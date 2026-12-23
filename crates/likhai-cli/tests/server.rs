//! Both sides talking over a real socket, in one process.

mod common;

use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    fs::{self, Permissions},
    io::{self, Read as _, Write as _},
    os::unix::{
        ffi::OsStrExt as _,
        fs::PermissionsExt as _,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Barrier,
        mpsc::{Receiver, channel},
    },
    thread,
    time::Duration,
};

use common::{LONG, request, wait_until};
use likhai_cli::{BindError, OpenError, Outcome, Reply, Request, Server, open};
use tempfile::TempDir;

struct App {
    server: Server,
    requests: Receiver<(Request, Reply)>,
    socket: PathBuf,
    _dir: TempDir,
}

/// An app that leaves answering to the test.
fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let (sender, requests) = channel();
    let server = Server::bind(&socket, move |request, reply| {
        let _ = sender.send((request, reply));
    })
    .unwrap();
    App {
        server,
        requests,
        socket,
        _dir: dir,
    }
}

impl App {
    fn next(&self) -> (Request, Reply) {
        self.requests.recv_timeout(LONG).expect("no request came")
    }
}

/// An app that takes everything.
fn easy_app(socket: &Path) -> Result<Server, BindError> {
    Server::bind(socket, |_, reply| reply.opened().done())
}

fn never() -> io::Result<()> {
    panic!("the app was started, but one was running")
}

/// Sends the bytes as they are and returns everything that comes back.
fn say(socket: &Path, bytes: &[u8]) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(LONG)).unwrap();
    // The app may hang up before it has read everything.
    let _ = stream.write_all(bytes);
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

#[test]
fn the_request_arrives_as_it_was_sent() {
    let app = app();
    let mut asked = request("/a b/ü.rs", false);
    let mut odd = asked.paths[0].clone();
    odd.path = OsStr::from_bytes(b"/not\xff\xfeutf8\n").into();
    odd.line = None;
    odd.column = None;
    asked.paths.push(odd);
    thread::scope(|scope| {
        let client = scope.spawn(|| open(&asked, &app.socket, never));
        let (got, reply) = app.next();
        assert_eq!(got, asked);
        let waiting = reply.opened();
        // The terminal has its prompt back, though the file is still open.
        assert_eq!(client.join().unwrap().unwrap(), Outcome::Opened);
        assert!(!waiting.client_gone());
    });
}

#[test]
fn waiting_ends_when_every_file_is_closed() {
    let app = app();
    thread::scope(|scope| {
        let client = scope.spawn(|| open(&request("/a", true), &app.socket, never));
        let (_, reply) = app.next();
        let one = reply.opened();
        let other = one.clone();
        one.done();
        thread::sleep(Duration::from_millis(30));
        assert!(!client.is_finished());
        assert!(!other.client_gone());
        drop(other);
        assert_eq!(client.join().unwrap().unwrap(), Outcome::Closed);
    });
}

#[test]
fn waiting_outlives_the_server() {
    let App {
        server,
        requests,
        socket,
        _dir,
    } = app();
    thread::scope(|scope| {
        let client = scope.spawn(|| open(&request("/a", true), &socket, never));
        let waiting = requests.recv_timeout(LONG).unwrap().1.opened();
        drop(server);
        assert!(!waiting.client_gone());
        waiting.done();
        assert_eq!(client.join().unwrap().unwrap(), Outcome::Closed);
    });
}

#[test]
fn a_panic_isnt_a_closed_file() {
    let app = app();
    thread::scope(|scope| {
        let client = scope.spawn(|| open(&request("/a", true), &app.socket, never));
        let waiting = app.next().1.opened();
        let crash = thread::spawn(move || {
            let _waiting = waiting;
            panic!("on purpose");
        });
        assert!(crash.join().is_err());
        assert!(matches!(client.join().unwrap(), Err(OpenError::AppGone)));
    });
}

#[test]
fn the_app_notices_that_a_client_went_away() {
    let app = app();
    let mut client = UnixStream::connect(&app.socket).unwrap();
    client
        .write_all(b"{\"version\":1,\"wait\":true,\"paths\":[{\"path\":\"/a\"}]}\n")
        .unwrap();
    let waiting = app.next().1.opened();
    assert!(!waiting.client_gone());
    drop(client);
    wait_until("the client is gone", || waiting.client_gone());
    waiting.done();
}

#[test]
fn a_refusal_says_why() {
    let app = app();
    let refusal = |answer: fn(Reply)| {
        thread::scope(|scope| {
            let client = scope.spawn(|| open(&request("/a", true), &app.socket, never));
            answer(app.next().1);
            match client.join().unwrap() {
                Err(OpenError::Refused(reason)) => reason,
                other => panic!("not refused: {other:?}"),
            }
        })
    };
    assert_eq!(refusal(|reply| reply.refused("no window")), "no window");
    assert!(!refusal(drop).is_empty());
    // Characters that take the most room must still fit without waiting.
    let long = refusal(|reply| reply.refused("\u{1}".repeat(1_000_000)));
    assert_eq!(long.len(), 1000);
}

#[test]
fn garbage_is_refused_and_harms_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let _server = easy_app(&socket).unwrap();
    for garbage in [&b"\n"[..], b"GET / HTTP/1.1\r\n", b"\xff\x00\n", b"[1]\n"] {
        assert!(say(&socket, garbage).contains("refused"));
    }
    // This one leaves in the middle of a line.
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(b"{\"version\":1,").unwrap();
    drop(stream);
    let outcome = open(&request("/a", false), &socket, never).unwrap();
    assert_eq!(outcome, Outcome::Opened);
}

