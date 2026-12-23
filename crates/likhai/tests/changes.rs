//! What a chat changes: beside the chat while it happens, and to look through
//! and undo afterwards.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

mod world;

use std::fs;

use gpui_kit::{Entity, Focusable as _, TestAppContext, VisualTestContext};
use likhai::code_pane::Place;
use likhai::workspace::Workspace;
use world::{World, chat, rows, start, wait, wait_for_row};

/// The file in front, with the line the cursor is in.
fn in_front(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<(String, u32)> {
    workspace.read_with(cx, |workspace, cx| {
        let document = workspace.code().read(cx).active()?.read(cx);
        Some((document.name().to_string(), document.place(cx).0))
    })
}

fn text(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> String {
    workspace.read_with(cx, |workspace, cx| {
        let document = workspace.code().read(cx).active().unwrap().read(cx);
        document.editor().read(cx).text().to_string()
    })
}

fn say(message: &str, cx: &mut VisualTestContext) {
    cx.simulate_input(message);
    cx.simulate_keystrokes("enter");
}

/// The changes on screen, one line for each file.
fn changes(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    workspace.read_with(cx, |workspace, cx| {
        let Some(view) = workspace.changes_view() else {
            return Vec::new();
        };
        let files = view.read(cx).diff().files().iter();
        files
            .map(|file| {
                let (path, what) = (file.path.display(), file.what);
                format!("{path} {what}+{} -{}", file.added, file.removed)
            })
            .collect()
    })
}

#[gpui_kit::test]
fn the_code_follows_what_the_chat_changes(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    say("edit", cx);
    wait("the file", cx, |cx| {
        in_front(&workspace, cx) == Some(("a.rs".into(), 2))
    });
    assert_eq!(text(&workspace, cx), "one\n2\nthree\n");
    // The keyboard stays in the chat.
    wait_for_row(&chat, "1 files +1 -1", cx);
    say("command", cx);
    wait_for_row(&chat, "2 files +2 -0", cx);
    // It's open already, so its text changes and the place moves on.
    wait("the new line", cx, |cx| {
        in_front(&workspace, cx) == Some(("a.rs".into(), 4))
    });
    assert_eq!(text(&workspace, cx), "one\n2\nthree\nfour\n");
    assert_eq!(rows(&chat, cx).len(), 6);
}

#[gpui_kit::test]
fn it_stops_following_when_the_person_looks_elsewhere(cx: &mut TestAppContext) {
    let world = World::new();
    fs::write(world.root().join("mine.txt"), "1\n2\n3\n").unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    say("late edit", cx);
    // Into another file before the tool is done.
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open(world.root().join("mine.txt"), Place::default(), window, cx)
        })
        .detach();
    wait("my file", cx, |cx| in_front(&workspace, cx).is_some());
    world.go();
    wait_for_row(&chat, "1 files +1 -1", cx);
    assert_eq!(in_front(&workspace, cx).unwrap().0, "mine.txt");
    // The next message starts it again.
    let handle = chat.read_with(cx, |chat, cx| chat.focus_handle(cx));
    cx.update(|window, cx| window.focus(&handle, cx));
    say("command", cx);
    wait("the change", cx, |cx| {
        in_front(&workspace, cx) == Some(("a.rs".into(), 4))
    });
}

#[gpui_kit::test]
fn changes_are_undone_piece_by_piece(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    let file = world.root().join("a.rs");
    let on_disk = || fs::read_to_string(&file).unwrap();
    say("edit", cx);
    wait_for_row(&chat, "1 files +1 -1", cx);
    say("command", cx);
    wait_for_row(&chat, "2 files +2 -0", cx);

    cx.simulate_keystrokes("cmd-alt-c");
    wait("the changes", cx, |cx| {
        changes(&workspace, cx) == ["a.rs +2 -1", "b.txt new+1 -0"]
    });
    // Down to the first piece, and undo it.
    cx.simulate_keystrokes("down backspace");
    wait("the undo", cx, |cx| {
        changes(&workspace, cx) == ["a.rs +1 -0", "b.txt new+1 -0"]
    });
    assert_eq!(on_disk(), "one\ntwo\nthree\nfour\n");
    // The open file shows it too.
    wait("the text", cx, |cx| text(&workspace, cx) == on_disk());
    cx.simulate_keystrokes("cmd-z");
    wait("the way back", cx, |cx| {
        changes(&workspace, cx) == ["a.rs +2 -1", "b.txt new+1 -0"]
    });
    assert_eq!(on_disk(), "one\n2\nthree\nfour\n");

    // One reply alone.
    cx.simulate_keystrokes("tab");
    wait("the last reply", cx, |cx| {
        changes(&workspace, cx) == ["a.rs +1 -0", "b.txt new+1 -0"]
    });
    // Enter opens the file at the piece, Esc in the changes closes them.
    cx.simulate_keystrokes("down enter");
    wait("the file", cx, |cx| {
        in_front(&workspace, cx) == Some(("a.rs".into(), 4))
    });
    assert!(workspace.read_with(cx, |workspace, _| workspace.changes_view().is_none()));
    cx.simulate_keystrokes("cmd-alt-c");
    assert!(workspace.read_with(cx, |workspace, _| workspace.changes_view().is_some()));
    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(cx, |workspace, _| workspace.changes_view().is_none()));
    say("hi", cx);
    wait_for_row(&chat, "hello", cx);
}

#[gpui_kit::test]
fn undoing_keeps_what_is_not_saved(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let chat = chat(&workspace, cx);
    say("edit", cx);
    wait_for_row(&chat, "1 files +1 -1", cx);
    wait("the file", cx, |cx| in_front(&workspace, cx).is_some());
    // Type something at the top without saving it.
    let code = workspace.read_with(cx, |workspace, _| workspace.code().clone());
    code.update_in(cx, |code, window, cx| {
        let document = code.active().unwrap().clone();
        document.update(cx, |document, cx| document.go_to(1, 1, window, cx));
        window.focus(&code.focus_handle(cx), cx);
    });
    cx.simulate_input("mine ");
    cx.simulate_keystrokes("cmd-alt-c");
    wait("the changes", cx, |cx| {
        changes(&workspace, cx) == ["a.rs +1 -1"]
    });
    cx.simulate_keystrokes("down backspace");
    wait("the undo", cx, |cx| {
        text(&workspace, cx) == "mine one\ntwo\nthree\n"
    });
    let on_disk = fs::read_to_string(world.root().join("a.rs")).unwrap();
    assert_eq!(on_disk, "one\n2\nthree\n");
}
