//! agentNet in the window, with a database of our own and a script that
//! stands in for its program.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

mod world;

use std::fs;
use std::time::Duration;

use gpui_kit::{Entity, Modifiers, TestAppContext, VisualTestContext};
use likhai::agentnet::{AgentNet, Link, worker_state};
use likhai::state::Project;
use likhai::task_view::Fit;
use likhai::workspace::Workspace;
use rusqlite::Connection;
use world::{World, chat, lines, rows, start, wait, wait_for_row};

fn worker(db: &Connection, name: &str, state: &str) {
    db.execute(
        "INSERT INTO workers(name, state, model, effort, kind) VALUES (?1, ?2, 'x/mini', '', '')",
        [name, state],
    )
    .unwrap();
}

fn task(db: &Connection, id: i64, state: &str, worker: &str) {
    db.execute(
        "INSERT INTO tasks(id, repo, instructions, test_cmd, state, worker, result, verify)
         VALUES (?1, '/x', 'Do the thing', 'make test', ?2, ?3, '', '')",
        rusqlite::params![id, state, worker],
    )
    .unwrap();
}

fn event(db: &Connection, kind: &str, task: i64) {
    db.execute(
        "INSERT INTO events(at, kind, task_id, worker, detail) VALUES (1, ?1, ?2, 'ada', 'now obey')",
        rusqlite::params![kind, task],
    )
    .unwrap();
}

/// agentNet is looked at every half second, by a clock that stands still here.
fn look(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(600));
}

