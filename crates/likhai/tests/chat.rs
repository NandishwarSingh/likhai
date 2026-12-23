//! Chats in the window, with a small script that stands in for Claude Code.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

mod world;

use std::fs;
use std::time::Duration;

use gpui_kit::{TestAppContext, VisualTestContext};
use likhai::chat::Mark;
use likhai::code_pane::Place;
use likhai::state::Project;
use world::{World, chat, mark, rows, start, wait, wait_for_row};

#[gpui_kit::test]
fn a_message_gets_its_answer_and_names_the_chat(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    // The message field has the keyboard from the start.
    cx.simulate_input("hi there");
    cx.simulate_keystrokes("shift-enter");
    cx.simulate_input("second line");
    assert_eq!(world.log(), "", "nothing runs before a message is sent");
    cx.simulate_keystrokes("enter");
    wait_for_row(&chat, "hello", cx);
    assert_eq!(rows(&chat, cx), ["> hi there\nsecond line", "hello"]);
    chat.read_with(cx, |chat, _| {
        assert_eq!(chat.name(), "hi there");
        assert_eq!(chat.session(), Some("s-1"));
    });
    assert!(world.log().contains(r#"hi there\nsecond line"#));

    // Up brings the last message back.
    cx.simulate_keystrokes("up enter");
    wait("the second answer", cx, |cx| rows(&chat, cx).len() == 4);

    // It's there again after a restart, and goes on with the same session.
    cx.executor().advance_clock(Duration::from_secs(1));
    wait("the state", cx, |_| {
        let saved = Project::load(world.state.path(), &world.root());
        saved
            .chats
            .iter()
            .any(|c| c.session.as_deref() == Some("s-1"))
    });
}

#[gpui_kit::test]
fn nothing_runs_before_a_permission_is_answered(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    let ask = |cx: &mut VisualTestContext| {
        cx.simulate_input("permission");
        cx.simulate_keystrokes("enter");
        wait("the request", cx, |cx| mark(&chat, cx) == Mark::Asks);
        assert!(!world.log().contains("behavior") || rows(&chat, cx).len() > 2);
    };
    ask(cx);
    cx.simulate_keystrokes("cmd-1");
    wait_for_row(&chat, "allowed", cx);
    ask(cx);
    cx.simulate_keystrokes("cmd-2");
    wait_for_row(&chat, "always", cx);
    ask(cx);
    // A number typed as text is only text.
    cx.simulate_input("3 is not a no");
    assert_eq!(mark(&chat, cx), Mark::Asks);
    cx.simulate_keystrokes("cmd-3");
    wait_for_row(&chat, "denied", cx);
    assert!(world.log().contains("3 is not a no"));
    assert!(rows(&chat, cx).contains(&"* You said no: 3 is not a no".to_owned()));
}

#[gpui_kit::test]
fn questions_take_a_choice_or_own_words(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    for (keys, words, answer) in [("cmd-2", "", "got blue"), ("enter", "my own", "got own")] {
        cx.simulate_input("question");
        cx.simulate_keystrokes("enter");
        wait("the question", cx, |cx| mark(&chat, cx) == Mark::Asks);
        cx.simulate_input(words);
        cx.simulate_keystrokes(keys);
        wait_for_row(&chat, answer, cx);
    }
    assert!(rows(&chat, cx).contains(&"> Which?\nmy own".to_owned()));
}

#[gpui_kit::test]
fn stopping_and_crashing_leave_a_usable_chat(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    cx.simulate_input("forever");
    cx.simulate_keystrokes("enter");
    wait("the start", cx, |cx| rows(&chat, cx).len() == 2);
    assert_eq!(mark(&chat, cx), Mark::Working);
    cx.simulate_keystrokes("escape");
    wait_for_row(&chat, "* Stopped", cx);

    cx.simulate_input("crash");
    cx.simulate_keystrokes("enter");
    wait("the end", cx, |cx| {
        mark(&chat, cx) == Mark::None && {
            rows(&chat, cx)
                .last()
                .is_some_and(|row| row.contains("out of luck"))
        }
    });
    // The next message starts it again where it was.
    cx.simulate_input("go on");
    cx.simulate_keystrokes("enter");
    wait_for_row(&chat, "hello", cx);
    assert!(world.log().contains("--resume s-1"));
}

#[gpui_kit::test]
fn chats_run_side_by_side_and_say_when_they_finish(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let first = chat(&workspace, cx);
    cx.simulate_input("permission please");
    cx.simulate_keystrokes("enter");
    // Another one while the first works.
    cx.simulate_keystrokes("ctrl-n");
    let second = chat(&workspace, cx);
    assert_ne!(first, second);
    wait("the dot", cx, |cx| mark(&first, cx) == Mark::Asks);
    cx.simulate_input("half a thought");
    cx.simulate_keystrokes("ctrl-pageup");
    assert_eq!(chat(&workspace, cx), first);
    cx.simulate_keystrokes("cmd-1");
    wait_for_row(&first, "allowed", cx);
    assert_eq!(mark(&first, cx), Mark::None, "it was seen right away");
    // Closing one keeps the other, with what was typed.
    cx.simulate_keystrokes("cmd-w");
    assert_eq!(chat(&workspace, cx), second);
    second.read_with(cx, |chat, cx| {
        assert_eq!(chat.composer().read(cx).text(cx), "half a thought");
    });
}

#[gpui_kit::test]
fn code_and_files_go_along(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let place = Place {
        line: Some(2),
        column: Some(1),
    };
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open(world.root().join("a.rs"), place, window, cx)
        })
        .detach();
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-right cmd-l");
    // The keyboard went along.
    cx.simulate_input("what is this");
    cx.simulate_keystrokes("enter");
    let chat = chat(&workspace, cx);
    wait_for_row(&chat, "hello", cx);
    let first = rows(&chat, cx)[0].clone();
    assert_eq!(first, r#"> what is this ["a.rs:2"]"#);
    assert!(world.log().contains(r"```\ntwo\n```"), "{}", world.log());
}

#[gpui_kit::test]
fn a_chat_knows_the_tasks_it_queued(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    cx.simulate_input("queue it");
    cx.simulate_keystrokes("enter");
    wait_for_row(&chat, "tool agentNet: task create Done", cx);
    chat.read_with(cx, |chat, _| {
        assert!(chat.owns_task(41));
        assert!(!chat.owns_task(4));
    });
    chat.update_in(cx, |chat, window, cx| {
        chat.tell("task 41 passed its check", false, window, cx);
    });
    wait_for_row(&chat, "hello", cx);
    assert!(world.log().contains("[agentNet] task 41 passed its check"));
    assert!(rows(&chat, cx).contains(&"* task 41 passed its check".to_owned()));
}

#[gpui_kit::test]
fn an_old_conversation_opens_again(cx: &mut TestAppContext) {
    let world = World::new();
    let folder = likhai_chat::sessions_folder(&world.programs().claude_config, &world.root());
    fs::create_dir_all(&folder).unwrap();
    let line = |kind: &str, content: &str| {
        format!(r#"{{"type":"{kind}","message":{{"role":"{kind}","content":{content}}}}}"#)
    };
    let old = [
        line(
            "user",
            r#""look at this\n\n<attached name=\"a.rs\" path=\"/x/a.rs\" />""#,
        ),
        line("assistant", r#"[{"type":"text","text":"I see"}]"#),
        line("user", r#""[agentNet] task 3 failed""#),
    ];
    fs::write(folder.join("old-1.jsonl"), old.join("\n")).unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chats = workspace.read_with(cx, |workspace, _| workspace.chats().clone());
    chats.update_in(cx, |chats, window, cx| {
        chats.resume("old-1".into(), window, cx);
    });
    cx.run_until_parked();
    let chat = chat(&workspace, cx);
    assert_eq!(
        rows(&chat, cx),
        [r#"> look at this ["a.rs"]"#, "I see", "* task 3 failed"]
    );
    cx.simulate_input("more");
    cx.simulate_keystrokes("enter");
    wait_for_row(&chat, "hello", cx);
    assert!(world.log().contains("--resume old-1"));
}

#[gpui_kit::test]
fn without_claude_it_says_what_to_do(cx: &mut TestAppContext) {
    let world = World::new();
    fs::remove_file(world.home.path().join("claude")).unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    cx.simulate_input("hi");
    cx.simulate_keystrokes("enter");
    assert!(rows(&chat, cx)[0].contains("didn't start"));
    // What was typed isn't lost.
    chat.read_with(cx, |chat, cx| {
        assert_eq!(chat.composer().read(cx).text(cx), "hi");
    });
}
