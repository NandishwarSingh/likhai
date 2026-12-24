//! Real programs in real terminals.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use likhai_term::{
    Colors, Event, KeyPress, Link, Mods, Mouse, MouseAction, MouseButton, Options, Rgb, Session,
    Size,
};

const PATIENCE: Duration = Duration::from_secs(20);

fn colors() -> Colors {
    let mut named = [Rgb::default(); 16];
    for (i, color) in named.iter_mut().enumerate() {
        *color = Rgb(200, 10, u8::try_from(i).unwrap());
    }
    Colors {
        foreground: Rgb(220, 220, 220),
        background: Rgb(20, 20, 20),
        cursor: Rgb(255, 255, 255),
        named,
        dark: true,
    }
}

const fn size(columns: u16, rows: u16) -> Size {
    Size {
        columns,
        rows,
        cell_width: 8.5,
        cell_height: 17.0,
    }
}

struct Terminal {
    session: Session,
    events: Receiver<Event>,
    seen: Vec<Event>,
}

impl Terminal {
    fn run(command: &[&str]) -> Self {
        Self::sized(command, size(80, 24))
    }

    fn shell(script: &str) -> Self {
        Self::run(&["/bin/sh", "-c", script])
    }

    fn sized(command: &[&str], size: Size) -> Self {
        let (sender, events) = channel();
        let options = Options {
            command: Some(command.iter().map(OsString::from).collect()),
            folder: PathBuf::from("/"),
            env: vec![("PS1".into(), "ready> ".into())],
            size,
            colors: colors(),
        };
        let session = Session::start(options, move |event| {
            let _ = sender.send(event);
        })
        .unwrap();
        Self {
            session,
            events,
            seen: Vec::new(),
        }
    }

    fn text(&self) -> String {
        self.session.frame().text()
    }

    #[track_caller]
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let begun = Instant::now();
        while !done(self) {
            assert!(
                begun.elapsed() < PATIENCE,
                "never {what}. The screen:\n{}",
                self.text()
            );
            if let Ok(event) = self.events.recv_timeout(Duration::from_millis(50)) {
                self.seen.push(event);
            }
        }
    }

    #[track_caller]
    fn shows(&mut self, text: &str) {
        self.until(&format!("showed {text:?}"), |t| t.text().contains(text));
    }

    #[track_caller]
    fn copied(&mut self) -> String {
        self.session.copy();
        self.until("copied", |t| {
            t.seen.iter().any(|event| matches!(event, Event::Copy(_)))
        });
        let at = self
            .seen
            .iter()
            .position(|event| matches!(event, Event::Copy(_)))
            .unwrap();
        let Event::Copy(text) = self.seen.remove(at) else {
            unreachable!()
        };
        text
    }

    fn key(&self, key: &str) {
        let text = (key.chars().count() == 1).then(|| key.to_string());
        self.session.key(KeyPress {
            key: key.into(),
            text,
            ..Default::default()
        });
    }

    fn ctrl(&self, key: &str) {
        self.session.key(KeyPress {
            key: key.into(),
            mods: Mods {
                ctrl: true,
                ..Default::default()
            },
            ..Default::default()
        });
    }

    fn mouse(&self, action: MouseAction, column: u16, row: u16) {
        // A drag takes in the letter once it's past its middle.
        let within = if matches!(action, MouseAction::Press(_)) {
            2.0
        } else {
            7.0
        };
        self.session.mouse(Mouse {
            action,
            x: f32::from(column) * 8.5 + within,
            y: f32::from(row) * 17.0 + 8.0,
            mods: Mods::default(),
        });
    }
}

const LEFT: MouseButton = MouseButton::Left;

#[test]
fn shows_output_with_its_colors_and_ends() {
    let mut t = Terminal::shell(
        r"printf 'plain \033[1;31mred\033[0m \033[7mswapped\033[0m 漢 end'; exit 3",
    );
    t.until("ended", |t| {
        t.seen.contains(&Event::Ended { code: Some(3) })
    });
    let frame = t.session.frame();
    assert!(
        t.text().starts_with("plain red swapped 漢  end"),
        "{}",
        t.text()
    );
    let line = &frame.lines[0];
    let red = line.runs.iter().find(|run| run.text == "red").unwrap();
    assert!(red.style.bold);
    assert_eq!(red.style.color, Rgb(200, 10, 1));
    assert_eq!(line.fills, [(10..17, Rgb(220, 220, 220))]);
    let wide = line.runs.iter().find(|run| run.text == "漢").unwrap();
    assert_eq!((wide.column, wide.columns), (18, 2));
    assert_eq!(t.seen.last(), Some(&Event::Ended { code: Some(3) }));
}

