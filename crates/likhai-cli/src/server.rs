//! The side of the app that listens.

use std::{
    fmt,
    fs::{self, File, OpenOptions, Permissions},
    io,
    os::unix::{
        fs::{FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags},
    fs::{FlockOperation, flock},
    io::Errno,
};

use crate::{
    arguments::Request,
    connection::{Connection, wait_ready},
    message::{self, Answer, Unreadable},
    socket,
};

/// How long a client gets to send its request.
const PATIENCE: Duration = Duration::from_secs(5);
/// How many clients may be sending at once, as each can use a megabyte.
const MAX_CLIENTS: usize = 64;
/// In characters. Keeps an answer small enough to be sent without waiting.
const MAX_REASON: usize = 1000;

#[derive(Debug)]
pub enum BindError {
    /// Another likhai is listening, so this one isn't needed.
    AlreadyRunning,
    Io(io::Error),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("likhai is already running"),
            Self::Io(error) => write!(f, "couldn't listen for the likhai command: {error}"),
        }
    }
}

impl std::error::Error for BindError {}

impl From<io::Error> for BindError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Listens for as long as it lives. Terminals that already wait for a file go
/// on waiting after it is dropped.
pub struct Server {
    path: PathBuf,
    stopped: Arc<AtomicBool>,
    /// Closing it wakes the listening thread.
    wake: Option<UnixStream>,
    listening: Option<JoinHandle<()>>,
    /// Held to the very end. Only its holder may touch the socket's file.
    _lock: File,
}

impl Server {
    /// Starts listening. `on_request` is called on a background thread, one
    /// request at a time, so it should only pass the request on.
    pub fn bind(
        path: &Path,
        on_request: impl Fn(Request, Reply) + Send + 'static,
    ) -> Result<Self, BindError> {
        socket::make_folder(socket::folder_of(path)?)?;
        let lock = lock(&path.with_added_extension("lock"))?;
        remove_stale(path)?;
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let (wake, woken) = UnixStream::pair()?;
        let stopped = Arc::new(AtomicBool::new(false));
        let clients = Clients {
            on_request: Arc::new(Mutex::new(on_request)),
            stopped: stopped.clone(),
            sending: Arc::new(()),
        };
        let listening = thread::Builder::new()
            .name("likhai-socket".into())
            .spawn(move || listen(&listener, &woken, &clients))?;
        Ok(Self {
            path: path.to_owned(),
            stopped,
            wake: Some(wake),
            listening: Some(listening),
            _lock: lock,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        let _ = fs::remove_file(&self.path);
        drop(self.wake.take());
        if let Some(listening) = self.listening.take() {
            let _ = listening.join();
        }
    }
}

/// The lock goes away with its process, however that ends. Its file stays:
/// removing it would let two apps lock two different files.
fn lock(path: &Path) -> Result<File, BindError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)?;
    loop {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(file),
            Err(Errno::INTR) => {}
            Err(Errno::WOULDBLOCK) => return Err(BindError::AlreadyRunning),
            Err(error) => return Err(BindError::Io(error.into())),
        }
    }
}

