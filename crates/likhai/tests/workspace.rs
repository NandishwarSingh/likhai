//! The whole window: tabs, what comes back after a restart, and closing with
//! unsaved work.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

use std::fs;
use std::path::Path;
use std::time::Duration;

use gpui_kit::component::{Root, ThemeMode, WindowExt as _};
use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use likhai::boss::Programs;
use likhai::code_pane::Place;
use likhai::workspace::{Folder, Workspace};
use tempfile::{TempDir, tempdir};

/// A project with three files, and a place for its state.
fn project() -> (TempDir, TempDir) {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("src")).unwrap();
    for name in ["src/a.rs", "src/b.rs", "c.md"] {
        fs::write(
            project.path().join(name),
            format!("{name}\nsecond\nthird\n"),
        )
        .unwrap();
    }
    (project, tempdir().unwrap())
}

fn start(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        likhai::theme::install(ThemeMode::Dark, cx);
        likhai::syntax::install(cx);
        likhai::keymap::bind(cx);
        likhai::files::bind(cx);
        likhai::picker::bind(cx);
        likhai::terminal::bind(cx);
        likhai::composer::bind(cx);
        likhai::chat::bind(cx);
    });
    // The watcher's news comes from a thread of its own.
    cx.executor().allow_parking();
}

fn window<'a>(
    project: &Path,
    state: &Path,
    cx: &'a mut TestAppContext,
) -> (Entity<Workspace>, &'a mut VisualTestContext) {
    let folder = Folder::open(project).unwrap();
    let mut opened = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let workspace = cx.new(|cx| Workspace::new(folder, state, Programs::default(), window, cx));
        opened = Some(workspace.clone());
        Root::new(workspace, window, cx)
    });
    cx.run_until_parked();
    (opened.unwrap(), cx)
}

fn open(
    workspace: &Entity<Workspace>,
    path: &Path,
    line: u32,
    column: u32,
    cx: &mut VisualTestContext,
) {
    let place = Place {
        line: Some(line),
        column: Some(column),
    };
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open(path.to_owned(), place, window, cx)
        })
        .detach();
    cx.run_until_parked();
}

/// The open files with the cursor's line and column, and which is in front.
fn tabs(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> (Vec<String>, usize) {
    workspace.read_with(cx, |workspace, cx| {
        let code = workspace.code().read(cx);
        let tabs = code.documents().map(|document| {
            let document = document.read(cx);
            let (line, column, _) = document.place(cx);
            format!("{}:{line}:{column}", document.name())
        });
        (tabs.collect(), code.active_index())
    })
}

#[gpui_kit::test]
fn open_files_and_places_come_back(cx: &mut TestAppContext) {
    let (project, state) = project();
    let root = project.path();
    start(cx);
    {
        let (workspace, cx) = window(root, state.path(), cx);
        open(&workspace, &root.join("src/a.rs"), 2, 3, cx);
        open(&workspace, &root.join("c.md"), 1, 1, cx);
        open(&workspace, &root.join("src/b.rs"), 3, 6, cx);
        // Opening one that's open already only brings it to the front.
        open(&workspace, &root.join("src/a.rs"), 2, 3, cx);
        assert_eq!(
            tabs(&workspace, cx),
            (
                vec!["a.rs:2:3".into(), "c.md:1:1".into(), "b.rs:3:6".into()],
                0
            )
        );
        cx.simulate_keystrokes("ctrl-pagedown ctrl-pagedown");
        assert_eq!(tabs(&workspace, cx).1, 2);
        // It writes them down by itself, without waiting to be closed.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    }
    // Gone in the meantime, so it's left out.
    fs::remove_file(root.join("c.md")).unwrap();
    let (workspace, cx) = window(root, state.path(), cx);
    assert_eq!(
        tabs(&workspace, cx),
        (vec!["a.rs:2:3".into(), "b.rs:3:6".into()], 1)
    );
}

#[gpui_kit::test]
fn finds_a_file_by_name(cx: &mut TestAppContext) {
    let (project, state) = project();
    start(cx);
    let (workspace, cx) = window(project.path(), state.path(), cx);
    cx.simulate_keystrokes("ctrl-o");
    cx.simulate_input("b.rs:2");
    cx.simulate_keystrokes("enter");
    assert_eq!(tabs(&workspace, cx).0, ["b.rs:2:1"]);
    cx.simulate_keystrokes("ctrl-j");
    cx.simulate_input("3:4");
    cx.simulate_keystrokes("enter");
    assert_eq!(tabs(&workspace, cx).0, ["b.rs:3:4"]);
    // Escape gives the keyboard back to the code.
    cx.simulate_keystrokes("ctrl-o escape x ctrl-s");
    let text = fs::read_to_string(project.path().join("src/b.rs")).unwrap();
    assert_eq!(text, "src/b.rs\nsecond\nthixrd\n");
}

#[gpui_kit::test]
fn unsaved_work_is_never_closed_without_asking(cx: &mut TestAppContext) {
    let (project, state) = project();
    let file = project.path().join("c.md");
    start(cx);
    let (workspace, cx) = window(project.path(), state.path(), cx);
    let may_close = |cx: &mut VisualTestContext| {
        workspace.update_in(cx, |workspace, window, cx| workspace.may_close(window, cx))
    };
    assert!(may_close(cx));
    open(&workspace, &file, 1, 1, cx);
    cx.simulate_keystrokes("x");
    assert!(!may_close(cx));
    cx.update(|window, cx| {
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    });
    cx.simulate_keystrokes("ctrl-q");
    assert_eq!(tabs(&workspace, cx).0.len(), 1, "it closed the tab");
    cx.update(|window, cx| {
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-s");
    assert!(may_close(cx));
    cx.simulate_keystrokes("ctrl-q");
    assert!(tabs(&workspace, cx).0.is_empty());
    assert!(fs::read_to_string(file).unwrap().starts_with("xc.md"));
}

#[gpui_kit::test]
fn an_open_file_follows_a_rename_and_its_undo(cx: &mut TestAppContext) {
    let (project, state) = project();
    let root = project.path();
    start(cx);
    let (workspace, cx) = window(root, state.path(), cx);
    open(&workspace, &root.join("src/a.rs"), 1, 1, cx);
    cx.simulate_keystrokes("x");

    cx.simulate_keystrokes("ctrl-l f2 cmd-a");
    cx.simulate_input("new.rs");
    cx.simulate_keystrokes("enter");
    assert_eq!(tabs(&workspace, cx).0, ["new.rs:1:2"]);
    cx.simulate_keystrokes("ctrl-] ctrl-s");
    let text = |name: &str| fs::read_to_string(root.join(name)).unwrap();
    assert!(text("src/new.rs").starts_with("xsrc/a.rs"));
    assert!(!root.join("src/a.rs").exists());

    cx.simulate_keystrokes("ctrl-l cmd-z");
    assert_eq!(tabs(&workspace, cx).0, ["a.rs:1:2"]);
    cx.simulate_keystrokes("ctrl-] y ctrl-s");
    assert!(text("src/a.rs").starts_with("xysrc/a.rs"));
    assert!(!root.join("src/new.rs").exists());
}
