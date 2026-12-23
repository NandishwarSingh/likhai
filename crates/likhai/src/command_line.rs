//! A # command while it's typed: the menu at the cursor, and what the command
//! would be about.

use std::ops::Range;
use std::time::Duration;

use gpui_kit::component::input::{
    EditorState, InputEdit, InputEditsEvent, InputEvent, Rope, RopeExt as _,
};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_commands::parse::{self, Command, Name, Place, Typed};

use crate::code;
use crate::popup::AtCursor;
use crate::scope::{self, Scope};

/// No command is longer than this. It keeps a file that is one long line quick.
const LONGEST: usize = 2_000;
const PATIENT: Duration = Duration::from_secs(1);
/// How long Enter may wait when the command was typed faster than its file
/// could be read.
const HURRIED: Duration = Duration::from_millis(30);

/// A command to run. The rows are those of the text without the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub command: Command,
    pub rows: Option<Range<usize>>,
}

/// The line with the command on it.
#[derive(Clone)]
struct Line {
    text: String,
    row: usize,
    /// The cursor, in bytes from the start of the line.
    cursor: usize,
    /// All the rest of the file.
    others: Rope,
}

/// What the command would be about.
struct Known {
    others: Rope,
    row: usize,
    indent: usize,
    scope: Scope,
}

struct Menu {
    typed: Typed,
    selected: usize,
    /// The arrow keys were used, so Enter takes the name.
    moved: bool,
}

/// Lines that were selected, and what was typed since.
struct Picked {
    range: Range<usize>,
    typed: Option<Range<usize>>,
}

pub struct CommandLine {
    editor: Entity<EditorState>,
    language: &'static str,
    line: Option<Line>,
    known: Option<Known>,
    menu: Option<Menu>,
    picked: Option<Picked>,
    reading: Option<Task<()>>,
    _subscriptions: [Subscription; 3],
}

impl EventEmitter<Run> for CommandLine {}

