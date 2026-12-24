//! One open file: its editor, whether it has changes, and saving it.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    self, Editor, EditorState, InputEvent, Position, Rope, RopeExt as _,
};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_files::Leftover;
use likhai_files::save::{self, Format, Loaded, SaveError, Stamp};

use crate::command_line::{CommandLine, Run};
use crate::completions::PAGE;
use crate::copies::{Copies, Unsaved};
use crate::helper::{Helper, HelperEvent, Target};
use crate::servers::Servers;
use crate::{code, keymap, languages, scope};

/// How long finding the piece of code at the cursor may take. Longer than
/// that, and it goes by the empty lines.
const PATIENT: Duration = Duration::from_millis(100);
/// How long after a change its copy is made. What's typed in the meantime is
/// in it too.
const COPY_AFTER: Duration = Duration::from_millis(500);

pub enum DocumentEvent {
    /// Its name, or whether it has unsaved changes.
    Changed,
    Saved,
    /// It was written for the first time or under a new name.
    Moved,
    /// The place where something is defined.
    GoTo(Target),
    Say(SharedString),
    /// A # command that was typed in it.
    Run(Run),
}

/// How the file on disk compares with the one that was opened.
enum Disk {
    Same,
    /// Something else wrote it while there were unsaved changes here.
    Changed(Box<Loaded>),
    Deleted,
}

/// The copy of a document's unsaved text, for after a crash.
struct Copy {
    copies: Copies,
    id: String,
    /// Something changed since the last one.
    due: bool,
    /// The next one is on its way.
    coming: bool,
    /// There may be one on disk.
    made: bool,
    /// The one a crash left behind, until there's a new one.
    left: Option<String>,
}

pub struct Document {
    path: Option<PathBuf>,
    name: SharedString,
    language: &'static str,
    editor: Entity<EditorState>,
    format: Format,
    /// Nothing for a file that isn't on disk yet.
    stamp: Option<Stamp>,
    /// The text on disk, to tell whether there is anything to save.
    saved: Rope,
    changed: bool,
    disk: Disk,
    /// nano's mark: where the selection that the arrow keys extend began.
    mark: Option<usize>,
    /// The cursor was sent somewhere, and the next frame has to scroll there.
    show_cursor: bool,
    /// Closes when the last save that was started is over.
    saving: Option<async_channel::Receiver<()>>,
    /// Terminals that go on when this is closed.
    waiting: Vec<likhai_cli::Waiting>,
    servers: Option<Entity<Servers>>,
    /// Knows the language. Nothing for a file without one.
    helper: Option<(Entity<Helper>, Subscription)>,
    command_line: Entity<CommandLine>,
    copy: Option<Copy>,
    _changes: Subscription,
    _commands: Subscription,
}

impl EventEmitter<DocumentEvent> for Document {}

impl Focusable for Document {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.read(cx).focus_handle(cx)
    }
}

impl Document {
    /// Keeps a terminal waiting until this is closed.
    pub fn keep_waiting(&mut self, waiting: likhai_cli::Waiting) {
        self.waiting.push(waiting);
    }

    /// The app ends, which closes everything.
    pub fn let_go(&mut self) {
        self.waiting.clear();
    }

    /// A file that was read from `path`.
    pub fn open(path: PathBuf, file: Loaded, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut document = Self::with_text(&file.text, Some(path), window, cx);
        document.format = file.format();
        document.stamp = Some(file.stamp);
        if file.read_only {
            document
                .editor
                .update(cx, |editor, cx| editor.set_readonly(true, cx));
        }
        document
    }

    /// An empty file, which has a path when one was asked for by name.
    pub fn new_file(path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_text("", path, window, cx)
    }