/// Removes what a crashed app left. Only for the holder of the lock.
fn remove_stale(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(there) if there.file_type().is_socket() => fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is in the way and isn't a socket", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn listen<F: Fn(Request, Reply) + Send + 'static>(
    listener: &UnixListener,
    woken: &UnixStream,
    clients: &Clients<F>,
) {
    loop {
        let ready = wait_ready(
            &mut [
                PollFd::new(listener, PollFlags::IN),
                PollFd::new(woken, PollFlags::IN),
            ],
            None,
        );
        if clients.stopped.load(Ordering::SeqCst) {
            return;
        }
        match ready.and_then(|_| listener.accept()) {
            Ok((stream, _)) => clients.welcome(stream),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            // Most likely out of file descriptors, which takes a moment to pass.
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

struct Clients<F> {
    on_request: Arc<Mutex<F>>,
    stopped: Arc<AtomicBool>,
    /// Has one more reference for each client that is still sending.
    sending: Arc<()>,
}

impl<F: Fn(Request, Reply) + Send + 'static> Clients<F> {
    /// Gives each client its own thread, so a slow one holds up only itself.
    fn welcome(&self, stream: UnixStream) {
        let Ok(connection) = Connection::new(stream) else {
            return;
        };
        if Arc::strong_count(&self.sending) > MAX_CLIENTS {
            let reason = "likhai is busy, try again".into();
            say(&connection, Answer::Refused(reason));
            return;
        }
        let sending = self.sending.clone();
        let on_request = self.on_request.clone();
        let stopped = self.stopped.clone();
        // Without a thread the connection closes, and the client tries again.
        let _ = thread::Builder::new()
            .name("likhai-client".into())
            .spawn(move || {
                let heard = hear(connection);
                drop(sending);
                let Some((request, reply)) = heard else {
                    return;
                };
                let on_request = on_request.lock().unwrap_or_else(PoisonError::into_inner);
                if stopped.load(Ordering::SeqCst) {
                    reply.hang_up();
                } else {
                    on_request(request, reply);
                }
            });
    }
}

fn hear(mut connection: Connection) -> Option<(Request, Reply)> {
    let reason = match connection.receive(Some(Instant::now() + PATIENCE)) {
        Ok(line) => match message::decode_request(&line) {
            Ok(request) => {
                let reply = Reply {
                    wait: request.wait,
                    connection: Some(connection),
                };
                return Some((request, reply));
            }
            Err(Unreadable::OtherVersion(_)) => {
                "the running likhai is another version, restart likhai"
            }
            Err(Unreadable::Malformed) => "likhai couldn't read the request",
        },
        Err(error) => match error.kind() {
            io::ErrorKind::TimedOut => "the request took too long to arrive",
            io::ErrorKind::FileTooLarge => "the request is too big",
            _ => return None,
        },
    };
    say(&connection, Answer::Refused(reason.into()));
    None
}

/// Never waits, because the app's main thread answers too. An answer always
/// fits in an empty socket, and a client that has left doesn't need it.
fn say(connection: &Connection, answer: Answer) {
    if let Ok(line) = message::encode_answer(answer) {
        let _ = connection.send(line, Instant::now());
    }
}

/// The answer still to be given. Dropping it refuses the request.
#[must_use = "dropping it refuses the request"]
pub struct Reply {
    wait: bool,
    connection: Option<Connection>,
}

impl Reply {
    /// Tells the client its request was taken.
    pub fn opened(mut self) -> Waiting {
        let connection = self.connection.take();
        if let Some(connection) = &connection {
            say(connection, Answer::Opened);
        }
        Waiting {
            client: connection
                .filter(|_| self.wait)
                .map(|connection| Arc::new(Client(connection))),
        }
    }

    /// Tells the client why not. The reason is shown in the terminal.
    pub fn refused(mut self, reason: impl Into<String>) {
        self.refuse(&reason.into());
    }

    fn refuse(&mut self, reason: &str) {
        if let Some(connection) = self.connection.take() {
            let reason = reason.chars().take(MAX_REASON).collect();
            say(&connection, Answer::Refused(reason));
        }
    }

    /// Without an answer the client looks for another app, or starts one.
    fn hang_up(mut self) {
        self.connection = None;
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.refuse("likhai didn't open it");
    }
}

/// A terminal that waits for files to be closed. Clone it to have one for each
/// file: the terminal goes on when the last one is gone.
#[derive(Clone)]
#[must_use = "the terminal stops waiting when this is dropped"]
pub struct Waiting {
    client: Option<Arc<Client>>,
}

impl Waiting {
    /// The file is closed. The same as dropping it.
    pub fn done(self) {}

    /// Whether the terminal went away, for example with Ctrl+C. Always false
    /// for a client that didn't ask to wait.
    pub fn client_gone(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|client| client.0.is_closed())
    }
}

struct Client(Connection);

impl Drop for Client {
    fn drop(&mut self) {
        // A crash drops things too, and git must not take that for a finished
        // message. Hanging up without a word is an error to the client.
        if !thread::panicking() {
            say(&self.0, Answer::Done);
        }
    }
}
