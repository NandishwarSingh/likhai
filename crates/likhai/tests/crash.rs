//! Unsaved text after a likhai that ended without closing its files.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::{Entity, TestAppContext, VisualTestContext};
use likhai::code_pane::Place;
use likhai::document::Document;
use likhai::workspace::Workspace;
use likhai_files::{Recovery, save};

mod world;

use world::{World, start};

fn open(workspace: &Entity<Workspace>, path: PathBuf, cx: &mut VisualTestContext) {
    let opening = workspace.update_in(cx, |workspace, window, cx| {
        workspace.open(path, Place::default(), window, cx)
    });
    opening.detach();
    cx.run_until_parked();
}

/// Every open file: its name, its text and whether it has changes.
fn files(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<(String, String, bool)> {
    workspace.read_with(cx, |workspace, cx| {
        let describe = |document: &Entity<Document>| {
            let document = document.read(cx);
            let text = document.editor().read(cx).value().to_string();
            (document.name().to_string(), text, document.has_changes())
        };
        workspace
            .code()
            .read(cx)
            .documents()
            .map(describe)
            .collect()
    })
}

fn active(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<Document> {
    workspace.read_with(cx, |workspace, cx| {
        workspace.code().read(cx).active().unwrap().clone()
    })
}

/// Long enough for a copy.
fn a_moment(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(600));
    cx.run_until_parked();
}

/// The window is gone without any of its files being closed, like when the
/// app is killed.
fn crash(workspace: Entity<Workspace>, cx: &mut VisualTestContext) {
    let weak = workspace.downgrade();
    let (code, documents) = workspace.read_with(cx, |workspace, cx| {
        let code = workspace.code();
        let documents = code.read(cx).documents();
        (
            code.downgrade(),
            documents.map(Entity::downgrade).collect::<Vec<_>>(),
        )
    });
    drop(workspace);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    // Something that holds on to the window also holds on to its copies.
    weak.assert_released();
    code.assert_released();
    for document in documents {
        document.assert_released();
    }
}

/// The files with copies of unsaved text in the state folder.
fn copies(world: &World) -> usize {
    let mut count = 0;
    let Ok(projects) = fs::read_dir(world.state.path().join("unsaved")) else {
        return 0;
    };
    for project in projects.flatten() {
        let files = fs::read_dir(project.path()).unwrap().flatten();
        count += files
            .filter(|file| {
                file.path()
                    .extension()
                    .is_some_and(|ending| ending == "copy")
            })
            .count();
    }
    count
}

#[gpui::test]
fn typed_text_comes_back_after_a_crash(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let file = world.root().join("a.rs");
    let (workspace, window) = world.window(cx);
    open(&workspace, file.clone(), window);
    window.simulate_input("typed ");
    a_moment(window);
    window.simulate_input("more ");
    a_moment(window);
    assert_eq!(copies(&world), 1);
    // This is after the last copy, so it's lost. A second is the promise.
    window.simulate_input("late");
    crash(workspace, window);
    assert_eq!(fs::read_to_string(&file).unwrap(), "one\ntwo\nthree\n");

    let (workspace, window) = world.window(cx);
    let text = "typed more one\ntwo\nthree\n";
    assert_eq!(
        files(&workspace, window),
        [("a.rs".into(), text.into(), true)]
    );
    let document = active(&workspace, window);
    let place = document.read_with(window, |document, cx| document.place(cx));
    assert_eq!(place, (1, 12, 0));

    // Saving works as if nothing had happened, and leaves no copy behind.
    window.simulate_keystrokes("ctrl-s");
    window.run_until_parked();
    assert_eq!(fs::read_to_string(&file).unwrap(), text);
    assert_eq!(copies(&world), 0);
    drop(document);
    crash(workspace, window);
    let (workspace, window) = world.window(cx);
    assert_eq!(
        files(&workspace, window),
        [("a.rs".into(), text.into(), false)]
    );
}

#[gpui::test]
fn two_texts_for_one_file_both_come_back(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let file = world.root().join("a.rs");
    let stamp = save::load(&file).unwrap().stamp;
    for text in ["older", "newer"] {
        let recovery = Recovery::new(world.state.path(), &world.root());
        let text = [text].into_iter();
        recovery
            .keep("0", Some(&file), Some(&stamp), text, 0)
            .unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
    let (workspace, window) = world.window(cx);
    let both = [
        ("a.rs".into(), "newer".into(), true),
        ("untitled".into(), "older".into(), true),
    ];
    assert_eq!(files(&workspace, window), both);
    a_moment(window);
    assert_eq!(copies(&world), 2);
}

#[gpui::test]
fn a_text_that_came_back_survives_the_next_crash_too(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let (workspace, window) = world.window(cx);
    open(&workspace, world.root().join("a.rs"), window);
    window.simulate_input("typed ");
    a_moment(window);
    crash(workspace, window);
    let text = "typed one\ntwo\nthree\n";
    // Right after the start, before there is a new copy, and then after it.
    for wait in [false, true, true] {
        let (workspace, window) = world.window(cx);
        assert_eq!(
            files(&workspace, window),
            [("a.rs".into(), text.into(), true)]
        );
        if wait {
            a_moment(window);
        }
        assert_eq!(copies(&world), 1);
        crash(workspace, window);
    }
}

#[gpui::test]
fn a_file_without_a_name_comes_back(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let (workspace, window) = world.window(cx);
    let code = workspace.read_with(window, |workspace, _| workspace.code().clone());
    code.update_in(window, |code, window, cx| code.new_file(window, cx));
    window.simulate_input("a note");
    a_moment(window);
    drop(code);
    crash(workspace, window);

    let (workspace, window) = world.window(cx);
    assert_eq!(
        files(&workspace, window),
        [("untitled".into(), "a note".into(), true)]
    );
}

#[gpui::test]
fn text_thrown_away_on_purpose_stays_away(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let (workspace, window) = world.window(cx);
    open(&workspace, world.root().join("a.rs"), window);
    window.simulate_input("x");
    a_moment(window);
    assert_eq!(copies(&world), 1);
    // Undone, so there's nothing to lose any more.
    window.simulate_keystrokes("cmd-z");
    window.run_until_parked();
    assert_eq!(copies(&world), 0);

    // Closed without saving.
    window.simulate_input("y");
    a_moment(window);
    let code = workspace.read_with(window, |workspace, _| workspace.code().clone());
    window.simulate_keystrokes("cmd-w");
    window.run_until_parked();
    let drop = window.debug_bounds("dont-save").unwrap();
    window.simulate_click(drop.center(), gpui_kit::Modifiers::default());
    window.run_until_parked();
    assert!(code.read_with(window, |code, _| code.is_empty()));
    a_moment(window);
    assert_eq!(copies(&world), 0);

    // The whole window closed without saving, with a copy still to come.
    open(&workspace, world.root().join("a.rs"), window);
    window.simulate_input("z");
    a_moment(window);
    window.simulate_input("z");
    let may_close = workspace.update_in(window, |workspace, window, cx| {
        workspace.may_close(window, cx)
    });
    assert!(!may_close);
    window.run_until_parked();
    let close = window.debug_bounds("close-anyway").unwrap();
    window.simulate_click(close.center(), gpui_kit::Modifiers::default());
    window.run_until_parked();
    assert_eq!(copies(&world), 0);
    let _ = workspace;
    let (workspace, window) = world.window(cx);
    assert_eq!(
        files(&workspace, window),
        [("a.rs".into(), "one\ntwo\nthree\n".into(), false)]
    );
}

#[gpui::test]
fn a_file_that_changed_since_isnt_overwritten(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let file = world.root().join("a.rs");
    let (workspace, window) = world.window(cx);
    open(&workspace, file.clone(), window);
    window.simulate_input("mine ");
    a_moment(window);
    crash(workspace, window);
    fs::write(&file, "theirs\n").unwrap();

    let (workspace, window) = world.window(cx);
    let mine = "mine one\ntwo\nthree\n";
    assert_eq!(
        files(&workspace, window),
        [("a.rs".into(), mine.into(), true)]
    );
    // Neither saving nor another look at the disk settles it.
    let document = active(&workspace, window);
    let looking = document.update_in(window, |document, window, cx| {
        document.check_disk(window, cx)
    });
    looking.detach();
    window.simulate_keystrokes("ctrl-s");
    window.run_until_parked();
    assert_eq!(fs::read_to_string(&file).unwrap(), "theirs\n");
    assert!(document.read_with(window, |document, _| document.has_changes()));

    document.update_in(window, |document, window, cx| {
        document.keep_mine(window, cx)
    });
    window.run_until_parked();
    assert_eq!(fs::read_to_string(&file).unwrap(), mine);
    assert_eq!(copies(&world), 0);
}

#[gpui::test]
fn a_file_that_was_deleted_since_comes_back_unsaved(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let file = world.root().join("a.rs");
    let (workspace, window) = world.window(cx);
    open(&workspace, file.clone(), window);
    window.simulate_input("mine ");
    a_moment(window);
    crash(workspace, window);
    fs::remove_file(&file).unwrap();

    let (workspace, window) = world.window(cx);
    let mine = "mine one\ntwo\nthree\n";
    assert_eq!(
        files(&workspace, window),
        [("a.rs".into(), mine.into(), true)]
    );
    window.simulate_keystrokes("ctrl-s");
    window.run_until_parked();
    assert!(!file.exists());
    let document = active(&workspace, window);
    document.update_in(window, |document, window, cx| {
        document.keep_mine(window, cx)
    });
    window.run_until_parked();
    assert_eq!(fs::read_to_string(&file).unwrap(), mine);
}

#[gpui::test]
fn text_that_was_saved_after_all_isnt_brought_back(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let file = world.root().join("a.rs");
    let (workspace, window) = world.window(cx);
    open(&workspace, file.clone(), window);
    window.simulate_input("typed ");
    a_moment(window);
    crash(workspace, window);
    // The kill came between the save and the end of its copy.
    let text = "typed one\ntwo\nthree\n";
    fs::write(&file, text).unwrap();
    let (workspace, window) = world.window(cx);
    assert_eq!(
        files(&workspace, window),
        [("a.rs".into(), text.into(), false)]
    );
    assert_eq!(copies(&world), 0);
}

#[gpui::test]
fn quitting_with_unsaved_text_keeps_the_last_letter(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    let (workspace, window) = world.window(cx);
    open(&workspace, world.root().join("a.rs"), window);
    window.simulate_input("last");
    // What the app does when the Mac shuts down.
    let kept = window.update(|_, cx| workspace.update(cx, |workspace, cx| workspace.let_go(cx)));
    window.foreground_executor().spawn(kept).detach();
    window.run_until_parked();
    crash(workspace, window);
    let (workspace, window) = world.window(cx);
    let text = "lastone\ntwo\nthree\n";
    assert_eq!(
        files(&workspace, window),
        [("a.rs".into(), text.into(), true)]
    );
}

#[gpui::test]
fn when_copies_cant_be_made_it_says_so_once(cx: &mut TestAppContext) {
    start(cx);
    let world = World::new();
    // A file where the folder should be.
    fs::write(world.state.path().join("unsaved"), "").unwrap();
    let (workspace, window) = world.window(cx);
    open(&workspace, world.root().join("a.rs"), window);
    window.simulate_input("x");
    a_moment(window);
    let said = workspace.read_with(window, |workspace, _| workspace.note().cloned());
    assert!(
        said.as_ref()
            .is_some_and(|said| said.starts_with("A crash would lose unsaved text")),
        "{said:?}"
    );
    // And typing goes on.
    window.simulate_input("y");
    a_moment(window);
    assert_eq!(files(&workspace, window)[0].1, "xyone\ntwo\nthree\n");
}
