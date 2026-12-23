//! The # commands, from typing one to the change in the file.

// GPUI's test macro spells its names from here.
extern crate gpui_kit as gpui;

mod world;

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};

use gpui_kit::{Entity, TestAppContext, VisualTestContext};
use likhai::answer_view::AnswerView;
use likhai::boss::{ModelServers, Programs};
use likhai::code_pane::Place;
use likhai::document::Document;
use likhai::model_picker::ModelPicker;
use likhai::state::Settings;
use likhai::workspace::Workspace;
use serde_json::{Value, json};
use world::{World, start, wait};

const RUST: &str = "fn a() {\n    one();\n}\n\nfn b() {\n    two();\n}\n";

fn open(
    world: &World,
    workspace: &Entity<Workspace>,
    name: &str,
    text: &str,
    line: u32,
    cx: &mut VisualTestContext,
) -> Entity<Document> {
    let path = world.root().join(name);
    fs::write(&path, text).unwrap();
    let place = Place {
        line: Some(line),
        column: Some(1),
    };
    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open(path.clone(), place, window, cx).detach();
        });
    });
    wait("the file", cx, |cx| {
        workspace.read_with(cx, |workspace, cx| {
            let document = workspace.code().read(cx).active();
            document.is_some_and(|it| it.read(cx).path() == Some(&path))
        })
    });
    workspace.read_with(cx, |workspace, cx| {
        workspace.code().read(cx).active().unwrap().clone()
    })
}

fn text(document: &Entity<Document>, cx: &mut VisualTestContext) -> String {
    document.read_with(cx, |document, cx| {
        document.editor().read(cx).text().to_string()
    })
}

/// The commands in the menu, and the rows they would be about.
fn menu(
    document: &Entity<Document>,
    cx: &mut VisualTestContext,
) -> (Vec<&'static str>, Option<std::ops::Range<usize>>) {
    document.read_with(cx, |document, cx| {
        let line = document.command_line().read(cx);
        let names = line.names().iter().map(|name| name.word());
        (names.collect(), line.rows())
    })
}

fn answer(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<AnswerView> {
    workspace.read_with(cx, |workspace, _| {
        workspace.answer().expect("there is an answer").clone()
    })
}

fn picker(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<ModelPicker> {
    workspace.read_with(cx, |workspace, _| {
        workspace.model_picker().expect("it's open").clone()
    })
}

fn model(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> String {
    workspace.read_with(cx, |workspace, cx| {
        workspace.models().read(cx).model().id.clone()
    })
}

/// Waits until the answer is there, or what went wrong.
fn finished(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<String> {
    let view = answer(workspace, cx);
    wait("the answer", cx, |cx| {
        view.read_with(cx, |view, _| {
            let done = view.change().is_some() || view.problem().is_some();
            done || !view.is_asking()
        })
    });
    // The change is compared with the file beside the window.
    cx.run_until_parked();
    view.read_with(cx, |view, _| view.problem())
}

#[gpui_kit::test]
fn a_line_that_starts_with_a_hash_is_left_alone(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    for (name, lines) in [
        ("a.py", ["#explain why", "#fix", "# fix this", "#model: x"]),
        ("a.md", ["#explain", "# Fix", "#fix it", "## model"]),
        ("a.css", ["#fix", "#model .a", "#explain, b", "#f"]),
        ("a.c", ["#include <a.h>", "#if A", "#define fix", "#fix"]),
        ("a.sh", ["#!/bin/sh", "#fix", "#explain x", "#model"]),
    ] {
        let document = open(&world, &workspace, name, "", 1, cx);
        let mut expected = String::new();
        for line in lines {
            for letter in line.chars() {
                cx.simulate_input(&letter.to_string());
                cx.run_until_parked();
                assert_eq!(menu(&document, cx).0, [""; 0], "{name}: {line}");
            }
            cx.simulate_keystrokes("enter");
            expected += &format!("{line}\n");
        }
        // The kit may indent the next line, which is no business of this.
        let written = text(&document, cx);
        let written: Vec<_> = written.lines().map(str::trim).collect();
        let expected: Vec<_> = expected.lines().collect();
        assert_eq!(written[..expected.len()], expected[..], "{name}");
        assert!(workspace.read_with(cx, |workspace, _| workspace.answer().is_none()));

        // With the mark it is one, everywhere.
        cx.simulate_input("#explain!");
        wait("the menu", cx, |cx| menu(&document, cx).0 == ["explain"]);
        cx.simulate_keystrokes("escape");
        assert!(menu(&document, cx).0.is_empty());
    }
}

#[gpui_kit::test]
fn enter_only_runs_what_was_just_written(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let document = open(&world, &workspace, "b.rs", "one();\n#fix\n", 1, cx);
    let answered = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |workspace, _| workspace.answer().is_some())
    };

    // In front of other text it would take that along.
    cx.simulate_input("#fix ");
    cx.run_until_parked();
    assert!(menu(&document, cx).0.is_empty());
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&document, cx), "#fix \none();\n#fix\n");
    // It was there already.
    cx.simulate_keystrokes("down end enter");
    assert_eq!(text(&document, cx), "#fix \none();\n#fix\n\n");
    // Escape says it's no command.
    cx.simulate_input("#explain");
    wait("the menu", cx, |cx| !menu(&document, cx).0.is_empty());
    cx.simulate_keystrokes("escape enter");
    assert_eq!(text(&document, cx), "#fix \none();\n#fix\n#explain\n\n");
    assert!(!answered(cx));
}

