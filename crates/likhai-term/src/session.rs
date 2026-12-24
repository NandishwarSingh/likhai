//! One program in a terminal, on threads of its own.
//!
//! - `term` owns the screen. It takes the program's output and the window's
//!   input, and makes frames.
//! - `term-read` reads what the program writes.
//! - `term-write` sends it input, so a program that doesn't read can't stop the
//!   screen.
//! - `term-wait` waits for the program to end.

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use libghostty_vt::error::Result as GhosttyResult;
use libghostty_vt::fmt::Format;
use libghostty_vt::screen::Screen as ActiveScreen;
use libghostty_vt::selection::FormatOptions;
use libghostty_vt::selection::gesture::{self, Gesture};
use libghostty_vt::terminal::{
    ColorScheme, CompressionMode, CompressionResult, ConformanceLevel, DeviceAttributeFeature,
    DeviceAttributes, DeviceType, Mode, Point, PointCoordinate, PrimaryDeviceAttributes,
    ScrollViewport, SecondaryDeviceAttributes, SizeReportSize, TertiaryDeviceAttributes,
};
use libghostty_vt::{Terminal, key, mouse, paste};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::frame::{Frame, Painter, Rgb};
use crate::keys::{self, KeyPress, Mods};

const TERM: &str = "xterm-256color";
/// Rows that can be scrolled back to.
const SCROLLBACK: usize = 10_000;
/// The least time between two frames. Faster than any screen shows them.
const FRAME_GAP: Duration = Duration::from_millis(7);
/// How long a program may ask to hold the screen still while it draws.
const LONGEST_HOLD: Duration = Duration::from_millis(150);
/// The program has to wait when this much of its output isn't shown yet.
const MAX_UNREAD: usize = 1024 * 1024;
/// After this long without output, old rows are packed to save memory.
const IDLE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    pub columns: u16,
    pub rows: u16,
    /// Of one cell, in pixels.
    pub cell_width: f32,
    pub cell_height: f32,
}

