//! A fake language server: the test binary running itself again.
//!
//! Each test file has a `fake_server` test that calls [`serve_if_asked`]. The test harness
//! prints to stdout before it runs anything, so the fake server's stdout goes to /dev/null
//! and the messages go through descriptor 3, which the shell points at the real one.
//!
//! It runs in the test's root folder, reads `options.json` there and adds a line to
//! `log.jsonl` for its start and for every message it gets.

// Each test file uses only a part of this.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use likhai_lsp::ServerSpec;
use likhai_lsp::transport::{Message, ResponseError, read_message, write_message};
use serde_json::{Value, json};

/// Longer than anything here should take, but short enough for a clear failure.
pub const PATIENCE: Duration = Duration::from_secs(4);

const ASKED: &str = "LIKHAI_FAKE_SERVER";
const RUN: &str = "--exact fake_server --nocapture 3>&1 1>/dev/null";

pub fn fake_spec() -> ServerSpec {
    let exe = std::env::current_exe().unwrap();
    ServerSpec {
        name: "fake".into(),
        command: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!("exec \"$0\" {RUN}"),
            exe.to_str().unwrap().into(),
        ],
        env: vec![(ASKED.into(), "1".into())],
        initialization_options: Some(json!({ "from": "the spec" })),
        settings: json!({ "python": { "pythonPath": "/venv/bin/python" } }),
    }
}

