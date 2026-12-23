mod common;

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use common::{
    PATIENCE, fake_spec, is_alive, log, logged, set_options, starts, wait_for, wait_until,
};
use likhai_lsp::edits::Encoding;
use likhai_lsp::{Client, Event, Level, RequestError, RequestId, ServerSpec, path_to_uri};
use lsp_types::notification::Notification;
use lsp_types::request::Request;
use serde_json::{Value, json};
use tempfile::TempDir;

#[test]
fn fake_server() {
    common::serve_if_asked();
}

/// Requests only the fake server knows.
macro_rules! test_requests {
    ($($name:ident = $method:literal,)*) => {$(
        enum $name {}
        impl Request for $name {
            type Params = Value;
            type Result = Value;
            const METHOD: &'static str = $method;
        }
    )*};
}

test_requests! {
    Echo = "test/echo",
    Fail = "test/error",
    Silence = "test/silence",
    Hold = "test/hold",
    Release = "test/release",
    Trickle = "test/trickle",
    Emit = "test/emit",
    Ask = "test/ask",
    Raw = "test/raw",
    Flood = "test/flood",
    Die = "test/die",
    Sleep = "test/sleep",
}

enum Note {}
impl Notification for Note {
    type Params = Value;
    const METHOD: &'static str = "test/note";
}

struct Setup {
    client: Client,
    events: Receiver<Event>,
    root: TempDir,
}

fn setup() -> Setup {
    setup_with(&Value::Null)
}

fn setup_with(options: &Value) -> Setup {
    let root = tempfile::tempdir().unwrap();
    set_options(root.path(), options);
    let (sender, events) = mpsc::channel();
    let client = Client::start(fake_spec(), root.path().into(), move |event| {
        let _ = sender.send(event);
    })
    .unwrap();
    Setup {
        client,
        events,
        root,
    }
}

type Answers = Receiver<anyhow::Result<Value>>;

impl Setup {
    fn send<R: Request<Params = Value, Result = Value>>(
        &self,
        params: Value,
    ) -> (RequestId, Answers) {
        let (sender, answers) = mpsc::channel();
        let id = self.client.request::<R>(params, move |answer| {
            let _ = sender.send(answer);
        });
        (id, answers)
    }

    fn ask<R: Request<Params = Value, Result = Value>>(
        &self,
        params: Value,
    ) -> anyhow::Result<Value> {
        only(&self.send::<R>(params).1)
    }

    fn wait_ready(&self) {
        wait_for(&self.events, "Ready", |event| {
            matches!(event, Event::Ready(_))
        });
    }

    fn wait_stopped(&self) -> (Option<i32>, String) {
        let event = wait_for(&self.events, "Stopped", |event| {
            matches!(event, Event::Stopped { .. })
        });
        match event {
            Event::Stopped { code, stderr_tail } => (code, stderr_tail),
            _ => unreachable!(),
        }
    }
}

/// The answer, after checking that `done` can't be called again: its sender is gone.
fn only(answers: &Answers) -> anyhow::Result<Value> {
    let answer = answers.recv_timeout(PATIENCE).expect("done wasn't called");
    assert_eq!(
        answers.recv_timeout(PATIENCE).err(),
        Some(mpsc::RecvTimeoutError::Disconnected)
    );
    answer
}

fn reason(answer: anyhow::Result<Value>) -> RequestError {
    let error = answer.expect_err("the request should have failed");
    error.downcast_ref::<RequestError>().unwrap().clone()
}

#[test]
fn messages_wait_for_initialize_and_keep_their_order() {
    let before = Instant::now();
    let setup = setup_with(&json!({ "delay": 400 }));
    let (_, first) = setup.send::<Echo>(json!([1]));
    setup.client.notify::<Note>(json!({ "note": 2 }));
    let (_, third) = setup.send::<Echo>(json!([3]));
    assert!(before.elapsed() < Duration::from_millis(400));

    assert_eq!(only(&first).unwrap(), json!([1]));
    assert_eq!(only(&third).unwrap(), json!([3]));
    assert!(before.elapsed() >= Duration::from_millis(400));
    // The fake server logs "early" if anything comes before it has answered.
    let seen: Vec<Value> = log(setup.root.path())[1..]
        .iter()
        .map(|line| line["method"].clone())
        .collect();
    assert_eq!(
        seen,
        [
            "initialize",
            "initialized",
            "test/echo",
            "test/note",
            "test/echo"
        ]
    );
    let Event::Ready(capabilities) = setup.events.recv_timeout(PATIENCE).unwrap() else {
        panic!("the first event isn't Ready");
    };
    assert!(capabilities.hover_provider.is_some());
}