#[test]
fn a_message_that_is_too_big_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let _server = easy_app(&socket).unwrap();
    let answer = say(&socket, &vec![b' '; 3 * 1024 * 1024]);
    assert!(answer.contains("too big"), "{answer}");

    let huge = request(&format!("/{}", "a".repeat(1024 * 1024)), false);
    let result = open(&huge, &socket, never);
    assert!(matches!(result, Err(OpenError::TooBig)));

    // A lot, but not too much.
    let big = request(&format!("/{}", "a".repeat(1000 * 1000)), false);
    assert_eq!(open(&big, &socket, never).unwrap(), Outcome::Opened);
}

#[test]
fn silent_clients_hold_nobody_up() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let _server = easy_app(&socket).unwrap();
    let silent: Vec<_> = (0..10)
        .map(|_| UnixStream::connect(&socket).unwrap())
        .collect();
    let (sender, done) = channel();
    thread::spawn(move || sender.send(open(&request("/a", false), &socket, never)));
    // Less than the time the silent ones get.
    let result = done.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(result.unwrap(), Outcome::Opened);
    drop(silent);
}

#[test]
fn twenty_clients_at_once() {
    let app = app();
    let barrier = Barrier::new(20);
    thread::scope(|scope| {
        let clients: Vec<_> = (0..20)
            .map(|number| {
                let (barrier, socket) = (&barrier, &app.socket);
                scope.spawn(move || {
                    let request = request(&format!("/{number}"), number % 2 == 0);
                    barrier.wait();
                    open(&request, socket, never).unwrap()
                })
            })
            .collect();
        let mut paths = Vec::new();
        let mut waiting = Vec::new();
        for _ in 0..20 {
            let (request, reply) = app.next();
            paths.push(request.paths[0].path.clone());
            waiting.push(reply.opened());
        }
        drop(waiting);
        for (number, client) in clients.into_iter().enumerate() {
            let expected = match number % 2 {
                0 => Outcome::Closed,
                _ => Outcome::Opened,
            };
            assert_eq!(client.join().unwrap(), expected);
        }
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 20);
    });
}

#[test]
fn only_one_of_eight_servers_wins() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        // The folder isn't there yet either.
        let socket = dir.path().join("likhai/s");
        let barrier = Barrier::new(8);
        let results: Vec<_> = thread::scope(|scope| {
            let racers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        easy_app(&socket)
                    })
                })
                .collect();
            racers
                .into_iter()
                .map(|racer| racer.join().unwrap())
                .collect()
        });
        let (won, lost): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
        assert_eq!(won.len(), 1);
        for result in lost {
            assert!(matches!(result, Err(BindError::AlreadyRunning)));
        }
        // The losers left the winner's socket alone.
        let outcome = open(&request("/a", false), &socket, never).unwrap();
        assert_eq!(outcome, Outcome::Opened);
    }
}

#[test]
fn a_dropped_server_makes_room_for_the_next() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    for _ in 0..3 {
        let server = easy_app(&socket).unwrap();
        assert!(matches!(easy_app(&socket), Err(BindError::AlreadyRunning)));
        let mode = fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(server);
        assert!(!socket.exists());
    }
}

#[test]
fn a_file_in_the_way_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    fs::write(&socket, "precious").unwrap();
    assert!(matches!(easy_app(&socket), Err(BindError::Io(_))));
    assert_eq!(fs::read(&socket).unwrap(), b"precious");
}

#[test]
fn an_unsafe_folder_is_refused_by_both_sides() {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o777)).unwrap();
    let socket = dir.path().join("s");
    assert!(matches!(easy_app(&socket), Err(BindError::Io(_))));
    let result = open(&request("/a", false), &socket, never);
    assert!(matches!(result, Err(OpenError::Io(_))));
}

#[test]
fn the_app_is_started_once_and_only_when_needed() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("likhai/s");
    let started = Cell::new(0);
    let server = RefCell::new(None);
    let start = || {
        started.set(started.get() + 1);
        *server.borrow_mut() = Some(easy_app(&socket).unwrap());
        Ok(())
    };
    for _ in 0..3 {
        let outcome = open(&request("/a", false), &socket, start).unwrap();
        assert_eq!(outcome, Outcome::Opened);
        assert_eq!(started.get(), 1);
    }
}

#[test]
fn a_failed_start_is_reported_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let result = open(&request("/a", false), &dir.path().join("s"), || {
        Err(io::ErrorKind::NotFound.into())
    });
    assert!(matches!(result, Err(OpenError::Start(_))));
}

#[test]
fn another_version_says_to_restart() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("s");
    let server = easy_app(&socket).unwrap();
    let answer = say(&socket, b"{\"version\":2,\"open\":[]}\n");
    assert!(answer.contains("restart likhai"), "{answer}");
    drop(server);

    let other = UnixListener::bind(&socket).unwrap();
    thread::scope(|scope| {
        let client = scope.spawn(|| open(&request("/a", false), &socket, never));
        let (mut stream, _) = other.accept().unwrap();
        stream.write_all(b"{\"version\":2,\"ok\":true}\n").unwrap();
        let error = client.join().unwrap().unwrap_err();
        assert!(matches!(error, OpenError::OtherVersion));
        assert!(error.to_string().contains("restart likhai"));
    });
}
