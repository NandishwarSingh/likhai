//! A terminal pane: draws what a session shows and passes on keys and mouse.

use std::collections::HashMap;
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_term::{
    Cursor, CursorShape, Event, Frame, KeyPress, Line, Link, Mods, Mouse, MouseAction, Place, Rgb,
    Session, Size as Grid,
};

use crate::theme;

actions!(
    terminal,
    [
        Copy,
        Paste,
        SelectAll,
        Clear,
        /// Tab belongs to the program, not to moving around the window.
        SendTab,
        SendBackTab,
        PasteAnyway,
        DontPaste,
    ]
);

pub const CONTEXT: &str = "Terminal";
const PADDING: Pixels = px(8.);
const SCROLLBAR: Pixels = px(10.);

pub fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-c", Copy, Some(CONTEXT)),
        KeyBinding::new("cmd-v", Paste, Some(CONTEXT)),
        KeyBinding::new("cmd-a", SelectAll, Some(CONTEXT)),
        KeyBinding::new("cmd-k", Clear, Some(CONTEXT)),
        KeyBinding::new("tab", SendTab, Some(CONTEXT)),
        KeyBinding::new("shift-tab", SendBackTab, Some(CONTEXT)),
        KeyBinding::new("enter", PasteAnyway, Some("TerminalAsksAboutPaste")),
        KeyBinding::new("escape", DontPaste, Some("TerminalAsksAboutPaste")),
    ]);
}

/// What the window around it has to know.
#[derive(Debug, Clone)]
pub enum TerminalEvent {
    TitleChanged,
    Bell,
    Ended(Option<u32>),
    OpenUrl(String),
    OpenFile {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
}

/// The size of one character.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cell {
    width: Pixels,
    height: Pixels,
}

/// A line's text, ready to draw.
struct Drawn {
    line: Arc<Line>,
    parts: Vec<(u16, ShapedLine)>,
}

pub struct Terminal {
    session: Session,
    folder: PathBuf,
    title: SharedString,
    focus: FocusHandle,
    bounds: Bounds<Pixels>,
    cell: Cell,
    grid: Option<Grid>,
    /// By the address of the line, which its `Arc` keeps from being reused.
    drawn: HashMap<usize, Rc<Drawn>>,
    drawn_for: Option<(SharedString, Pixels)>,
    /// Text an input method is still composing.
    composing: String,
    /// A paste that would run something, until it's allowed or dropped.
    asking: Option<String>,
    link: Option<(Vec<Place>, Link)>,
    pointer: Option<Point<Pixels>>,
    /// Where on the scrollbar's thumb it's held.
    scrolling: Option<Pixels>,
    selecting: bool,
    ended: bool,
    _theme: Subscription,
    _focus: [Subscription; 2],
}

impl EventEmitter<TerminalEvent> for Terminal {}