impl CommandLine {
    pub fn new(
        editor: &Entity<EditorState>,
        language: &'static str,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = [
            cx.subscribe(editor, |this, _, event: &InputEditsEvent, cx| {
                this.edited(event, cx);
            }),
            cx.subscribe(editor, |this, _, event, cx| {
                if matches!(event, InputEvent::Blur) {
                    this.close(cx);
                }
            }),
            cx.observe(editor, |this, _, cx| this.moved(cx)),
        ];
        Self {
            editor: editor.clone(),
            language,
            line: None,
            known: None,
            menu: None,
            picked: None,
            reading: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn set_language(&mut self, language: &'static str, cx: &mut Context<Self>) {
        self.language = language;
        self.known = None;
        self.close(cx);
    }

    /// The names in the menu, if it's open.
    pub fn names(&self) -> &[Name] {
        self.menu.as_ref().map_or(&[], |menu| &menu.typed.matches)
    }

    /// The rows it would be about, in the text without the command.
    pub fn rows(&self) -> Option<Range<usize>> {
        let known = self.known.as_ref()?;
        self.picked_rows(known).or_else(|| known.scope.rows.clone())
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.line = None;
        self.reading = None;
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    // What was selected before.

    fn moved(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let selections = editor.selections();
        if let [(range, _)] = &selections[..]
            && !range.is_empty()
        {
            self.picked = Some(Picked {
                range: range.clone(),
                typed: None,
            });
            return self.close(cx);
        }
        let Some(line) = &self.line else { return };
        // The word of an edit comes after this, and looks again.
        let row = editor.text().offset_to_point(editor.cursor()).row;
        if row != line.row {
            self.close(cx);
        }
    }

    fn edited(&mut self, event: &InputEditsEvent, cx: &mut Context<Self>) {
        for (edit, _) in event.edits() {
            let keeps = self.picked.as_mut().is_none_or(|picked| picked.shift(edit));
            if !keeps {
                self.picked = None;
            }
        }
        self.line = self.read_line(cx);
        self.show(cx);
        self.look(cx);
    }

    /// The selected rows, when the command is right above or under them.
    fn picked_rows(&self, known: &Known) -> Option<Range<usize>> {
        let picked = self.picked.as_ref()?;
        let command = self.line.as_ref()?.text.len() + 1;
        let start = known.others.line_start_offset(known.row);
        // From the text with the command in it to the one without.
        let without = |at: usize| {
            if at > start {
                at.saturating_sub(command)
            } else {
                at
            }
        };
        let (from, to) = (without(picked.range.start), without(picked.range.end));
        let row = |at: usize| known.others.offset_to_point(at.min(known.others.len())).row;
        let rows = row(from)..row(to.saturating_sub(1).max(from)) + 1;
        let between = if rows.start >= known.row {
            known.row..rows.start
        } else if rows.end <= known.row {
            rows.end..known.row
        } else {
            return None;
        };
        scope::only_blank(&known.others, between).then_some(rows)
    }

    // The command itself.

    /// The line at the cursor, if it could be a command.
    fn read_line(&self, cx: &App) -> Option<Line> {
        let editor = self.editor.read(cx);
        let [(range, _)] = &editor.selections()[..] else {
            return None;
        };
        if !range.is_empty() || !editor.is_editable() {
            return None;
        }
        let text = editor.text();
        let row = text.offset_to_point(range.start).row;
        let line = text.line_start_offset(row)..text.line_end_offset(row);
        if line.len() > LONGEST {
            return None;
        }
        let words = text.slice(line.clone()).to_string();
        // In front of other text it would take that along.
        if !words[range.start - line.start..].trim().is_empty() {
            return None;
        }
        let name = words.trim_start().strip_prefix('#')?;
        let name = name.split([' ', '\t', '!']).next().unwrap_or_default();
        let fits = |known: &Name| !name.is_empty() && known.word().starts_with(name);
        if !Name::ALL.iter().any(fits) {
            return None;
        }
        let mut others = text.clone();
        others.remove(code::whole_lines(text, line.clone()));
        Some(Line {
            cursor: range.start - line.start,
            text: words,
            row,
            others,
        })
    }

    /// Reads around the line for what the command is about, beside the window.
    fn look(&mut self, cx: &mut Context<Self>) {
        let Some(line) = &self.line else {
            self.reading = None;
            return;
        };
        if self.is_known() {
            return;
        }
        let (language, line) = (self.language, line.clone());
        let work = cx
            .background_executor()
            .spawn(async move { Known::read(&line, language, PATIENT) });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let known = work.await;
            this.update(cx, |this, cx| {
                this.known = Some(known);
                this.show(cx);
            })
            .ok();
        }));
    }

    fn is_known(&self) -> bool {
        let (Some(line), Some(known)) = (&self.line, &self.known) else {
            return false;
        };
        known.row == line.row && known.indent == line.indent() && known.others == line.others
    }

    /// Opens, narrows or closes the menu.
    fn show(&mut self, cx: &mut Context<Self>) {
        let typed = self.line.as_ref().filter(|_| self.is_known());
        let typed = typed.zip(self.known.as_ref()).and_then(|(line, known)| {
            parse::command_at(&line.text, line.cursor, self.language, known.scope.place)
        });
        let before = self.menu.take();
        let Some(typed) = typed else {
            if before.is_some() {
                cx.notify();
            }
            return;
        };
        let chosen = before
            .filter(|menu| menu.moved)
            .map(|menu| menu.typed.matches[menu.selected]);
        let same = typed.matches.iter().position(|name| Some(*name) == chosen);
        self.menu = Some(Menu {
            selected: same.unwrap_or(0),
            moved: same.is_some(),
            typed,
        });
        cx.notify();
    }

    /// Moves through the names. Gives false when there is nothing to choose.
    pub fn step(&mut self, rows: isize, cx: &mut Context<Self>) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        let count = menu.typed.matches.len();
        if count < 2 {
            return false;
        }
        let step = if rows > 0 { 1 } else { count - 1 };
        menu.selected = (menu.selected + step) % count;
        menu.moved = true;
        cx.notify();
        true
    }

    pub fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.menu.is_some();
        self.close(cx);
        open
    }

    pub fn tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let open = self.menu.is_some();
        self.complete(window, cx);
        open
    }

    /// Writes the whole name of the chosen command. Gives false when it's there
    /// already.
    fn complete(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let (Some(menu), Some(line)) = (&self.menu, &self.line) else {
            return false;
        };
        let name = menu.typed.matches[menu.selected].word();
        let range = menu.typed.range.clone();
        if line.text[range.clone()].trim_matches(['#', '!']) == name {
            return false;
        }
        self.editor.update(cx, |editor, cx| {
            let start = editor.text().line_start_offset(line.row);
            editor.set_selected_range(start + range.start..start + range.end, cx);
            editor.replace(format!("#{name} "), window, cx);
        });
        true
    }

    /// Enter runs a command that is all there. Gives false when it's only the
    /// end of a line.
    pub fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Closed with Escape, or not written just now.
        if self.line.is_none() {
            return false;
        }
        let chosen = self.menu.as_ref().is_some_and(|menu| menu.moved);
        self.line = self.read_line(cx);
        let Some(line) = self.line.clone() else {
            return false;
        };
        if !self.is_known() {
            // Not even a hint that it is one: then it's too early to wait.
            if parse::run(&line.text, self.language, Place::Code).is_none() {
                return false;
            }
            self.known = Some(Known::read(&line, self.language, HURRIED));
        }
        let place = self.known.as_ref().map(|known| known.scope.place);
        let place = place.unwrap_or(Place::String);
        let Some(command) = parse::run(&line.text, self.language, place) else {
            if chosen {
                self.complete(window, cx);
            }
            return chosen;
        };
        let rows = self.rows();
        self.close(cx);
        self.picked = None;
        self.editor.update(cx, |editor, cx| {
            code::put(editor, &line.others.to_string(), window, cx);
            let row = line
                .row
                .min(line.others.offset_to_point(line.others.len()).row);
            let start = editor.text().line_start_offset(row);
            editor.set_selected_range(start..start, cx);
        });
        cx.emit(Run { command, rows });
        true
    }

    fn about(&self, name: Name) -> String {
        if name == Name::Model {
            return "choose who answers".into();
        }
        let picked = self.known.as_ref().and_then(|it| self.picked_rows(it));
        let selected = if picked.is_some() { "selected " } else { "" };
        let Some(rows) = self.rows() else {
            return "there is no code here".into();
        };
        match rows.len() {
            1 => format!("{selected}line {}", self.shown(rows.start)),
            _ => format!(
                "{selected}lines {} to {}",
                self.shown(rows.start),
                self.shown(rows.end - 1)
            ),
        }
    }

    /// The number a row has while the command is still there.
    fn shown(&self, row: usize) -> usize {
        let command = self.known.as_ref().map_or(0, |known| known.row);
        row + 1 + usize::from(row >= command)
    }
}

