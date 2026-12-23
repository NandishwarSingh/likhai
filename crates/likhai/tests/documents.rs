//! Typing, undoing and saving in an open file, in a window without a screen.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

use std::fs;
use std::path::PathBuf;

use futures::FutureExt as _;
use gpui_kit::component::Root;
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, TestAppContext, VisualTestContext,
    Window, div,
};
use likhai::document::Document;
use likhai_files::save;
use tempfile::{TempDir, tempdir};

mod model;

use model::{Model, Random};

const SOURCE: &str = "fn main() {\n    let a = 1;\n\n    if a > 0 {\n        print(a);\n    }\n}\n";

/// The document alone in a window, where the keys work.
struct Page {
    document: Entity<Document>,
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("Workspace")
            .size_full()
            .child(self.document.clone())
    }
}

struct Open {
    document: Entity<Document>,
    path: PathBuf,
    _folder: TempDir,
}

impl Open {
    fn text(&self, cx: &mut VisualTestContext) -> String {
        self.document
            .read_with(cx, |document, cx| document.editor().read(cx).value())
            .to_string()
    }

    fn on_disk(&self) -> String {
        fs::read_to_string(&self.path).unwrap()
    }

    fn has_changes(&self, cx: &mut VisualTestContext) -> bool {
        self.document
            .read_with(cx, |document, _| document.has_changes())
    }

    fn check_disk(&self, cx: &mut VisualTestContext) {
        self.document
            .update_in(cx, |document, window, cx| document.check_disk(window, cx))
            .detach();
        cx.run_until_parked();
    }
}

fn open<'a>(text: &str, cx: &'a mut TestAppContext) -> (Open, &'a mut VisualTestContext) {
    let folder = tempdir().unwrap();
    let path = folder.path().join("main.rs");
    fs::write(&path, text).unwrap();
    cx.update(|cx| {
        gpui_kit::init(cx);
        likhai::keymap::bind(cx);
        likhai::syntax::install(cx);
    });
    let mut document = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let file = save::load(&path).unwrap();
        let opened = cx.new(|cx| Document::open(path.clone(), file, window, cx));
        document = Some(opened.clone());
        let view = cx.new(|_| Page { document: opened });
        Root::new(view, window, cx)
    });
    let document = document.unwrap();
    cx.update(|window, cx| window.focus(&document.focus_handle(cx), cx));
    cx.run_until_parked();
    let open = Open {
        document,
        path,
        _folder: folder,
    };
    (open, cx)
}

/// Presses keys for `rounds` small edits and gives back what the text has to
/// be when they're all done right.
fn type_at_random(random: &mut Random, rounds: usize, cx: &mut VisualTestContext) -> String {
    let mut model = Model {
        text: SOURCE.to_owned(),
        cursor: 0,
    };
    cx.write_to_clipboard(ClipboardItem::new_string("pasted".into()));
    // Moving alone would leave the steps to redo from an earlier round.
    model.insert("s");
    cx.simulate_keystrokes("s");
    for _ in 0..rounds {
        let before = &model.text[model.line_start()..model.cursor];
        // Spaces in front of the text go a tab stop at a time.
        let can_take_back = !before.trim().is_empty() && before.is_ascii();
        match random.below(16) {
            0 | 1 => {
                model.enter();
                cx.simulate_keystrokes("enter");
            }
            2 | 3 if can_take_back => {
                model.cursor -= 1;
                model.text.remove(model.cursor);
                cx.simulate_keystrokes("backspace");
            }
            4 => {
                model.cursor = model.line_end();
                cx.simulate_keystrokes("end");
            }
            5 => {
                model.insert("pasted");
                cx.simulate_keystrokes("ctrl-v");
            }
            6 if can_take_back => {
                model.cursor -= 1;
                cx.simulate_keystrokes("left");
            }
            7 => {
                // As far down as it goes, to the start of the last line.
                model.cursor = model.text.len();
                cx.simulate_keystrokes("cmd-down");
            }
            8 => {
                model.cursor = 0;
                cx.simulate_keystrokes("cmd-up");
            }
            9 => {
                model.insert("\u{e9}");
                cx.simulate_keystrokes("\u{e9}");
            }
            _ => {
                let letter = ["a", "b", "x", "_", "7"][random.below(5)];
                model.insert(letter);
                cx.simulate_keystrokes(letter);
            }
        }
    }
    model.text
}

/// How many rounds the random tests do. `LIKHAI_ROUNDS=5000` is a long check.
fn rounds() -> usize {
    std::env::var("LIKHAI_ROUNDS").map_or(60, |rounds| rounds.parse().unwrap())
}