#[gpui_kit::test]
fn explains_beside_the_code_and_leaves_the_file_alone(cx: &mut TestAppContext) {
    let world = World::new();
    world.answer(&["It calls ", "**two**."]);
    start(cx);
    let (workspace, cx) = world.window(cx);
    let document = open(&world, &workspace, "b.rs", RUST, 4, cx);

    // Rust has no lines that start like this, so the menu opens early.
    cx.simulate_input("#");
    cx.run_until_parked();
    assert!(menu(&document, cx).0.is_empty());
    cx.simulate_input("e");
    wait("the menu", cx, |cx| {
        menu(&document, cx) == (vec!["explain"], Some(3..6))
    });
    cx.simulate_keystrokes("tab");
    cx.simulate_input("in short");
    assert_eq!(
        text(&document, cx).lines().nth(3),
        Some("#explain in short")
    );
    cx.simulate_keystrokes("enter");

    // The line is gone, and nothing else changed.
    let without = RUST.replace("\n\n", "\n");
    assert_eq!(text(&document, cx), without);
    assert_eq!(finished(&workspace, cx), None);
    let view = answer(&workspace, cx);
    view.read_with(cx, |view, _| assert_eq!(view.wrote(), "It calls **two**."));
    let question = world.question();
    assert!(question.contains("The selected code:\n```\nfn b() {\n    two();\n}\n```"));
    assert!(question.contains("What the user asks:\nin short"));
    assert!(question.contains("File: b.rs"));

    // Escape brings the chat back and the keyboard to the code.
    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(cx, |workspace, _| workspace.answer().is_none()));
    cx.simulate_input("x");
    assert_eq!(text(&document, cx).lines().nth(3), Some("xfn b() {"));
}

#[gpui_kit::test]
fn a_fix_waits_for_a_yes(cx: &mut TestAppContext) {
    let world = World::new();
    world.answer(&["```rust\nfn b() {\n", "    three();\n    two();\n}\n```\n"]);
    start(cx);
    let (workspace, cx) = world.window(cx);
    let document = open(&world, &workspace, "b.rs", RUST, 5, cx);
    let path = world.root().join("b.rs");

    cx.simulate_keystrokes("cmd-shift-e");
    assert_eq!(finished(&workspace, cx), None);
    wait("the change", cx, |cx| {
        answer(&workspace, cx).read_with(cx, |view, _| view.change().is_some())
    });
    // It's only shown.
    assert_eq!(text(&document, cx), RUST);
    assert_eq!(fs::read_to_string(&path).unwrap(), RUST);

    // Leaving it is one key, and so is making it.
    cx.simulate_keystrokes("escape");
    assert_eq!(text(&document, cx), RUST);
    cx.simulate_keystrokes("cmd-shift-e");
    wait("the change again", cx, |cx| {
        answer(&workspace, cx).read_with(cx, |view, _| view.change().is_some())
    });
    // The file may change around the code meanwhile.
    cx.update(|window, cx| {
        document.update(cx, |document, cx| {
            document.put(&format!("// new\n{RUST}"), window, cx);
        });
    });
    cx.simulate_keystrokes("enter");
    let fixed = "// new\nfn a() {\n    one();\n}\n\nfn b() {\n    three();\n    two();\n}\n";
    assert_eq!(text(&document, cx), fixed);
    assert_eq!(fs::read_to_string(&path).unwrap(), RUST);
    assert!(workspace.read_with(cx, |workspace, _| workspace.answer().is_none()));
    // One step takes it back.
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(text(&document, cx), format!("// new\n{RUST}"));
}