impl Line {
    fn indent(&self) -> usize {
        self.text.len() - self.text.trim_start().len()
    }
}

impl Known {
    fn read(line: &Line, language: &str, budget: Duration) -> Self {
        let indent = line.indent();
        Self {
            others: line.others.clone(),
            row: line.row,
            indent,
            scope: scope::find(&line.others, language, line.row, indent, budget),
        }
    }
}

impl Picked {
    /// Moves along with an edit. Gives false when it's over: the edit was in
    /// it, or somewhere else than the one before.
    fn shift(&mut self, edit: &InputEdit) -> bool {
        let (start, old, new) = (edit.start_byte, edit.old_end_byte, edit.new_end_byte);
        if old <= self.range.start {
            let shift = |at: usize| at - old + new;
            self.range = shift(self.range.start)..shift(self.range.end);
        } else if start < self.range.end {
            return false;
        }
        let typed = match &self.typed {
            None => start..new,
            Some(typed) if start <= typed.end && old >= typed.start => {
                start.min(typed.start)..new.max((typed.end + new).saturating_sub(old))
            }
            Some(_) => return false,
        };
        self.typed = Some(typed);
        true
    }
}

impl Render for CommandLine {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (Some(menu), Some(line)) = (&self.menu, &self.line) else {
            return Empty.into_any_element();
        };
        let theme = cx.theme();
        let system = window.text_system();
        let family = system.resolve_font(&font(theme.mono_font_family.clone()));
        let size = theme.mono_font_size;
        let letter = system.ch_advance(family, size).unwrap_or(size * 0.6);
        let typed = line.text.get(menu.typed.range.start..line.cursor);
        let typed = typed.map_or(0, |text| text.chars().count());
        // The names start where the # is.
        let back = letter * typed as f32 + px(9.);
        let whole = menu.typed.matches.len() == 1;
        let rows = menu.typed.matches.iter().enumerate().map(|(row, name)| {
            let selected = row == menu.selected;
            let hover = theme.list_hover;
            h_flex()
                .id(("command", row))
                .h(px(23.))
                .px_2()
                .gap_3()
                .whitespace_nowrap()
                .when(selected && !whole, |line| line.bg(theme.list_active))
                .when(!selected, |line| line.hover(move |line| line.bg(hover)))
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .child(format!("#{}", name.word())),
                )
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(self.about(*name)),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(menu) = &mut this.menu {
                        menu.selected = row;
                    }
                    if !this.complete(window, cx) {
                        this.enter(window, cx);
                    }
                }))
        });
        let list = v_flex()
            .id("commands")
            .debug_selector(|| "commands".into())
            .occlude()
            .py_1()
            .text_xs()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .shadow_md()
            .children(rows);
        // Without `flex` it would be as wide as the window.
        let list = div().flex().child(list);
        let popup = AtCursor::new(self.editor.clone(), back, list);
        deferred(popup).with_priority(1).into_any_element()
    }
}