#[test]
fn initialize_says_what_likhai_can_do() {
    let setup = setup();
    setup.wait_ready();
    let params = &logged(setup.root.path(), "initialize")[0]["params"];
    let uri = path_to_uri(setup.root.path()).unwrap();
    assert_eq!(params["rootUri"], uri.as_str());
    assert_eq!(params["workspaceFolders"][0]["uri"], uri.as_str());
    assert_eq!(params["processId"], std::process::id());
    assert_eq!(
        params["initializationOptions"],
        json!({ "from": "the spec" })
    );
    let capabilities = &params["capabilities"];
    let document = &capabilities["textDocument"];
    let item = &document["completion"]["completionItem"];
    assert_eq!(item["snippetSupport"], true);
    assert_eq!(item["insertReplaceSupport"], true);
    assert_eq!(item["labelDetailsSupport"], true);
    assert_eq!(
        item["resolveSupport"]["properties"],
        json!(["documentation", "detail", "additionalTextEdits"])
    );
    assert_eq!(
        document["completion"]["completionList"]["itemDefaults"],
        json!(["commitCharacters", "editRange", "insertTextFormat", "data"])
    );
    assert_eq!(
        document["publishDiagnostics"]["tagSupport"]["valueSet"],
        json!([1, 2])
    );
    assert_eq!(document["hover"]["contentFormat"][0], "markdown");
    assert_eq!(document["definition"]["linkSupport"], true);
    assert!(document["publishDiagnostics"].is_object());
    assert_eq!(
        capabilities["general"]["positionEncodings"],
        json!(["utf-8", "utf-16"])
    );
}

#[test]
fn keeps_the_encoding_the_server_picked() {
    for (picked, expected) in [
        (Value::Null, Encoding::Utf16),
        (json!("utf-16"), Encoding::Utf16),
        (json!("utf-8"), Encoding::Utf8),
    ] {
        let setup = setup_with(&json!({ "encoding": picked }));
        setup.wait_ready();
        assert_eq!(setup.client.encoding(), expected);
    }
}

#[test]
fn reads_an_answer_that_comes_byte_by_byte() {
    let setup = setup();
    let params = json!({ "text": "é and more" });
    assert_eq!(setup.ask::<Trickle>(params.clone()).unwrap(), params);
}

#[test]
fn answers_may_come_out_of_order() {
    let setup = setup();
    let (_, first) = setup.send::<Hold>(json!("first"));
    let (_, second) = setup.send::<Hold>(json!("second"));
    let (_, release) = setup.send::<Release>(Value::Null);
    assert_eq!(only(&release).unwrap(), Value::Null);
    assert_eq!(only(&second).unwrap(), "second");
    assert_eq!(only(&first).unwrap(), "first");
}

#[test]
fn an_error_answer_reaches_done() {
    let setup = setup();
    assert_eq!(
        reason(setup.ask::<Fail>(Value::Null)),
        RequestError::Server {
            code: -32001,
            message: "no such luck".into()
        }
    );
}

#[test]
fn an_answer_of_the_wrong_shape_is_an_error() {
    enum Wrong {}
    impl Request for Wrong {
        type Params = Value;
        type Result = u32;
        const METHOD: &'static str = "test/echo";
    }
    let setup = setup();
    let (sender, answers) = mpsc::channel();
    setup
        .client
        .request::<Wrong>(json!(["text"]), move |answer| {
            let _ = sender.send(answer);
        });
    let error = answers.recv_timeout(PATIENCE).unwrap().unwrap_err();
    assert!(error.to_string().contains("test/echo"), "{error:#}");
}

#[test]
fn a_request_that_cannot_be_sent_fails() {
    enum Unwritable {}
    impl Request for Unwritable {
        // JSON has no object with lists for keys.
        type Params = HashMap<Vec<u8>, u8>;
        type Result = Value;
        const METHOD: &'static str = "test/echo";
    }
    let setup = setup();
    let (sender, answers) = mpsc::channel();
    setup
        .client
        .request::<Unwritable>(HashMap::from([(vec![1], 1)]), move |answer| {
            let _ = sender.send(answer);
        });
    assert!(matches!(reason(only(&answers)), RequestError::NotSent(_)));
    assert_eq!(setup.ask::<Echo>(json!([1])).unwrap(), json!([1]));
}

