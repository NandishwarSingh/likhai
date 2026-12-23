//! What a language server adds to the code: completion, errors, and where
//! something is defined.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

mod world;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::FromRawFd as _;
use std::path::Path;
use std::time::Duration;

use gpui_kit::component::WindowExt as _;
use gpui_kit::{Bounds, Entity, Pixels, TestAppContext, VisualTestContext, px};
use likhai::code_pane::Place;
use likhai::document::Document;
use likhai::state::Settings;
use likhai::workspace::Workspace;
use likhai_lsp::transport::{Message, read_message, write_message};
use serde_json::{Value, json};
use world::{World, start, wait};

const STAND_IN: &str = "LIKHAI_STAND_IN";

/// The language server is this very program. What it prints as a test goes
/// nowhere, and what it says as a server goes through descriptor 3.
#[test]
fn stand_in_server() {
    if std::env::var_os(STAND_IN).is_none() {
        return;
    }
    // SAFETY: the script opened it for this and nothing else uses it.
    let mut output = unsafe { File::from_raw_fd(3) };
    let mut input = io::stdin().lock();
    let mut text = String::new();
    while let Ok(Some(message)) = read_message(&mut input) {
        match message {
            Message::Request { id, method, params } => {
                note(&method, &params);
                let result = Ok(answer(&method, &params, &text));
                write_message(&mut output, &Message::Response { id, result }).unwrap();
            }
            Message::Notification { method, params } => {
                note(&method, &params);
                if method == "exit" {
                    break;
                }
                let sent = params["textDocument"]["text"]
                    .as_str()
                    .or_else(|| params["contentChanges"][0]["text"].as_str());
                if let Some(sent) = sent {
                    text = sent.to_owned();
                    let message = Message::Notification {
                        method: "textDocument/publishDiagnostics".into(),
                        params: json!({
                            "uri": params["textDocument"]["uri"],
                            "diagnostics": diagnostics(&text),
                        }),
                    };
                    write_message(&mut output, &message).unwrap();
                }
            }
            Message::Response { .. } => {}
        }
        output.flush().unwrap();
    }
    std::process::exit(0);
}

fn note(method: &str, params: &Value) {
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var_os(STAND_IN).unwrap())
        .unwrap();
    writeln!(log, "{method} {params}").unwrap();
}

fn answer(method: &str, params: &Value, text: &str) -> Value {
    let line = params["position"]["line"].as_u64().unwrap_or_default();
    let line = text.lines().nth(line as usize).unwrap_or_default();
    match method {
        "initialize" => json!({ "capabilities": {
            "positionEncoding": "utf-16",
            "completionProvider": { "triggerCharacters": ["."], "resolveProvider": true },
            "hoverProvider": true,
            "definitionProvider": true,
        }}),
        "textDocument/completion" if params["context"]["triggerCharacter"] == "." => json!([
            { "label": "length", "kind": 5 },
            { "label": "last", "kind": 3 },
        ]),
        // Nothing in comments.
        "textDocument/completion" if line.starts_with("//") => Value::Null,
        "textDocument/completion" => json!([
            { "label": "alpha", "kind": 6 },
            { "label": "alphabet", "kind": 6 },
            { "label": "beta", "kind": 6 },
            { "label": "imported", "kind": 3 },
            { "label": "invoke", "kind": 3, "insertTextFormat": 2,
              "insertText": "invoke(${1:first}, ${2:second})$0" },
        ]),
        "completionItem/resolve" => {
            let mut item = params.clone();
            item["documentation"] = json!(format!("All about {}", params["label"]));
            if params["label"] == "imported" {
                let start = json!({ "line": 0, "character": 0 });
                item["additionalTextEdits"] =
                    json!([{ "range": { "start": start, "end": start }, "newText": "use it;\n" }]);
            }
            item
        }
        "textDocument/hover" => json!({ "contents": "a **word**" }),
        "textDocument/definition" => {
            let here = params["textDocument"]["uri"].as_str().unwrap();
            json!({
                "uri": here.replace("a.rs", "b.rs"),
                // After a letter that counts as two.
                "range": {
                    "start": { "line": 1, "character": 5 },
                    "end": { "line": 1, "character": 8 },
                },
            })
        }
        _ => Value::Null,
    }
}

/// `wrong` is an error and `odd` a warning, wherever they are.
fn diagnostics(text: &str) -> Vec<Value> {
    let mut found = Vec::new();
    for (line, text) in text.lines().enumerate() {
        for (word, severity) in [("wrong", 1), ("odd", 2)] {
            if let Some(at) = text.find(word) {
                let at = text[..at].encode_utf16().count();
                found.push(json!({
                    "range": {
                        "start": { "line": line, "character": at },
                        "end": { "line": line, "character": at + word.len() },
                    },
                    "severity": severity,
                    "message": format!("this is {word}"),
                    "source": "stand-in",
                }));
            }
        }
    }
    found
}