impl Focusable for Terminal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Terminal {
    /// Runs `command`, or the user's shell, in `folder`.
    pub fn start(
        command: Option<Vec<OsString>>,
        folder: PathBuf,
        env: Vec<(String, String)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        let (sender, events) = async_channel::unbounded();
        let colors = theme::terminal(cx.theme());
        let cell = Cell {
            width: px(8.),
            height: px(16.),
        };
        let session = Session::start(
            likhai_term::Options {
                command,
                folder: folder.clone(),
                env,
                size: Grid {
                    columns: 80,
                    rows: 24,
                    cell_width: cell.width.into(),
                    cell_height: cell.height.into(),
                },
                colors,
            },
            move |event| {
                // Fails once the pane is gone.
                let _ = sender.send_blocking(event);
            },
        )?;
        Ok(cx.new(|cx| {
            cx.spawn_in(window, async move |this, cx| {
                while let Ok(event) = events.recv().await {
                    if this
                        .update_in(cx, |this: &mut Self, _, cx| this.hear(event, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
            let focus = cx.focus_handle();
            Self {
                session,
                title: name_of(&folder),
                folder,
                bounds: Bounds::default(),
                cell,
                grid: None,
                drawn: HashMap::new(),
                drawn_for: None,
                composing: String::new(),
                asking: None,
                link: None,
                pointer: None,
                scrolling: None,
                selecting: false,
                ended: false,
                _theme: cx.observe_global::<Theme>(|this, cx| {
                    this.session.set_colors(theme::terminal(cx.theme()));
                    this.drawn.clear();
                }),
                _focus: [
                    cx.on_focus(&focus, window, |this, _, _| this.session.set_focused(true)),
                    cx.on_blur(&focus, window, |this, _, _| this.session.set_focused(false)),
                ],
                focus,
            }
        }))
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    /// The program in front of the shell, for asking before closing.
    pub fn running(&self) -> Option<String> {
        if self.ended {
            None
        } else {
            self.session.running()
        }
    }

    /// Types `text`, as if the user did.
    pub fn send(&self, text: &str) {
        self.session.text(text);
    }

    /// What's on the screen, for checks.
    pub fn screen(&self) -> String {
        self.session.frame().text()
    }

    fn hear(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Changed => {
                self.find_link(cx);
                cx.notify();
            }
            Event::Title(title) => {
                self.title = if title.trim().is_empty() {
                    name_of(&self.folder)
                } else {
                    title.into()
                };
                cx.emit(TerminalEvent::TitleChanged);
                cx.notify();
            }
            Event::Bell => cx.emit(TerminalEvent::Bell),
            Event::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            Event::UnsafePaste(text) => {
                self.asking = Some(text);
                cx.notify();
            }
            Event::Ended { code } => {
                self.ended = true;
                cx.emit(TerminalEvent::Ended(code));
                cx.notify();
            }
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, _: &mut Context<Self>) {
        self.session.copy();
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.session.paste(text, false);
        }
    }

    fn paste_anyway(&mut self, _: &PasteAnyway, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.asking.take() {
            self.session.paste(text, true);
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn dont_paste(&mut self, _: &DontPaste, window: &mut Window, cx: &mut Context<Self>) {
        self.asking = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let mods = mods(keystroke.modifiers);
        // Plain text comes through the input handler, so that accents and
        // input methods work. Cmd belongs to the window.
        let types = keystroke
            .key_char
            .as_ref()
            .is_some_and(|text| !text.chars().any(char::is_control));
        let plain = types && !mods.ctrl && !mods.alt && keystroke.key != "enter";
        if plain || mods.cmd || self.asking.is_some() || !self.composing.is_empty() {
            return;
        }
        self.session.key(KeyPress {
            key: keystroke.key.clone(),
            text: keystroke.key_char.clone().filter(|_| types),
            mods,
            repeat: event.is_held,
        });
        cx.stop_propagation();
    }

    fn send_key(&self, key: &str, mods: Mods) {
        self.session.key(KeyPress {
            key: key.into(),
            text: None,
            mods,
            repeat: false,
        });
    }

    fn send_mouse(&self, action: MouseAction, at: Point<Pixels>, modifiers: Modifiers) {
        let at = at - self.origin();
        self.session.mouse(Mouse {
            action,
            x: at.x.into(),
            y: at.y.into(),
            mods: mods(modifiers),
        });
    }

    fn origin(&self) -> Point<Pixels> {
        self.bounds.origin + point(PADDING, PADDING)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let frame = self.session.frame();
        if event.button == MouseButton::Left {
            if let Some(thumb) = self.thumb(&frame)
                && event.position.x >= self.bounds.right() - SCROLLBAR
            {
                let held = if thumb.contains(&event.position) {
                    event.position.y - thumb.top()
                } else {
                    thumb.size.height / 2.
                };
                self.scrolling = Some(held);
                self.scroll_with(event.position, &frame);
                return;
            }
            if event.modifiers.platform {
                if let Some((_, link)) = self.link.clone() {
                    self.open(link, cx);
                }
                return;
            }
        }
        let taken = frame.takes_mouse && !event.modifiers.shift;
        let button = match event.button {
            MouseButton::Left => likhai_term::MouseButton::Left,
            MouseButton::Middle => likhai_term::MouseButton::Middle,
            MouseButton::Right if taken => likhai_term::MouseButton::Right,
            _ => return,
        };
        self.selecting = event.button == MouseButton::Left;
        self.send_mouse(MouseAction::Press(button), event.position, event.modifiers);
        if taken {
            cx.stop_propagation();
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent) {
        self.scrolling = None;
        self.selecting = false;
        let button = match event.button {
            MouseButton::Left => likhai_term::MouseButton::Left,
            MouseButton::Middle => likhai_term::MouseButton::Middle,
            MouseButton::Right => likhai_term::MouseButton::Right,
            MouseButton::Navigate(_) => return,
        };
        self.send_mouse(
            MouseAction::Release(button),
            event.position,
            event.modifiers,
        );
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, over: bool, cx: &mut Context<Self>) {
        self.pointer = over.then_some(event.position);
        if self.scrolling.is_some() {
            let frame = self.session.frame();
            self.scroll_with(event.position, &frame);
            return;
        }
        self.hover(event.modifiers, cx);
        if over || self.selecting {
            let held = match event.pressed_button {
                Some(MouseButton::Left) if self.selecting => Some(likhai_term::MouseButton::Left),
                Some(MouseButton::Left) => return,
                Some(MouseButton::Middle) => Some(likhai_term::MouseButton::Middle),
                Some(MouseButton::Right) => Some(likhai_term::MouseButton::Right),
                _ => None,
            };
            self.send_mouse(MouseAction::Move(held), event.position, event.modifiers);
        }
    }

    fn wheel(&mut self, event: &ScrollWheelEvent) {
        let lines = event.delta.pixel_delta(self.cell.height).y / self.cell.height;
        if lines != 0.0 {
            self.send_mouse(MouseAction::Wheel(lines), event.position, event.modifiers);
        }
    }

    /// Shows the link under the pointer while Cmd is held.
    fn hover(&mut self, modifiers: Modifiers, cx: &mut Context<Self>) {
        if !modifiers.platform {
            if self.link.take().is_some() {
                cx.notify();
            }
            return;
        }
        let before = self.link.take();
        self.link = self.pointer.and_then(|at| {
            let (column, row) = self.cell_at(at)?;
            self.session.frame().link_at(column, row)
        });
        if self.link.as_ref().map(|(at, _)| at) != before.as_ref().map(|(at, _)| at) {
            cx.notify();
        }
    }

    /// The text under the pointer may have moved.
    fn find_link(&mut self, cx: &mut Context<Self>) {
        if self.link.is_some() {
            self.hover(
                Modifiers {
                    platform: true,
                    ..Default::default()
                },
                cx,
            );
        }
    }

    fn open(&self, link: Link, cx: &mut Context<Self>) {
        match link {
            Link::Url(url) => cx.emit(TerminalEvent::OpenUrl(url)),
            Link::File { path, line, column } => {
                let folder = self.session.folder().unwrap_or_else(|| self.folder.clone());
                let path = match path.strip_prefix("~/") {
                    Some(rest) => std::env::home_dir().unwrap_or_default().join(rest),
                    None => folder.join(path),
                };
                cx.emit(TerminalEvent::OpenFile { path, line, column });
            }
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "inside the pane"
    )]
    fn cell_at(&self, at: Point<Pixels>) -> Option<(u16, u16)> {
        let at = at - self.origin();
        (at.x >= px(0.) && at.y >= px(0.)).then(|| {
            (
                (at.x / self.cell.width) as u16,
                (at.y / self.cell.height) as u16,
            )
        })
    }

    /// The scrollbar's thumb, if there's anything to scroll.
    #[expect(clippy::cast_precision_loss, reason = "a place on a scrollbar")]
    fn thumb(&self, frame: &Frame) -> Option<Bounds<Pixels>> {
        let scroll = frame.scroll;
        if scroll.total <= scroll.shown {
            return None;
        }
        let track = self.bounds.size.height;
        let height = (track * (scroll.shown as f32 / scroll.total as f32)).max(px(24.));
        let top = (track - height) * (scroll.offset as f32 / (scroll.total - scroll.shown) as f32);
        Some(Bounds::new(
            point(self.bounds.right() - SCROLLBAR, self.bounds.top() + top),
            size(SCROLLBAR, height),
        ))
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a place on a scrollbar"
    )]
    fn scroll_with(&self, at: Point<Pixels>, frame: &Frame) {
        let (Some(held), Some(thumb)) = (self.scrolling, self.thumb(frame)) else {
            return;
        };
        let room = self.bounds.size.height - thumb.size.height;
        let part = ((at.y - held - self.bounds.top()) / room).clamp(0.0, 1.0);
        let rows = frame.scroll.total - frame.scroll.shown;
        self.session
            .scroll_to((part * rows as f32).round() as usize);
    }

    /// Fits the program's screen to the pane.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a pane is a few thousand pixels at most"
    )]
    fn fit(&mut self, bounds: Bounds<Pixels>, cell: Cell) {
        self.bounds = bounds;
        self.cell = cell;
        let room = |all: Pixels, one: Pixels, least: f32| {
            ((all - PADDING * 2.) / one).floor().clamp(least, 1_000.) as u16
        };
        let grid = Grid {
            columns: room(bounds.size.width, cell.width, 10.),
            rows: room(bounds.size.height, cell.height, 2.),
            cell_width: cell.width.into(),
            cell_height: cell.height.into(),
        };
        if self.grid != Some(grid) {
            self.grid = Some(grid);
            self.session.resize(grid);
        }
    }

    /// The line's text, from the frame before if it's the same line.
    fn prepare(
        &mut self,
        line: &Arc<Line>,
        kept: &mut HashMap<usize, Rc<Drawn>>,
        window: &Window,
        font: &Font,
        size: Pixels,
    ) -> Rc<Drawn> {
        let key = Arc::as_ptr(line) as usize;
        let drawn = kept
            .get(&key)
            .cloned()
            .or_else(|| self.drawn.get(&key).cloned())
            .unwrap_or_else(|| {
                let parts = line
                    .runs
                    .iter()
                    .filter(|run| !run.text.trim().is_empty())
                    .map(|run| {
                        let style = TextRun {
                            len: run.text.len(),
                            font: Font {
                                weight: if run.style.bold {
                                    FontWeight::BOLD
                                } else {
                                    font.weight
                                },
                                style: if run.style.italic {
                                    FontStyle::Italic
                                } else {
                                    FontStyle::Normal
                                },
                                ..font.clone()
                            },
                            color: if run.style.faint {
                                color(run.style.color).opacity(0.6)
                            } else {
                                color(run.style.color)
                            },
                            background_color: None,
                            underline: run.style.underline.then(|| UnderlineStyle {
                                thickness: px(1.),
                                ..Default::default()
                            }),
                            strikethrough: run.style.strikethrough.then(|| StrikethroughStyle {
                                thickness: px(1.),
                                ..Default::default()
                            }),
                        };
                        let shaped = window.text_system().shape_line(
                            run.text.clone().into(),
                            size,
                            &[style],
                            Some(self.cell.width),
                        );
                        (run.column, shaped)
                    })
                    .collect();
                Rc::new(Drawn {
                    line: line.clone(),
                    parts,
                })
            });
        debug_assert!(Arc::ptr_eq(&drawn.line, line));
        kept.insert(key, drawn.clone());
        drawn
    }

    fn question(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let text = self.asking.as_ref()?;
        let lines = text.trim_end().lines().count();
        let says = if lines > 1 {
            format!("Pasting these {lines} lines can run them right away.")
        } else {
            "Pasting this can run it right away.".to_string()
        };
        Some(
            div()
                .key_context("TerminalAsksAboutPaste")
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .bg(cx.theme().popover)
                .border_b_1()
                .border_color(cx.theme().border)
                .text_sm()
                .child(div().flex_1().child(says))
                .child(
                    Button::new("dont-paste")
                        .small()
                        .ghost()
                        .label("Don't paste")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dont_paste(&DontPaste, window, cx);
                        })),
                )
                .child(
                    Button::new("paste-anyway")
                        .small()
                        .primary()
                        .label("Paste")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.paste_anyway(&PasteAnyway, window, cx);
                        })),
                ),
        )
    }
}