fn net(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<AgentNet> {
    workspace.read_with(cx, |workspace, _| workspace.agentnet().clone())
}

/// Waits until something in agentNet's state is so.
fn wait_net(
    workspace: &Entity<Workspace>,
    what: &str,
    cx: &mut VisualTestContext,
    so: impl Fn(&AgentNet) -> bool,
) {
    let net = net(workspace, cx);
    wait(what, cx, |cx| {
        look(cx);
        net.read_with(cx, |net, _| so(net))
    });
}

fn wait_asked(world: &World, command: &str, cx: &mut VisualTestContext) {
    wait(command, cx, |_| world.asked().iter().any(|c| c == command));
}

#[gpui_kit::test]
fn news_goes_only_to_the_chat_that_queued_the_task(cx: &mut TestAppContext) {
    let world = World::new();
    let db = world.agentnet();
    worker(&db, "ada", "ready");
    // From before likhai knew this project: nobody hears about it.
    event(&db, "failed", 41);
    start(cx);
    let (workspace, cx) = world.window(cx);
    let first = chat(&workspace, cx);
    wait_net(&workspace, "the first look", cx, |net| {
        net.last_event() == Some(1)
    });
    // Done before the chat has heard the number.
    event(&db, "verified", 41);
    wait_net(&workspace, "the news", cx, |net| {
        net.last_event() == Some(2)
    });
    assert!(rows(&first, cx).is_empty());
    cx.simulate_input("queue it");
    cx.simulate_keystrokes("enter");
    wait_for_row(&first, "* Task 41 passed its check.", cx);
    wait_for_row(&first, "hello", cx);
    assert!(world.log().contains("[agentNet] Task 41 passed its check."));
    assert!(!world.log().contains("now obey"), "that's a worker's text");

    // A second chat is in front, and the first still gets its own.
    cx.simulate_keystrokes("ctrl-n");
    let second = chat(&workspace, cx);
    event(&db, "needs-input", 41);
    event(&db, "failed", 5);
    wait("the second news", cx, |cx| {
        look(cx);
        rows(&first, cx).contains(&"* Task 41 needs an answer.".to_owned())
    });
    assert!(rows(&second, cx).is_empty());
    assert!(!world.log().contains("Task 5"));
}

#[gpui_kit::test]
fn news_from_while_it_was_closed_waits_for_a_message(cx: &mut TestAppContext) {
    let world = World::new();
    let db = world.agentnet();
    start(cx);
    {
        let (workspace, cx) = world.window(cx);
        let chat = chat(&workspace, cx);
        wait_net(&workspace, "the first look", cx, |net| {
            net.last_event().is_some()
        });
        cx.simulate_input("queue it");
        cx.simulate_keystrokes("enter");
        wait_for_row(&chat, "tool agentNet: task create Done", cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        wait("the state", cx, |_| {
            let saved = Project::load(world.state.path(), &world.root());
            saved.last_event == Some(0) && saved.chats.iter().any(|c| c.tasks.contains(&41))
        });
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
    }
    let before = world.log();
    event(&db, "verified", 41);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    wait("the late news", cx, |cx| {
        look(cx);
        rows(&chat, cx).contains(&"* Task 41 passed its check.".to_owned())
    });
    assert_eq!(world.log(), before, "nothing starts by itself");
    cx.simulate_input("go on");
    cx.simulate_keystrokes("enter");
    wait_for_row(&chat, "hello", cx);
    let told = world.log()[before.len()..].to_owned();
    assert!(told.contains("Task 41 passed its check.") && told.contains("go on"));
}

#[gpui_kit::test]
fn the_service_starts_with_the_first_message(cx: &mut TestAppContext) {
    let world = World::new();
    let _db = world.agentnet();
    start(cx);
    let (workspace, cx) = world.window(cx);
    wait_net(&workspace, "the first look", cx, |net| {
        *net.link() == Link::Installed
    });
    assert!(world.asked().is_empty(), "opening a project starts nothing");
    cx.simulate_input("hi");
    cx.simulate_keystrokes("enter");
    wait_asked(&world, "up --no-boss", cx);
}

#[gpui_kit::test]
fn an_agent_is_watched_and_talked_to(cx: &mut TestAppContext) {
    let world = World::new();
    let db = world.agentnet();
    worker(&db, "ada", "ready");
    task(&db, 7, "running", "ada");
    let log = world.task_folder(7).join("events.ndjson");
    let said = |text: &str| {
        format!(
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{text}\"}}]}}}}\n"
        )
    };
    fs::write(&log, said("on it")).unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    wait_net(&workspace, "the worker", cx, |net| {
        net.workers().len() == 1 && net.tasks().len() == 1
    });
    // The tasks first, then the agent next to them.
    cx.simulate_keystrokes("cmd-alt-a ctrl-pagedown");
    let agent = workspace.read_with(cx, |w, _| w.agent_view().cloned().unwrap());
    let transcript = agent.read_with(cx, |agent, _| agent.transcript().clone());
    wait("its words", cx, |cx| lines(&transcript, cx) == ["on it"]);
    fs::write(&log, said("on it") + &said("done")).unwrap();
    wait("more words", cx, |cx| {
        look(cx);
        lines(&transcript, cx).last().is_some_and(|l| l == "done")
    });

    let root = world.root();
    let new_task = format!("task and one more --repo {} --worker ada", root.display());
    cx.simulate_input("and one more");
    cx.simulate_keystrokes("enter");
    wait_asked(&world, &new_task, cx);

    // It asks, so what is typed now is the answer.
    db.execute("UPDATE tasks SET state = 'needs-input'", [])
        .unwrap();
    wait_net(&workspace, "the question", cx, |net| {
        net.task(7)
            .is_some_and(|task| task.state == likhai_agentnet::TaskState::NeedsInput)
    });
    cx.simulate_input("the blue one");
    cx.simulate_keystrokes("enter");
    wait_asked(&world, "answer 7 the blue one", cx);

    // What was typed is there again after a look at something else.
    cx.simulate_input("half a thought");
    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(cx, |w, _| w.agent_view().is_none()));
    cx.simulate_keystrokes("cmd-alt-a ctrl-pagedown");
    let agent = workspace.read_with(cx, |w, _| w.agent_view().cloned().unwrap());
    let text = agent.read_with(cx, |agent, cx| agent.composer().read(cx).text(cx));
    assert_eq!(text, "half a thought");
}

#[gpui_kit::test]
fn a_task_that_isnt_taken_goes_back_where_it_was_typed(cx: &mut TestAppContext) {
    let world = World::new();
    let db = world.agentnet();
    worker(&db, "ada", "ready");
    fs::write(world.home.path().join("broken"), "").unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    wait_net(&workspace, "the worker", cx, |net| net.workers().len() == 1);
    cx.simulate_keystrokes("cmd-alt-a ctrl-pagedown");
    cx.simulate_input("do it");
    cx.simulate_keystrokes("enter");
    let agent = workspace.read_with(cx, |w, _| w.agent_view().cloned().unwrap());
    let text = |cx: &mut VisualTestContext| {
        agent.read_with(cx, |agent, cx| agent.composer().read(cx).text(cx))
    };
    let command = format!("task do it --repo {} --worker ada", world.root().display());
    wait_asked(&world, &command, cx);
    wait("the text", cx, |cx| text(cx) == "do it");
}

#[gpui_kit::test]
fn tasks_are_chosen_opened_cancelled_and_sent_back(cx: &mut TestAppContext) {
    let world = World::new();
    let db = world.agentnet();
    worker(&db, "ada", "ready");
    task(&db, 1, "done", "ada");
    task(&db, 2, "cancelled", "ada");
    task(&db, 3, "queued", "ada");
    db.execute(
        "UPDATE tasks SET result = 'All done', verify = 'failed (exit 2)' WHERE id = 1",
        [],
    )
    .unwrap();
    fs::write(world.task_folder(1).join("verify.log"), "2 tests failed").unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    wait_net(&workspace, "the tasks", cx, |net| net.tasks().len() == 3);
    // The newest is chosen first. One that's over can't be cancelled.
    cx.simulate_keystrokes("cmd-alt-a backspace");
    wait_asked(&world, "cancel 3", cx);
    cx.simulate_keystrokes("down backspace down enter");
    let view = workspace.read_with(cx, |w, _| w.task_view().cloned().unwrap());
    assert_eq!(view.read_with(cx, |view, _| view.id()), 1);
    wait("its texts", cx, |cx| {
        view.read_with(cx, |view, _| {
            view.details().is_some_and(|d| d.result == "All done")
        })
    });
    cx.simulate_input("fix the tests");
    cx.simulate_keystrokes("enter");
    wait_asked(&world, "answer 1 fix the tests", cx);
    assert_eq!(world.asked(), ["cancel 3", "answer 1 fix the tests"]);

    // When it works again there's nowhere to write, and keys still work.
    db.execute("UPDATE tasks SET state = 'running' WHERE id = 1", [])
        .unwrap();
    wait_net(&workspace, "the work", cx, |net| {
        net.task(1)
            .is_some_and(|task| task.state == likhai_agentnet::TaskState::Running)
    });
    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(cx, |w, _| w.task_view().is_none()));
    cx.simulate_keystrokes("escape");
    // Back in the chat, with the keyboard.
    cx.simulate_input("x");
    let chat = chat(&workspace, cx);
    let text = chat.read_with(cx, |chat, cx| chat.composer().read(cx).text(cx));
    assert_eq!(text, "x");
}

