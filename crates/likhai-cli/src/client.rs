//! The side of the terminal: asks the app, and starts it when none runs.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io,
    os::unix::{fs::OpenOptionsExt as _, net::UnixStream, process::CommandExt as _},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{
    arguments::Request,
    connection::Connection,
    message::{self, Answer, MAX_BYTES, Unreadable},
    socket,
};

/// How long the app gets to start, and to answer.
const PATIENCE: Duration = Duration::from_secs(10);
const PAUSE: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The app took the request.
    Opened,
    /// The app took it, and the files are closed again.
    Closed,
}

#[derive(Debug)]
pub enum OpenError {
    /// The app couldn't be started.
    Start(io::Error),
    /// The app runs or was started, but doesn't answer.
    NoAnswer,
    /// The app said no, and this is why.
    Refused(String),
    /// The running app is older or newer than this program.
    OtherVersion,
    /// The app ended before the files were closed.
    AppGone,
    /// More paths than fit in one message.
    TooBig,
    Io(io::Error),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(error) => write!(f, "couldn't start likhai: {error}"),
            Self::NoAnswer => {
                let seconds = PATIENCE.as_secs();
                write!(f, "likhai didn't answer within {seconds} seconds")
            }
            Self::Refused(reason) => f.write_str(reason),
            Self::OtherVersion => {
                f.write_str("the running likhai is another version, restart likhai")
            }
            Self::AppGone => f.write_str("likhai ended before the file was closed"),
            Self::TooBig => f.write_str("too many files to open at once"),
            Self::Io(error) => write!(f, "couldn't talk to likhai: {error}"),
        }
    }
}

impl std::error::Error for OpenError {}

/// Hands the request to the app. When none answers, `start` is called once and
/// has to start one. With `wait`, returns only when the files are closed.
pub fn open(
    request: &Request,
    socket: &Path,
    start: impl FnOnce() -> io::Result<()>,
) -> Result<Outcome, OpenError> {
    open_within(PATIENCE, request, socket, start)
}

fn open_within(
    patience: Duration,
    request: &Request,
    socket: &Path,
    start: impl FnOnce() -> io::Result<()>,
) -> Result<Outcome, OpenError> {
    let line = message::encode_request(request).map_err(|error| OpenError::Io(error.into()))?;
    if line.len() > MAX_BYTES {
        return Err(OpenError::TooBig);
    }
    let ask = || ask(&line, request.wait, socket, patience);
    if let Some(outcome) = ask()? {
        return Ok(outcome);
    }
    start().map_err(OpenError::Start)?;
    let deadline = Instant::now() + patience;
    loop {
        if let Some(outcome) = ask()? {
            return Ok(outcome);
        }
        if Instant::now() >= deadline {
            return Err(OpenError::NoAnswer);
        }
        thread::sleep(PAUSE);
    }
}

/// One try. None when there is no app to answer.
fn ask(
    line: &[u8],
    wait: bool,
    socket: &Path,
    patience: Duration,
) -> Result<Option<Outcome>, OpenError> {
    let Some(mut app) = connect(socket).map_err(OpenError::Io)? else {
        return Ok(None);
    };
    let deadline = Instant::now() + patience;
    // An app that refuses halfway stops reading, and its answer says why.
    if let Err(error) = app.send(line.to_vec(), deadline)
        && !is_hang_up(&error)
    {
        return Err(failed(error));
    }
    match app.receive(Some(deadline)) {
        Ok(answer) => match understand(&answer)? {
            Answer::Opened if wait => {}
            Answer::Opened => return Ok(Some(Outcome::Opened)),
            Answer::Refused(reason) => return Err(OpenError::Refused(reason)),
            Answer::Done => return Err(nonsense()),
        },
        // The app was just ending.
        Err(error) if is_hang_up(&error) => return Ok(None),
        Err(error) => return Err(failed(error)),
    }
    match app.receive(None) {
        Ok(answer) => match understand(&answer)? {
            Answer::Done => Ok(Some(Outcome::Closed)),
            Answer::Refused(_) | Answer::Opened => Err(nonsense()),
        },
        Err(error) if is_hang_up(&error) => Err(OpenError::AppGone),
        Err(error) => Err(failed(error)),
    }
}

fn connect(socket: &Path) -> io::Result<Option<Connection>> {
    let connected = socket::check_folder(socket::folder_of(socket)?)
        .and_then(|()| UnixStream::connect(socket))
        .and_then(Connection::new);
    match connected {
        Ok(connection) => Ok(Some(connection)),
        Err(error) => match error.kind() {
            // Refused by the system: the socket is there, but its app is gone.
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Ok(None),
            _ => Err(error),
        },
    }
}

fn understand(answer: &[u8]) -> Result<Answer, OpenError> {
    message::decode_answer(answer).map_err(|error| match error {
        Unreadable::OtherVersion(_) => OpenError::OtherVersion,
        Unreadable::Malformed => nonsense(),
    })
}

fn nonsense() -> OpenError {
    let error = io::Error::new(io::ErrorKind::InvalidData, "its answer makes no sense");
    OpenError::Io(error)
}

fn failed(error: io::Error) -> OpenError {
    match error.kind() {
        io::ErrorKind::TimedOut => OpenError::NoAnswer,
        _ => OpenError::Io(error),
    }
}

fn is_hang_up(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::NotConnected
    )
}

/// Starts `program --app` so that it outlives the terminal. What it prints is
/// added to the end of `log`. It keeps the terminal's environment, because
/// that has the PATH where the language servers are.
pub fn start_app(program: &Path, log: &Path) -> io::Result<()> {
    if let Some(folder) = log.parent() {
        fs::create_dir_all(folder)?;
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)?;
    // The app starts in another folder, where a relative path leads nowhere.
    let mut command = Command::new(std::path::absolute(program)?);
    command
        .arg("--app")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: only one system call happens between fork and exec, and nothing
    // is allocated or locked.
    unsafe {
        // Ctrl+C and closing the terminal reach every process of its session,
        // so the app gets a session of its own.
        command.pre_exec(|| {
            rustix::process::setsid()?;
            Ok(())
        });
    }
    let mut app = command.spawn()?;
    // With --wait this process can outlive the app, which would stay behind as
    // a zombie if nobody asked how it ended.
    thread::Builder::new()
        .name("likhai-reaper".into())
        .spawn(move || app.wait())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, os::unix::net::UnixListener};

    use super::*;
    use crate::arguments::Target;

    const SHORT: Duration = Duration::from_millis(100);

    fn request() -> Request {
        Request {
            paths: vec![Target {
                path: "/a".into(),
                line: None,
                column: None,
            }],
            wait: false,
        }
    }

    #[test]
    fn gives_up_when_the_started_app_never_listens() {
        let dir = tempfile::tempdir().unwrap();
        let started = Cell::new(0);
        let result = open_within(SHORT, &request(), &dir.path().join("s"), || {
            started.set(started.get() + 1);
            Ok(())
        });
        assert!(matches!(result, Err(OpenError::NoAnswer)));
        assert_eq!(started.get(), 1);
    }

    #[test]
    fn an_app_that_hangs_isnt_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let _listener = UnixListener::bind(&socket).unwrap();
        let result = open_within(SHORT, &request(), &socket, || panic!("started"));
        assert!(matches!(result, Err(OpenError::NoAnswer)));
    }
}
