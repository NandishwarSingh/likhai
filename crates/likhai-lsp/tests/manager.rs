mod common;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::{
    PATIENCE, fake_program, is_alive, log, logged, set_options, starts, wait_for, wait_until,
};
use likhai_lsp::{Condition, Event, Language, Manager, ManagerEvent, path_to_uri};
use serde_json::{Value, json};
use tempfile::TempDir;

#[test]
fn fake_server() {
    common::serve_if_asked();
}

struct Setup {
    manager: Manager,
    events: Receiver<ManagerEvent>,
    root: PathBuf,
    /// Holds the program, and is removed at the end.
    _folder: TempDir,
}

/// A manager for one root, where every language is served by the fake server.
fn setup() -> Setup {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let program = fake_program(folder.path());
    let (sender, events) = mpsc::channel();
    let manager = Manager::with_search(
        vec![root.clone()],
        move |_| Some(program.clone()),
        move |event| {
            let _ = sender.send(event);
        },
    );
    Setup {
        manager,
        events,
        root,
        _folder: folder,
    }
}

impl Setup {
    fn wait_ready(&self) {
        wait_for(&self.events, "Ready", |event| {
            matches!(
                event,
                ManagerEvent::Server {
                    event: Event::Ready(_),
                    ..
                }
            )
        });
    }

    fn wait_stopped(&self) {
        wait_for(&self.events, "Stopped", is_stopped);
    }

    fn wait_logged(&self, method: &str, count: usize) -> Vec<Value> {
        wait_until(method, || logged(&self.root, method).len() >= count);
        logged(&self.root, method)
    }
}

fn is_stopped(event: &ManagerEvent) -> bool {
    matches!(
        event,
        ManagerEvent::Server {
            event: Event::Stopped { .. },
            ..
        }
    )
}

fn uri(path: &Path) -> String {
    path_to_uri(path).unwrap().as_str().to_string()
}

#[test]
fn one_server_runs_from_the_first_open_file_to_the_last() {
    let setup = setup();
    let (a, b) = (setup.root.join("a.ts"), setup.root.join("b.tsx"));
    assert!(setup.manager.client(&a).is_none());
    assert_eq!(setup.manager.condition(&a), None);
    setup.manager.open(&a, "one".into());
    setup.manager.open(&b, "two".into());
    assert_eq!(setup.manager.condition(&a), Some(Condition::Starting));
    setup.wait_ready();
    assert_eq!(setup.manager.condition(&a), Some(Condition::Ready));
    setup.manager.change(&a, "one!".into());
    setup.manager.change(&a, "one!!".into());
    setup.manager.save(&a);
    assert!(setup.manager.client(&a).is_some());

    setup.manager.close(&a);
    setup.wait_logged("textDocument/didClose", 1);
    let pid = starts(&setup.root)[0];
    assert!(is_alive(pid));
    setup.manager.close(&b);
    setup.wait_stopped();
    assert!(!is_alive(pid));
    assert!(setup.manager.client(&b).is_none());
    assert_eq!(starts(&setup.root).len(), 1);

    let mut opened: Vec<Value> = logged(&setup.root, "textDocument/didOpen")
        .iter()
        .map(|line| line["params"]["textDocument"].clone())
        .collect();
    opened.sort_by_key(|file| file["uri"].to_string());
    assert_eq!(
        opened,
        [
            json!({ "uri": uri(&a), "languageId": "typescript", "version": 1, "text": "one" }),
            json!({ "uri": uri(&b), "languageId": "typescriptreact", "version": 1, "text": "two" }),
        ]
    );
    let changes: Vec<Value> = logged(&setup.root, "textDocument/didChange")
        .iter()
        .map(|line| {
            let params = &line["params"];
            json!([params["textDocument"]["version"], params["contentChanges"]])
        })
        .collect();
    assert_eq!(
        changes,
        [
            json!([2, [{ "text": "one!" }]]),
            json!([3, [{ "text": "one!!" }]])
        ]
    );
    let end: Vec<Value> = log(&setup.root)
        .iter()
        .rev()
        .take(5)
        .rev()
        .map(|line| line["method"].clone())
        .collect();
    assert_eq!(
        end,
        [
            "textDocument/didSave",
            "textDocument/didClose",
            "textDocument/didClose",
            "shutdown",
            "exit"
        ]
    );
}

