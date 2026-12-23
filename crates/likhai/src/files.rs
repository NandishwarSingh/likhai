//! The project's files on the left: a tree that follows the disk.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_files::tree::{Entry, Kind, Tree, Undo};

pub const CONTEXT: &str = "Files";
const ROW: Pixels = px(24.);

actions!(
    files,
    [
        SelectNext,
        SelectPrevious,
        /// Opens a folder, or goes into it.
        Expand,
        /// Closes a folder, or goes to the one around it.
        Collapse,
        Open,
        Rename,
        MoveToTrash,
        UndoLast,
        NewFile,
        NewFolder,
        StopNaming,
    ]
);

pub fn bind(cx: &mut App) {
    let here = Some("Files && !Input");
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, here),
        KeyBinding::new("up", SelectPrevious, here),
        KeyBinding::new("right", Expand, here),
        KeyBinding::new("left", Collapse, here),
        KeyBinding::new("space", Open, here),
        KeyBinding::new("enter", Open, here),
        KeyBinding::new("ctrl-r", Rename, here),
        KeyBinding::new("f2", Rename, here),
        KeyBinding::new("backspace", MoveToTrash, here),
        KeyBinding::new("cmd-backspace", MoveToTrash, here),
        KeyBinding::new("delete", MoveToTrash, here),
        KeyBinding::new("cmd-z", UndoLast, here),
        KeyBinding::new("ctrl-z", UndoLast, here),
        KeyBinding::new("escape", StopNaming, Some("Files > Input")),
    ]);
}

pub enum FilesEvent {
    Open(PathBuf),
    /// Open files under the first path are now under the second.
    Moved(PathBuf, PathBuf),
}

/// A file being dragged, out of the tree or onto a folder in it.
#[derive(Clone)]
pub struct DraggedFile {
    pub path: PathBuf,
    name: SharedString,
}

impl Render for DraggedFile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_0p5()
            .text_sm()
            .rounded(cx.theme().radius)
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().border)
            .child(self.name.clone())
    }
}

/// One line on screen.
#[derive(Clone)]
struct Row {
    path: PathBuf,
    name: SharedString,
    depth: usize,
    folder: bool,
    ignored: bool,
    open: bool,
}

/// What the text field in the tree is for.
enum Naming {
    /// The path that gets another name.
    Rename(PathBuf),
    /// Something new in this folder.
    Create { folder: PathBuf, is_folder: bool },
}

struct NameField {
    naming: Naming,
    input: Entity<InputState>,
    _events: Subscription,
}

/// Something that was done to the files, and can be undone.
struct Step {
    undo: Undo,
    /// Where it was and where it went.
    moved: Option<(PathBuf, PathBuf)>,
    /// What is back after undoing it.
    back: Option<PathBuf>,
}

pub struct Files {
    tree: Rc<std::cell::RefCell<Tree>>,
    root: PathBuf,
    /// What was read of each open folder.
    read: HashMap<PathBuf, Vec<Entry>>,
    open: BTreeSet<PathBuf>,
    rows: Vec<Row>,
    selected: Option<PathBuf>,
    /// Files with changes waiting to be looked at.
    marked: HashSet<PathBuf>,
    field: Option<NameField>,
    undo: Vec<Step>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
}

impl EventEmitter<FilesEvent> for Files {}

impl Focusable for Files {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Files {
    pub fn new(tree: Tree, open: BTreeSet<PathBuf>, cx: &mut Context<Self>) -> Self {
        let root = tree.root().to_owned();
        let mut files = Self {
            tree: Rc::new(tree.into()),
            root: root.clone(),
            read: HashMap::new(),
            open,
            rows: Vec::new(),
            selected: None,
            marked: HashSet::new(),
            field: None,
            undo: Vec::new(),
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
        };
        files.open.insert(root);
        files.read_again();
        files
    }

    /// The folders that are open, to have them again next time.
    pub fn open_folders(&self) -> impl Iterator<Item = &Path> {
        self.open.iter().map(PathBuf::as_path)
    }

    pub fn set_marked(&mut self, marked: HashSet<PathBuf>, cx: &mut Context<Self>) {
        if marked != self.marked {
            self.marked = marked;
            cx.notify();
        }
    }