#[test]
fn the_program_hears_about_a_new_size() {
    let mut t = Terminal::shell("trap 'stty size' WINCH; stty size; while :; do sleep 0.05; done");
    t.shows("24 80");
    t.session.resize(size(100, 30));
    t.shows("30 100");
    assert_eq!(t.session.frame().columns, 100);
}

#[test]
fn long_lines_wrap_again_at_another_width() {
    let mut t = Terminal::sized(
        &[
            "/bin/sh",
            "-c",
            "printf 'abcdefghijklmnopqrstuvwxyz\\n'; exec cat",
        ],
        size(10, 6),
    );
    t.shows("abcdefghij\nklmnopqrst\nuvwxyz\n");
    t.session.resize(size(40, 6));
    t.shows("abcdefghijklmnopqrstuvwxyz\n");
}

#[test]
fn old_rows_can_be_scrolled_back_to() {
    let mut t =
        Terminal::shell("i=1; while [ $i -le 500 ]; do echo line $i; i=$((i+1)); done; exec cat");
    t.shows("line 500");
    assert!(t.session.frame().scroll.at_bottom());
    t.session.scroll_to(0);
    t.shows("line 1\nline 2\n");
    assert!(!t.session.frame().scroll.at_bottom());
    t.session.scroll_by(10);
    t.shows("line 11\n");
    // Typing goes back to where the program is.
    t.key("x");
    t.shows("line 500\nx");
}