#[test]
fn a_file_changed_while_the_server_starts_is_opened_with_its_latest_text() {
    let setup = setup();
    set_options(&setup.root, &json!({ "delay": 100 }));
    let path = setup.root.join("a.rs");
    setup.manager.open(&path, "old".into());
    setup.manager.change(&path, "new".into());
    setup.wait_ready();
    let opened = setup.wait_logged("textDocument/didOpen", 1);
    let last = logged(&setup.root, "textDocument/didChange")
        .last()
        .map(|line| line["params"]["contentChanges"][0]["text"].clone())
        .unwrap_or_else(|| opened[0]["params"]["textDocument"]["text"].clone());
    // Which of the two messages carries it depends on how fast the process was started.
    assert_eq!(last, "new");
}

#[test]
fn a_crashed_server_is_restarted_with_its_files() {
    let setup = setup();
    let (a, b) = (setup.root.join("a.py"), setup.root.join("b.py"));
    setup.manager.open(&a, "a".into());
    setup.manager.open(&b, "b".into());
    setup.wait_ready();
    setup.manager.change(&a, "a2".into());
    setup.manager.change(&a, "CRASH ONCE".into());
    setup.wait_stopped();
    setup.wait_ready();
    // The first server got two files and the second one two again.
    let opened = setup.wait_logged("textDocument/didOpen", 4);
    let mut again: Vec<Value> = opened[2..]
        .iter()
        .map(|line| {
            let file = &line["params"]["textDocument"];
            json!([file["uri"], file["version"], file["text"]])
        })
        .collect();
    again.sort_by_key(Value::to_string);
    assert_eq!(
        again,
        [json!([uri(&a), 3, "CRASH ONCE"]), json!([uri(&b), 1, "b"])]
    );

    // Versions go on from where they were.
    setup.manager.change(&a, "a4".into());
    let changes = setup.wait_logged("textDocument/didChange", 3);
    assert_eq!(changes[2]["params"]["textDocument"]["version"], 4);
    assert_eq!(starts(&setup.root).len(), 2);
}

#[test]
fn gives_up_after_three_restarts() {
    let setup = setup();
    let path = setup.root.join("a.rs");
    setup.manager.open(&path, "CRASH".into());
    let mut stops = 0;
    let event = loop {
        let event = setup.events.recv_timeout(PATIENCE).unwrap();
        stops += usize::from(is_stopped(&event));
        if let ManagerEvent::GaveUp { .. } = event {
            break event;
        }
    };
    assert_eq!(stops, 4);
    assert_eq!(setup.manager.condition(&path), Some(Condition::GaveUp));
    let ManagerEvent::GaveUp {
        language,
        root,
        reason,
    } = event
    else {
        unreachable!();
    };
    assert_eq!((language, &root), (Language::Rust, &setup.root));
    assert!(reason.contains("3 restarts"), "{reason}");

    // Another file doesn't bring it back, and nothing is left running.
    setup.manager.open(&setup.root.join("b.rs"), "fine".into());
    setup.manager.change(&path, "fine".into());
    assert!(
        setup
            .events
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    );
    let pids = starts(&setup.root);
    assert_eq!(pids.len(), 4);
    assert!(!pids.into_iter().any(is_alive));

    // Closing everything and starting over does.
    setup.manager.close(&path);
    setup.manager.close(&setup.root.join("b.rs"));
    setup.manager.open(&path, "fine".into());
    setup.wait_ready();
    assert_eq!(starts(&setup.root).len(), 5);
}