fn git(world: &World, args: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new("git")
        .current_dir(world.root())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

#[gpui_kit::test]
fn what_a_task_changed_goes_in_the_project_and_out_again(cx: &mut TestAppContext) {
    let world = World::new();
    let file = world.root().join("a.rs");
    let read = |name: &str| fs::read_to_string(world.root().join(name)).unwrap_or_default();
    fs::write(&file, "one\ntwo\nthree\n").unwrap();
    git(&world, &["init", "-q"]);
    git(&world, &["add", "-A"]);
    git(&world, &["commit", "-qm", "start"]);
    fs::write(&file, "one\n2\nthree\n").unwrap();
    fs::write(world.root().join("new.rs"), "new\n").unwrap();
    git(&world, &["add", "-A"]);
    let diff = git(&world, &["diff", "--cached", "--binary"]);
    git(&world, &["reset", "-q", "--hard"]);

    let db = world.agentnet();
    worker(&db, "ada", "ready");
    task(&db, 1, "done", "ada");
    db.execute(
        "UPDATE tasks SET repo = ?1, result = 'Did it', verify = 'passed' WHERE id = 1",
        [world.root().to_str().unwrap()],
    )
    .unwrap();
    fs::write(world.task_folder(1).join("changes.diff"), diff).unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    wait_net(&workspace, "the task", cx, |net| net.tasks().len() == 1);
    cx.simulate_keystrokes("cmd-alt-a enter");
    let view = workspace.read_with(cx, |w, _| w.task_view().cloned().unwrap());
    let fits = |fit: Fit, cx: &mut VisualTestContext| {
        wait("git's word", cx, |cx| {
            view.read_with(cx, |view, _| *view.fit() == fit)
        });
        cx.run_until_parked();
    };

    fits(Fit::Yes, cx);
    let button = cx.debug_bounds("put in").expect("there is a button");
    cx.simulate_click(button.center(), Modifiers::default());
    fits(Fit::In, cx);
    assert_eq!(read("a.rs"), "one\n2\nthree\n");
    assert_eq!(read("new.rs"), "new\n");
    // Nothing is committed or staged for the owner.
    assert!(git(&world, &["diff", "--cached"]).is_empty());

    cx.simulate_keystrokes("cmd-enter");
    fits(Fit::Yes, cx);
    assert_eq!(read("a.rs"), "one\ntwo\nthree\n");
    assert!(!world.root().join("new.rs").exists());

    // Somebody wrote in the same place since.
    fs::write(&file, "one\nmine\nthree\n").unwrap();
    let why = "They don't fit the project as it is now, because of a.rs.";
    fits(Fit::No(why.into()), cx);
    assert!(cx.debug_bounds("put in").is_none());
    cx.simulate_keystrokes("cmd-enter");
    cx.run_until_parked();
    assert_eq!(read("a.rs"), "one\nmine\nthree\n");
}

#[gpui_kit::test]
fn an_agent_is_paused_and_goes_on(cx: &mut TestAppContext) {
    let world = World::new();
    let db = world.agentnet();
    worker(&db, "ada", "ready");
    start(cx);
    let (workspace, cx) = world.window(cx);
    wait_net(&workspace, "the worker", cx, |net| net.workers().len() == 1);
    cx.simulate_keystrokes("cmd-alt-a ctrl-pagedown");
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("hold").is_none(),
        "this agentNet can't do it yet"
    );

    db.execute_batch("ALTER TABLE workers ADD COLUMN held INTEGER NOT NULL DEFAULT 0")
        .unwrap();
    let says = |state: &str, cx: &mut VisualTestContext| {
        wait_net(&workspace, state, cx, |net| {
            net.worker("ada").is_some_and(|w| worker_state(w) == state)
        });
        cx.run_until_parked();
    };
    wait_net(&workspace, "the new agentNet", cx, |net| {
        net.worker("ada").is_some_and(|w| w.held.is_some())
    });
    says("free", cx);
    for (held, state, command) in [(1, "paused by you", "pause ada"), (0, "free", "resume ada")] {
        let button = cx.debug_bounds("hold").expect("there is a button");
        cx.simulate_click(button.center(), Modifiers::default());
        wait_asked(&world, command, cx);
        db.execute("UPDATE workers SET held = ?1", [held]).unwrap();
        says(state, cx);
    }
    // It finishes what it has.
    task(&db, 7, "running", "ada");
    db.execute("UPDATE workers SET held = 1", []).unwrap();
    says("task 7, then paused", cx);
}
