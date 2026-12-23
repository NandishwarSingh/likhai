//! An app in a process of its own, which can be killed.

mod common;

use std::{
    env, fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, mpsc::channel},
    thread,
};

use common::{LONG, request, wait_until};
use likhai_cli::{OpenError, Outcome, Server, open, start_app};
use rustix::process::{Pid, Signal, getsid, kill_process, test_kill_process};

const SOCKET: &str = "LIKHAI_TEST_SOCKET";

/// Not a test: the other tests run this file again with only this in it, to
/// have an app that takes every request and never closes a file.
#[test]
fn app() {
    let Some(socket) = env::var_os(SOCKET) else {
        return;
    };
    let open_files = Mutex::new(Vec::new());
    let _server = Server::bind(Path::new(&socket), move |_, reply| {
        open_files.lock().unwrap().push(reply.opened());
    })
    .unwrap();
    // Ends by itself in case the test that started it couldn't kill it.
    thread::sleep(LONG);
}

fn run_app(socket: &Path) -> Child {
    let app = Command::new(env::current_exe().unwrap())
        .args(["app", "--exact"])
        .env(SOCKET, socket)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let ready = || {
        open(&request("/a", false), socket, || {
            Err(std::io::ErrorKind::Other.into())
        })
    };
    wait_until("the app listens", || ready().is_ok());
    app
}

fn write_script(path: &Path, text: &str) {
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The number the last `pid=` line in the log has.
fn logged_pid(log: &Path) -> Pid {
    let text = fs::read_to_string(log).unwrap();
    let pid = text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("pid="));
    Pid::from_raw(pid.unwrap().parse().unwrap()).unwrap()
}

#[test]
fn a_killed_app_leaves_a_socket_that_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let mut app = run_app(&socket);
    app.kill().unwrap();
    app.wait().unwrap();
    assert!(socket.exists());

    let mut server = None;
    let outcome = open(&request("/a", false), &socket, || {
        server = Some(Server::bind(&socket, |_, reply| reply.opened().done()).unwrap());
        Ok(())
    });
    assert_eq!(outcome.unwrap(), Outcome::Opened);
    assert!(server.is_some());
}

#[test]
fn waiting_ends_in_an_error_when_the_app_dies() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let mut app = run_app(&socket);
    let (sender, result) = channel();
    thread::spawn(move || {
        let start = || panic!("the app was started, but one was running");
        sender.send(open(&request("/a", true), &socket, start))
    });
    let early = result.recv_timeout(std::time::Duration::from_millis(50));
    assert!(early.is_err(), "didn't wait: {early:?}");
    app.kill().unwrap();
    app.wait().unwrap();
    let result = result.recv_timeout(LONG).unwrap();
    assert!(matches!(result, Err(OpenError::AppGone)), "{result:?}");
}

#[test]
fn the_app_is_started_used_again_and_started_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| -> PathBuf { dir.path().join(name) };
    let (socket, log, program) = (path("s"), path("log"), path("likhai"));
    let this = env::current_exe().unwrap();
    write_script(
        &program,
        &format!(
            "echo pid=$$\n{SOCKET}='{}' exec '{}' app --exact",
            socket.display(),
            this.display()
        ),
    );
    let ask = || {
        let mut started = false;
        let outcome = open(&request("/a", false), &socket, || {
            started = true;
            start_app(&program, &log)
        });
        assert_eq!(outcome.unwrap(), Outcome::Opened);
        started
    };
    assert!(ask());
    assert!(!ask());
    let app = logged_pid(&log);
    kill_process(app, Signal::KILL).unwrap();
    wait_until("the app is gone", || test_kill_process(app).is_err());
    assert!(ask());
    kill_process(logged_pid(&log), Signal::KILL).unwrap();
}

#[test]
fn a_started_app_is_cut_loose_from_the_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("likhai");
    let log = dir.path().join("logs/log");
    fs::create_dir(dir.path().join("logs")).unwrap();
    fs::write(&log, "earlier\n").unwrap();
    write_script(
        &program,
        "echo \"args=$*\"\necho \"folder=$(pwd)\"\necho \"path=$PATH\"\n\
         read line || echo no input\necho problem >&2\necho pid=$$\nexec sleep 8",
    );
    start_app(&program, &log).unwrap();
    let text = || fs::read_to_string(&log).unwrap();
    wait_until("the app has written its log", || {
        text().contains("pid=") && text().ends_with('\n')
    });

    let text = text();
    let path = format!("path={}", env::var("PATH").unwrap());
    let lines: Vec<_> = text.lines().take(6).collect();
    let expected = [
        "earlier",
        "args=--app",
        "folder=/",
        &path,
        "no input",
        "problem",
    ];
    assert_eq!(lines, expected);

    let app = logged_pid(&log);
    assert_eq!(getsid(Some(app)).unwrap(), app);
    kill_process(app, Signal::KILL).unwrap();
    // A zombie would still be found.
    wait_until("the app is gone", || test_kill_process(app).is_err());
}

#[test]
fn a_missing_program_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    assert!(start_app(&missing, &dir.path().join("log")).is_err());
}