    fn with_text(
        text: &str,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let language = path.as_deref().map_or("text", languages::of);
        let editor = cx.new(|cx| code::editor(text.to_owned(), language, window, cx));
        let changes = cx.subscribe_in(&editor, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.mark = None;
                this.compare(cx);
            }
        });
        let command_line = cx.new(|cx| CommandLine::new(&editor, language, cx));
        let commands = cx.subscribe(&command_line, |_, _, run: &Run, cx| {
            cx.emit(DocumentEvent::Run(run.clone()));
        });
        Self {
            name: name_of(path.as_deref()),
            path,
            language,
            saved: editor.read(cx).text().clone(),
            editor,
            format: Format::default(),
            stamp: None,
            changed: false,
            disk: Disk::Same,
            mark: None,
            show_cursor: false,
            saving: None,
            waiting: Vec::new(),
            servers: None,
            helper: None,
            command_line,
            copy: None,
            _changes: changes,
            _commands: commands,
        }
    }

    /// Has a language server read along, if there is one for this file.
    pub fn connect(
        &mut self,
        servers: Entity<Servers>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.servers = Some(servers);
        self.find_helper(window, cx);
    }

    /// The file is closed, whoever still looks at it.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.disconnect(cx);
        self.forget_copy();
        self.copy = None;
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        if let Some((helper, _)) = self.helper.take() {
            helper.update(cx, |helper, cx| helper.leave(cx));
        }
    }

    fn find_helper(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The old one goes first, because its server hears of that.
        self.disconnect(cx);
        let (Some(path), Some(servers)) = (&self.path, &self.servers) else {
            return;
        };
        let helper = Helper::new(path, &self.editor, servers, window, cx);
        self.helper = helper.map(|helper| {
            let events = cx.subscribe(&helper, |_, _, event, cx| {
                cx.emit(match event {
                    HelperEvent::GoTo(target) => DocumentEvent::GoTo(target.clone()),
                    HelperEvent::Say(text) => DocumentEvent::Say(text.clone()),
                });
            });
            (helper, events)
        });
    }

    pub fn helper(&self) -> Option<&Entity<Helper>> {
        self.helper.as_ref().map(|(helper, _)| helper)
    }

    /// Goes to the next error or the one before, and says what it is.
    pub fn step_problem(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(helper) = self.helper().cloned() else {
            return;
        };
        let Some(at) = helper.read(cx).next_problem(forward, cx) else {
            cx.emit(DocumentEvent::Say("Nothing is wrong in this file".into()));
            return;
        };
        self.editor
            .update(cx, |editor, cx| editor.set_selected_range(at..at, cx));
        self.show_cursor = true;
        window.focus(&self.focus_handle(cx), cx);
        helper.update(cx, Helper::show_problem);
        cx.notify();
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn name(&self) -> SharedString {
        self.name.clone()
    }

    pub fn language(&self) -> &'static str {
        self.language
    }

    pub fn editor(&self) -> &Entity<EditorState> {
        &self.editor
    }

    /// Whether closing it would lose something.
    pub fn has_changes(&self) -> bool {
        self.changed
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        self.path.is_none() && self.editor.read(cx).text().len() == 0
    }

    pub fn is_marking(&self) -> bool {
        self.mark.is_some()
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).text();
        let new_file = self.stamp.is_none() && text.len() > 0;
        let changed = new_file || text.len() != self.saved.len() || *text != self.saved;
        if changed {
            self.copy_soon(cx);
        } else {
            self.forget_copy();
        }
        if changed != self.changed {
            self.changed = changed;
            cx.emit(DocumentEvent::Changed);
            cx.notify();
        }
    }

    /// Has copies made of unsaved text from now on.
    pub fn keep_copies(&mut self, copies: Copies, cx: &mut Context<Self>) {
        self.copy = Some(Copy {
            id: copies.next_id(),
            copies,
            due: false,
            coming: false,
            made: false,
            left: None,
        });
        self.compare(cx);
    }

    fn copy_soon(&mut self, cx: &mut Context<Self>) {
        let Some(copy) = &mut self.copy else { return };
        copy.due = true;
        if std::mem::replace(&mut copy.coming, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let mut wait = COPY_AFTER;
            loop {
                cx.background_executor().timer(wait).await;
                let Ok(Some(copied)) = this.update(cx, |this, cx| {
                    let copied = this.copy_now(cx);
                    if let (None, Some(copy)) = (&copied, &mut this.copy) {
                        copy.coming = false;
                    }
                    copied
                }) else {
                    return;
                };
                let started = Instant::now();
                if let Ok(Err(error)) = copied.recv().await {
                    this.update(cx, |this, cx| this.complain(&error, cx)).ok();
                }
                // A very large text shouldn't keep the disk busy all the time.
                wait = COPY_AFTER.max(started.elapsed() * 10);
            }
        })
        .detach();
    }

    /// Makes a copy if there's something new to keep. The answer comes when
    /// it's on disk.
    pub fn copy_now(&mut self, cx: &App) -> Option<async_channel::Receiver<Result<()>>> {
        let copy = self.copy.as_mut()?;
        if !std::mem::take(&mut copy.due) {
            return None;
        }
        copy.made = true;
        let editor = self.editor.read(cx);
        let unsaved = Unsaved {
            path: self.path.clone(),
            base: self.stamp,
            text: editor.text().clone(),
            cursor: editor.cursor(),
            instead_of: copy.left.take(),
        };
        Some(copy.copies.keep(&copy.id, unsaved))
    }

    fn forget_copy(&mut self) {
        let Some(copy) = &mut self.copy else { return };
        copy.due = false;
        if std::mem::take(&mut copy.made) {
            copy.copies.forget(&copy.id);
        }
        if let Some(left) = copy.left.take() {
            copy.copies.forget(&left);
        }
    }

    fn complain(&self, error: &anyhow::Error, cx: &mut Context<Self>) {
        let first = self
            .copy
            .as_ref()
            .is_some_and(|copy| copy.copies.may_complain());
        if first {
            let text = format!("A crash would lose unsaved text: {error:#}");
            cx.emit(DocumentEvent::Say(text.into()));
        }
    }

    /// Puts unsaved text back that a crash left behind, as one step to undo.
    /// `file` is what's on disk now.
    pub fn recover(
        &mut self,
        leftover: Leftover,
        file: Option<Loaded>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if leftover.disk_changed {
            // Saving it would undo what somebody else did, so it asks first.
            self.stamp = leftover.base;
            self.disk = match file {
                Some(file) => Disk::Changed(file.into()),
                // Not text any more. Saving will say so.
                None if self.path.as_deref().is_some_and(Path::exists) => Disk::Same,
                None => Disk::Deleted,
            };
        }
        if let Some(copy) = &mut self.copy {
            copy.left = Some(leftover.id);
        }
        self.put(&leftover.text, window, cx);
        self.editor.update(cx, |editor, cx| {
            let at = leftover.cursor.min(editor.text().len());
            editor.set_selected_range(at..at, cx);
        });
        self.show_cursor = true;
        self.compare(cx);
        cx.notify();
    }

    /// Lines and columns count from 1, the way people and compilers do.
    pub fn go_to(&mut self, line: u32, column: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let place = Position::new(line.saturating_sub(1), column.saturating_sub(1));
            editor.set_cursor_position(place, window, cx);
        });
        self.show_cursor = true;
        cx.notify();
    }

    /// Puts the cursor at the start of a line and leaves the keyboard where it
    /// is, which the editor's own way doesn't.
    pub fn show_line(&mut self, line: u32, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let place = Position::new(line.saturating_sub(1), 0);
            let offset = editor.text().position_to_offset(&place);
            editor.set_selected_range(offset..offset, cx);
        });
        self.show_cursor = true;
        cx.notify();
    }

    /// Scrolls to the cursor when it's out of sight, and puts it a third of
    /// the way down, with what's around it in view.
    fn scroll_to_cursor(&self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let (Some(height), Some(rows)) = (editor.line_height(), editor.visible_row_range())
            else {
                return;
            };
            let row = editor.cursor_position().line as usize;
            if (rows.start..rows.end.saturating_sub(2)).contains(&row) {
                return;
            }
            let top = row.saturating_sub(rows.len() / 3);
            editor.set_scroll_offset(point(px(0.), height * -(top as f32)), cx);
        });
    }

    /// The line and column of the cursor, from 1, and how many letters are
    /// selected.
    pub fn place(&self, cx: &App) -> (u32, u32, usize) {
        let editor = self.editor.read(cx);
        let place = editor.cursor_position();
        let selected = editor
            .selections()
            .iter()
            .map(|(range, _)| editor.text().slice(range.clone()).chars().count())
            .sum();
        (place.line + 1, place.character + 1, selected)
    }

    /// The lines a selection touches, whole, with the first and last one's
    /// numbers from 1. None when nothing is selected.
    pub fn selected_lines(&self, cx: &App) -> Option<(String, u32, u32)> {
        let editor = self.editor.read(cx);
        let text = editor.text();
        let selections = editor.selections();
        let start = selections.iter().map(|(range, _)| range.start).min()?;
        let end = selections.iter().map(|(range, _)| range.end).max()?;
        if start == end {
            return None;
        }
        let first = text.offset_to_point(start).row;
        let end = text.offset_to_point(end);
        // Up to the very start of a line doesn't take that line in.
        let last = if end.column == 0 {
            end.row - 1
        } else {
            end.row
        };
        let lines = text.line_start_offset(first)..text.line_end_offset(last);
        let number = |row: usize| u32::try_from(row + 1).unwrap_or(u32::MAX);
        Some((text.slice(lines).to_string(), number(first), number(last)))
    }

    pub fn command_line(&self) -> &Entity<CommandLine> {
        &self.command_line
    }

    /// The rows that are selected, or those of the piece of code at the cursor.
    pub fn rows_here(&self, cx: &App) -> Option<Range<usize>> {
        if let Some((_, first, last)) = self.selected_lines(cx) {
            return Some(first as usize - 1..last as usize);
        }
        let editor = self.editor.read(cx);
        let row = editor.text().offset_to_point(editor.cursor()).row;
        scope::find(editor.text(), self.language, row, 0, PATIENT).rows
    }

    /// The file was renamed or moved in the tree.
    pub fn set_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.name = name_of(Some(&path));
        let language = languages::of(&path);
        if language != self.language {
            self.language = language;
            self.editor
                .update(cx, |editor, cx| editor.set_highlighter(language, cx));
            self.command_line
                .update(cx, |line, cx| line.set_language(language, cx));
        }
        self.path = Some(path);
        self.find_helper(window, cx);
        // Its copy has the old path.
        self.compare(cx);
        cx.emit(DocumentEvent::Moved);
        cx.notify();
    }

    /// Writes the file. The answer says whether it's on disk now; when it
    /// isn't, the reason is already on screen.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        self.write(false, window, cx)
    }

    /// Writes it under another path, asking nothing: the panel that picked the
    /// name has already asked about replacing.
    pub fn save_as(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        self.stamp = None;
        self.set_path(path, window, cx);
        self.write(true, window, cx)
    }

    fn write(&mut self, anyway: bool, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        let text = self.editor.read(cx).text().clone();
        let (saving, saved) = async_channel::bounded(1);
        let earlier = self.saving.replace(saved);
        cx.spawn_in(window, async move |this, cx| {
            let _saving = saving;
            // Two saves in a row land in order, and the second knows what the
            // first one left on disk.
            if let Some(earlier) = earlier {
                let _ = earlier.recv().await;
            }
            let written = text.clone();
            let Ok(work) = this.update(cx, |this, cx| this.put_on_disk(text, anyway, cx)) else {
                return false;
            };
            let result = work.await;
            this.update_in(cx, |this, window, cx| {
                this.after_write(result, written, window, cx)
            })
            .unwrap_or(false)
        })
    }

    fn put_on_disk(&self, text: Rope, anyway: bool, cx: &App) -> Task<Result<Stamp, SaveError>> {
        // Without a path it's asked for before this.
        let path = self.path.clone().unwrap_or_default();
        let (format, stamp) = (self.format.clone(), self.stamp);
        cx.background_executor().spawn(async move {
            let text = text.to_string();
            match stamp {
                Some(stamp) if !anyway => save::save(&path, &text, &format, &stamp),
                None if !anyway && path.exists() => match save::load(&path) {
                    Ok(current) => Err(SaveError::ChangedOnDisk { current }),
                    Err(_) => save::save_anyway(&path, &text, &format),
                },
                _ => save::save_anyway(&path, &text, &format),
            }
        })
    }

    fn after_write(
        &mut self,
        result: Result<Stamp, SaveError>,
        written: Rope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match result {
            Ok(stamp) => {
                self.stamp = Some(stamp);
                self.saved = written;
                self.disk = Disk::Same;
                self.compare(cx);
                if let Some(helper) = self.helper() {
                    helper.read(cx).saved(cx);
                }
                cx.emit(DocumentEvent::Saved);
                cx.notify();
                return true;
            }
            Err(SaveError::ChangedOnDisk { current }) => self.disk = Disk::Changed(current.into()),
            Err(SaveError::DeletedOnDisk) => self.disk = Disk::Deleted,
            Err(error) => {
                let message = format!("{} wasn't saved: {error}.", self.name);
                window.push_notification(Notification::error(message), cx);
            }
        }
        cx.notify();
        false
    }

    /// Something changed on disk. Without unsaved changes the new text just
    /// appears; otherwise the person picks.
    pub fn check_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        let (Some(path), Some(stamp)) = (self.path.clone(), self.stamp) else {
            return Task::ready(());
        };
        let from = path.clone();
        let read = cx.background_executor().spawn(async move {
            match save::load(&from) {
                Ok(file) if file.stamp.same_content(&stamp) => Disk::Same,
                Ok(file) => Disk::Changed(file.into()),
                Err(_) if !from.exists() => Disk::Deleted,
                // Not text any more, or not allowed: saving will say so.
                Err(_) => Disk::Same,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let disk = read.await;
            this.update_in(cx, |this, window, cx| {
                // It may have been saved or renamed here since it was read.
                let same = this.stamp.is_some_and(|now| now.same_content(&stamp));
                if !same || this.path.as_ref() != Some(&path) {
                    return;
                }
                match disk {
                    Disk::Changed(file) if !this.changed => this.take(&file, window, cx),
                    disk => this.disk = disk,
                }
                cx.notify();
            })
            .ok();
        })
    }

    /// Puts another text in its place, as one step to undo.
    pub fn put(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| code::put(editor, text, window, cx));
    }

    /// Shows what's on disk. What was here before is one undo away.
    fn take(&mut self, file: &Loaded, window: &mut Window, cx: &mut Context<Self>) {
        self.format = file.format();
        self.stamp = Some(file.stamp);
        self.saved = Rope::from(file.text.as_str());
        self.disk = Disk::Same;
        self.editor
            .update(cx, |editor, cx| code::put(editor, &file.text, window, cx));
        self.compare(cx);
    }

    pub fn use_theirs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Disk::Changed(file) = std::mem::replace(&mut self.disk, Disk::Same) {
            self.take(&file, window, cx);
        }
        window.focus(&self.focus_handle(cx), cx);
        cx.notify();
    }

    /// Keeps the text from here. The other version goes under it in the undo
    /// steps, so neither is lost.
    pub fn keep_mine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Disk::Changed(file) = std::mem::replace(&mut self.disk, Disk::Same) {
            let mine = self.editor.read(cx).text().to_string();
            self.take(&file, window, cx);
            self.editor
                .update(cx, |editor, cx| code::put(editor, &mine, window, cx));
        }
        self.write(true, window, cx).detach();
        window.focus(&self.focus_handle(cx), cx);
        cx.notify();
    }

    /// Gives a key to the menu of commands first, then to the list of
    /// completions or the snippet. Gives true when one of them took it.
    fn helped(
        &self,
        cx: &mut Context<Self>,
        command: impl FnOnce(&mut CommandLine, &mut Context<CommandLine>) -> bool,
        key: impl FnOnce(&mut Helper, &mut Context<Helper>) -> bool,
    ) -> bool {
        let took = self.command_line.update(cx, command)
            || self
                .helper()
                .cloned()
                .is_some_and(|helper| helper.update(cx, key));
        if took {
            cx.stop_propagation();
        }
        took
    }

    fn enter(&mut self, action: &input::Enter, window: &mut Window, cx: &mut Context<Self>) {
        // Both need the window, one after the other.
        let command = self.command_line.clone();
        let ran = !action.secondary && command.update(cx, |line, cx| line.enter(window, cx));
        if ran {
            cx.stop_propagation();
        }
        if ran
            || action.secondary
            || self.helped(cx, |_, _| false, |helper, cx| helper.enter(window, cx))
        {
            return;
        }
        let done = self
            .editor
            .update(cx, |editor, cx| code::enter_before_text(editor, window, cx));
        if done {
            cx.stop_propagation();
        }
    }

    /// Cuts the selection, or the whole line when there is none.
    fn cut_line(&mut self, _: &keymap::CutLine, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let nothing = editor
                .selections()
                .iter()
                .all(|(range, _)| range.is_empty());
            if nothing {
                let range = code::whole_lines(editor.text(), editor.selected_range());
                editor.set_selected_range(range, cx);
            }
        });
        window.dispatch_action(Box::new(input::Cut), cx);
    }

    fn toggle_mark(&mut self, _: &keymap::ToggleMark, _: &mut Window, cx: &mut Context<Self>) {
        self.mark = match self.mark {
            Some(_) => None,
            None => Some(self.editor.read(cx).cursor()),
        };
        cx.emit(DocumentEvent::Changed);
        cx.notify();
    }

    fn end_mark(&mut self, cx: &mut Context<Self>) {
        if self.mark.take().is_some() {
            cx.emit(DocumentEvent::Changed);
        }
    }

    /// While the mark is set, a key that moves the cursor also selects. The
    /// kit moves from a selection's edge, so it's folded to the cursor first
    /// and spread out again afterwards.
    fn moving(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mark) = self.mark else { return };
        self.editor.update(cx, |editor, cx| {
            let cursor = editor.cursor();
            editor.set_selected_range(cursor..cursor, cx);
        });
        cx.defer_in(window, move |this, _, cx| {
            this.editor.update(cx, |editor, cx| {
                let cursor = editor.cursor();
                let range = mark.min(cursor)..mark.max(cursor);
                editor.set_selected_range_with_direction(range, cursor < mark, cx);
                cx.notify();
            });
        });
    }

    fn conflict(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (text, take) = match self.disk {
            Disk::Same => return None,
            Disk::Changed(_) => ("This file was also changed outside likhai.", true),
            Disk::Deleted => ("This file was deleted outside likhai.", false),
        };
        let bar = h_flex()
            .px_3()
            .py_1p5()
            .gap_2()
            .text_sm()
            .bg(cx.theme().secondary)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().flex_1().child(text))
            .when(take, |bar| {
                bar.child(
                    Button::new("theirs")
                        .small()
                        .ghost()
                        .label("Use the version on disk")
                        .on_click(cx.listener(|this, _, window, cx| this.use_theirs(window, cx))),
                )
            })
            .child(
                Button::new("mine")
                    .small()
                    .label(if take { "Keep mine" } else { "Save it again" })
                    .on_click(cx.listener(|this, _, window, cx| this.keep_mine(window, cx))),
            );
        Some(bar)
    }
}