    /// Something in these paths changed on disk.
    pub fn changed(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let ignore_rules = |path: &PathBuf| path.ends_with(".gitignore");
        if paths.iter().any(ignore_rules) {
            self.read_again();
            cx.notify();
            return;
        }
        let mut folders = HashSet::new();
        for path in paths {
            folders.extend(path.parent());
            // Only the outermost folder is named when a whole one moved.
            folders.extend(
                self.read
                    .keys()
                    .map(PathBuf::as_path)
                    .filter(|open| open.starts_with(path)),
            );
        }
        let folders: Vec<PathBuf> = folders
            .into_iter()
            .filter(|folder| self.read.contains_key(*folder))
            .map(Path::to_owned)
            .collect();
        if folders.is_empty() {
            return;
        }
        for folder in &folders {
            self.read_folder(folder);
        }
        self.lay_out();
        cx.notify();
    }

    fn read_again(&mut self) {
        self.read.clear();
        for folder in self.open.clone() {
            self.read_folder(&folder);
        }
        self.lay_out();
    }

    fn read_folder(&mut self, folder: &Path) {
        match self.tree.borrow().children(folder) {
            Ok(entries) => _ = self.read.insert(folder.to_owned(), entries),
            Err(_) => _ = self.read.remove(folder),
        }
    }

    fn lay_out(&mut self) {
        self.rows.clear();
        let mut waiting = vec![(self.root.clone(), 0)];
        // Folders are put in where they belong, so go through them depth first.
        let mut rows = Vec::new();
        self.lay_out_folder(&mut waiting, &mut rows);
        self.rows = rows;
        if let Some(selected) = &self.selected
            && !self.rows.iter().any(|row| row.path == *selected)
        {
            self.selected = None;
        }
    }

    fn lay_out_folder(&self, waiting: &mut Vec<(PathBuf, usize)>, rows: &mut Vec<Row>) {
        let Some((folder, depth)) = waiting.pop() else {
            return;
        };
        for entry in self.read.get(&folder).into_iter().flatten() {
            let folder = entry.kind == Kind::Folder;
            let open = folder && self.open.contains(&entry.path);
            rows.push(Row {
                path: entry.path.clone(),
                name: entry.name.clone().into(),
                depth,
                folder,
                ignored: entry.ignored,
                open,
            });
            if open {
                waiting.push((entry.path.clone(), depth + 1));
                self.lay_out_folder(waiting, rows);
            }
        }
    }

    fn row(&self) -> Option<(usize, &Row)> {
        let selected = self.selected.as_ref()?;
        self.rows
            .iter()
            .enumerate()
            .find(|(_, row)| row.path == *selected)
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get(index) {
            self.selected = Some(row.path.clone());
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        let next = self.row().map_or(0, |(index, _)| index + 1);
        self.select(next, cx);
    }

    fn select_previous(&mut self, _: &SelectPrevious, _: &mut Window, cx: &mut Context<Self>) {
        let previous = self.row().map_or(0, |(index, _)| index.saturating_sub(1));
        self.select(previous, cx);
    }

    fn expand(&mut self, _: &Expand, _: &mut Window, cx: &mut Context<Self>) {
        let Some((index, row)) = self.row() else {
            return;
        };
        if row.folder && !row.open {
            let path = row.path.clone();
            self.set_open(&path, true, cx);
        } else if row.folder {
            self.select(index + 1, cx);
        }
    }

    fn collapse(&mut self, _: &Collapse, _: &mut Window, cx: &mut Context<Self>) {
        let Some((_, row)) = self.row() else { return };
        let path = row.path.clone();
        if row.open {
            self.set_open(&path, false, cx);
        } else if let Some(around) = path.parent()
            && let Some(index) = self.rows.iter().position(|row| row.path == around)
        {
            self.select(index, cx);
        }
    }

    fn open_selected(&mut self, _: &Open, _: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, row)) = self.row() {
            let row = row.clone();
            self.activate(&row, cx);
        }
    }

    fn activate(&mut self, row: &Row, cx: &mut Context<Self>) {
        self.selected = Some(row.path.clone());
        if row.folder {
            self.set_open(&row.path, !row.open, cx);
        } else {
            cx.emit(FilesEvent::Open(row.path.clone()));
            cx.notify();
        }
    }

    fn set_open(&mut self, folder: &Path, open: bool, cx: &mut Context<Self>) {
        if open {
            self.open.insert(folder.to_owned());
            self.read_folder(folder);
        } else {
            self.open.remove(folder);
            self.read.remove(folder);
        }
        self.lay_out();
        cx.notify();
    }

