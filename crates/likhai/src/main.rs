//! `likhai` in a terminal hands its arguments to the running app, or starts
//! one. `likhai --app` is that app.

use std::ffi::OsString;
use std::os::unix::process::parent_id;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use std::{env, io, thread};

use likhai::app::{self, Asked};
use likhai::boss::Programs;
use likhai::state;
use likhai_cli::{BindError, Command, HELP, Server, open, parse, start_app};

/// How long a new app waits for one that is just ending.
const HANDOVER: Duration = Duration::from_secs(3);

fn main() -> ExitCode {
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();
    let is_app = args.first().is_some_and(|arg| arg == "--app");
    let ended = if is_app {
        args.remove(0);
        run(args)
    } else if args.is_empty() && parent_id() == 1 {
        // The Finder and the Dock start it without a word.
        run(args)
    } else {
        ask(args)
    };
    match ended {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("likhai: {why}");
            ExitCode::FAILURE
        }
    }
}

/// The side of the terminal.
fn ask(args: Vec<OsString>) -> Result<(), String> {
    let folder = env::current_dir().map_err(|error| format!("no current folder: {error}"))?;
    let request = match parse(args, &folder)? {
        Command::Help => {
            print!("{HELP}");
            return Ok(());
        }
        Command::Version => {
            println!("likhai {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Command::Open(request) => request,
    };
    let start = || -> io::Result<()> {
        // The command may be a link to the real program.
        let program = env::current_exe()?.canonicalize()?;
        start_app(&program, &state::folder().join("likhai.log"))
    };
    let opened = open(&request, &state::socket(), start);
    opened.map(|_| ()).map_err(|error| error.to_string())
}

/// The app, until its last window is closed.
fn run(args: Vec<OsString>) -> Result<(), String> {
    let (ask, asked) = async_channel::unbounded();
    let from_finder = args.is_empty() && parent_id() == 1;
    if !args.is_empty() {
        let folder = env::current_dir().map_err(|error| format!("no current folder: {error}"))?;
        let Command::Open(request) = parse(args, &folder)? else {
            return Err("--app only takes files and folders".into());
        };
        let first = Asked {
            paths: request.paths,
            reply: None,
        };
        _ = ask.try_send(first);
    }
    // First of all, so that the terminal is heard as soon as possible.
    let server = match listen(ask) {
        Ok(server) => server,
        // The one that listens gets the request.
        Err(BindError::AlreadyRunning) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    gpui_kit::application()
        .with_assets(likhai::assets::Icons)
        .run(move |cx| {
            app::init(state::folder(), Programs::find(), cx);
            app::serve(asked, cx);
            if from_finder {
                app::open_last(cx);
            } else {
                app::quit_when_lonely(cx);
            }
            // The terminals that wait hear from it until the very end.
            cx.on_app_quit(move |_| {
                let _ = &server;
                async {}
            })
            .detach();
        });
    Ok(())
}

fn listen(ask: async_channel::Sender<Asked>) -> Result<Server, BindError> {
    let end = Instant::now() + HANDOVER;
    loop {
        let ask = ask.clone();
        let bound = Server::bind(&state::socket(), move |request, reply| {
            _ = ask.try_send(Asked::new(request, reply));
        });
        match bound {
            Err(BindError::AlreadyRunning) if Instant::now() < end => {
                thread::sleep(Duration::from_millis(50));
            }
            bound => return bound,
        }
    }
}