#[gpui_kit::test]
fn undoing_random_edits_gives_back_the_original(cx: &mut TestAppContext) {
    let (open, cx) = open(SOURCE, cx);
    let mut random = Random(0x5eed);
    for round in 0..rounds() {
        cx.simulate_keystrokes("cmd-up");
        let edits = 1 + random.below(30);
        let expected = type_at_random(&mut random, edits, cx);
        assert_eq!(open.text(cx), expected, "round {round}");
        for _ in 0..edits + 2 {
            cx.simulate_keystrokes("ctrl-z");
        }
        assert_eq!(open.text(cx), SOURCE, "undo in round {round}");
        assert!(!open.has_changes(cx), "round {round}");
        for _ in 0..edits + 2 {
            cx.simulate_keystrokes("ctrl-y");
        }
        assert_eq!(open.text(cx), expected, "redo in round {round}");
        for _ in 0..edits + 2 {
            cx.simulate_keystrokes("ctrl-z");
        }
    }
}

#[gpui_kit::test]
fn saves_what_was_typed(cx: &mut TestAppContext) {
    let (open, cx) = open(SOURCE, cx);
    let expected = type_at_random(&mut Random(7), 200, cx);
    assert!(open.has_changes(cx));
    cx.simulate_keystrokes("ctrl-s");
    let saved = open
        .document
        .update_in(cx, |document, window, cx| document.save(window, cx));
    cx.run_until_parked();
    assert_eq!(saved.now_or_never(), Some(true));
    assert_eq!(open.on_disk(), expected);
    assert!(!open.has_changes(cx));
}

#[gpui_kit::test]
fn two_quick_saves_are_not_a_conflict(cx: &mut TestAppContext) {
    let (open, cx) = open("one\n", cx);
    let mut saves = Vec::new();
    for key in ["a", "b", "c"] {
        cx.update(|window, cx| {
            window.dispatch_keystroke(gpui_kit::Keystroke::parse(key).unwrap(), cx);
        });
        let save = open
            .document
            .update_in(cx, |document, window, cx| document.save(window, cx));
        saves.push(save);
    }
    cx.run_until_parked();
    for save in saves {
        assert_eq!(save.now_or_never(), Some(true));
    }
    assert_eq!(open.on_disk(), "abcone\n");
    assert!(!open.has_changes(cx));
}

#[gpui_kit::test]
fn a_change_on_disk_shows_when_there_is_nothing_to_lose(cx: &mut TestAppContext) {
    let (open, cx) = open("one\n", cx);
    fs::write(&open.path, "one\ntwo\n").unwrap();
    open.check_disk(cx);
    assert_eq!(open.text(cx), "one\ntwo\n");
    assert!(!open.has_changes(cx));
    // The old text is one undo away.
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(open.text(cx), "one\n");
    assert!(open.has_changes(cx));
}

#[gpui_kit::test]
fn both_versions_survive_a_conflict(cx: &mut TestAppContext) {
    let (open, cx) = open("one\n", cx);
    cx.simulate_keystrokes("a");
    fs::write(&open.path, "theirs\n").unwrap();
    cx.simulate_keystrokes("ctrl-s");
    let save = open
        .document
        .update_in(cx, |document, window, cx| document.save(window, cx));
    cx.run_until_parked();
    assert_eq!(save.now_or_never(), Some(false), "it overwrote a change");
    assert_eq!(open.on_disk(), "theirs\n");

    open.document
        .update_in(cx, |document, window, cx| document.keep_mine(window, cx));
    cx.run_until_parked();
    assert_eq!(open.on_disk(), "aone\n");
    assert!(!open.has_changes(cx));
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(open.text(cx), "theirs\n");
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(open.text(cx), "aone\n");
}

#[gpui_kit::test]
fn a_deleted_file_can_be_saved_again(cx: &mut TestAppContext) {
    let (open, cx) = open("one\n", cx);
    fs::remove_file(&open.path).unwrap();
    open.check_disk(cx);
    assert_eq!(open.text(cx), "one\n");
    open.document
        .update_in(cx, |document, window, cx| document.keep_mine(window, cx));
    cx.run_until_parked();
    assert_eq!(open.on_disk(), "one\n");
}

#[gpui_kit::test]
fn the_mark_selects_and_cutting_takes_a_line(cx: &mut TestAppContext) {
    let (open, cx) = open("one two\nthree\nfour\n", cx);
    cx.simulate_keystrokes("ctrl-a right right right ctrl-c");
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("one"));

    cx.simulate_keystrokes("down home ctrl-k");
    assert_eq!(open.text(cx), "one two\nfour\n");
    let cut = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(cut.as_deref(), Some("three\n"));
    cx.simulate_keystrokes("ctrl-v");
    assert_eq!(open.text(cx), "one two\nthree\nfour\n");
}