/// A project whose Rust files are read by the stand-in, with one of them open.
fn world(text: &str) -> World {
    let world = World::new();
    fs::write(world.root().join("a.rs"), text).unwrap();
    install(&world);
    world
}

fn install(world: &World) {
    let program = std::env::current_exe().unwrap();
    let script = format!(
        "#!/bin/sh\n{STAND_IN}='{}' exec '{}' --exact stand_in_server --nocapture 3>&1 1>/dev/null\n",
        log(world).display(),
        program.display(),
    );
    world.language_server("rust-analyzer", &script);
}

fn log(world: &World) -> std::path::PathBuf {
    world.home.path().join("server.log")
}

fn heard(world: &World, method: &str) -> usize {
    let log = fs::read_to_string(log(world)).unwrap_or_default();
    log.lines().filter(|line| line.starts_with(method)).count()
}

/// Opens a file and waits until its server is there.
fn open(
    world: &World,
    workspace: &Entity<Workspace>,
    name: &str,
    line: u32,
    cx: &mut VisualTestContext,
) -> Entity<Document> {
    let path = world.root().join(name);
    let place = Place {
        line: Some(line),
        column: Some(1),
    };
    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open(path, place, window, cx).detach();
        });
    });
    wait("the file", cx, |cx| in_front(workspace, cx).0 == name);
    let opened = heard(world, "textDocument/didOpen");
    wait("the server", cx, |_| {
        heard(world, "textDocument/didOpen") >= opened.max(1)
    });
    // Its first word about the file, which is nothing when all is well.
    wait("the server to be ready", cx, |cx| {
        workspace.read_with(cx, |workspace, cx| {
            let path = world.root().join(name);
            workspace.servers().read(cx).status(&path).is_none()
        })
    });
    workspace.read_with(cx, |workspace, cx| {
        workspace.code().read(cx).active().unwrap().clone()
    })
}

/// The name, the text, and the line and column of the cursor.
fn in_front(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> (String, String, u32, u32) {
    workspace.read_with(cx, |workspace, cx| {
        let Some(document) = workspace.code().read(cx).active() else {
            return Default::default();
        };
        let document = document.read(cx);
        let (line, column, _) = document.place(cx);
        let text = document.editor().read(cx).text().to_string();
        (document.name().to_string(), text, line, column)
    })
}

fn text(document: &Entity<Document>, cx: &mut VisualTestContext) -> String {
    document.read_with(cx, |document, cx| {
        document.editor().read(cx).text().to_string()
    })
}

/// Where the cursor is drawn.
fn cursor(document: &Entity<Document>, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    document.read_with(cx, |document, cx| {
        let editor = document.editor().read(cx);
        editor.prepaint_caret_geometry().unwrap().cursor_bounds()
    })
}

/// The completions on screen, the chosen one first.
fn listed(document: &Entity<Document>, cx: &mut VisualTestContext) -> Vec<String> {
    document.read_with(cx, |document, cx| {
        let helper = document.helper().unwrap().read(cx);
        let Some(menu) = helper.menu() else {
            return Vec::new();
        };
        let chosen = menu.item().unwrap().label.clone();
        let labels = menu.labels().into_iter().map(str::to_owned);
        let others = labels.filter(|label| *label != chosen);
        [chosen.clone()].into_iter().chain(others).collect()
    })
}

#[gpui_kit::test]
fn completes_while_typing(cx: &mut TestAppContext) {
    let world = world("one\n\n// two\n");
    start(cx);
    let (workspace, cx) = world.window(cx);
    let document = open(&world, &workspace, "a.rs", 2, cx);

    cx.simulate_input("a");
    wait("the list", cx, |cx| {
        listed(&document, cx) == ["alpha", "alphabet"]
    });
    // Under the word that is typed, with its name below the first letter.
    let (list, cursor) = (
        cx.debug_bounds("completions").unwrap(),
        cursor(&document, cx),
    );
    assert!(list.top() > cursor.bottom() && list.top() < cursor.bottom() + px(12.));
    assert!(list.left() < cursor.left() && list.right() > cursor.left());
    assert!(list.size.width < px(500.));
    // The rest is found without the server.
    let asked = heard(&world, "textDocument/completion");
    cx.simulate_input("lphab");
    assert_eq!(listed(&document, cx), ["alphabet"]);
    cx.simulate_keystrokes("backspace backspace");
    assert_eq!(listed(&document, cx), ["alpha", "alphabet"]);
    assert_eq!(heard(&world, "textDocument/completion"), asked);
    cx.simulate_keystrokes("down tab");
    assert_eq!(text(&document, cx), "one\nalphabet\n// two\n");
    assert!(listed(&document, cx).is_empty());
    // One step takes it back.
    cx.simulate_keystrokes("cmd-z");
    assert_eq!(text(&document, cx), "one\nalph\n// two\n");

    // Enter ends the line unless something was chosen.
    cx.simulate_input("a");
    wait("the list again", cx, |cx| !listed(&document, cx).is_empty());
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&document, cx), "one\nalpha\n\n// two\n");
    assert!(listed(&document, cx).is_empty());
    cx.simulate_input("b");
    wait("beta", cx, |cx| listed(&document, cx) == ["beta"]);
    cx.simulate_keystrokes("down enter");
    assert_eq!(text(&document, cx), "one\nalpha\nbeta\n// two\n");

    // Escape and moving away close it, and a dot opens it.
    cx.simulate_input(".");
    wait("what comes after a dot", cx, |cx| {
        listed(&document, cx) == ["last", "length"]
    });
    cx.simulate_keystrokes("escape");
    assert!(listed(&document, cx).is_empty());
    cx.simulate_keystrokes("ctrl-space");
    wait("the list by its key", cx, |cx| {
        !listed(&document, cx).is_empty()
    });
    cx.simulate_keystrokes("left");
    assert!(listed(&document, cx).is_empty());
}