fn name_of(path: Option<&Path>) -> SharedString {
    path.and_then(Path::file_name)
        .map_or("untitled".into(), |name| {
            name.to_string_lossy().into_owned().into()
        })
}

impl Render for Document {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.show_cursor) {
            // A new editor has to be laid out before it knows its lines. The
            // file may be closed by then.
            let this = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                _ = this.update(cx, |this, cx| this.scroll_to_cursor(cx));
            });
        }
        let editor = self.editor.clone();
        // One menu at the cursor is enough.
        let commands = !self.command_line.read(cx).names().is_empty();
        let helper = self.helper().filter(|_| !commands).cloned();
        /// Every key that moves the cursor goes through `moving` first.
        macro_rules! moves {
            ($element:expr, $($action:ident),+) => {
                $element$(.capture_action(cx.listener(|this, _: &input::$action, window, cx| {
                    this.moving(window, cx);
                })))+
            };
        }
        /// These move through the list of completions while there is one.
        macro_rules! steps {
            ($element:expr, $($action:ident: $rows:expr),+) => {
                $element$(.capture_action(cx.listener(|this, _: &input::$action, _, cx| {
                    this.helped(
                        cx,
                        |line, cx| line.step($rows, cx),
                        |helper, cx| helper.step($rows, cx),
                    );
                })))+
            };
        }
        let element = v_flex()
            .size_full()
            .capture_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::cut_line))
            .on_action(cx.listener(Self::toggle_mark))
            .capture_action(cx.listener(|this, _: &input::Escape, _, cx| {
                if !this.helped(cx, CommandLine::escape, Helper::escape) {
                    this.end_mark(cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &input::IndentInline, window, cx| {
                let command = this.command_line.clone();
                if command.update(cx, |line, cx| line.tab(window, cx)) {
                    cx.stop_propagation();
                    return;
                }
                this.helped(cx, |_, _| false, |helper, cx| helper.tab(window, cx));
            }))
            .capture_action(cx.listener(|this, _: &input::OutdentInline, _, cx| {
                this.helped(cx, |_, _| false, Helper::back_tab);
            }))
            .capture_action(cx.listener(|this, _: &input::ShowCompletions, _, cx| {
                this.helped(
                    cx,
                    |_, _| false,
                    |helper, cx| {
                        helper.complete_here(cx);
                        true
                    },
                );
            }))
            .capture_action(cx.listener(|this, _: &input::Copy, _, cx| this.end_mark(cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.end_mark(cx)),
            );
        let element =
            steps!(element, MoveUp: -1, MoveDown: 1, MovePageUp: -PAGE, MovePageDown: PAGE);
        moves!(
            element,
            MoveUp,
            MoveDown,
            MoveLeft,
            MoveRight,
            MoveHome,
            MoveEnd,
            MovePageUp,
            MovePageDown,
            MoveToStart,
            MoveToEnd,
            MoveToPreviousWord,
            MoveToNextWord
        )
        .children(self.conflict(cx))
        .child(
            div().flex_1().min_h_0().child(
                Editor::new(&self.editor)
                    .size_full()
                    .h_full()
                    .bordered(false)
                    .appearance(false)
                    .context_menu(move |menu, _, cx| {
                        let menu = menu
                            .menu("Explain", Box::new(keymap::ExplainCode))
                            .menu("Fix", Box::new(keymap::FixCode))
                            .menu("Put in the chat", Box::new(keymap::SendToChat))
                            .separator();
                        let can = editor.read(cx).context_menu_capabilities();
                        input::default_context_menu(menu, can)
                    }),
            ),
        )
        .children(helper)
        .child(self.command_line.clone())
    }
}