#[test]
fn a_request_times_out() {
    let setup = setup();
    setup.wait_ready();
    let (_, slow) = setup.send::<Hold>(json!("late"));
    setup.client.set_request_timeout(Duration::from_millis(100));
    let before = Instant::now();
    assert_eq!(
        reason(setup.ask::<Silence>(Value::Null)),
        RequestError::TimedOut
    );
    let took = before.elapsed();
    assert!(took >= Duration::from_millis(100), "{took:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");
    // It only counts for requests made after it was set.
    setup.ask::<Release>(Value::Null).unwrap();
    assert_eq!(only(&slow).unwrap(), "late");
    assert_eq!(logged(setup.root.path(), "$/cancelRequest").len(), 1);
}

#[test]
fn a_request_can_be_cancelled() {
    let setup = setup();
    let (id, answers) = setup.send::<Hold>(json!("late"));
    setup.client.cancel(id);
    assert_eq!(reason(only(&answers)), RequestError::Cancelled);
    // Cancelling it again does nothing, and neither does the answer when it still comes.
    setup.client.cancel(id);
    setup.ask::<Release>(Value::Null).unwrap();
    assert_eq!(setup.ask::<Echo>(json!([1])).unwrap(), json!([1]));

    let sent = &logged(setup.root.path(), "test/hold")[0]["id"];
    let cancelled = logged(setup.root.path(), "$/cancelRequest");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(&cancelled[0]["params"]["id"], sent);
}

#[test]
fn a_dying_server_fails_what_is_open() {
    let setup = setup();
    let (_, waiting) = setup.send::<Silence>(Value::Null);
    // It dies in the middle of a message.
    let (_, killer) = setup.send::<Die>(json!("Content-Length: 100\r\n\r\n{\"json"));
    assert_eq!(reason(only(&waiting)), RequestError::Stopped);
    assert_eq!(reason(only(&killer)), RequestError::Stopped);
    let (code, tail) = setup.wait_stopped();
    assert_eq!(code, Some(3));
    assert!(tail.ends_with("last words"), "{tail:?}");
    // Later ones fail right away.
    assert_eq!(
        reason(setup.ask::<Echo>(Value::Null)),
        RequestError::Stopped
    );
    assert!(
        setup
            .events
            .recv_timeout(Duration::from_millis(50))
            .is_err()
    );
}

#[test]
fn a_panic_in_a_callback_does_no_harm() {
    let root = tempfile::tempdir().unwrap();
    let client = Client::start(fake_spec(), root.path().into(), |event| {
        if let Event::Ready(_) = event {
            panic!("on purpose, in on_event");
        }
    })
    .unwrap();
    client.request::<Echo>(Value::Null, |_| panic!("on purpose, in done"));
    client.request::<Fail>(Value::Null, |_| panic!("on purpose, in done"));
    client.set_request_timeout(Duration::from_millis(50));
    client.request::<Silence>(Value::Null, |_| panic!("on purpose, in done"));
    client.set_request_timeout(Duration::MAX);
    std::thread::sleep(Duration::from_millis(100));
    let (sender, answers) = mpsc::channel();
    client.request::<Echo>(json!([1]), move |answer| {
        let _ = sender.send(answer);
    });
    assert_eq!(only(&answers).unwrap(), json!([1]));
}