#[gpui_kit::test]
fn tab_goes_through_a_snippet(cx: &mut TestAppContext) {
    let world = world("one\n\n");
    start(cx);
    let (workspace, cx) = world.window(cx);
    let document = open(&world, &workspace, "a.rs", 2, cx);
    cx.simulate_input("inv");
    wait("the list", cx, |cx| listed(&document, cx) == ["invoke"]);
    cx.simulate_keystrokes("tab");
    assert_eq!(text(&document, cx), "one\ninvoke(first, second)\n");
    // What is there is selected, so typing replaces it.
    cx.simulate_input("12");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("345");
    assert_eq!(text(&document, cx), "one\ninvoke(12, 345)\n");
    cx.simulate_keystrokes("shift-tab");
    cx.simulate_input("6");
    assert_eq!(text(&document, cx), "one\ninvoke(6, 345)\n");
    cx.simulate_keystrokes("tab tab");
    cx.simulate_input(";");
    assert_eq!(text(&document, cx), "one\ninvoke(6, 345);\n");
    // Now it's an ordinary key again.
    cx.simulate_keystrokes("tab");
    assert_eq!(text(&document, cx), "one\ninvoke(6, 345);    \n");
}

#[gpui_kit::test]
fn an_import_comes_along_however_fast_it_is_taken(cx: &mut TestAppContext) {
    let world = world("one\n\n");
    start(cx);
    let (workspace, cx) = world.window(cx);
    let document = open(&world, &workspace, "a.rs", 2, cx);
    cx.simulate_input("imp");
    wait("the list", cx, |cx| listed(&document, cx) == ["imported"]);
    assert_eq!(heard(&world, "completionItem/resolve"), 0);
    // The answer can come before or after this is typed.
    cx.simulate_keystrokes("tab");
    cx.simulate_input("()");
    wait("the import", cx, |cx| {
        text(&document, cx) == "use it;\none\nimported()\n"
    });
    // The cursor is still where the typing goes on.
    cx.simulate_input(";");
    assert_eq!(text(&document, cx), "use it;\none\nimported();\n");

    // Slowly, it's all one step.
    cx.simulate_keystrokes("enter");
    cx.simulate_input("imp");
    wait("the list", cx, |cx| listed(&document, cx) == ["imported"]);
    cx.executor().advance_clock(Duration::from_millis(100));
    wait("what it's about", cx, |cx| {
        document.read_with(cx, |document, cx| {
            let menu = document.helper().unwrap().read(cx).menu();
            menu.is_some_and(|menu| menu.is_known())
        })
    });
    let (list, about) = (cx.debug_bounds("completions"), cx.debug_bounds("about"));
    assert!(!list.unwrap().intersects(&about.unwrap()));
    cx.simulate_keystrokes("tab");
    assert_eq!(
        text(&document, cx),
        "use it;\nuse it;\none\nimported();\nimported\n"
    );
}