impl Size {
    fn pty(self) -> PtySize {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a pane isn't 65,000 pixels wide"
        )]
        let pixels = |cells: u16, size: f32| (f32::from(cells) * size).round() as u16;
        PtySize {
            rows: self.rows,
            cols: self.columns,
            pixel_width: pixels(self.columns, self.cell_width),
            pixel_height: pixels(self.rows, self.cell_height),
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "cells are a few pixels"
    )]
    fn cell(self) -> (u32, u32) {
        (
            self.cell_width.round().max(1.0) as u32,
            self.cell_height.round().max(1.0) as u32,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Colors {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    /// The 16 that programs name: black, red, green, ... and the bright ones.
    pub named: [Rgb; 16],
    pub dark: bool,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// The program and its arguments, or the user's shell.
    pub command: Option<Vec<OsString>>,
    pub folder: PathBuf,
    pub env: Vec<(String, String)>,
    pub size: Size,
    pub colors: Colors,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// There's a new frame to draw.
    Changed,
    Title(String),
    Bell,
    /// Text for the clipboard: what `copy` took, or what the program put there.
    Copy(String),
    /// This would run as a command as soon as it's pasted. Paste it again with
    /// `sure` once the user agreed.
    UnsafePaste(String),
    /// The program has ended. Always the last event.
    Ended {
        code: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MouseAction {
    Press(MouseButton),
    Release(MouseButton),
    /// The held button, if any.
    Move(Option<MouseButton>),
    /// In rows, up is positive.
    Wheel(f32),
}

/// `x` and `y` are pixels from the first cell's corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mouse {
    pub action: MouseAction,
    pub x: f32,
    pub y: f32,
    pub mods: Mods,
}

enum Message {
    /// Output is waiting in the inbox.
    Output,
    Resize(Size),
    Colors(Box<Colors>),
    Key(KeyPress),
    Text(String),
    Paste {
        text: String,
        sure: bool,
    },
    Mouse(Mouse),
    ScrollTo(usize),
    ScrollBy(isize),
    ToBottom,
    Focus(bool),
    Copy,
    SelectAll,
    Unselect,
    Clear,
    Ended(Option<u32>),
    Close,
}

/// A terminal with a program in it. Dropping it ends the program.
pub struct Session {
    messages: Sender<Message>,
    frame: Arc<Mutex<Arc<Frame>>>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    process: Option<u32>,
}

impl Session {
    /// Starts the program. `on_event` runs on the terminal's own thread, so it
    /// should hand the event on and return.
    pub fn start(
        options: Options,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> anyhow::Result<Self> {
        let pair = native_pty_system()
            .openpty(options.size.pty())
            .context("opening a terminal")?;
        let mut command = match &options.command {
            Some(argv) => CommandBuilder::from_argv(argv.clone()),
            None => CommandBuilder::new_default_prog(),
        };
        command.cwd(&options.folder);
        command.env("TERM", TERM);
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "likhai");
        command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        // Set by the terminal likhai was started from, and wrong in here.
        for name in [
            "TERM_SESSION_ID",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "TMUX",
            "TMUX_PANE",
            "COLUMNS",
            "LINES",
        ] {
            command.env_remove(name);
        }
        // An app started from the Dock has no language set, and then programs
        // print question marks for everything but ASCII.
        if command.get_env("LANG").is_none() && command.get_env("LC_ALL").is_none() {
            command.env("LANG", "en_US.UTF-8");
        }
        for (name, value) in &options.env {
            command.env(name, value);
        }
        let mut child = pair
            .slave
            .spawn_command(command)
            .context("starting the program")?;
        // Reading only ends once nobody has the other side open.
        drop(pair.slave);
        let reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let master = Arc::new(Mutex::new(pair.master));
        let process = child.process_id();
        let killer = child.clone_killer();

        let (messages, inbox) = channel();
        let output = Arc::new(Unread::default());
        let frame = Arc::new(Mutex::new(Arc::new(Frame::default())));
        let (input, typed) = channel::<Vec<u8>>();
        spawn("term-write", move || write_input(writer, &typed))?;
        spawn("term-read", {
            let (messages, output) = (messages.clone(), output.clone());
            move || read_output(reader, &messages, &output)
        })?;
        spawn("term-wait", {
            let messages = messages.clone();
            move || {
                let code = child.wait().ok().map(|status| status.exit_code());
                // Its last output may still be on the way.
                thread::sleep(Duration::from_millis(50));
                let _ = messages.send(Message::Ended(code));
            }
        })?;
        spawn("term", {
            let (frame, master) = (frame.clone(), master.clone());
            move || {
                let screen = Screen::new(&options, input, master, frame, on_event);
                match screen {
                    Ok(screen) => screen.run(&inbox, &output, process),
                    // Only when there's no memory left.
                    Err(_) => kill(process, killer),
                }
                output.close();
            }
        })?;
        Ok(Self {
            messages,
            frame,
            master,
            process,
        })
    }

    pub fn frame(&self) -> Arc<Frame> {
        lock(&self.frame).clone()
    }

    pub fn resize(&self, size: Size) {
        self.send(Message::Resize(size));
    }

    pub fn set_colors(&self, colors: Colors) {
        self.send(Message::Colors(Box::new(colors)));
    }

    pub fn key(&self, key: KeyPress) {
        self.send(Message::Key(key));
    }

    /// Text that didn't come from one key, such as from an input method.
    pub fn text(&self, text: impl Into<String>) {
        self.send(Message::Text(text.into()));
    }

    /// `sure` pastes even what would run at once.
    pub fn paste(&self, text: impl Into<String>, sure: bool) {
        self.send(Message::Paste {
            text: text.into(),
            sure,
        });
    }

    pub fn mouse(&self, mouse: Mouse) {
        self.send(Message::Mouse(mouse));
    }

    /// Shows the rows from this one on.
    pub fn scroll_to(&self, row: usize) {
        self.send(Message::ScrollTo(row));
    }

    /// Negative is up, to older rows.
    pub fn scroll_by(&self, rows: isize) {
        self.send(Message::ScrollBy(rows));
    }

    pub fn scroll_to_bottom(&self) {
        self.send(Message::ToBottom);
    }

    pub fn set_focused(&self, focused: bool) {
        self.send(Message::Focus(focused));
    }

    /// The selected text comes back as [`Event::Copy`].
    pub fn copy(&self) {
        self.send(Message::Copy);
    }

    pub fn select_all(&self) {
        self.send(Message::SelectAll);
    }

    pub fn unselect(&self) {
        self.send(Message::Unselect);
    }

    /// Empties the screen and what can be scrolled back to.
    pub fn clear(&self) {
        self.send(Message::Clear);
    }

    pub fn process_id(&self) -> Option<u32> {
        self.process
    }

    /// What runs in front of the shell, for asking before closing it.
    pub fn running(&self) -> Option<String> {
        let front = lock(&self.master).process_group_leader()?;
        if Some(front) == self.process.and_then(|id| i32::try_from(id).ok()) {
            return None;
        }
        process_name(front)
    }

    /// Where the program in front works now, which `cd` changes.
    pub fn folder(&self) -> Option<PathBuf> {
        let front = lock(&self.master).process_group_leader()?;
        process_folder(front)
    }

    fn send(&self, message: Message) {
        // Fails once the program has ended, when there's nothing left to tell.
        let _ = self.messages.send(message);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.send(Message::Close);
    }
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    thread::Builder::new().name(name.into()).spawn(run)?;
    Ok(())
}

/// What the program wrote and the screen hasn't taken yet.
#[derive(Default)]
struct Unread {
    /// The bytes, and whether anyone still wants them.
    state: Mutex<(Vec<u8>, bool)>,
    taken: Condvar,
}

impl Unread {
    /// Waits while there's too much already. True if the screen has to be told.
    fn add(&self, bytes: &[u8]) -> bool {
        let mut state = self
            .taken
            .wait_while(lock(&self.state), |(unread, closed)| {
                unread.len() > MAX_UNREAD && !*closed
            })
            .unwrap_or_else(PoisonError::into_inner);
        let first = state.0.is_empty();
        state.0.extend_from_slice(bytes);
        first
    }

    fn take(&self, into: &mut Vec<u8>) {
        into.clear();
        std::mem::swap(&mut lock(&self.state).0, into);
        self.taken.notify_all();
    }

    fn close(&self) {
        lock(&self.state).1 = true;
        self.taken.notify_all();
    }
}

/// Output on its way to the screen.
#[derive(Default)]
struct Taken {
    bytes: Vec<u8>,
    used: usize,
}

impl Taken {
    const PIECE: usize = 16 * 1024;

    fn is_empty(&self) -> bool {
        self.used >= self.bytes.len()
    }

    fn next(&mut self, output: &Unread) -> Option<&[u8]> {
        if self.is_empty() {
            output.take(&mut self.bytes);
            self.used = 0;
        }
        let start = self.used;
        self.used = self.bytes.len().min(start + Self::PIECE);
        (start < self.used).then(|| &self.bytes[start..self.used])
    }
}

fn read_output(mut reader: Box<dyn Read + Send>, messages: &Sender<Message>, output: &Unread) {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return,
            Ok(count) => {
                if output.add(&buffer[..count]) && messages.send(Message::Output).is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn write_input(mut writer: Box<dyn Write + Send>, typed: &Receiver<Vec<u8>>) {
    for bytes in typed {
        if writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .is_err()
        {
            return;
        }
    }
}

/// What the terminal's core asks for while it takes in output.
struct Outside {
    input: Sender<Vec<u8>>,
    size: Cell<Size>,
    dark: Cell<bool>,
    events: RefCell<Vec<Event>>,
}

fn answer(terminal: &mut Terminal<'static, 'static>, outside: &Rc<Outside>) -> GhosttyResult<()> {
    let to_program = outside.clone();
    let bell = outside.clone();
    let title = outside.clone();
    let size = outside.clone();
    let scheme = outside.clone();
    let clipboard = outside.clone();
    terminal
        .on_pty_write(move |_, data| {
            // Asked for its title, a terminal types it. Output chose that title,
            // so it could put a command at the prompt.
            if !data.starts_with(b"\x1b]l") && !data.starts_with(b"\x1b]L") {
                let _ = to_program.input.send(data.to_vec());
            }
        })?
        .on_bell(move |_| bell.events.borrow_mut().push(Event::Bell))?
        .on_title_changed(move |terminal| {
            let text = terminal.title().unwrap_or_default().to_string();
            title.events.borrow_mut().push(Event::Title(text));
        })?
        .on_xtversion(|_| Some(concat!("likhai ", env!("CARGO_PKG_VERSION"))))?
        .on_size(move |_| {
            let size = size.size.get();
            let (cell_width, cell_height) = size.cell();
            Some(SizeReportSize {
                rows: size.rows,
                columns: size.columns,
                cell_width,
                cell_height,
            })
        })?
        .on_color_scheme(move |_| {
            Some(if scheme.dark.get() {
                ColorScheme::Dark
            } else {
                ColorScheme::Light
            })
        })?
        .on_device_attributes(|_| {
            Some(DeviceAttributes {
                primary: PrimaryDeviceAttributes::new(
                    ConformanceLevel::VT220,
                    &[DeviceAttributeFeature::ANSI_COLOR],
                ),
                secondary: SecondaryDeviceAttributes {
                    device_type: DeviceType::VT220,
                    firmware_version: 1,
                    rom_cartridge: 0,
                },
                tertiary: TertiaryDeviceAttributes::default(),
            })
        })?
        // Programs may put text on the clipboard. They can't read it: nobody
        // answers that.
        .on_clipboard_write(move |_, write| {
            let text = write
                .contents()
                .find(|content| content.mime.starts_with("text/plain"))
                .map(|content| content.data.to_string())
                .filter(|text| !text.is_empty());
            if let Some(text) = text {
                clipboard.events.borrow_mut().push(Event::Copy(text));
            }
            Ok(())
        })?;
    Ok(())
}

struct Pointer {
    gesture: Gesture<'static>,
    press: gesture::PressEvent<'static>,
    drag: gesture::DragEvent<'static>,
    release: gesture::ReleaseEvent<'static>,
    encoder: mouse::Encoder<'static>,
    event: mouse::Event<'static>,
    selecting: bool,
    /// Where a drag is, to keep scrolling while it's past the edge.
    past_edge: Option<Mouse>,
    /// Parts of a row the wheel has turned.
    wheel: f32,
    began: Instant,
}

struct Screen<F> {
    terminal: Terminal<'static, 'static>,
    outside: Rc<Outside>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    frame: Arc<Mutex<Arc<Frame>>>,
    painter: Painter,
    keys: key::Encoder<'static>,
    key: key::Event<'static>,
    pointer: Pointer,
    size: Size,
    on_event: F,
}

impl<F: Fn(Event)> Screen<F> {
    fn new(
        options: &Options,
        input: Sender<Vec<u8>>,
        master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
        frame: Arc<Mutex<Arc<Frame>>>,
        on_event: F,
    ) -> GhosttyResult<Self> {
        let size = options.size;
        let outside = Rc::new(Outside {
            input,
            size: Cell::new(size),
            dark: Cell::new(options.colors.dark),
            events: RefCell::default(),
        });
        let mut terminal = Terminal::new(libghostty_vt::terminal::Options {
            cols: size.columns.max(1),
            rows: size.rows.max(1),
            max_scrollback: SCROLLBACK,
        })?;
        answer(&mut terminal, &outside)?;
        let mut press = gesture::PressEvent::new()?;
        press.set_repeat_interval(Duration::from_millis(500))?;
        let mut screen = Self {
            terminal,
            outside,
            master,
            frame,
            painter: Painter::new()?,
            keys: key::Encoder::new()?,
            key: key::Event::new()?,
            pointer: Pointer {
                gesture: Gesture::new()?,
                press,
                drag: gesture::DragEvent::new()?,
                release: gesture::ReleaseEvent::new()?,
                encoder: mouse::Encoder::new()?,
                event: mouse::Event::new()?,
                selecting: false,
                past_edge: None,
                wheel: 0.0,
                began: Instant::now(),
            },
            size,
            on_event,
        };
        screen.resize(size)?;
        screen.set_colors(&options.colors)?;
        Ok(screen)
    }

    fn run(mut self, inbox: &Receiver<Message>, output: &Unread, process: Option<u32>) {
        let mut taken = Taken::default();
        let mut next_frame = Instant::now();
        let mut dirty = true;
        let mut packed = false;
        let mut ended = None;
        // Since when the program holds the screen still while it draws.
        let mut held: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let due = held.map_or(next_frame, |since| next_frame.max(since + LONGEST_HOLD));
            if dirty && now >= due {
                self.show();
                dirty = false;
                next_frame = Instant::now() + FRAME_GAP;
                continue;
            }
            let received = if !taken.is_empty() || ended.is_some() {
                receive(inbox, Duration::ZERO)
            } else if dirty {
                receive(inbox, due - now)
            } else if self.pointer.past_edge.is_some() {
                receive(inbox, Duration::from_millis(30))
            } else if packed {
                inbox.recv().map(Some).map_err(|_| ())
            } else {
                receive(inbox, IDLE)
            };
            match received {
                Ok(Some(Message::Close)) | Err(()) => {
                    end(process);
                    return;
                }
                Ok(Some(Message::Ended(code))) => ended = Some(code),
                Ok(Some(Message::Output)) => {}
                Ok(Some(message)) => {
                    // Nothing it could fail with is worth ending the session.
                    let _ = self.handle(message);
                    dirty = true;
                }
                Ok(None) if taken.is_empty() && !dirty && ended.is_none() => {
                    if self.pointer.past_edge.is_some() {
                        dirty = self.keep_dragging().is_ok();
                    } else {
                        // One step at a time, so that input never waits for it.
                        packed = !matches!(
                            self.terminal.compress(CompressionMode::Incremental),
                            Ok(CompressionResult::Pending)
                        );
                    }
                }
                Ok(None) => {}
            }
            // A flood of output is taken in pieces, so that it can't keep keys
            // and frames waiting.
            if let Some(piece) = taken.next(output) {
                self.terminal.vt_write(piece);
                (dirty, packed) = (true, false);
            } else if let Some(code) = ended {
                self.tell();
                self.show();
                (self.on_event)(Event::Ended { code });
                return;
            }
            held = if self.terminal.mode(Mode::SYNC_OUTPUT).unwrap_or(false) {
                held.or(Some(now))
            } else {
                None
            };
            self.tell();
        }
    }

    fn tell(&self) {
        for event in self.outside.events.take() {
            (self.on_event)(event);
        }
    }

    fn show(&mut self) {
        if let Ok(frame) = self.painter.frame(&self.terminal) {
            *lock(&self.frame) = Arc::new(frame);
            (self.on_event)(Event::Changed);
        }
    }

    fn emit(&self, event: Event) {
        self.outside.events.borrow_mut().push(event);
    }

    fn send(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.outside.input.send(bytes);
        }
    }

    fn handle(&mut self, message: Message) -> GhosttyResult<()> {
        match message {
            Message::Resize(size) => self.resize(size)?,
            Message::Colors(colors) => self.set_colors(&colors)?,
            Message::Key(key) => self.press(&key)?,
            Message::Text(text) => {
                self.typed()?;
                self.send(text.into_bytes());
            }
            Message::Paste { text, sure } => self.paste(text, sure)?,
            Message::Mouse(mouse) => self.mouse(mouse)?,
            Message::ScrollTo(row) => self.terminal.scroll_viewport(ScrollViewport::Row(row)),
            Message::ScrollBy(rows) => {
                self.terminal.scroll_viewport(ScrollViewport::Delta(rows));
            }
            Message::ToBottom => self.terminal.scroll_viewport(ScrollViewport::Bottom),
            Message::Focus(focused) => {
                if self.terminal.mode(Mode::FOCUS_EVENT)? {
                    self.send(if focused { b"\x1b[I" } else { b"\x1b[O" }.to_vec());
                }
            }
            Message::Copy => {
                if let Some(text) = self.selected()? {
                    self.emit(Event::Copy(text));
                }
            }
            Message::SelectAll => {
                let all = self.terminal.select_all()?;
                self.terminal.set_selection(all.as_ref())?;
            }
            Message::Unselect => {
                self.terminal.set_selection(None)?;
            }
            Message::Clear => {
                // Forget the old rows, then let the shell draw its prompt anew.
                self.terminal.vt_write(b"\x1b[3J");
                self.send(b"\x0c".to_vec());
            }
            Message::Output | Message::Ended(_) | Message::Close => {}
        }
        Ok(())
    }

    fn resize(&mut self, size: Size) -> GhosttyResult<()> {
        if size.columns == 0 || size.rows == 0 {
            return Ok(());
        }
        self.size = size;
        self.outside.size.set(size);
        let (width, height) = size.cell();
        self.terminal
            .resize(size.columns, size.rows, width, height)?;
        // The program finds out by itself: this sends it a signal.
        let _ = lock(&self.master).resize(size.pty());
        Ok(())
    }

    fn set_colors(&mut self, colors: &Colors) -> GhosttyResult<()> {
        let mut palette = self.terminal.default_color_palette()?;
        for (slot, color) in palette.0.iter_mut().zip(colors.named) {
            *slot = color.into();
        }
        self.terminal
            .set_default_color_palette(Some(palette))?
            .set_default_fg_color(Some(colors.foreground.into()))?
            .set_default_bg_color(Some(colors.background.into()))?
            .set_default_cursor_color(Some(colors.cursor.into()))?;
        if self.outside.dark.replace(colors.dark) != colors.dark
            && self.terminal.mode(Mode::COLOR_SCHEME_REPORT)?
        {
            let scheme = if colors.dark { 1 } else { 2 };
            self.send(format!("\x1b[?997;{scheme}n").into_bytes());
        }
        Ok(())
    }

    /// Typing goes back to the prompt and drops the selection.
    fn typed(&mut self) -> GhosttyResult<()> {
        self.terminal.set_selection(None)?;
        self.terminal.scroll_viewport(ScrollViewport::Bottom);
        Ok(())
    }

    fn press(&mut self, press: &KeyPress) -> GhosttyResult<()> {
        let Some((known, unshifted)) = keys::named(&press.key) else {
            if let Some(text) = &press.text {
                self.typed()?;
                self.send(text.clone().into_bytes());
            }
            return Ok(());
        };
        let mut mods = press.mods;
        let mut text = press.text.clone().filter(|_| !mods.ctrl && !mods.cmd);
        // Option types `#` or `[` on some keyboards, and those are wanted. The
        // likes of `∫` are not, so there it's the Alt key.
        let mut consumed = Mods::default();
        if mods.alt {
            if text
                .as_deref()
                .is_some_and(|text| text.is_ascii() && text != press.key)
            {
                mods.alt = false;
            } else {
                text = None;
            }
        }
        if mods.shift && text.is_some() {
            consumed.shift = true;
        }
        self.key
            .set_action(if press.repeat {
                key::Action::Repeat
            } else {
                key::Action::Press
            })
            .set_key(known)
            .set_mods(mods.ghostty())
            .set_consumed_mods(consumed.ghostty())
            .set_unshifted_codepoint(unshifted)
            .set_utf8(text.or_else(|| {
                // What Alt goes with.
                (mods.alt && unshifted != '\0').then(|| {
                    if mods.shift {
                        unshifted.to_uppercase().collect()
                    } else {
                        unshifted.to_string()
                    }
                })
            }));
        self.keys
            .set_options_from_terminal(&self.terminal)
            .set_macos_option_as_alt(key::OptionAsAlt::True);
        let mut bytes = Vec::new();
        self.keys.encode_to_vec(&self.key, &mut bytes)?;
        if !bytes.is_empty() {
            self.typed()?;
            self.send(bytes);
        }
        Ok(())
    }

    fn paste(&mut self, text: String, sure: bool) -> GhosttyResult<()> {
        let bracketed = self.terminal.mode(Mode::BRACKETED_PASTE)?;
        if !bracketed && !sure && !paste::is_safe(&text) {
            self.emit(Event::UnsafePaste(text));
            return Ok(());
        }
        self.typed()?;
        let mut data = text.into_bytes();
        // Room for the marks around it.
        let mut encoded = vec![0; data.len() + 32];
        let length = paste::encode(&mut data, bracketed, &mut encoded)?;
        encoded.truncate(length);
        self.send(encoded);
        Ok(())
    }

    fn selected(&self) -> GhosttyResult<Option<String>> {
        let options = FormatOptions::new()
            .with_emit_format(Format::Plain)
            .with_unwrap(true)
            .with_trim(true);
        let text = self.terminal.format_selection_alloc(None, options)?;
        Ok(text
            .map(|text| String::from_utf8_lossy(&text).into_owned())
            .filter(|text| !text.is_empty()))
    }

    /// Ghostty counts in cells of whole pixels, and ours may not be.
    #[expect(clippy::cast_precision_loss, reason = "cells are a few pixels")]
    fn whole(&self, mouse: Mouse) -> (f32, f32) {
        let (width, height) = self.size.cell();
        (
            mouse.x / self.size.cell_width * width as f32,
            mouse.y / self.size.cell_height * height as f32,
        )
    }

    /// The cell under a place in the pane, or the nearest one.
    fn cell(&self, x: f32, y: f32) -> Point {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "kept within the screen"
        )]
        let cell = |at: f32, size: f32, count: u16| {
            (at / size).clamp(0.0, f32::from(count.saturating_sub(1))) as u16
        };
        Point::Viewport(PointCoordinate {
            x: cell(x, self.size.cell_width, self.size.columns),
            y: cell(y, self.size.cell_height, self.size.rows).into(),
        })
    }

    fn mouse(&mut self, mouse: Mouse) -> GhosttyResult<()> {
        let for_program =
            self.terminal.is_mouse_tracking()? && !mouse.mods.shift && !self.pointer.selecting;
        if let MouseAction::Wheel(rows) = mouse.action {
            return self.wheel(mouse, rows, for_program);
        }
        if for_program {
            let button = |button| match button {
                MouseButton::Left => mouse::Button::Left,
                MouseButton::Middle => mouse::Button::Middle,
                MouseButton::Right => mouse::Button::Right,
            };
            let (action, button) = match mouse.action {
                MouseAction::Press(b) => (mouse::Action::Press, Some(button(b))),
                MouseAction::Release(b) => (mouse::Action::Release, Some(button(b))),
                MouseAction::Move(b) => (mouse::Action::Motion, b.map(button)),
                MouseAction::Wheel(_) => return Ok(()),
            };
            return self.report(mouse, action, button);
        }
        match mouse.action {
            MouseAction::Press(MouseButton::Left) => {
                let at = self.terminal.grid_ref(self.cell(mouse.x, mouse.y))?;
                let (x, y) = self.whole(mouse);
                let selection = self
                    .pointer
                    .press
                    .set_repeat_distance(self.size.cell_width.into())?
                    .set_time(self.pointer.began.elapsed())?
                    .set_position(x.into(), y.into())?
                    .apply(&mut self.pointer.gesture, &self.terminal, at)?;
                self.terminal.set_selection(selection.as_ref())?;
                self.pointer.selecting = true;
            }
            MouseAction::Move(Some(MouseButton::Left)) if self.pointer.selecting => {
                self.drag(mouse)?;
                let height = self.size.cell_height * f32::from(self.size.rows);
                self.pointer.past_edge = (mouse.y < 0.0 || mouse.y > height).then_some(mouse);
            }
            MouseAction::Release(MouseButton::Left) => {
                self.pointer.selecting = false;
                self.pointer.past_edge = None;
                let at = self.terminal.grid_ref(self.cell(mouse.x, mouse.y)).ok();
                self.pointer
                    .release
                    .apply(&mut self.pointer.gesture, &self.terminal, at)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn drag(&mut self, mouse: Mouse) -> GhosttyResult<()> {
        let at = self.terminal.grid_ref(self.cell(mouse.x, mouse.y))?;
        let (cell_width, cell_height) = self.size.cell();
        let geometry = gesture::Geometry {
            columns: self.size.columns.into(),
            cell_width,
            padding_left: 0,
            screen_height: cell_height * u32::from(self.size.rows),
        };
        let (x, y) = self.whole(mouse);
        let selection = self
            .pointer
            .drag
            .set_rectangle(mouse.mods.alt)?
            .set_position(x.max(0.0).into(), y.into())?
            .apply(&mut self.pointer.gesture, &self.terminal, at, geometry)?;
        self.terminal.set_selection(selection.as_ref())?;
        Ok(())
    }

    fn keep_dragging(&mut self) -> GhosttyResult<()> {
        let Some(mouse) = self.pointer.past_edge else {
            return Ok(());
        };
        let rows = if mouse.y < 0.0 { -1 } else { 1 };
        self.terminal.scroll_viewport(ScrollViewport::Delta(rows));
        self.drag(mouse)
    }

    fn wheel(&mut self, mouse: Mouse, rows: f32, for_program: bool) -> GhosttyResult<()> {
        if rows.is_sign_positive() != self.pointer.wheel.is_sign_positive() {
            self.pointer.wheel = 0.0;
        }
        self.pointer.wheel += rows;
        let whole = self.pointer.wheel.trunc();
        self.pointer.wheel -= whole;
        #[expect(clippy::cast_possible_truncation, reason = "a turn is a few rows")]
        let whole = whole as isize;
        if whole == 0 {
            return Ok(());
        }
        let arrows = self.terminal.active_screen()? == ActiveScreen::Alternate
            && self.terminal.mode(Mode::ALT_SCROLL)?;
        if for_program {
            let button = if whole > 0 {
                mouse::Button::Four
            } else {
                mouse::Button::Five
            };
            for _ in 0..whole.unsigned_abs().min(50) {
                self.report(mouse, mouse::Action::Press, Some(button))?;
            }
        } else if arrows {
            // `less` and `man` don't take the mouse, but do take arrow keys.
            let arrow = match (whole > 0, self.terminal.mode(Mode::DECCKM)?) {
                (true, true) => "\x1bOA",
                (true, false) => "\x1b[A",
                (false, true) => "\x1bOB",
                (false, false) => "\x1b[B",
            };
            self.send(arrow.repeat(whole.unsigned_abs().min(50)).into_bytes());
        } else {
            self.terminal.scroll_viewport(ScrollViewport::Delta(-whole));
        }
        Ok(())
    }

    fn report(
        &mut self,
        at: Mouse,
        action: mouse::Action,
        button: Option<mouse::Button>,
    ) -> GhosttyResult<()> {
        let (cell_width, cell_height) = self.size.cell();
        let screen_width = cell_width * u32::from(self.size.columns);
        let screen_height = cell_height * u32::from(self.size.rows);
        let (x, y) = self.whole(at);
        self.pointer
            .event
            .set_action(action)
            .set_button(button)
            .set_mods(at.mods.ghostty())
            .set_position(mouse::Position { x, y });
        self.pointer
            .encoder
            .set_options_from_terminal(&self.terminal)
            .set_any_button_pressed(button.is_some())
            .set_track_last_cell(true)
            .set_size(mouse::EncoderSize {
                screen_width,
                screen_height,
                cell_width,
                cell_height,
                padding_top: 0,
                padding_bottom: 0,
                padding_right: 0,
                padding_left: 0,
            });
        let mut bytes = Vec::new();
        self.pointer
            .encoder
            .encode_to_vec(&self.pointer.event, &mut bytes)?;
        self.send(bytes);
        Ok(())
    }
}

fn receive(inbox: &Receiver<Message>, wait: Duration) -> Result<Option<Message>, ()> {
    match inbox.recv_timeout(wait) {
        Ok(message) => Ok(Some(message)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => Err(()),
    }
}

unsafe extern "C" {
    safe fn killpg(group: i32, signal: i32) -> i32;
    /// Writes a process's name and returns its length.
    fn proc_name(pid: i32, buffer: *mut u8, size: u32) -> i32;
    /// Writes what `flavor` asks about a process and returns its length.
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut u8, size: i32) -> i32;
}

/// Tells the shell and what runs in it that the terminal is gone, as closing a
/// terminal always does, and makes sure of it a second later.
fn end(process: Option<u32>) {
    const SIGHUP: i32 = 1;
    const SIGKILL: i32 = 9;
    let Some(group) = process.and_then(|id| i32::try_from(id).ok()) else {
        return;
    };
    if killpg(group, SIGHUP) != 0 {
        return;
    }
    thread::sleep(Duration::from_secs(1));
    // By now the id could only belong to someone else if every process of the
    // group ended, and then a new group would have to have taken it.
    killpg(group, SIGKILL);
}

fn kill(process: Option<u32>, mut killer: Box<dyn ChildKiller + Send + Sync>) {
    if process.is_some() {
        let _ = killer.kill();
    }
}

fn process_name(id: i32) -> Option<String> {
    let mut buffer = [0_u8; 256];
    // SAFETY: the buffer is as long as it says.
    let length = unsafe { proc_name(id, buffer.as_mut_ptr(), 256) };
    let name = buffer.get(..usize::try_from(length).ok()?)?;
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

fn process_folder(id: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    /// `PROC_PIDVNODEPATHINFO` from `sys/proc_info.h`. It fills in the current
    /// and the root folder: 152 bytes about each, then its path.
    const FOLDERS: i32 = 9;
    const SIZE: usize = 2 * (152 + 1024);
    let mut buffer = [0_u8; SIZE];
    // SAFETY: the buffer is as long as it says.
    let length = unsafe { proc_pidinfo(id, FOLDERS, 0, buffer.as_mut_ptr(), SIZE as i32) };
    if usize::try_from(length).ok()? < SIZE {
        return None;
    }
    let path = buffer[152..152 + 1024].split(|byte| *byte == 0).next()?;
    (!path.is_empty()).then(|| OsString::from_vec(path.to_vec()).into())
}