#[test]
fn answers_what_servers_ask() {
    let setup = setup();
    let folder = json!({
        "uri": path_to_uri(setup.root.path()).unwrap().as_str(),
        "name": setup.root.path().file_name().unwrap().to_str().unwrap(),
    });
    let cases = [
        (
            "workspace/configuration",
            json!({ "items": [
                { "section": "python" },
                { "section": "python.pythonPath" },
                { "section": "python.pythonPath.x" },
                { "section": "other" },
                {},
            ] }),
            json!([
                { "pythonPath": "/venv/bin/python" },
                "/venv/bin/python",
                null,
                null,
                { "python": { "pythonPath": "/venv/bin/python" } },
            ]),
        ),
        ("workspace/configuration", json!({ "items": [] }), json!([])),
        (
            "window/workDoneProgress/create",
            json!({ "token": "t" }),
            Value::Null,
        ),
        (
            "client/registerCapability",
            json!({ "registrations": [] }),
            Value::Null,
        ),
        (
            "client/unregisterCapability",
            json!({ "unregisterations": [] }),
            Value::Null,
        ),
        ("workspace/workspaceFolders", Value::Null, json!([folder])),
    ];
    for (method, params, expected) in cases {
        let answer = setup
            .ask::<Ask>(json!({ "method": method, "params": params }))
            .unwrap();
        assert_eq!(answer, json!({ "result": expected }), "{method}");
    }

    let edit = json!({ "method": "workspace/applyEdit", "params": { "edit": {} } });
    let answer = setup.ask::<Ask>(edit).unwrap();
    assert_eq!(answer["result"]["applied"], false);

    for method in ["window/showMessageRequest", "made/up"] {
        let answer = setup.ask::<Ask>(json!({ "method": method })).unwrap();
        assert_eq!(answer["error"]["code"], -32601, "{method}");
    }
}

#[test]
fn notifications_become_events() {
    let setup = setup();
    setup.wait_ready();
    let progress =
        |value: Value| json!({ "method": "$/progress", "params": { "token": 7, "value": value } });
    // All of these arrive in one read.
    let sent = json!([
        {
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///a.rs",
                "version": 4,
                "diagnostics": [{
                    "range": {
                        "start": { "line": 1, "character": 2 },
                        "end": { "line": 1, "character": 5 },
                    },
                    "message": "wrong",
                }],
            },
        },
        progress(json!({ "kind": "begin", "title": "Indexing", "percentage": 0 })),
        progress(json!({ "kind": "report", "message": "3/25", "percentage": 12 })),
        progress(json!({ "kind": "end" })),
        progress(json!({ "kind": "report", "message": "after its end" })),
        { "method": "window/showMessage", "params": { "type": 2, "message": "careful" } },
        { "method": "window/logMessage", "params": { "type": 1, "message": "for the log" } },
        { "method": "test/unknown", "params": {} },
    ]);
    setup.ask::<Emit>(sent).unwrap();

    let events: Vec<Event> = setup.events.try_iter().collect();
    let Event::Diagnostics(diagnostics) = &events[0] else {
        panic!("got {events:?}");
    };
    assert_eq!(diagnostics.version, Some(4));
    assert_eq!(diagnostics.diagnostics[0].message, "wrong");
    let progress = |message: Option<&str>, percentage, done| Event::Progress {
        title: "Indexing".into(),
        message: message.map(Into::into),
        percentage,
        done,
    };
    let message = |level, text: &str| Event::Message {
        level,
        text: text.into(),
    };
    assert_eq!(
        events[1..],
        [
            progress(None, Some(0), false),
            progress(Some("3/25"), Some(12), false),
            progress(None, None, true),
            message(Level::Warning, "careful"),
            message(Level::Log, "for the log"),
        ]
    );
}

#[test]
fn a_flood_on_stderr_blocks_nothing() {
    let setup = setup();
    setup.ask::<Flood>(Value::Null).unwrap();
    setup.client.shutdown();
    let (code, tail) = setup.wait_stopped();
    assert_eq!(code, Some(0));
    assert_eq!(tail.len(), 4096);
    assert!(tail.ends_with("x\nthe end"));
}

#[test]
fn unreadable_output_ends_the_server() {
    let huge_header = format!("X-Padding: {}\r\n", "x".repeat(9000));
    for raw in [&huge_header, "Content-Length: 99999999999\r\n\r\n"] {
        let setup = setup();
        let (_, answers) = setup.send::<Raw>(json!(raw));
        assert_eq!(reason(only(&answers)), RequestError::Stopped);
        let event = wait_for(&setup.events, "a complaint", |event| {
            matches!(event, Event::Message { .. })
        });
        let Event::Message { level, text } = event else {
            unreachable!();
        };
        assert_eq!(level, Level::Error);
        assert!(text.contains("unreadable"), "{text}");
        setup.wait_stopped();
        assert!(!is_alive(starts(setup.root.path())[0]));
    }
}

#[test]
fn one_bad_body_does_not_end_the_server() {
    let setup = setup();
    setup.send::<Raw>(json!("Content-Length: 3\r\n\r\n{!}"));
    assert_eq!(setup.ask::<Echo>(json!([1])).unwrap(), json!([1]));
}