#[gpui_kit::test]
fn errors_are_marked_listed_and_visited(cx: &mut TestAppContext) {
    let world = world("fine\né wrong\nodd\n");
    fs::write(world.root().join("b.rs"), "wrong\n").unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let marks = |document: &Entity<Document>, cx: &mut VisualTestContext| {
        document.read_with(cx, |document, cx| {
            let editor = document.editor().read(cx);
            let text = editor.text().to_string();
            let marks = editor.diagnostics().unwrap().iter();
            let marks = marks.map(|mark| (text[mark.range.clone()].to_owned(), mark.range.start));
            marks.collect::<Vec<_>>()
        })
    };
    let document = open(&world, &workspace, "a.rs", 1, cx);
    let place = |word: &str, at| (word.to_owned(), at);
    wait("the errors", cx, |cx| {
        marks(&document, cx) == [place("wrong", 8), place("odd", 14)]
    });
    // They stay where they belong while the server hasn't answered yet.
    cx.simulate_input("//");
    assert_eq!(marks(&document, cx), [place("wrong", 10), place("odd", 16)]);

    let wrong = |cx: &mut VisualTestContext| {
        document.read_with(cx, |document, cx| {
            let helper = document.helper().unwrap().read(cx);
            helper.problem_here(cx).map(|it| it.message.clone())
        })
    };
    assert_eq!(wrong(cx), None);
    cx.simulate_keystrokes("f8");
    assert_eq!(wrong(cx).as_deref(), Some("this is wrong"));
    let there = in_front(&workspace, cx);
    assert_eq!((there.2, there.3), (2, 3));
    cx.simulate_keystrokes("f8");
    assert_eq!(wrong(cx).as_deref(), Some("this is odd"));
    cx.simulate_keystrokes("f8");
    assert_eq!(wrong(cx).as_deref(), Some("this is wrong"));
    cx.simulate_keystrokes("shift-f8");
    assert_eq!(wrong(cx).as_deref(), Some("this is odd"));

    open(&world, &workspace, "b.rs", 1, cx);
    let count = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| workspace.servers().read(cx).count())
    };
    wait("both files", cx, |cx| count(cx) == (2, 1));
    cx.simulate_keystrokes("cmd-shift-m");
    cx.simulate_input("a.rs wrong");
    cx.simulate_keystrokes("enter");
    wait("the place", cx, |cx| {
        let there = in_front(&workspace, cx);
        (there.0.as_str(), there.2, there.3) == ("a.rs", 2, 3)
    });
    // A server without files has nothing more to say.
    cx.simulate_keystrokes("cmd-z ctrl-q ctrl-q");
    wait("no errors", cx, |cx| count(cx) == (0, 0));
}

#[gpui_kit::test]
fn goes_to_a_definition_and_back(cx: &mut TestAppContext) {
    let world = world("one\ntwo\n");
    fs::write(world.root().join("b.rs"), "one\n\u{1F600} é fn\n").unwrap();
    start(cx);
    let (workspace, cx) = world.window(cx);
    open(&world, &workspace, "a.rs", 2, cx);
    cx.simulate_keystrokes("f12");
    let place = |cx: &mut VisualTestContext| {
        let there = in_front(&workspace, cx);
        (there.0, there.2, there.3)
    };
    wait("the definition", cx, |cx| {
        place(cx) == ("b.rs".into(), 2, 5)
    });
    cx.simulate_keystrokes("ctrl--");
    wait("the way back", cx, |cx| place(cx) == ("a.rs".into(), 2, 1));
}

#[gpui_kit::test]
fn a_missing_server_is_mentioned_once(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let notes = |cx: &mut VisualTestContext| cx.update(|window, cx| window.notifications(cx).len());
    let path = world.root().join("a.rs");
    let look = |cx: &mut VisualTestContext| {
        let path = path.clone();
        cx.update(|window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open(path, Place::default(), window, cx).detach();
            });
        });
    };
    look(cx);
    wait("the hint", cx, |cx| notes(cx) == 1);
    let told = Settings::load(world.state.path()).told_missing;
    assert_eq!(told.into_iter().collect::<Vec<_>>(), ["rust-analyzer"]);

    // It's there now, and the open file gets it without being opened again.
    install(&world);
    workspace.read_with(cx, |workspace, cx| {
        workspace.servers().read(cx).manager().retry();
    });
    wait("the server", cx, |_| {
        heard(&world, "textDocument/didOpen") == 1
    });
    remove(&world.home.path().join("servers/rust-analyzer"));

    // Another day.
    let mut app = cx.cx.clone();
    let (second, cx) = world.window(&mut app);
    cx.update(|window, cx| {
        second.update(cx, |workspace, cx| {
            workspace
                .open(path.clone(), Place::default(), window, cx)
                .detach();
        });
    });
    wait("the bottom line", cx, |cx| {
        second.read_with(cx, |workspace, cx| {
            workspace.servers().read(cx).status(&path).is_some()
        })
    });
    assert_eq!(cx.update(|window, cx| window.notifications(cx).len()), 0);
}

fn remove(path: &Path) {
    fs::remove_file(path).unwrap();
}
