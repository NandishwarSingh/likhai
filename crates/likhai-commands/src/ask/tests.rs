//! Asks a small server on this Mac and a script that stands in for `claude`.

use std::{
    io::{Read as _, Write as _},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt as _,
    path::Path,
    sync::mpsc::{Receiver, channel},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{Answer, AskError, CancelFlag, Request, Servers, ask, ask_within};
use crate::{
    keys::{InMemory, Keys, Secret},
    models::{self, Model, Price, Provider},
};

const KEY: &str = "sk-or-v1-very-secret";
/// Stands in for the minute a silent server gets.
const SHORT: Duration = Duration::from_millis(300);
/// The longest a cancelled question may take.
const AT_ONCE: Duration = Duration::from_millis(200);
const LONG: Duration = Duration::from_secs(10);

/// Answers one request with `reply` and hands over what was asked.
fn serve(reply: impl FnOnce(&mut TcpStream) + Send + 'static) -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tell, asked) = channel();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = tell.send(read_request(&mut stream));
        reply(&mut stream);
    });
    (address, asked)
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut seen = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let n = stream.read(&mut chunk).unwrap();
        seen.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&seen).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .filter_map(|line| line.split_once(": "))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, length)| length.parse().unwrap());
            if body.len() >= length {
                return text;
            }
        }
        assert!(n > 0, "the request ended early: {text}");
    }
}

fn send(stream: &mut TcpStream, text: &str) {
    stream.write_all(text.as_bytes()).unwrap();
    stream.flush().unwrap();
}

const STREAM: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
const DONE: &str = "data: [DONE]\n\n";

fn piece(text: &str) -> String {
    let event = serde_json::json!({ "choices": [{ "delta": { "content": text } }] });
    format!("data: {event}\n\n")
}

fn model(provider: Provider) -> Model {
    Model {
        id: "some/model".into(),
        name: "Some Model".into(),
        provider,
        price: Price::Free,
    }
}

fn keys() -> InMemory {
    let keys = InMemory::default();
    keys.set(Provider::OpenRouter, Secret::new(KEY)).unwrap();
    keys
}

fn request(address: &str) -> Request {
    Request {
        servers: Servers {
            openrouter: address.into(),
            local: address.into(),
            claude: "/nowhere/claude".into(),
        },
        ..Request::new("Be short.", "What is this?")
    }
}

/// Asks, and gives back the pieces along with the result.
fn ask_at(address: &str, provider: Provider) -> (Vec<String>, Result<Answer, AskError>) {
    let mut pieces = Vec::new();
    let result = ask_within(
        SHORT,
        &request(address),
        &model(provider),
        &keys(),
        &CancelFlag::default(),
        |text| pieces.push(text.to_owned()),
    );
    (pieces, result)
}

fn answer_to(reply: impl Into<String>, provider: Provider) -> Result<Answer, AskError> {
    let reply = reply.into();
    let (address, _asked) = serve(move |stream| send(stream, &reply));
    ask_at(&address, provider).1
}

fn page(status: &str, headers: &str, body: &str) -> String {
    let length = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\n{headers}\r\n{body}")
}

#[test]
fn an_answer_arrives_piece_by_piece() {
    let (go, wait) = channel();
    let (address, asked) = serve(move |stream| {
        send(stream, STREAM);
        send(stream, ": OPENROUTER PROCESSING\n\n");
        send(stream, &piece("Hé"));
        // Only goes on once the first piece has been shown.
        wait.recv_timeout(LONG).unwrap();
        send(stream, &piece("llo"));
        send(stream, DONE);
        // Stays open: the end is what the server says, not when it hangs up.
        let _ = stream.read(&mut [0]);
    });
    let mut pieces = Vec::new();
    let answer = ask(
        request(&address),
        &model(Provider::OpenRouter),
        &keys(),
        CancelFlag::default(),
        |text| {
            pieces.push(text.to_owned());
            let _ = go.send(());
        },
    )
    .unwrap();
    assert_eq!(pieces, ["Hé", "llo"]);
    assert_eq!(answer.text, "Héllo");

    let asked = asked.recv_timeout(LONG).unwrap();
    let (head, body) = asked.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
    assert!(head.contains(&format!("Bearer {KEY}")), "{head}");
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["model"], "some/model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][0]["content"], "Be short.");
    assert_eq!(body["messages"][1]["content"], "What is this?");
    // It was free when it was chosen, and it can't become anything else.
    let most = json!({ "prompt": 0, "completion": 0 });
    assert_eq!(body["provider"]["max_price"], most);
}