fn name_of(folder: &Path) -> SharedString {
    folder
        .file_name()
        .map_or_else(
            || folder.display().to_string(),
            |name| name.to_string_lossy().into(),
        )
        .into()
}

fn color(Rgb(r, g, b): Rgb) -> Hsla {
    Rgba {
        r: f32::from(r) / 255.,
        g: f32::from(g) / 255.,
        b: f32::from(b) / 255.,
        a: 1.,
    }
    .into()
}

const fn mods(modifiers: Modifiers) -> Mods {
    Mods {
        shift: modifiers.shift,
        alt: modifiers.alt,
        ctrl: modifiers.control,
        cmd: modifiers.platform,
    }
}

impl EntityInputHandler for Terminal {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.composing.is_empty()).then(|| 0..self.composing.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.composing.clear();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing.clear();
        if self.asking.is_none() && !text.is_empty() {
            self.session.text(text);
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing = text.into();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cursor = self.session.frame().cursor?;
        Some(Bounds::new(
            self.origin()
                + point(
                    self.cell.width * f32::from(cursor.column),
                    self.cell.height * f32::from(cursor.row),
                ),
            size(self.cell.width, self.cell.height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for Terminal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        div()
            .id("terminal")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .bg(cx.theme().background)
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::paste_anyway))
            .on_action(cx.listener(Self::dont_paste))
            .on_action(cx.listener(|this, _: &SelectAll, _, _| this.session.select_all()))
            .on_action(cx.listener(|this, _: &Clear, _, _| this.session.clear()))
            .on_action(cx.listener(|this, _: &SendTab, _, _| {
                this.send_key("tab", Mods::default());
            }))
            .on_action(cx.listener(|this, _: &SendBackTab, _, _| {
                let shift = Mods {
                    shift: true,
                    ..Mods::default()
                };
                this.send_key("tab", shift);
            }))
            .on_key_down(cx.listener(Self::key))
            .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, cx| {
                this.hover(event.modifiers, cx);
            }))
            // Files dropped here are typed as paths, as in Terminal.app.
            .on_drop(cx.listener(|this, files: &ExternalPaths, window, cx| {
                let paths: Vec<String> = files.paths().iter().map(|path| quoted(path)).collect();
                this.session.paste(paths.join(" "), true);
                window.focus(&this.focus, cx);
            }))
            .child(Screen {
                terminal: this.clone(),
            })
            .children(self.question(cx))
            .context_menu(move |menu, window, cx| {
                let terminal = this.read(cx);
                let theirs = terminal.session.frame().takes_mouse && !window.modifiers().shift;
                menu.when(!theirs, |menu| {
                    menu.action_context(terminal.focus.clone())
                        .menu("Copy", Box::new(Copy))
                        .menu("Paste", Box::new(Paste))
                        .menu("Select all", Box::new(SelectAll))
                        .separator()
                        .menu("Clear", Box::new(Clear))
                })
            })
    }
}