#[test]
fn a_missing_server_is_reported_once() {
    let folder = tempfile::tempdir().unwrap();
    let (sender, events) = mpsc::channel();
    let manager = Manager::with_search(
        vec![folder.path().into()],
        |_| None,
        move |event| {
            let _ = sender.send(event);
        },
    );
    manager.open(&folder.path().join("a.java"), String::new());
    assert_eq!(
        events.recv_timeout(PATIENCE).unwrap(),
        ManagerEvent::Missing {
            language: Language::Java,
            program: "jdtls",
            install: "brew install jdtls",
        }
    );
    manager.open(&folder.path().join("b.java"), String::new());
    assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
}

#[test]
fn a_program_that_cannot_run_is_reported() {
    let folder = tempfile::tempdir().unwrap();
    let (sender, events) = mpsc::channel();
    let manager = Manager::with_search(
        vec![folder.path().into()],
        |_| Some("/no/such/program".into()),
        move |event| {
            let _ = sender.send(event);
        },
    );
    manager.open(&folder.path().join("a.css"), String::new());
    let event = events.recv_timeout(PATIENCE).unwrap();
    let ManagerEvent::GaveUp { reason, .. } = event else {
        panic!("got {event:?}");
    };
    assert!(reason.contains("/no/such/program"), "{reason}");
}

#[test]
fn each_language_and_root_has_its_own_server() {
    let folder = tempfile::tempdir().unwrap();
    let roots: Vec<PathBuf> = ["one", "two"].map(|name| folder.path().join(name)).into();
    for root in &roots {
        std::fs::create_dir(root).unwrap();
    }
    let program = fake_program(folder.path());
    let manager = Manager::with_search(roots.clone(), move |_| Some(program.clone()), |_| {});
    manager.open(&roots[0].join("a.rs"), String::new());
    manager.open(&roots[0].join("b.rs"), String::new());
    manager.open(&roots[0].join("a.py"), String::new());
    manager.open(&roots[0].join("notes.txt"), String::new());
    manager.open(&roots[1].join("a.rs"), String::new());
    wait_until("every didOpen", || {
        logged(&roots[0], "textDocument/didOpen").len() == 3
            && logged(&roots[1], "textDocument/didOpen").len() == 1
    });
    assert_eq!(starts(&roots[0]).len(), 2);
    assert_eq!(starts(&roots[1]).len(), 1);
    let clients = [
        manager.client(&roots[0].join("a.rs")).unwrap(),
        manager.client(&roots[0].join("b.rs")).unwrap(),
        manager.client(&roots[1].join("a.rs")).unwrap(),
    ];
    assert!(std::sync::Arc::ptr_eq(&clients[0], &clients[1]));
    assert!(!std::sync::Arc::ptr_eq(&clients[0], &clients[2]));
}

#[test]
fn dropping_the_manager_stops_the_servers_without_waiting() {
    let setup = setup();
    set_options(&setup.root, &json!({ "stubborn": true }));
    setup.manager.open(&setup.root.join("a.rs"), String::new());
    setup.wait_ready();
    let pid = starts(&setup.root)[0];
    let before = Instant::now();
    drop(setup.manager);
    assert!(before.elapsed() < Duration::from_millis(200));
    wait_until("the server to end", || !is_alive(pid));
}

#[test]
fn quitting_waits_for_the_servers() {
    let setup = setup();
    set_options(&setup.root, &json!({ "stubborn": true }));
    setup.manager.open(&setup.root.join("a.rs"), String::new());
    setup.wait_ready();
    let pid = starts(&setup.root)[0];
    // Forever is fine too: a server is killed after a second.
    setup.manager.quit(Duration::MAX);
    assert!(!is_alive(pid));
}

#[test]
fn closing_a_file_while_its_server_starts_leaves_nothing_behind() {
    let setup = setup();
    let path = setup.root.join("a.rs");
    for _ in 0..5 {
        setup.manager.open(&path, String::new());
        thread::sleep(Duration::from_millis(5));
        setup.manager.close(&path);
    }
    // Whatever has started by now, or still does, has to end again.
    thread::sleep(Duration::from_millis(300));
    wait_until("the servers to end", || {
        !starts(&setup.root).into_iter().any(is_alive)
    });
}
