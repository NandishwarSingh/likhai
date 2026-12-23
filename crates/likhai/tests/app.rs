//! Windows for what the terminal asks, and quitting.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

use std::fs;
use std::path::Path;

use async_channel::Sender;
use gpui_kit::{AnyWindowHandle, TestAppContext, VisualTestContext};
use likhai::app::{self, Asked};
use likhai::boss::Programs;
use likhai::state::Settings;
use likhai_cli::Target;
use tempfile::{TempDir, tempdir};

fn start(cx: &mut TestAppContext) -> (TempDir, Sender<Asked>) {
    let state = tempdir().unwrap();
    let (ask, asked) = async_channel::unbounded();
    cx.executor().allow_parking();
    cx.update(|cx| {
        app::init(state.path().to_owned(), Programs::default(), cx);
        app::serve(asked, cx);
    });
    (state, ask)
}

fn open(ask: &Sender<Asked>, path: &Path, cx: &mut TestAppContext) {
    let target = Target {
        path: path.to_owned(),
        line: None,
        column: None,
    };
    ask.try_send(Asked {
        paths: vec![target],
        reply: None,
    })
    .unwrap();
    cx.run_until_parked();
}

fn repository(name: &str) -> TempDir {
    let folder = tempdir().unwrap();
    fs::create_dir_all(folder.path().join(".git")).unwrap();
    fs::create_dir_all(folder.path().join("src")).unwrap();
    fs::write(folder.path().join("src/a.txt"), name).unwrap();
    folder
}

fn title(window: AnyWindowHandle, cx: &mut TestAppContext) -> String {
    VisualTestContext::from_window(window, cx)
        .window_title()
        .unwrap_or_default()
}

#[gpui_kit::test]
fn every_project_has_one_window(cx: &mut TestAppContext) {
    let (state, ask) = start(cx);
    let (one, two) = (repository("one"), repository("two"));
    open(&ask, one.path(), cx);
    open(&ask, one.path(), cx);
    assert_eq!(cx.windows().len(), 1);
    // A file goes to the window of its project, and one from elsewhere to a
    // window for the repository it's in, not for the folder around it.
    open(&ask, &one.path().join("src/a.txt"), cx);
    assert_eq!(cx.windows().len(), 1);
    open(&ask, &two.path().join("src/a.txt"), cx);
    assert_eq!(cx.windows().len(), 2);
    let name = two.path().file_name().unwrap().to_str().unwrap().to_owned();
    let titles: Vec<_> = cx
        .windows()
        .into_iter()
        .map(|window| title(window, cx))
        .collect();
    assert!(titles.contains(&name), "{titles:?}");
    // A loose file doesn't make its folder a project.
    let loose = tempdir().unwrap();
    fs::write(loose.path().join("x.txt"), "x").unwrap();
    open(&ask, &loose.path().join("x.txt"), cx);
    assert_eq!(cx.windows().len(), 2);
    // What can't be opened makes no window, and the next request still works.
    open(&ask, &one.path().join("gone/b.txt"), cx);
    assert_eq!(cx.windows().len(), 2);

    let recent = Settings::load(state.path()).projects;
    let real = [&two, &one].map(|project| project.path().canonicalize().unwrap());
    assert_eq!(recent, real);
}

#[gpui_kit::test]
fn quitting_asks_about_unsaved_work(cx: &mut TestAppContext) {
    let (_state, ask) = start(cx);
    let project = repository("one");
    let file = project.path().join("src/a.txt");
    open(&ask, &file, cx);
    let window = cx.windows()[0];
    let mut window = VisualTestContext::from_window(window, cx);
    window.run_until_parked();
    window.simulate_input("x");
    window.simulate_keystrokes("cmd-q");
    window.run_until_parked();
    assert_eq!(window.windows().len(), 1, "it asks first");
    // Staying is really staying.
    window.simulate_keystrokes("escape");
    window.run_until_parked();
    window.simulate_input("y");
    window.simulate_keystrokes("ctrl-s");
    window.run_until_parked();
    assert_eq!(fs::read_to_string(&file).unwrap(), "xyone");
}