/// A path as a shell reads it back.
fn quoted(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = |c: char| c.is_alphanumeric() || "/._-+@%:,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.into_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Draws the cells.
struct Screen {
    terminal: Entity<Terminal>,
}

struct Prepared {
    frame: Arc<Frame>,
    lines: Vec<Rc<Drawn>>,
    cell: Cell,
    hitbox: Hitbox,
    /// The letter under a solid cursor, in the background's colour.
    under: Option<ShapedLine>,
    composing: Option<ShapedLine>,
    link: Vec<Place>,
    thumb: Option<Bounds<Pixels>>,
}

impl Element for Screen {
    type RequestLayoutState = ();
    type PrepaintState = Prepared;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            ..Default::default()
        };
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Prepared {
        let family = cx.theme().mono_font_family.clone();
        let text_size = cx.theme().mono_font_size;
        let font = Font {
            family: family.clone(),
            features: FontFeatures::disable_ligatures(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        };
        let text = window.text_system();
        let id = text.resolve_font(&font);
        let cell = Cell {
            width: text.ch_advance(id, text_size).unwrap_or(px(8.)),
            height: (text.ascent(id, text_size) + text.descent(id, text_size).abs()).ceil(),
        };
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let focused = self.terminal.read(cx).focus.is_focused(window);
        self.terminal.update(cx, |this, cx| {
            this.fit(bounds, cell);
            if this.drawn_for.as_ref() != Some(&(family.clone(), text_size)) {
                this.drawn_for = Some((family, text_size));
                this.drawn.clear();
            }
            let frame = this.session.frame();
            let mut kept = HashMap::with_capacity(frame.lines.len());
            let lines = frame
                .lines
                .iter()
                .map(|line| this.prepare(line, &mut kept, window, &font, text_size))
                .collect();
            this.drawn = kept;
            let shape = |text: String, color: Hsla, underline: bool| {
                let run = TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: underline.then(|| UnderlineStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    strikethrough: None,
                };
                window
                    .text_system()
                    .shape_line(text.into(), text_size, &[run], None)
            };
            let under = frame
                .cursor
                .filter(|cursor| focused && cursor.shape == CursorShape::Block)
                .and_then(|cursor| letter_at(&frame, cursor))
                .map(|letter| shape(letter, cx.theme().background, false));
            let composing = (!this.composing.is_empty())
                .then(|| shape(this.composing.clone(), cx.theme().foreground, true));
            Prepared {
                lines,
                cell,
                hitbox,
                under,
                composing,
                link: this
                    .link
                    .as_ref()
                    .map(|(places, _)| places.clone())
                    .unwrap_or_default(),
                thumb: this.thumb(&frame),
                frame,
            }
        })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (): &mut (),
        prepared: &mut Prepared,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.terminal.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.terminal.clone()),
            cx,
        );
        window.set_cursor_style(
            if prepared.link.is_empty() {
                if prepared.frame.takes_mouse {
                    CursorStyle::Arrow
                } else {
                    CursorStyle::IBeam
                }
            } else {
                CursorStyle::PointingHand
            },
            &prepared.hitbox,
        );
        let focused = focus.is_focused(window);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            draw(prepared, bounds, focused, window, cx);
        });
        self.listen(&prepared.hitbox, window);
    }
}