/// A program that runs the fake server whatever its arguments are.
pub fn fake_program(folder: &Path) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let path = folder.join("fake-server");
    let script = format!(
        "#!/bin/sh\n{ASKED}=1 exec '{}' {RUN}\n",
        exe.to_str().unwrap()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

pub fn set_options(root: &Path, options: &Value) {
    fs::write(root.join("options.json"), options.to_string()).unwrap();
}

/// What the fake servers in this folder have logged so far.
pub fn log(root: &Path) -> Vec<Value> {
    let text = fs::read_to_string(root.join("log.jsonl")).unwrap_or_default();
    // The last line may be half written.
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    whole
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The logged messages with this method.
pub fn logged(root: &Path, method: &str) -> Vec<Value> {
    let mut lines = log(root);
    lines.retain(|line| line["method"] == method);
    lines
}

/// The process ids of the servers that have started in this folder, in order.
pub fn starts(root: &Path) -> Vec<i32> {
    log(root)
        .iter()
        .filter_map(|line| line["start"].as_i64())
        .map(|pid| pid as i32)
        .collect()
}

pub fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !ready() {
        assert!(Instant::now() < end, "waited too long for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Reads from a channel until something matches.
pub fn wait_for<T: std::fmt::Debug>(
    events: &Receiver<T>,
    what: &str,
    matches: impl Fn(&T) -> bool,
) -> T {
    let end = Instant::now() + PATIENCE;
    loop {
        match events.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(event) if matches(&event) => return event,
            Ok(_) => {}
            Err(error) => panic!("no {what}: {error}"),
        }
    }
}

unsafe extern "C" {
    safe fn kill(pid: i32, signal: i32) -> i32;
}

/// Also true for a process that has ended but that nobody has waited for.
pub fn is_alive(pid: i32) -> bool {
    kill(pid, 0) == 0
}

pub fn serve_if_asked() {
    if std::env::var_os(ASKED).is_some() {
        serve();
        process::exit(0);
    }
}

struct Server {
    log: File,
    output: File,
    /// Requests that "test/release" answers.
    held: Vec<(Value, Value)>,
    /// Requests that wait for the client to answer the server's own, by its id.
    asked: HashMap<String, Value>,
    /// What it says it counts columns in.
    encoding: Value,
}

fn serve() {
    let options: Value = fs::read("options.json")
        .map(|text| serde_json::from_slice(&text).unwrap())
        .unwrap_or_default();
    let mut server = Server {
        log: OpenOptions::new()
            .create(true)
            .append(true)
            .open("log.jsonl")
            .unwrap(),
        output: OpenOptions::new().write(true).open("/dev/fd/3").unwrap(),
        held: Vec::new(),
        asked: HashMap::new(),
        encoding: options["encoding"].clone(),
    };
    server.note(&json!({ "start": process::id() }));

    let stubborn = options["stubborn"] == true;
    if stubborn {
        // Something that would outlive the server if only the server were killed.
        server.note(&json!({ "helper": start_helper() }));
    }

    // No room to queue: when the server stops looking, its stdin fills up.
    let (sender, messages) = mpsc::sync_channel(0);
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        while let Ok(Some(message)) = read_message(&mut input) {
            if sender.send(message).is_err() {
                return;
            }
        }
    });

    for message in &messages {
        match message {
            Message::Request { id, method, params } => {
                server.note(&json!({ "method": method, "id": id, "params": params }));
                if method == "initialize" {
                    if let Some(delay) = options["delay"].as_u64() {
                        let early = messages.recv_timeout(Duration::from_millis(delay));
                        if !matches!(early, Err(RecvTimeoutError::Timeout)) {
                            server.note(&json!({ "early": format!("{early:?}") }));
                        }
                    }
                    if let Some(reason) = options["refuse"].as_str() {
                        server.refuse(id, reason);
                        continue;
                    }
                }
                if !(stubborn && method == "shutdown") {
                    server.answer(id, &method, params);
                }
            }
            Message::Notification { method, params } => {
                server.note(&json!({ "method": method, "params": params }));
                if method == "exit" && !stubborn {
                    process::exit(0);
                }
                let text = params["textDocument"]["text"]
                    .as_str()
                    .or_else(|| params["contentChanges"][0]["text"].as_str());
                if text.is_some_and(|text| text.contains("CRASH")) {
                    let once = text.is_some_and(|text| text.contains("CRASH ONCE"));
                    if !once || File::create_new("crashed").is_ok() {
                        process::exit(1);
                    }
                }
            }
            Message::Response { id, result } => {
                let answer = match result {
                    Ok(result) => json!({ "result": result }),
                    Err(error) => json!({ "error": error }),
                };
                let asker = server.asked.remove(id.as_str().unwrap()).unwrap();
                server.reply(asker, answer);
            }
        }
    }
    if stubborn {
        loop {
            thread::park();
        }
    }
}

// Nobody waits for it, because the test is about it being left behind.
#[allow(clippy::zombie_processes)]
fn start_helper() -> u32 {
    Command::new("/bin/sleep").arg("30").spawn().unwrap().id()
}

impl Server {
    fn note(&mut self, line: &Value) {
        self.log.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn send(&mut self, message: &Message) {
        write_message(&mut self.output, message).unwrap();
    }

    fn reply(&mut self, id: Value, result: Value) {
        self.send(&Message::Response {
            id,
            result: Ok(result),
        });
    }

    fn refuse(&mut self, id: Value, reason: &str) {
        self.send(&Message::Response {
            id,
            result: Err(ResponseError {
                code: -32001,
                message: reason.into(),
                data: None,
            }),
        });
    }

    fn answer(&mut self, id: Value, method: &str, params: Value) {
        match method {
            "initialize" => {
                let result = json!({ "capabilities": {
                    "hoverProvider": true,
                    "positionEncoding": self.encoding,
                } });
                self.reply(id, result);
            }
            "shutdown" => self.reply(id, Value::Null),
            "test/echo" => self.reply(id, params),
            "test/error" => self.refuse(id, "no such luck"),
            "test/silence" => {}
            "test/hold" => self.held.push((id, params)),
            "test/release" => {
                self.reply(id, Value::Null);
                while let Some((id, params)) = self.held.pop() {
                    self.reply(id, params);
                }
            }
            "test/trickle" => {
                let mut bytes = Vec::new();
                let result = Ok(params);
                write_message(&mut bytes, &Message::Response { id, result }).unwrap();
                for byte in bytes {
                    self.output.write_all(&[byte]).unwrap();
                    thread::sleep(Duration::from_micros(200));
                }
            }
            // Sends notifications and the answer in a single write.
            "test/emit" => {
                let mut bytes = Vec::new();
                for item in params.as_array().unwrap() {
                    let message = Message::Notification {
                        method: item["method"].as_str().unwrap().into(),
                        params: item["params"].clone(),
                    };
                    write_message(&mut bytes, &message).unwrap();
                }
                let result = Ok(Value::Null);
                write_message(&mut bytes, &Message::Response { id, result }).unwrap();
                self.output.write_all(&bytes).unwrap();
            }
            // Sends the client a request and answers with what comes back.
            "test/ask" => {
                let own_id = format!("ask-{id}");
                self.asked.insert(own_id.clone(), id);
                self.send(&Message::Request {
                    id: own_id.into(),
                    method: params["method"].as_str().unwrap().into(),
                    params: params["params"].clone(),
                });
            }
            "test/raw" => {
                let bytes = params.as_str().unwrap().as_bytes();
                self.output.write_all(bytes).unwrap();
            }
            "test/flood" => {
                let line = [b'x'; 1023];
                for _ in 0..1024 {
                    io::stderr().write_all(&line).unwrap();
                    io::stderr().write_all(b"\n").unwrap();
                }
                io::stderr().write_all(b"the end").unwrap();
                self.reply(id, Value::Null);
            }
            "test/die" => {
                io::stderr().write_all(b"last words").unwrap();
                self.output
                    .write_all(params.as_str().unwrap_or("").as_bytes())
                    .unwrap();
                process::exit(3);
            }
            "test/sleep" => thread::sleep(Duration::from_secs(30)),
            _ => panic!("the fake server doesn't know {method}"),
        }
    }
}