    /// Opens the folders around `path` and selects it.
    pub fn reveal(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.selected.as_deref() == Some(path) || !path.starts_with(&self.root) {
            return;
        }
        let around: Vec<&Path> = path
            .ancestors()
            .skip(1)
            .take_while(|folder| folder.starts_with(&self.root))
            .collect();
        for folder in around.into_iter().rev() {
            if self.open.insert(folder.to_owned()) {
                self.read_folder(folder);
            }
        }
        self.lay_out();
        let index = self.rows.iter().position(|row| row.path == path);
        if let Some(index) = index {
            self.select(index, cx);
        }
    }

    /// The folder a new file goes into: the selected one, or the one around
    /// the selected file.
    fn current_folder(&self) -> PathBuf {
        match self.row() {
            Some((_, row)) if row.folder => row.path.clone(),
            Some((_, row)) => row.path.parent().unwrap_or(&self.root).to_owned(),
            None => self.root.clone(),
        }
    }

    pub fn new_file(&mut self, _: &NewFile, window: &mut Window, cx: &mut Context<Self>) {
        self.create(self.current_folder(), false, window, cx);
    }

    fn new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        self.create(self.current_folder(), true, window, cx);
    }

    fn create(
        &mut self,
        folder: PathBuf,
        is_folder: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.open.contains(&folder) {
            self.set_open(&folder, true, cx);
        }
        self.ask_name(Naming::Create { folder, is_folder }, "", window, cx);
    }

    fn rename(&mut self, _: &Rename, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, row)) = self.row() {
            let (path, name) = (row.path.clone(), row.name.clone());
            self.ask_name(Naming::Rename(path), &name, window, cx);
        }
    }

    fn ask_name(
        &mut self,
        naming: Naming,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name.to_owned()));
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            // The name without its ending, which mostly stays.
            let end = match name.rfind('.') {
                Some(0) | None => name.len(),
                Some(dot) => dot,
            };
            input.set_selected_range(0..end, cx);
        });
        let events = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => this.finish_naming(window, cx),
            InputEvent::Blur => {
                this.field = None;
                cx.notify();
            }
            _ => {}
        });
        self.field = Some(NameField {
            naming,
            input,
            _events: events,
        });
        cx.notify();
    }

    fn stop_naming(&mut self, _: &StopNaming, window: &mut Window, cx: &mut Context<Self>) {
        self.field = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn finish_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.field.take() else {
            return;
        };
        window.focus(&self.focus, cx);
        let name = field.input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            cx.notify();
            return;
        }
        match field.naming {
            Naming::Rename(path) => {
                let new = path.with_file_name(&name);
                if new != path {
                    let result = self.tree.borrow().rename(&path, &name);
                    self.done(result, Some((path, new)), window, cx);
                }
            }
            Naming::Create { folder, is_folder } => {
                let path = folder.join(&name);
                let result = if is_folder {
                    self.tree.borrow().create_folder(&folder, &name)
                } else {
                    self.tree.borrow().create_file(&folder, &name)
                };
                let made = result.is_ok();
                self.done(result, None, window, cx);
                if made {
                    self.reveal(&path, cx);
                    if !is_folder {
                        cx.emit(FilesEvent::Open(path));
                    }
                }
            }
        }
        cx.notify();
    }

    fn move_to_trash(&mut self, _: &MoveToTrash, window: &mut Window, cx: &mut Context<Self>) {
        let Some((index, row)) = self.row() else {
            return;
        };
        let (path, name) = (row.path.clone(), row.name.clone());
        if self.trash(path, window, cx) {
            self.select(index.min(self.rows.len().saturating_sub(1)), cx);
            let message = format!("{name} is in the Trash. Cmd+Z puts it back.");
            window.push_notification(Notification::info(message), cx);
        }
    }

    /// Whether it's in the Trash now. When it isn't, the reason is already on
    /// screen.
    pub fn trash(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let result = self.tree.borrow().trash(&path);
        let gone = result.is_ok();
        self.done(result, None, window, cx);
        if gone && let Some(step) = self.undo.last_mut() {
            step.back = Some(path);
        }
        gone
    }

    pub fn undo_last(&mut self, _: &UndoLast, window: &mut Window, cx: &mut Context<Self>) {
        let Some(step) = self.undo.pop() else { return };
        if let Err(error) = step.undo.undo() {
            // It can be tried again after making room for it.
            self.undo.push(step);
            say(&error, window, cx);
            return;
        }
        if let Some((from, to)) = step.moved {
            self.follow(&to, &from);
            cx.emit(FilesEvent::Moved(to, from));
        }
        if let Some(back) = step.back {
            self.selected = Some(back);
        }
        self.read_again();
        cx.notify();
    }

    fn move_into(
        &mut self,
        paths: &[PathBuf],
        folder: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for path in paths {
            if path.parent() == Some(folder) || folder.starts_with(path) {
                continue;
            }
            let Some(name) = path.file_name() else {
                continue;
            };
            let new = folder.join(name);
            let (result, moved) = if path.starts_with(&self.root) {
                let moved = Some((path.clone(), new.clone()));
                (self.tree.borrow().move_into(path, folder), moved)
            } else {
                // From Finder. The original stays where it is.
                (self.tree.borrow().copy_into(path, folder), None)
            };
            let done = result.is_ok();
            self.done(result, moved, window, cx);
            if done {
                self.selected = Some(new);
            }
        }
        self.set_open(folder, true, cx);
    }

    /// After every change: remembers how to undo it, or says what went wrong.
    fn done(
        &mut self,
        result: anyhow::Result<Undo>,
        moved: Option<(PathBuf, PathBuf)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(undo) => {
                self.undo.push(Step {
                    undo,
                    back: moved.as_ref().map(|(from, _)| from.clone()),
                    moved: moved.clone(),
                });
                if let Some((from, to)) = moved {
                    self.follow(&from, &to);
                    cx.emit(FilesEvent::Moved(from, to));
                }
            }
            Err(error) => say(&error, window, cx),
        }
        self.read_again();
        cx.notify();
    }

    /// Keeps folders open and the selection in place after a move.
    fn follow(&mut self, from: &Path, to: &Path) {
        let new = |path: &Path| match path.strip_prefix(from) {
            Ok(rest) if rest.as_os_str().is_empty() => to.to_owned(),
            Ok(rest) => to.join(rest),
            Err(_) => path.to_owned(),
        };
        self.open = self.open.iter().map(|path| new(path)).collect();
        self.selected = self.selected.as_deref().map(new);
    }

    fn toggle_ignored(&mut self, cx: &mut Context<Self>) {
        let show = !self.tree.borrow().show_ignored();
        self.tree.borrow_mut().set_show_ignored(show);
        self.read_again();
        cx.notify();
    }

    fn menu(
        this: &Entity<Self>,
        row: Option<&Row>,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        let focus = this.focus_handle(cx);
        let shows = this.read(cx).tree.borrow().show_ignored();
        let mut menu = menu.action_context(focus);
        if let Some(row) = row {
            let path = row.path.clone();
            this.update(cx, |this, cx| {
                this.selected = Some(path.clone());
                cx.notify();
            });
            let name = if row.folder { "Open folder" } else { "Open" };
            let name = if row.open { "Close folder" } else { name };
            menu = menu.menu(name, Box::new(Open)).separator();
        }
        menu = menu
            .menu("New file", Box::new(NewFile))
            .menu("New folder", Box::new(NewFolder));
        if let Some(row) = row {
            let inside = row
                .path
                .strip_prefix(&this.read(cx).root)
                .unwrap_or(&row.path);
            let copies = [
                ("Copy path", &row.path),
                ("Copy path in project", &inside.to_owned()),
            ]
            .map(|(label, path)| (label, path.to_string_lossy().into_owned()));
            menu = menu
                .separator()
                .menu("Rename", Box::new(Rename))
                .menu("Move to Trash", Box::new(MoveToTrash))
                .separator();
            for (label, path) in copies {
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                }));
            }
        }
        let shown = row.map_or_else(|| this.read(cx).root.clone(), |row| row.path.clone());
        menu.item(
            PopupMenuItem::new("Show in Finder").on_click(move |_, _, cx| cx.reveal_path(&shown)),
        )
        .separator()
        .item(
            PopupMenuItem::new("Show ignored files")
                .checked(shows)
                .on_click(window.listener_for(this, |this, _, _, cx| this.toggle_ignored(cx))),
        )
    }

    fn draw_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let lines = self.lines();
        lines[range]
            .iter()
            .map(|line| match line {
                Line::Row(index) => self.draw_row(*index, window, cx),
                Line::Field(depth) => self.draw_field(*depth, cx),
            })
            .collect()
    }

    /// The rows, with the text field for something new right under its folder.
    fn lines(&self) -> Vec<Line> {
        let mut lines: Vec<Line> = (0..self.rows.len()).map(Line::Row).collect();
        if let Some(NameField {
            naming: Naming::Create { folder, .. },
            ..
        }) = &self.field
        {
            let around = self.rows.iter().position(|row| row.path == *folder);
            let depth = around.map_or(0, |index| self.rows[index].depth + 1);
            lines.insert(around.map_or(0, |index| index + 1), Line::Field(depth));
        }
        lines
    }

    fn draw_field(&self, depth: usize, _: &mut Context<Self>) -> AnyElement {
        let Some(field) = &self.field else {
            return div().into_any_element();
        };
        h_flex()
            .w_full()
            .h(ROW)
            .pl(indent(depth) + px(18.))
            .pr_2()
            .child(Input::new(&field.input).xsmall().w_full())
            .into_any_element()
    }

    fn draw_row(&self, index: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let row = &self.rows[index];
        if let Some(NameField {
            naming: Naming::Rename(path),
            ..
        }) = &self.field
            && *path == row.path
        {
            return self.draw_field(row.depth, cx);
        }
        let theme = cx.theme();
        let selected = self.selected.as_ref() == Some(&row.path);
        let focused = self.focus.is_focused(window);
        let dragged = DraggedFile {
            path: row.path.clone(),
            name: row.name.clone(),
        };
        let (drop, background, hover) = (theme.drop_target, theme.list_active, theme.list_hover);
        // Dropping on a file puts it next to that file.
        let into = if row.folder {
            row.path.clone()
        } else {
            row.path.parent().unwrap_or(&self.root).to_owned()
        };
        let into_too = into.clone();
        let (clicked, menu_row, this) = (row.clone(), row.clone(), cx.entity());
        let chevron = if row.open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };
        h_flex()
            .id(("file", index))
            .w_full()
            .h(ROW)
            .pl(indent(row.depth))
            .pr_2()
            .gap_1()
            .text_sm()
            .text_color(if row.ignored {
                theme.muted_foreground
            } else {
                theme.sidebar_foreground
            })
            .when(selected && focused, |line| line.bg(background))
            .when(selected && !focused, |line| line.bg(hover))
            .when(!selected, |line| line.hover(move |style| style.bg(hover)))
            .child(div().w(px(14.)).flex_none().when(row.folder, |space| {
                space.child(
                    Icon::new(chevron)
                        .size_3p5()
                        .text_color(theme.muted_foreground),
                )
            }))
            .child(div().flex_1().truncate().child(row.name.clone()))
            .when(self.marked.contains(&row.path), |line| {
                line.child(div().size(px(6.)).flex_none().rounded_full().bg(theme.link))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus, cx);
                this.activate(&clicked, cx);
            }))
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            .when(row.folder, |line| {
                line.drag_over::<DraggedFile>(move |style, _, _, _| style.bg(drop))
                    .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(drop))
            })
            .on_drop(cx.listener(move |this, dragged: &DraggedFile, window, cx| {
                let path = dragged.path.clone();
                this.move_into(&[path], &into, window, cx);
                cx.stop_propagation();
            }))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.move_into(paths.paths(), &into_too, window, cx);
                cx.stop_propagation();
            }))
            .context_menu(move |menu, window, cx| {
                Self::menu(&this, Some(&menu_row), menu, window, cx)
            })
            .into_any_element()
    }
}