impl Screen {
    fn listen(&self, hitbox: &Hitbox, window: &mut Window) {
        let (terminal, over) = (self.terminal.clone(), hitbox.clone());
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && over.is_hovered(window) {
                terminal.update(cx, |this, cx| this.mouse_down(event, window, cx));
            }
        });
        let terminal = self.terminal.clone();
        let over = hitbox.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                terminal.update(cx, |this, _| {
                    if over.is_hovered(window) || this.selecting || this.scrolling.is_some() {
                        this.mouse_up(event);
                    }
                });
            }
        });
        let (terminal, over) = (self.terminal.clone(), hitbox.clone());
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let over = over.is_hovered(window);
                terminal.update(cx, |this, cx| this.mouse_move(event, over, cx));
            }
        });
        let (terminal, over) = (self.terminal.clone(), hitbox.clone());
        window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && over.should_handle_scroll(window) {
                terminal.update(cx, |this, _| this.wheel(event));
                cx.stop_propagation();
            }
        });
    }
}

/// The letter the cursor is on.
fn letter_at(frame: &Frame, cursor: Cursor) -> Option<String> {
    let line = frame.lines.get(usize::from(cursor.row))?;
    let run = line.runs.iter().find(|run| {
        (run.column..run.column + run.columns).contains(&cursor.column) && !run.text.is_empty()
    })?;
    if run.text.chars().count() != usize::from(run.columns) {
        // Wide letters and ones with accents are runs of their own.
        return Some(run.text.clone());
    }
    let letter = run
        .text
        .chars()
        .nth(usize::from(cursor.column - run.column))?;
    (letter != ' ').then(|| letter.to_string())
}