#[gpui_kit::test]
fn a_fix_never_goes_over_code_that_changed_since(cx: &mut TestAppContext) {
    let world = World::new();
    world.answer(&["```\nfn b() {\n    three();\n}\n```"]);
    start(cx);
    let (workspace, cx) = world.window(cx);
    let document = open(&world, &workspace, "b.rs", RUST, 5, cx);
    cx.simulate_keystrokes("cmd-shift-e");
    wait("the change", cx, |cx| {
        answer(&workspace, cx).read_with(cx, |view, _| view.change().is_some())
    });
    let mine = RUST.replace("two", "mine");
    cx.update(|window, cx| {
        document.update(cx, |document, cx| document.put(&mine, window, cx));
    });
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&document, cx), mine);
    let problem = finished(&workspace, cx).unwrap();
    assert!(problem.contains("changed since"), "{problem}");

    // An answer without code in it changes nothing either.
    world.answer(&["I would rather not."]);
    cx.simulate_keystrokes("escape cmd-shift-e");
    let problem = finished(&workspace, cx).unwrap();
    assert!(problem.contains("no code"), "{problem}");
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&document, cx), mine);
}

#[gpui_kit::test]
fn a_command_next_to_a_selection_is_about_that(cx: &mut TestAppContext) {
    let world = World::new();
    start(cx);
    let (workspace, cx) = world.window(cx);
    let lines = "one();\ntwo();\nthree();\n\nfour();\n";
    let document = open(&world, &workspace, "b.rs", lines, 1, cx);
    let select = |range: std::ops::Range<usize>, cx: &mut VisualTestContext| {
        document.update(cx, |document, cx| {
            document.editor().clone().update(cx, |editor, cx| {
                editor.set_selected_range(range, cx);
                cx.notify();
            });
        });
        cx.run_until_parked();
    };
    // The first two lines, and the command under them.
    select(0..13, cx);
    select(13..13, cx);
    cx.simulate_keystrokes("enter");
    cx.simulate_input("#fix");
    wait("the menu", cx, |cx| {
        menu(&document, cx) == (vec!["fix"], Some(0..2))
    });
    cx.simulate_keystrokes("escape cmd-z cmd-z cmd-z cmd-z cmd-z");

    // From further away it goes by what's under it again.
    select(0..13, cx);
    let end = text(&document, cx).find("\n\nfour").unwrap() + 1;
    select(end..end, cx);
    cx.simulate_input("#fix");
    wait("the menu", cx, |cx| !menu(&document, cx).0.is_empty());
    assert_eq!(menu(&document, cx).1, Some(3..4));
}

/// Stands in for OpenRouter and for a server on this Mac. The model called
/// `busy` has too much to do.
fn serve() -> (String, Receiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tell, asked) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let tell = tell.clone();
            std::thread::spawn(move || {
                let mut stream = stream.unwrap();
                let (head, body) = read_request(&stream);
                let reply = reply(&head, &body);
                // Nobody listens to the last ones when a test is over.
                let _ = tell.send((head, body));
                let _ = stream.write_all(reply.as_bytes());
            });
        }
    });
    (address, asked)
}

fn read_request(stream: &TcpStream) -> (String, Value) {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head).unwrap() == 0 {
            break;
        }
    }
    let length = head.lines().find_map(|line| {
        line.to_lowercase()
            .strip_prefix("content-length: ")?
            .parse()
            .ok()
    });
    let mut body = vec![0; length.unwrap_or(0)];
    reader.read_exact(&mut body).unwrap();
    (head, serde_json::from_slice(&body).unwrap_or_default())
}

fn reply(head: &str, body: &Value) -> String {
    let page = |status: &str, body: String| {
        let length = body.len();
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}")
    };
    if head.starts_with("GET") {
        let price = |amount: &str| json!({ "prompt": amount, "completion": amount });
        let models = json!({ "data": [
            { "id": "big", "name": "Big", "pricing": price("0.000002") },
            { "id": "busy", "name": "Busy", "pricing": price("0") },
            { "id": "small", "name": "Small", "pricing": price("0") },
        ]});
        return page("200 OK", models.to_string());
    }
    if body["model"] == "busy" {
        return page("429 Too Many Requests", "{}".into());
    }
    let piece =
        json!({ "choices": [{ "delta": { "content": format!("{} here", body["model"]) } }] });
    page("200 OK", format!("data: {piece}\n\ndata: [DONE]\n\n"))
}

fn with_servers(world: &World, address: &str) -> Programs {
    Programs {
        models: ModelServers::At {
            openrouter: address.into(),
            // Nobody is there.
            local: "http://127.0.0.1:1/v1".into(),
        },
        ..world.programs()
    }
}

