//! Types into a very large file and measures every key.
//!
//! `cargo run --release -p likhai --example editor_speed -- [lines] [keys]`
//!
//! Each key goes through the window the way a real one does. The time covers
//! handling it and laying out and painting the finished frame; waiting for the
//! screen's next refresh isn't part of it. A plain string gets the same edits,
//! and both have to end up the same.

use std::time::{Duration, Instant};

use gpui_kit::component::input::{EditorState, Position};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use likhai::document::Document;
use likhai_files::save;

#[path = "../tests/model/mod.rs"]
mod model;

use model::{Model, Random};

struct Bench {
    document: Entity<Document>,
}

impl Render for Bench {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context("Workspace")
            .size_full()
            .child(self.document.clone())
    }
}

fn source(lines: usize) -> String {
    let mut text = String::new();
    let mut n = 0;
    while n < lines {
        text.push_str(&format!(
            "/// Adds the parts of item {n}.\npub fn item_{n}(left: u64, right: u64) -> u64 {{\n    let total = left.wrapping_add(right) * {n};\n    let name = \"item {n}\";\n    total + name.len() as u64\n}}\n\n"
        ));
        n += 7;
    }
    text
}

fn memory_mb() -> f64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("/usr/bin/footprint")
        .args(["-p", &pid, "-f", "bytes"])
        .output();
    let text = out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    text.lines()
        .find_map(|l| {
            let (_, rest) = l.split_once("Footprint: ")?;
            rest.split_whitespace().next()?.parse::<f64>().ok()
        })
        .map_or(f64::NAN, |b| b / 1e6)
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let index = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len()) - 1;
    sorted[index].as_secs_f64() * 1e3
}

fn press(key: &str, window: &mut Window, cx: &mut App) -> Duration {
    let Ok(keystroke) = Keystroke::parse_with_os(key, OperatingSystem::Mac) else {
        unreachable!("{key} is not a key")
    };
    let begun = Instant::now();
    window.dispatch_keystroke(keystroke, cx);
    window.draw(cx).clear(cx);
    begun.elapsed()
}