#[test]
fn only_a_free_model_of_openrouter_gets_a_limit() {
    let question = Request::new("", "");
    let limit = |provider, price| {
        let model = Model {
            price,
            ..model(provider)
        };
        super::chat::body(&question, &model)
            .get("provider")
            .is_some()
    };
    assert!(limit(Provider::OpenRouter, Price::Free));
    assert!(!limit(Provider::OpenRouter, Price::Unknown));
    // Local servers may refuse what they don't know.
    assert!(!limit(Provider::Local, Price::Free));
}

#[test]
fn a_local_server_needs_no_key_and_never_gets_another_ones() {
    let reply = format!("{STREAM}{}{DONE}", piece("yes"));
    let (address, asked) = serve(move |stream| send(stream, &reply));
    let (_, answer) = ask_at(&address, Provider::Local);
    assert_eq!(answer.unwrap().text, "yes");
    let asked = asked.recv_timeout(LONG).unwrap();
    assert!(!asked.to_lowercase().contains("authorization"), "{asked}");
    assert!(!asked.contains(KEY));
}

#[test]
fn a_reason_to_finish_is_an_end_too() {
    let end = |reason: &str| {
        let last = format!("data: {{\"choices\":[{{\"finish_reason\":\"{reason}\"}}]}}\n\n");
        answer_to(
            format!("{STREAM}{}{last}", piece("a")),
            Provider::OpenRouter,
        )
    };
    assert_eq!(end("stop").unwrap().text, "a");
    assert_eq!(end("length"), Err(AskError::CutOff));
    assert!(matches!(
        end("content_filter"),
        Err(AskError::Refused { .. })
    ));
}

#[test]
fn each_status_says_what_happened() {
    let provider = Provider::OpenRouter;
    let body = r#"{"error":{"code":1,"message":"Something is off"}}"#;
    let refused =
        |status: &str, headers: &str| answer_to(page(status, headers, body), provider).unwrap_err();
    assert_eq!(
        refused("401 Unauthorized", ""),
        AskError::KeyRefused(provider)
    );
    assert_eq!(
        refused("402 Payment Required", ""),
        AskError::OutOfCredits(provider)
    );
    let limited = |retry_after| AskError::RateLimited {
        provider,
        retry_after,
    };
    assert_eq!(refused("429 Too Many Requests", ""), limited(None));
    assert_eq!(
        refused("429 Too Many Requests", "Retry-After: 20\r\n"),
        limited(Some(Duration::from_secs(20)))
    );
    assert_eq!(
        refused("404 Not Found", ""),
        AskError::ModelGone {
            model: "some/model".into()
        }
    );
    let said = String::from("Something is off");
    assert_eq!(
        refused("503 Service Unavailable", ""),
        AskError::ServerDown {
            provider,
            said: said.clone()
        }
    );
    assert_eq!(
        refused("403 Forbidden", ""),
        AskError::Refused {
            provider,
            said: said.clone()
        }
    );
    // A redirect isn't followed, so the key goes nowhere else.
    assert!(matches!(
        refused("307 Moved", "Location: http://127.0.0.1:1/\r\n"),
        AskError::Refused { .. }
    ));
}

#[test]
fn a_reset_time_becomes_a_wait() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let reset = (now + Duration::from_secs(600)).as_millis();
    let headers = format!("X-RateLimit-Reset: {reset}\r\n");
    let error = answer_to(page("429 Slow", &headers, ""), Provider::OpenRouter).unwrap_err();
    let AskError::RateLimited {
        retry_after: Some(wait),
        ..
    } = error
    else {
        panic!("{error:?}")
    };
    assert!((590..=600).contains(&wait.as_secs()), "{wait:?}");
}

#[test]
fn an_error_can_come_in_the_middle_or_instead_of_an_answer() {
    let credits = r#"{"error":{"code":402,"message":"No credits"},"choices":[{"delta":{"content":""},"finish_reason":"error"}]}"#;
    for reply in [
        format!("{STREAM}{}data: {credits}\n\n", piece("half")),
        format!("{STREAM}{credits}"),
    ] {
        assert_eq!(
            answer_to(reply, Provider::OpenRouter),
            Err(AskError::OutOfCredits(Provider::OpenRouter))
        );
    }
    assert_eq!(
        answer_to(
            format!("{STREAM}data: {{\"error\":\"out of memory\"}}\n\n"),
            Provider::Local
        ),
        Err(AskError::ServerDown {
            provider: Provider::Local,
            said: "out of memory".into()
        })
    );
}

