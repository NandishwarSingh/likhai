//! Runs a chat against a small script that stands in for Claude Code.

use std::{
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    sync::mpsc::{Receiver, channel},
    time::{Duration, Instant},
};

use likhai_chat::{Answer, Chat, Event, Options};

const WAIT: Duration = Duration::from_secs(10);

struct Running {
    chat: Chat,
    events: Receiver<Event>,
    _dir: tempfile::TempDir,
}

fn start(script: &str) -> Running {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("boss");
    std::fs::write(&program, format!("#!/bin/sh\n{script}")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let options = Options {
        program,
        folder: dir.path().to_path_buf(),
        ..Options::default()
    };
    let (sender, events) = channel();
    let chat = Chat::start(&options, move |event| {
        let _ = sender.send(event);
    })
    .unwrap();
    Running {
        chat,
        events,
        _dir: dir,
    }
}

impl Running {
    fn next(&self) -> Event {
        self.events.recv_timeout(WAIT).expect("no event in time")
    }
}

const ASK: &str = r#"
read init
read message
echo '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}'
read answer
case "$answer" in
  *'"behavior":"allow"'*) said=allowed ;;
  *'"behavior":"deny"'*) said=denied ;;
esac
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"'$said'"}]}}'
read rest
"#;

fn answer_with(answer: &Answer) -> Event {
    let run = start(ASK);
    run.chat.send("go", &[]);
    let Event::Permission(p) = run.next() else {
        panic!("expected a permission request")
    };
    assert!(!run.chat.answer_permission("someone-else", answer));
    assert!(run.chat.answer_permission(&p.request, answer));
    assert!(
        !run.chat.answer_permission(&p.request, answer),
        "a second click must not answer twice"
    );
    run.next()
}

#[test]
fn a_permission_can_be_allowed_or_denied() {
    assert_eq!(answer_with(&Answer::Allow), Event::Text("allowed".into()));
    assert_eq!(
        answer_with(&Answer::Deny("no".into())),
        Event::Text("denied".into())
    );
}

#[test]
fn a_crash_reports_its_code_and_last_words() {
    let run = start("echo 'not logged in' >&2\nexit 3\n");
    assert_eq!(
        run.next(),
        Event::Stopped {
            code: Some(3),
            stderr: "not logged in".into()
        }
    );
    // Writing to a chat that is gone does nothing.
    run.chat.send("hello?", &[]);
}

#[test]
fn a_missing_program_is_an_error() {
    let options = Options {
        program: PathBuf::from("/no/such/claude"),
        folder: std::env::temp_dir(),
        ..Options::default()
    };
    let Err(error) = Chat::start(&options, |_| {}) else {
        panic!("it started")
    };
    assert!(error.to_string().contains("/no/such/claude"));
}

#[test]
fn a_large_message_does_not_block_the_caller() {
    // The script never reads, so the pipe fills up.
    let run = start("sleep 5\n");
    let begun = Instant::now();
    run.chat.send(&"x".repeat(4 * 1024 * 1024), &[]);
    assert!(begun.elapsed() < Duration::from_millis(500));
}

#[test]
fn closing_a_chat_ends_the_process_without_waiting() {
    let run = start("trap '' TERM\nwhile read line; do :; done\nsleep 60\n");
    let begun = Instant::now();
    let Running {
        chat, events, _dir, ..
    } = run;
    drop(chat);
    assert!(begun.elapsed() < Duration::from_millis(200));
    // It ignores the closed input, so it gets killed.
    let event = events.recv_timeout(WAIT).unwrap();
    assert!(
        matches!(event, Event::Stopped { code: None, .. }),
        "{event:?}"
    );
}

#[test]
fn a_crash_is_noticed_while_something_it_started_holds_the_output() {
    let run = start("sleep 30 &\nexit 4\n");
    let begun = Instant::now();
    let event = run.next();
    assert!(
        matches!(event, Event::Stopped { code: Some(4), .. }),
        "{event:?}"
    );
    assert!(begun.elapsed() < Duration::from_secs(3));
}