async fn run(
    lines: usize,
    keys: usize,
    window: AnyWindowHandle,
    editor: Entity<EditorState>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let text = source(lines);
    println!(
        "{} lines, {:.1} MB",
        text.lines().count(),
        text.len() as f64 / 1e6
    );
    window.update(cx, |_, window, cx| {
        editor.update(cx, |e, cx| e.focus(window, cx));
        window.draw(cx).clear(cx);
    })?;
    // Let the first parse finish.
    cx.background_executor().timer(Duration::from_secs(3)).await;

    let mut model = Model { text, cursor: 0 };
    let mut random = Random(0x5eed);
    let mut times: Vec<(Duration, &'static str)> = Vec::with_capacity(keys);
    let letters = "abcdefghijklmnopqrstuvwxyz_ ";
    while times.len() < keys {
        // Somewhere else in the file every 40 keys, as when jumping around.
        if times.len().is_multiple_of(40) {
            let line = random.below(lines);
            window.update(cx, |_, window, cx| {
                editor.update(cx, |e, cx| {
                    e.set_cursor_position(
                        Position {
                            line: u32::try_from(line).unwrap_or(0),
                            character: 0,
                        },
                        window,
                        cx,
                    );
                });
                window.draw(cx).clear(cx);
            })?;
            model.cursor = model
                .text
                .match_indices('\n')
                .nth(line.wrapping_sub(1))
                .map_or(0, |(i, _)| i + 1);
        }
        let (key, kind): (String, &'static str) = match random.below(20) {
            0 | 1 => {
                model.enter();
                ("enter".into(), "enter")
            }
            2 | 3 if model.cursor > model.line_start() => {
                // Spaces before the text go a tab stop at a time, so only
                // take back what was typed after something.
                let before = &model.text[model.line_start()..model.cursor];
                if before.trim().is_empty() {
                    continue;
                }
                model.cursor -= 1;
                model.text.remove(model.cursor);
                ("backspace".into(), "backspace")
            }
            4 => {
                model.cursor = model.line_end();
                ("end".into(), "end")
            }
            5 => {
                // Pastes what the setup put on the clipboard.
                model.insert(PASTED);
                ("ctrl-v".into(), "paste")
            }
            6 if model.cursor > model.line_start() => {
                model.cursor -= 1;
                ("left".into(), "left")
            }
            _ => {
                let c = letters
                    .chars()
                    .nth(random.below(letters.len()))
                    .unwrap_or('x');
                model.insert(&c.to_string());
                (
                    if c == ' ' {
                        "space".into()
                    } else {
                        c.to_string()
                    },
                    "letter",
                )
            }
        };
        let took = window.update(cx, |_, window, cx| press(&key, window, cx))?;
        times.push((took, kind));
        if times.len().is_multiple_of(20) {
            // Room for the background parse, as between real keys.
            cx.background_executor()
                .timer(Duration::from_millis(30))
                .await;
        }
    }
    let typed = window.update(cx, |_, _, cx| editor.read(cx).value().to_string())?;
    let same = typed == model.text;
    if !same {
        let at = typed
            .bytes()
            .zip(model.text.bytes())
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        let around = |s: &str| {
            let from = s.floor_char_boundary(at.saturating_sub(60));
            s[from..s.ceil_char_boundary((at + 60).min(s.len()))].to_owned()
        };
        println!(
            "differs at byte {at}\n got: {:?}\nwant: {:?}",
            around(&typed),
            around(&model.text)
        );
    }
    let mut undone = 0;
    let original = source(lines);
    while window.update(cx, |_, _, cx| *editor.read(cx).text() != original)? && undone < keys * 3 {
        window.update(cx, |_, window, cx| press("ctrl-z", window, cx))?;
        undone += 1;
    }
    let back = window.update(cx, |_, _, cx| *editor.read(cx).text() == original)?;
    let mut all: Vec<Duration> = times.iter().map(|t| t.0).collect();
    all.sort_unstable();
    println!(
        "{} keys: median {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, worst {:.2} ms",
        all.len(),
        percentile(&all, 0.5),
        percentile(&all, 0.95),
        percentile(&all, 0.99),
        percentile(&all, 1.0)
    );
    for kind in ["letter", "enter", "backspace", "paste", "left", "end"] {
        let mut some: Vec<Duration> = times.iter().filter(|t| t.1 == kind).map(|t| t.0).collect();
        some.sort_unstable();
        if !some.is_empty() {
            println!(
                "  {kind:9} {:4}  median {:.2}  worst {:.2}",
                some.len(),
                percentile(&some, 0.5),
                percentile(&some, 1.0)
            );
        }
    }
    drop((all, times, original, typed, model));
    println!(
        "text matches: {same}, {undone} undos give back the original: {back}, memory {:.0} MB",
        memory_mb()
    );
    Ok(same && back)
}

const PASTED: &str = "pasted_text";

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<usize>());
    let lines = args.next().and_then(Result::ok).unwrap_or(200_000);
    let keys = args.next().and_then(Result::ok).unwrap_or(1_000);
    let path = std::env::temp_dir().join(format!("likhai-{}.rs", std::process::id()));
    let file = std::fs::write(&path, source(lines))
        .map_err(anyhow::Error::from)
        .and_then(|()| save::load(&path));
    let file = match file {
        Ok(file) => file,
        Err(error) => {
            eprintln!("{error:#}");
            std::process::exit(2);
        }
    };
    let _ = std::fs::remove_file(&path);
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            likhai::keymap::bind(cx);
            likhai::syntax::install(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            let options = WindowOptions {
                focus: false,
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(60.), px(60.)),
                    size(px(1200.), px(800.)),
                ))),
                ..Default::default()
            };
            let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                let document = cx.new(|cx| Document::open(path, file, window, cx));
                cx.new(|_| Bench { document })
            });
            cx.spawn(async move |cx| {
                let result = async {
                    let (window, view) = opened.await?;
                    let editor = cx.update(|cx| view.read(cx).document.read(cx).editor().clone());
                    // The person's clipboard comes back afterwards.
                    let clipboard = cx.update(|cx| {
                        let old = cx.read_from_clipboard();
                        cx.write_to_clipboard(ClipboardItem::new_string(PASTED.into()));
                        old
                    });
                    let result = run(lines, keys, window, editor, cx).await;
                    if let Some(old) = clipboard {
                        cx.update(|cx| cx.write_to_clipboard(old));
                    }
                    result
                }
                .await;
                match result {
                    Ok(true) => cx.update(|cx| cx.quit()),
                    Ok(false) => std::process::exit(1),
                    Err(error) => {
                        eprintln!("{error:#}");
                        std::process::exit(2);
                    }
                }
            })
            .detach();
        });
}