#[test]
fn a_dropped_connection_is_an_answer_cut_off() {
    let (address, _asked) = serve(|stream| {
        send(stream, STREAM);
        send(stream, &piece("half"));
    });
    let (pieces, result) = ask_at(&address, Provider::OpenRouter);
    assert_eq!(pieces, ["half"]);
    assert_eq!(result, Err(AskError::CutOff));

    // The same with a server that says how much should have come.
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    let half = piece("half");
    let reply = format!("{chunked}{:x}\r\n{half}\r\n", half.len());
    assert_eq!(answer_to(reply, Provider::Local), Err(AskError::CutOff));
}

#[test]
fn a_silent_server_is_given_up_on() {
    let hold = |stream: &mut TcpStream| {
        let _ = stream.read(&mut [0]);
    };
    let (address, _asked) = serve(hold);
    let (_, result) = ask_at(&address, Provider::Local);
    assert!(
        matches!(result, Err(AskError::ServerDown { .. })),
        "{result:?}"
    );

    let (address, _asked) = serve(move |stream| {
        send(stream, STREAM);
        send(stream, &piece("half"));
        hold(stream);
    });
    assert_eq!(
        ask_at(&address, Provider::Local).1,
        Err(AskError::CutOff),
        "silence in the middle"
    );
}

#[test]
fn a_slow_server_is_fine_as_long_as_something_comes() {
    let (address, _asked) = serve(|stream| {
        send(stream, STREAM);
        for _ in 0..5 {
            thread::sleep(SHORT / 3);
            send(stream, ": still here\n\n");
        }
        send(stream, &format!("{}{DONE}", piece("done")));
    });
    let (_, result) = ask_at(&address, Provider::Local);
    assert_eq!(result.unwrap().text, "done");
}

#[test]
fn nobody_there_is_said_differently_for_a_local_server() {
    // Bound and dropped again, so that nothing listens there.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let address = format!("http://127.0.0.1:{port}/v1");
    assert_eq!(
        ask_at(&address, Provider::Local).1,
        Err(AskError::LocalNotRunning {
            address: address.clone()
        })
    );
    assert!(matches!(
        ask_at(&address, Provider::OpenRouter).1,
        Err(AskError::ServerDown { .. })
    ));
}

#[test]
fn without_a_key_nothing_is_sent() {
    let (address, asked) = serve(|_| {});
    let result = ask(
        request(&address),
        &model(Provider::OpenRouter),
        &InMemory::default(),
        CancelFlag::default(),
        |_| {},
    );
    assert_eq!(result, Err(AskError::NoKey(Provider::OpenRouter)));
    assert!(asked.recv_timeout(Duration::from_millis(50)).is_err());
}

#[test]
fn cancelling_ends_it_at_once_and_hangs_up() {
    // Once while waiting for the first byte, and once in the middle.
    for start in ["", STREAM] {
        let (hung_up, hanging_up) = channel();
        let (address, asked) = serve(move |stream| {
            send(stream, start);
            stream.set_read_timeout(Some(LONG)).unwrap();
            let _ = hung_up.send(matches!(stream.read(&mut [0]), Ok(0)));
        });
        let cancel = CancelFlag::default();
        let button = cancel.clone();
        let pressed = thread::spawn(move || {
            asked.recv_timeout(LONG).unwrap();
            thread::sleep(Duration::from_millis(100));
            button.cancel();
            Instant::now()
        });
        let result = ask(
            request(&address),
            &model(Provider::OpenRouter),
            &keys(),
            cancel,
            |_| {},
        );
        let took = pressed.join().unwrap().elapsed();
        assert_eq!(result, Err(AskError::Cancelled));
        assert!(took < AT_ONCE, "took {took:?}");
        assert!(hanging_up.recv_timeout(LONG).unwrap(), "still connected");
    }
}

#[test]
fn a_key_never_shows_up_in_an_error() {
    let body = format!(r#"{{"error":{{"message":"Bad key {KEY}, or {KEY}"}}}}"#);
    for status in ["400 Bad", "401 No", "403 No", "404 No", "429 No", "500 No"] {
        let error = answer_to(page(status, "", &body), Provider::OpenRouter).unwrap_err();
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains("secret"), "{status}: {text}");
        }
    }
    let event = format!("{STREAM}data: {body}\n\n");
    let error = answer_to(event, Provider::OpenRouter).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("secret"));

    // One that can't even be sent.
    let keys = InMemory::default();
    let key = Secret::new("very\nsecret");
    keys.set(Provider::OpenRouter, key).unwrap();
    let request = request("http://127.0.0.1:1");
    let model = model(Provider::OpenRouter);
    let error = ask(request, &model, &keys, CancelFlag::default(), |_| {}).unwrap_err();
    assert_eq!(error, AskError::KeyRefused(Provider::OpenRouter));
}