enum Line {
    Row(usize),
    Field(usize),
}

fn indent(depth: usize) -> Pixels {
    px(8. + 12. * depth as f32)
}

fn say(error: &anyhow::Error, window: &mut Window, cx: &mut App) {
    window.push_notification(Notification::error(format!("{error:#}.")), cx);
}

impl Render for Files {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let root = self.root.clone();
        let root_too = root.clone();
        div()
            .id("files")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::expand))
            .on_action(cx.listener(Self::collapse))
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(Self::rename))
            .on_action(cx.listener(Self::move_to_trash))
            .on_action(cx.listener(Self::undo_last))
            .on_action(cx.listener(Self::new_file))
            .on_action(cx.listener(Self::new_folder))
            .on_action(cx.listener(Self::stop_naming))
            .on_drop(cx.listener(move |this, dragged: &DraggedFile, window, cx| {
                let path = dragged.path.clone();
                this.move_into(&[path], &root, window, cx);
            }))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.move_into(paths.paths(), &root_too, window, cx);
            }))
            .child(
                uniform_list(
                    "rows",
                    self.lines().len(),
                    cx.processor(|this, range, window, cx| this.draw_rows(range, window, cx)),
                )
                .size_full()
                .track_scroll(&self.scroll),
            )
            .vertical_scrollbar(&self.scroll)
            .context_menu(move |menu, window, cx| Self::menu(&this, None, menu, window, cx))
    }
}