#[test]
fn a_server_that_refuses_initialize_is_stopped() {
    let setup = setup_with(&json!({ "refuse": "not today" }));
    let (_, answers) = setup.send::<Echo>(Value::Null);
    assert_eq!(reason(only(&answers)), RequestError::Stopped);
    let event = setup.events.recv_timeout(PATIENCE).unwrap();
    let Event::Message { level, text } = event else {
        panic!("got {event:?}");
    };
    assert_eq!(level, Level::Error);
    assert!(text.contains("not today"), "{text}");
    setup.wait_stopped();
}

#[test]
fn a_program_that_does_not_exist_is_an_error() {
    let spec = ServerSpec {
        command: "/no/such/program".into(),
        ..fake_spec()
    };
    let error = Client::start(spec, "/".into(), |_| {}).err().unwrap();
    assert!(format!("{error:#}").contains("/no/such/program"));
}

#[test]
fn shutdown_is_polite_when_the_server_is() {
    let setup = setup();
    setup.wait_ready();
    setup.client.shutdown();
    setup.client.shutdown();
    assert!(setup.client.wait_stopped(PATIENCE));
    assert_eq!(setup.wait_stopped().0, Some(0));
    let seen: Vec<Value> = log(setup.root.path())
        .iter()
        .rev()
        .take(2)
        .map(|line| line["method"].clone())
        .collect();
    assert_eq!(seen, ["exit", "shutdown"]);
    assert_eq!(
        reason(setup.ask::<Echo>(Value::Null)),
        RequestError::Stopped
    );
}

#[test]
fn dropping_kills_a_server_that_will_not_stop() {
    let setup = setup_with(&json!({ "stubborn": true }));
    setup.wait_ready();
    let (_, waiting) = setup.send::<Silence>(Value::Null);
    let lines = log(setup.root.path());
    let helper = lines
        .iter()
        .find_map(|line| line["helper"].as_i64())
        .unwrap() as i32;
    let server = starts(setup.root.path())[0];
    assert!(is_alive(server) && is_alive(helper));

    let Setup {
        client,
        events,
        root: _root,
    } = setup;
    let before = Instant::now();
    drop(client);
    assert!(before.elapsed() < Duration::from_millis(100));
    assert_eq!(reason(only(&waiting)), RequestError::Stopped);
    wait_for(&events, "Stopped", |event| {
        matches!(event, Event::Stopped { code: None, .. })
    });
    let took = before.elapsed();
    assert!(took >= Duration::from_millis(900), "{took:?}");
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(!is_alive(server));
    wait_until("the helper to end", || !is_alive(helper));
}

#[test]
fn dropping_right_after_starting_leaves_no_process() {
    let setup = setup();
    drop(setup.client);
    wait_for(&setup.events, "Stopped", |event| {
        matches!(event, Event::Stopped { .. })
    });
    assert!(!starts(setup.root.path()).into_iter().any(is_alive));
}

#[test]
fn a_server_that_closes_its_output_is_killed() {
    let spec = ServerSpec {
        args: vec!["-c".into(), "exec >&-; echo bye >&2; sleep 30".into()],
        ..fake_spec()
    };
    let (sender, events) = mpsc::channel();
    let client = Client::start(spec, "/".into(), move |event| {
        let _ = sender.send(event);
    })
    .unwrap();
    let event = events.recv_timeout(PATIENCE).unwrap();
    assert_eq!(
        event,
        Event::Stopped {
            code: None,
            stderr_tail: "bye\n".into()
        }
    );
    assert!(client.wait_stopped(Duration::ZERO));
}

#[test]
fn a_server_that_stops_reading_never_blocks_the_caller() {
    let setup = setup();
    setup.wait_ready();
    setup.send::<Sleep>(Value::Null);
    let text = "x".repeat(100_000);
    let mut slowest = Duration::ZERO;
    for _ in 0..200 {
        let params = json!({ "text": text });
        let before = Instant::now();
        setup.client.notify::<Note>(params);
        slowest = slowest.max(before.elapsed());
    }
    assert!(slowest < Duration::from_millis(100), "{slowest:?}");
    let pid = starts(setup.root.path())[0];
    drop(setup.client);
    wait_until("the server to end", || !is_alive(pid));
}