fn draw(
    prepared: &Prepared,
    bounds: Bounds<Pixels>,
    focused: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Prepared {
        frame, lines, cell, ..
    } = prepared;
    let theme = cx.theme();
    let (ink, selection, thumb) = (theme.caret, theme.selection, theme.scrollbar_thumb);
    let origin = bounds.origin + point(PADDING, PADDING);
    let place = |columns: &Range<u16>, row: usize| {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a screen has a few hundred rows"
        )]
        let top = cell.height * row as f32;
        Bounds::new(
            origin + point(cell.width * f32::from(columns.start), top),
            size(
                cell.width * f32::from(columns.end - columns.start),
                cell.height,
            ),
        )
    };
    window.paint_quad(fill(bounds, color(frame.background)));
    for (row, line) in lines.iter().enumerate() {
        for (columns, shade) in &line.line.fills {
            window.paint_quad(fill(place(columns, row), color(*shade)));
        }
        if let Some(columns) = &line.line.selected {
            window.paint_quad(fill(place(columns, row), selection));
        }
    }
    let cursor = frame.cursor.map(|cursor| {
        let at = place(&(cursor.column..cursor.column + 1), usize::from(cursor.row));
        (cursor, at)
    });
    let cursor_color = frame.cursor_color.map_or(ink, color);
    for (row, line) in lines.iter().enumerate() {
        for (column, text) in &line.parts {
            let at = place(&(*column..*column), row).origin;
            // Fails only for a font that's gone, and then there's nothing to
            // draw it with.
            let _ = text.paint(at, cell.height, TextAlign::Left, None, window, cx);
        }
    }
    if let Some((cursor, at)) = cursor
        && prepared.composing.is_none()
    {
        let thick = px(2.);
        match cursor.shape {
            _ if !focused => window.paint_quad(outline(at, cursor_color, BorderStyle::Solid)),
            CursorShape::Hollow => window.paint_quad(outline(at, cursor_color, BorderStyle::Solid)),
            CursorShape::Block => window.paint_quad(fill(at, cursor_color)),
            CursorShape::Bar => window.paint_quad(fill(
                Bounds::new(at.origin, size(thick, at.size.height)),
                cursor_color,
            )),
            CursorShape::Underline => window.paint_quad(fill(
                Bounds::new(
                    point(at.left(), at.bottom() - thick),
                    size(at.size.width, thick),
                ),
                cursor_color,
            )),
        }
        if let Some(letter) = &prepared.under {
            let _ = letter.paint(at.origin, cell.height, TextAlign::Left, None, window, cx);
        }
    }
    if let (Some(text), Some((_, at))) = (&prepared.composing, cursor) {
        window.paint_quad(fill(
            Bounds::new(at.origin, size(text.width(), at.size.height)),
            color(frame.background),
        ));
        let _ = text.paint(at.origin, cell.height, TextAlign::Left, None, window, cx);
    }
    for (row, columns) in &prepared.link {
        let at = place(columns, usize::from(*row));
        window.paint_quad(fill(
            Bounds::new(
                point(at.left(), at.bottom() - px(1.)),
                size(at.size.width, px(1.)),
            ),
            ink,
        ));
    }
    if let Some(at) = prepared.thumb {
        window.paint_quad(fill(
            Bounds::new(
                at.origin + point(px(3.), px(0.)),
                size(px(4.), at.size.height),
            ),
            thumb,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{Path, quoted};

    #[test]
    fn dropped_files_are_quoted_for_the_shell() {
        assert_eq!(quoted(Path::new("/a/b-c.rs")), "/a/b-c.rs");
        assert_eq!(quoted(Path::new("/a/it's here")), r"'/a/it'\''s here'");
        assert_eq!(quoted(Path::new("/a/$(rm)")), "'/a/$(rm)'");
    }
}