#[test]
fn two_hundred_lines_paste_whole_and_run_nothing() {
    let lines: Vec<String> = (0..200)
        .map(|i| format!("{i:03} {}", "x".repeat(43)))
        .collect();
    let text = lines.join("\n");
    let expected = format!("\x1b[200~{text}\x1b[201~");
    let folder = tempfile();
    let file = folder.join("pasted");
    // The program turns on bracketed paste, as shells and editors do.
    let script = format!(
        "stty raw -echo; printf '\\033[?2004hready'; dd bs=1 count={1} 2>/dev/null > {0}.part; mv {0}.part {0}; exec cat",
        file.display(),
        expected.len()
    );
    let mut t = Terminal::shell(&script);
    t.shows("ready");
    t.session.paste(text, false);
    t.until("pasted", |_| file.exists());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_paste_that_would_run_asks_first() {
    let mut t = Terminal::shell("exec cat");
    t.session.paste("echo hi\n", false);
    t.until("asked", |t| {
        t.seen.contains(&Event::UnsafePaste("echo hi\n".into()))
    });
    assert!(!t.text().contains("echo hi"));
    t.session.paste("echo hi\n", true);
    t.shows("echo hi\necho hi");
}

#[test]
fn a_paste_cant_get_out_of_its_marks() {
    // Between the marks nothing runs, so the text must not hold the last one.
    let mut t = Terminal::shell("stty raw -echo; printf '\\033[?2004hready '; exec cat -v");
    t.shows("ready");
    t.session.paste("a\x1b[201~\rrm -rf x\r", false);
    t.until("pasted", |t| t.text().matches("201~").count() >= 2);
    assert_eq!(t.text().matches("^[[201~").count(), 1, "{}", t.text());
    assert!(t.text().trim_end().ends_with("^[[201~"), "{}", t.text());
}

#[test]
fn output_can_neither_read_the_clipboard_nor_type() {
    // What a terminal answers arrives as if it was typed. So it may tell its
    // size, but never give back text that the output chose or the clipboard.
    let script = r"stty raw -echo
printf '\033]2;rm -rf x\007\033]1;rm -rf x\007'
printf '\033[21t\033[20t'
printf '\033]52;c;?\007\033]52;p;?\033\\'
printf '\033]2;?\007\005\033P$qrm -rf x\033\\\033P+q524d\033\\'
printf '\033[18t'
exec cat -v";
    let mut t = Terminal::shell(script);
    t.shows("^[[8;24;80t");
    std::thread::sleep(Duration::from_millis(200));
    let text = t.text();
    assert!(!text.contains("rm -rf"), "{text}");
    assert!(!text.contains("]52"), "{text}");
    assert!(!t.seen.iter().any(|event| matches!(event, Event::Copy(_))));
}

#[test]
fn control_c_stops_the_program_in_front() {
    let mut t = Terminal::run(&["/bin/sh", "-i"]);
    t.shows("ready>");
    assert_eq!(t.session.running(), None);
    t.session.text("cd /usr/bin\r");
    t.until("changed folder", |t| {
        t.session.folder().as_deref() == Some(std::path::Path::new("/usr/bin"))
    });
    t.session.text("sleep 100\r");
    t.until("ran sleep", |t| {
        t.session.running().as_deref() == Some("sleep")
    });
    t.ctrl("c");
    t.until("stopped sleep", |t| t.session.running().is_none());
    t.session.text("echo sti''ll here\r");
    t.shows("still here");
}

#[test]
fn keys_arrive_as_programs_expect() {
    let cases: &[(&str, Option<&str>, Mods, &str)] = &[
        ("a", Some("a"), Mods::default(), "a"),
        (
            "a",
            Some("A"),
            Mods {
                shift: true,
                ..NONE
            },
            "A",
        ),
        (
            "1",
            Some("!"),
            Mods {
                shift: true,
                ..NONE
            },
            "!",
        ),
        ("enter", None, Mods::default(), "\r"),
        (
            "tab",
            None,
            Mods {
                shift: true,
                ..NONE
            },
            "\x1b[Z",
        ),
        ("backspace", None, Mods::default(), "\x7f"),
        ("escape", None, Mods::default(), "\x1b"),
        ("up", None, Mods::default(), "\x1b[A"),
        ("left", None, Mods { ctrl: true, ..NONE }, "\x1b[1;5D"),
        ("f5", None, Mods::default(), "\x1b[15~"),
        ("delete", None, Mods::default(), "\x1b[3~"),
        ("c", None, Mods { ctrl: true, ..NONE }, "\x03"),
        ("space", None, Mods { ctrl: true, ..NONE }, "\0"),
        // Option with a letter is Alt, but Option can also type a sign.
        ("b", Some("∫"), Mods { alt: true, ..NONE }, "\x1bb"),
        ("3", Some("#"), Mods { alt: true, ..NONE }, "#"),
    ];
    let expected: String = cases.iter().map(|case| case.3).collect();
    let folder = tempfile();
    let file = folder.join("keys");
    let script = format!(
        "stty raw -echo; printf ready; dd bs=1 count={1} 2>/dev/null > {0}.part; mv {0}.part {0}; exec cat",
        file.display(),
        expected.len()
    );
    let mut t = Terminal::shell(&script);
    t.shows("ready");
    for (key, text, mods, _) in cases {
        t.session.key(KeyPress {
            key: (*key).into(),
            text: text.map(Into::into),
            mods: *mods,
            repeat: false,
        });
    }
    t.until("typed", |_| file.exists());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
    std::fs::remove_dir_all(folder).unwrap();
}

const NONE: Mods = Mods {
    shift: false,
    alt: false,
    ctrl: false,
    cmd: false,
};

#[test]
fn the_mouse_selects_letters_words_and_lines() {
    let mut t = Terminal::shell("printf 'first line here\\nsecond line\\n'; exec cat");
    t.shows("second line");
    t.mouse(MouseAction::Press(LEFT), 0, 0);
    t.mouse(MouseAction::Move(Some(LEFT)), 6, 0);
    t.mouse(MouseAction::Move(Some(LEFT)), 5, 1);
    t.mouse(MouseAction::Release(LEFT), 5, 1);
    assert_eq!(t.copied(), "first line here\nsecond");
    std::thread::sleep(Duration::from_millis(600));
    for _ in 0..2 {
        t.mouse(MouseAction::Press(LEFT), 7, 0);
        t.mouse(MouseAction::Release(LEFT), 7, 0);
    }
    assert_eq!(t.copied(), "line");
    t.mouse(MouseAction::Press(LEFT), 7, 0);
    t.mouse(MouseAction::Release(LEFT), 7, 0);
    assert_eq!(t.copied(), "first line here");
}

#[test]
fn a_program_that_wants_the_mouse_gets_it() {
    let mut t =
        Terminal::shell("stty raw -echo; printf '\\033[?1000h\\033[?1006hready'; exec cat -v");
    t.shows("ready");
    t.until("took the mouse", |t| t.session.frame().takes_mouse);
    t.mouse(MouseAction::Press(LEFT), 9, 4);
    t.mouse(MouseAction::Release(LEFT), 9, 4);
    t.mouse(MouseAction::Wheel(1.0), 2, 2);
    t.shows("^[[<0;10;5M^[[<0;10;5m^[[<64;3;3M");
    // Shift takes it back to select.
    let shift = Mods {
        shift: true,
        ..NONE
    };
    for (action, x) in [
        (MouseAction::Press(LEFT), 1.0),
        (MouseAction::Move(Some(LEFT)), 8.5 * 5.0 - 1.0),
        (MouseAction::Release(LEFT), 8.5 * 5.0 - 1.0),
    ] {
        t.session.mouse(Mouse {
            action,
            x,
            y: 8.0,
            mods: shift,
        });
    }
    assert_eq!(t.copied(), "ready");
}

#[test]
fn a_flood_of_output_doesnt_hold_up_the_window() {
    let mut t = Terminal::shell("exec yes 'a line that repeats for as long as anyone lets it'");
    t.shows("a line that repeats");
    let mut longest = Duration::ZERO;
    let begun = Instant::now();
    let mut frames = 0;
    while begun.elapsed() < Duration::from_secs(1) {
        let asked = Instant::now();
        let _ = t.session.frame();
        longest = longest.max(asked.elapsed());
        if t.events.try_recv().is_ok() {
            frames += 1;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(longest < Duration::from_millis(50), "{longest:?}");
    assert!((10..=150).contains(&frames), "{frames} frames in a second");
    t.ctrl("c");
    t.until("stopped", |t| {
        t.seen
            .iter()
            .any(|event| matches!(event, Event::Ended { .. }))
    });
}

#[test]
fn a_frame_isnt_shown_half_drawn() {
    let mut t = Terminal::shell(
        "printf 'before\\033[?2026h\\033[2J\\033[Hhalf'; sleep 0.05; printf ' whole\\033[?2026l'; exec cat",
    );
    t.shows("whole");
    // The clear and the first half came 50 ms before the rest. Without the
    // hold there would have been a frame with only them.
    let mut t = Terminal::shell("printf '\\033[?2026hstuck'; exec cat");
    t.shows("stuck");
}

#[test]
fn closing_ends_what_runs_inside() {
    let folder = tempfile();
    let file = folder.join("pid");
    let t = Terminal::shell(&format!("sleep 300 & echo $! > {}; wait", file.display()));
    let begun = Instant::now();
    let pid = loop {
        if let Ok(pid) = std::fs::read_to_string(&file)
            && pid.ends_with('\n')
        {
            break pid.trim().to_string();
        }
        assert!(begun.elapsed() < PATIENCE);
        std::thread::sleep(Duration::from_millis(20));
    };
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(alive());
    drop(t);
    while alive() {
        assert!(begun.elapsed() < PATIENCE, "sleep is still there");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn vim_draws_resizes_and_quits() {
    let mut t = Terminal::sized(
        &["/usr/bin/vim", "-u", "NONE", "-N", "-c", "set number"],
        size(60, 12),
    );
    t.shows("  1\n~");
    t.until("went full screen", |t| t.session.frame().full_screen);
    t.key("i");
    t.shows("-- INSERT --");
    t.session.text("one");
    t.key("enter");
    t.session.text("two");
    t.key("escape");
    t.shows("  1 one\n  2 two\n~\n");
    t.session.resize(size(50, 20));
    t.until("used the new rows", |t| {
        t.text().lines().filter(|line| *line == "~").count() == 17
    });
    t.session.text(":q!\r");
    t.until("quit", |t| t.seen.contains(&Event::Ended { code: Some(0) }));
}

#[test]
fn links_are_found_across_a_wrapped_line() {
    let mut t = Terminal::sized(
        &[
            "/bin/sh",
            "-c",
            "printf 'see https://example.com/a/long/path ok\\nsrc/main.rs:12:5\\n'; exec cat",
        ],
        size(20, 6),
    );
    t.shows("src/main.rs:12:5");
    let frame = t.session.frame();
    let (places, link) = frame.link_at(2, 1).unwrap();
    assert_eq!(link, Link::Url("https://example.com/a/long/path".into()));
    assert_eq!(places, [(0, 4..20), (1, 0..15)]);
    let (_, link) = frame.link_at(3, 2).unwrap();
    assert_eq!(
        link,
        Link::File {
            path: "src/main.rs".into(),
            line: Some(12),
            column: Some(5)
        }
    );
}

fn tempfile() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let folder = std::env::temp_dir().join(format!(
        "likhai-term-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}