#[gpui_kit::test]
fn a_model_is_chosen_with_its_price_in_sight(cx: &mut TestAppContext) {
    let world = World::new();
    let (address, asked) = serve();
    start(cx);
    let (workspace, cx) = world.window_with(with_servers(&world, &address), cx);
    let document = open(&world, &workspace, "b.rs", RUST, 5, cx);
    assert_eq!(model(&workspace, cx), "sonnet");

    // By name, without a list.
    cx.simulate_keystrokes("up");
    cx.simulate_input("#model haiku");
    wait("the menu", cx, |cx| menu(&document, cx).0 == ["model"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(model(&workspace, cx), "haiku");
    assert!(!text(&document, cx).contains('#'));

    cx.simulate_keystrokes("cmd-alt-m");
    let list = picker(&workspace, cx);
    wait("the lists", cx, |cx| {
        list.read_with(cx, |list, _| list.names().len()) == 8
    });
    let names = list.read_with(cx, |list, _| list.names());
    assert_eq!(names[2], "Claude Haiku: part of your Claude plan");
    assert!(
        names[3].starts_with("No local server is running"),
        "{names:?}"
    );
    assert_eq!(
        names[4..],
        [
            "key",
            "Busy: free",
            "Small: free",
            "Big: $2.00 in and $2.00 out per million tokens"
        ]
    );

    // A free one needs a key, which goes to nobody but OpenRouter.
    cx.simulate_input("small");
    assert_eq!(list.read_with(cx, |list, _| list.names()), ["Small: free"]);
    cx.simulate_keystrokes("enter");
    assert!(list.read_with(cx, |list, _| list.wants_key()));
    cx.simulate_input("sk-or-1");
    cx.simulate_keystrokes("enter");
    wait("the model", cx, |cx| model(&workspace, cx) == "small");
    assert!(workspace.read_with(cx, |workspace, _| workspace.model_picker().is_none()));
    let saved = Settings::load(world.state.path());
    assert_eq!(saved.model.unwrap().id, "small");
    let files = fs::read_to_string(world.state.path().join("settings.json")).unwrap();
    assert!(!files.contains("sk-or"));

    while asked.try_recv().is_ok() {}
    cx.simulate_keystrokes("cmd-e");
    assert_eq!(finished(&workspace, cx), None);
    let wrote = answer(&workspace, cx).read_with(cx, |view, _| view.wrote().to_owned());
    assert_eq!(wrote, "\"small\" here");
    let (head, body) = asked.recv().unwrap();
    assert!(
        head.to_lowercase()
            .contains("authorization: bearer sk-or-1")
    );
    assert_eq!(body["provider"]["max_price"]["completion"], 0);

    // One that costs money waits for a yes that Enter alone can't give.
    cx.simulate_keystrokes("cmd-alt-m");
    let list = picker(&workspace, cx);
    cx.simulate_input("big");
    wait("the paid one", cx, |cx| {
        list.read_with(cx, |list, _| list.names().len()) == 1
    });
    cx.simulate_keystrokes("enter enter");
    let price = list.read_with(cx, |list, _| list.price());
    assert!(price.unwrap().contains("Big costs money: $2.00"));
    assert_eq!(model(&workspace, cx), "small");
    cx.simulate_keystrokes("cmd-enter");
    assert_eq!(model(&workspace, cx), "big");
    // And it's asked again after a restart.
    assert_eq!(Settings::load(world.state.path()).model, None);
}

#[gpui_kit::test]
fn a_model_that_fails_says_why_and_offers_another(cx: &mut TestAppContext) {
    let world = World::new();
    let (address, _asked) = serve();
    start(cx);
    let (workspace, cx) = world.window_with(with_servers(&world, &address), cx);
    let document = open(&world, &workspace, "b.rs", RUST, 5, cx);
    let choose = |name: &str, cx: &mut VisualTestContext| {
        cx.simulate_keystrokes("cmd-alt-m");
        cx.simulate_input(name);
        let list = picker(&workspace, cx);
        wait("the model", cx, |cx| {
            list.read_with(cx, |list, _| list.names().len()) == 1
        });
        cx.simulate_keystrokes("enter");
        if list.read_with(cx, |list, _| list.wants_key()) {
            cx.simulate_input("sk-or-1");
            cx.simulate_keystrokes("enter");
        }
        wait("the choice", cx, |cx| model(&workspace, cx) == name);
    };
    choose("busy", cx);
    cx.simulate_keystrokes("cmd-shift-e");
    let problem = finished(&workspace, cx).unwrap();
    assert_eq!(
        problem,
        "OpenRouter has had too many questions for now. Try again later."
    );
    assert_eq!(text(&document, cx), RUST);
    // The next free one takes over with a click.
    let button = cx.debug_bounds("next model").expect("another is offered");
    cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
    assert_eq!(model(&workspace, cx), "small");
    let problem = finished(&workspace, cx).unwrap();
    assert!(problem.contains("no code"), "{problem}");

    // Claude stopping in the middle changes nothing.
    cx.simulate_keystrokes("escape");
    choose("haiku", cx);
    let half = json!({ "type": "stream_event", "event": { "delta":
        { "type": "text_delta", "text": "```\nfn b() {" } } });
    fs::write(world.home.path().join("log.answer"), format!("{half}\n")).unwrap();
    cx.simulate_keystrokes("cmd-shift-e");
    let problem = finished(&workspace, cx).unwrap();
    assert!(problem.contains("cut off"), "{problem}");
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&document, cx), RUST);
}