#[test]
fn models_can_be_listed() {
    let list = r#"{"data":[{"id":"qwen3:8b"}]}"#;
    let (address, asked) = serve(move |stream| send(stream, &page("200 OK", "", list)));
    let servers = request(&address).servers;
    let cancel = CancelFlag::default();
    let models = models::list(Provider::Local, &servers, &keys(), &cancel).unwrap();
    assert_eq!(models[0].id, "qwen3:8b");
    let asked = asked.recv_timeout(LONG).unwrap();
    assert!(asked.starts_with("GET /v1/models HTTP/1.1\r\n"), "{asked}");
}

/// A script in place of `claude`, in a folder that is gone with it.
struct Claude(tempfile::TempDir);

impl Claude {
    fn new(script: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        let script = format!("#!/bin/sh\nhere='{}'\n{script}", dir.path().display());
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.path().join(name)).unwrap_or_default()
    }

    fn ask(&self, silence: Duration, cancel: &CancelFlag) -> (String, Result<Answer, AskError>) {
        let mut request = request("");
        request.servers.claude = self.0.path().join("claude");
        let mut shown = String::new();
        let result = ask_within(
            silence,
            &request,
            &model(Provider::Claude),
            &InMemory::default(),
            cancel,
            |text| shown.push_str(text),
        );
        (shown, result)
    }
}

#[test]
fn the_arguments_for_claude() {
    assert_eq!(
        super::claude_arguments("haiku", "Be short."),
        [
            "-p",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--verbose",
            "--tools",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--model",
            "haiku",
            "--system-prompt",
            "Be short.",
        ]
    );
}

#[test]
fn claude_gets_the_question_on_stdin() {
    let claude = Claude::new(
        r#"
cat > "$here/question"
printf '%s\n' "$@" > "$here/arguments"
echo 'something that is not json'
echo '{"type":"system","subtype":"init"}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hel"}}}'
echo '{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"lo"}}}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Hello"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Hello","stop_reason":"end_turn"}'
"#,
    );
    let (shown, answer) = claude.ask(LONG, &CancelFlag::default());
    assert_eq!(answer.unwrap().text, "Hello");
    assert_eq!(shown, "Hello");
    assert_eq!(claude.file("question"), "What is this?");
    assert!(!claude.file("arguments").contains("What is this?"));
}

#[test]
fn claude_answering_in_one_piece_is_fine_too() {
    let claude = Claude::new(
        r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"Hello"}'"#,
    );
    let (shown, answer) = claude.ask(LONG, &CancelFlag::default());
    assert_eq!(
        (shown.as_str(), answer.unwrap().text.as_str()),
        ("Hello", "Hello")
    );
}

#[test]
fn claude_not_being_there_or_stopping_early() {
    let result = ask(
        request(""),
        &model(Provider::Claude),
        &InMemory::default(),
        CancelFlag::default(),
        |_| {},
    );
    assert_eq!(result, Err(AskError::ClaudeNotInstalled));

    let crashed = Claude::new("echo 'it broke' >&2; exit 1");
    assert_eq!(
        crashed.ask(LONG, &CancelFlag::default()).1,
        Err(AskError::ServerDown {
            provider: Provider::Claude,
            said: "it broke".into()
        })
    );

    const HALF: &str =
        r#"echo '{"type":"stream_event","event":{"delta":{"type":"text_delta","text":"half"}}}'"#;
    for script in [HALF.to_owned(), format!("{HALF}\nsleep 30")] {
        // On a busy Mac a new script can take a second to start.
        let (shown, result) =
            Claude::new(&script).ask(Duration::from_secs(4), &CancelFlag::default());
        assert_eq!((shown.as_str(), result), ("half", Err(AskError::CutOff)));
    }
}

fn is_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + LONG;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn cancelling_kills_claude_and_what_it_started() {
    let claude = Claude::new("sleep 60 &\necho \"$$ $!\" > \"$here/pids\"\nwait");
    let cancel = CancelFlag::default();
    let button = cancel.clone();
    let pids = claude.0.path().join("pids");
    let pressed = thread::spawn(move || {
        let ready = |path: &Path| std::fs::read_to_string(path).is_ok_and(|t| t.ends_with('\n'));
        wait_until("it never started", || ready(&pids));
        button.cancel();
        Instant::now()
    });
    let (_, result) = claude.ask(LONG, &cancel);
    let took = pressed.join().unwrap().elapsed();
    assert_eq!(result, Err(AskError::Cancelled));
    assert!(took < AT_ONCE, "took {took:?}");
    let pids = claude.file("pids");
    assert_eq!(pids.split_whitespace().count(), 2, "{pids}");
    for pid in pids.split_whitespace() {
        wait_until("still running", || !is_alive(pid));
    }
}
