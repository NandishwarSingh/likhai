//! The open files, in tabs.

use std::path::{Path, PathBuf};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::RopeExt as _;
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tab::TabBar;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::*;
use likhai_files::{Leftover, save};

use crate::command_line::Run;
use crate::copies::Copies;
use crate::document::{Document, DocumentEvent};
use crate::helper::Target;
use crate::servers::Servers;
use crate::{places, tabs};

pub enum CodeEvent {
    /// Another file is in front, or none is left.
    Switched,
    /// The tabs, their order or their names. Worth remembering.
    Changed,
    Opened(PathBuf),
    Saved(PathBuf),
    Closed(PathBuf),
    Say(SharedString),
    Run(Entity<Document>, Run),
}

struct Open {
    document: Entity<Document>,
    /// Only there because a chat changed it. The next one takes its place.
    passing: bool,
    _events: Subscription,
    _editor: Subscription,
}

/// How many places there are to go back to.
const MOST_PLACES: usize = 100;

/// A place to go to once a file is open.
#[derive(Debug, Clone, Copy, Default)]
pub struct Place {
    pub line: Option<u32>,
    pub column: Option<u32>,
}

pub struct CodePane {
    /// The project folder, for the panel that asks where to save.
    root: PathBuf,
    open: Vec<Open>,
    active: usize,
    /// Files still being read, so that asking twice opens one tab.
    loading: Vec<(PathBuf, async_channel::Receiver<()>)>,
    scroll: ScrollHandle,
    /// The file a chat changed, on its way.
    following: Option<Task<()>>,
    servers: Entity<Servers>,
    copies: Copies,
    /// Where the jumps to a definition came from, the last one at the end.
    trail: Vec<(PathBuf, Place)>,
    focus: FocusHandle,
}

impl EventEmitter<CodeEvent> for CodePane {}

impl Focusable for CodePane {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.active() {
            Some(document) => document.focus_handle(cx),
            None => self.focus.clone(),
        }
    }
}

impl CodePane {
    pub fn new(
        root: PathBuf,
        servers: Entity<Servers>,
        copies: Copies,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            root,
            open: Vec::new(),
            active: 0,
            loading: Vec::new(),
            scroll: ScrollHandle::new(),
            following: None,
            servers,
            copies,
            trail: Vec::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn active(&self) -> Option<&Entity<Document>> {
        self.open.get(self.active).map(|open| &open.document)
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    pub fn documents(&self) -> impl Iterator<Item = &Entity<Document>> {
        self.open.iter().map(|open| &open.document)
    }

    pub fn find(&self, path: &Path, cx: &App) -> Option<&Entity<Document>> {
        self.documents()
            .find(|document| document.read(cx).path() == Some(path))
    }

    pub fn has_changes(&self, cx: &App) -> bool {
        self.documents()
            .any(|document| document.read(cx).has_changes())
    }

    fn position(&self, path: &Path, cx: &App) -> Option<usize> {
        self.documents()
            .position(|document| document.read(cx).path() == Some(path))
    }

    /// Shows a file, reading it first if it isn't open. A path that doesn't
    /// exist yet becomes a new file with that name.
    pub fn open(
        &mut self,
        path: PathBuf,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        if let Some(index) = self.position(&path, cx) {
            self.open[index].passing = false;
            self.switch(index, window, cx);
            self.go_to(index, place, window, cx);
            return Task::ready(true);
        }
        if let Some((_, loaded)) = self.loading.iter().find(|(there, _)| *there == path) {
            let loaded = loaded.clone();
            return cx.spawn(async move |this, cx| {
                _ = loaded.recv().await;
                this.read_with(cx, |this, cx| this.position(&path, cx).is_some())
                    .unwrap_or(false)
            });
        }
        // Closes when the file is there.
        let (loading, loaded) = async_channel::bounded::<()>(1);
        self.loading.push((path.clone(), loaded));
        let from = path.clone();
        let read = cx.background_executor().spawn(async move {
            match from.symlink_metadata() {
                Ok(_) => save::load(&from).map(Some),
                Err(_) => Ok(None),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            let _loading = loading;
            this.update_in(cx, |this, window, cx| {
                this.loading.retain(|(there, _)| *there != path);
                let document = match result {
                    Ok(file) => cx.new(|cx| match file {
                        Some(file) => Document::open(path.clone(), file, window, cx),
                        None => Document::new_file(Some(path.clone()), window, cx),
                    }),
                    Err(error) => {
                        let name = path.file_name().unwrap_or(path.as_os_str());
                        let message = format!("{} didn't open: {error:#}.", name.display());
                        window.push_notification(Notification::error(message), cx);
                        return false;
                    }
                };
                let index = this.add(document, window, cx);
                this.go_to(index, place, window, cx);
                cx.emit(CodeEvent::Opened(path));
                true
            })
            .unwrap_or(false)
        })
    }

    /// Shows a file that a chat just changed, and leaves the keyboard where it
    /// is.
    pub fn follow(
        &mut self,
        path: PathBuf,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let read = match self.position(&path, cx) {
            // The line is one in the new text, so that comes first.
            Some(index) => {
                let document = self.open[index].document.clone();
                let fresh = document.update(cx, |document, cx| document.check_disk(window, cx));
                cx.background_executor().spawn(async move {
                    fresh.await;
                    None
                })
            }
            None => {
                let from = path.clone();
                cx.background_executor()
                    .spawn(async move { save::load(&from).ok() })
            }
        };
        self.following = Some(cx.spawn_in(window, async move |this, cx| {
            let file = read.await;
            this.update_in(cx, |this, window, cx| {
                let index = match (this.position(&path, cx), file) {
                    (Some(index), _) => {
                        this.show(index, cx);
                        index
                    }
                    (None, Some(file)) => {
                        let document = cx.new(|cx| Document::open(path, file, window, cx));
                        this.put_in_passing(document, window, cx)
                    }
                    // Gone again, or not text. Nobody asked for it.
                    (None, None) => return,
                };
                let document = this.open[index].document.clone();
                document.update(cx, |document, cx| document.show_line(line, cx));
            })
            .ok();
        }));
    }

    /// Goes where something is defined, and remembers where that was from.
    fn jump(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(document) = self.active() {
            let document = document.read(cx);
            let (line, column, _) = document.place(cx);
            if let Some(path) = document.path() {
                let place = Place {
                    line: Some(line),
                    column: Some(column),
                };
                self.trail.push((path.to_owned(), place));
                let extra = self.trail.len().saturating_sub(MOST_PLACES);
                self.trail.drain(..extra);
            }
        }
        let Target {
            path,
            place,
            encoding,
        } = target;
        let opening = self.open(path.clone(), Place::default(), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if !opening.await {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                let Some(document) = this.find(&path, cx).cloned() else {
                    return;
                };
                document.update(cx, |document, cx| {
                    let editor = document.editor().read(cx);
                    let at = places::from_server(editor.text(), place, encoding);
                    let place = editor.text().offset_to_position(at);
                    document.go_to(place.line + 1, place.character + 1, window, cx);
                });
            })
            .ok();
        })
        .detach();
    }

    /// Back to where the last jump came from.
    pub fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.trail.pop() {
            Some((path, place)) => self.open(path, place, window, cx).detach(),
            None => cx.emit(CodeEvent::Say("This is where you started".into())),
        }
    }

    fn put_in_passing(
        &mut self,
        document: Entity<Document>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let before = self.open.iter().position(|open| open.passing);
        let spare = before.filter(|index| !self.open[*index].document.read(cx).has_changes());
        let index = match spare {
            Some(index) => {
                let before = self.open.remove(index);
                before.document.update(cx, Document::close);
                index
            }
            None if self.open.is_empty() => 0,
            None => self.active + 1,
        };
        self.insert(index, document, true, window, cx);
        self.show(index, cx);
        cx.emit(CodeEvent::Changed);
        index
    }

    /// The person took an interest in the file in front, so it stays.
    pub fn keep(&mut self, cx: &mut Context<Self>) {
        self.following = None;
        if let Some(open) = self.open.get_mut(self.active)
            && open.passing
        {
            open.passing = false;
            cx.notify();
        }
    }

    fn go_to(&self, index: usize, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(line), Some(open)) = (place.line, self.open.get(index)) {
            let column = place.column.unwrap_or(1);
            open.document
                .update(cx, |document, cx| document.go_to(line, column, window, cx));
        }
    }

    pub fn copies(&self) -> &Copies {
        &self.copies
    }

    /// Opens unsaved text that a crash left behind. Gives the name of its
    /// file, or nothing when it turns out to have been saved.
    pub fn recover(
        &mut self,
        mut leftover: Leftover,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<SharedString>> {
        let from = leftover.path.clone();
        let read = cx
            .background_executor()
            .spawn(async move { save::load(&from?).ok() });
        cx.spawn_in(window, async move |this, cx| {
            let file = read.await;
            this.update_in(cx, |this, window, cx| {
                if file.as_ref().is_some_and(|file| file.text == leftover.text) {
                    this.copies.forget(&leftover.id);
                    return None;
                }
                let path = leftover.path.take();
                let there = path
                    .as_deref()
                    .and_then(|path| this.find(path, cx).cloned());
                // Two crashes can each leave a text for one file. The older one
                // gets a tab without a name.
                let taken = there
                    .as_ref()
                    .is_some_and(|document| document.read(cx).has_changes());
                let (path, file) = if taken { (None, None) } else { (path, file) };
                leftover.disk_changed &= !taken;
                let document = there.filter(|_| !taken).unwrap_or_else(|| {
                    let document = cx.new(|cx| match (path, file.clone()) {
                        (Some(path), Some(file)) => Document::open(path, file, window, cx),
                        (path, _) => Document::new_file(path, window, cx),
                    });
                    this.add(document.clone(), window, cx);
                    document
                });
                document.update(cx, |document, cx| {
                    document.recover(leftover, file, window, cx);
                    Some(document.name())
                })
            })
            .ok()
            .flatten()
        })
    }

    pub fn new_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let document = cx.new(|cx| Document::new_file(None, window, cx));
        self.add(document, window, cx);
    }

    /// Puts it right of the one in front, and gives its place.
    fn add(
        &mut self,
        document: Entity<Document>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        // An untouched new file makes room.
        let spare = self
            .active()
            .is_some_and(|active| active.read(cx).is_empty(cx));
        let index = match self.open.len() {
            0 => 0,
            _ if spare => {
                let before = self.open.remove(self.active);
                before.document.update(cx, Document::close);
                self.active
            }
            _ => self.active + 1,
        };
        self.insert(index, document, false, window, cx);
        self.switch(index, window, cx);
        cx.emit(CodeEvent::Changed);
        index
    }

    fn insert(
        &mut self,
        index: usize,
        document: Entity<Document>,
        passing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (servers, copies) = (self.servers.clone(), self.copies.clone());
        document.update(cx, |document, cx| {
            document.connect(servers, window, cx);
            document.keep_copies(copies, cx);
        });
        let events = cx.subscribe_in(&document, window, |this, document, event, window, cx| {
            match event {
                DocumentEvent::Changed => {}
                DocumentEvent::Moved => cx.emit(CodeEvent::Changed),
                DocumentEvent::Saved => {
                    if let Some(path) = document.read(cx).path() {
                        cx.emit(CodeEvent::Saved(path.to_owned()));
                    }
                }
                DocumentEvent::GoTo(target) => this.jump(target.clone(), window, cx),
                DocumentEvent::Say(text) => cx.emit(CodeEvent::Say(text.clone())),
                DocumentEvent::Run(run) => {
                    cx.emit(CodeEvent::Run(document.clone(), run.clone()));
                }
            }
            cx.notify();
        });
        // The cursor's place is shown at the bottom of the window.
        let editor = cx.observe(&document.read(cx).editor().clone(), |_, _, cx| cx.notify());
        self.open.insert(
            index,
            Open {
                document,
                passing,
                _events: events,
                _editor: editor,
            },
        );
    }

    pub fn switch(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.show(index, cx);
        if !self.open.is_empty() {
            window.focus(&self.focus_handle(cx), cx);
        }
    }

    /// Shows a line of an open file.
    pub fn bring(
        &mut self,
        document: &Entity<Document>,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.open.iter().position(|open| open.document == *document);
        if let Some(index) = index {
            self.open[index].passing = false;
            self.switch(index, window, cx);
            document.update(cx, |document, cx| document.show_line(line, cx));
        }
    }

    /// Brings a file to the front without the keyboard.
    fn show(&mut self, index: usize, cx: &mut Context<Self>) {
        self.active = index.min(self.open.len().saturating_sub(1));
        self.scroll.scroll_to_item(self.active);
        cx.emit(CodeEvent::Switched);
        cx.notify();
    }

    pub fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.switch(tabs::next(self.active, self.open.len()), window, cx);
    }

    pub fn previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.switch(tabs::previous(self.active, self.open.len()), window, cx);
    }

    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        let Some(document) = self.active().cloned() else {
            return Task::ready(false);
        };
        self.save_document(document, window, cx)
    }

    fn save_document(
        &mut self,
        document: Entity<Document>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        if document.read(cx).path().is_none() {
            return self.save_document_as(document, window, cx);
        }
        document.update(cx, |document, cx| document.save(window, cx))
    }

    /// Whether every file with changes is on disk now.
    pub fn save_all(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        let changed: Vec<_> = self
            .documents()
            .filter(|document| document.read(cx).has_changes())
            .cloned()
            .collect();
        cx.spawn_in(window, async move |this, cx| {
            for document in changed {
                let saving = this.update_in(cx, |this, window, cx| {
                    this.save_document(document, window, cx)
                });
                let Ok(saving) = saving else { return false };
                if !saving.await {
                    return false;
                }
            }
            true
        })
    }

    pub fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(document) = self.active().cloned() {
            self.save_document_as(document, window, cx).detach();
        }
    }

    fn save_document_as(
        &mut self,
        document: Entity<Document>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        let path = document.read(cx).path().map(Path::to_owned);
        let folder = path.as_deref().and_then(Path::parent).unwrap_or(&self.root);
        let name = path.as_deref().and_then(Path::file_name);
        let name = name.map(|name| name.to_string_lossy().into_owned());
        let answer = cx.prompt_for_new_path(folder, name.as_deref());
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = answer.await else {
                return false;
            };
            let saving = document.update_in(cx, |document, window, cx| {
                document.save_as(path, window, cx)
            });
            match saving {
                Ok(saving) => saving.await,
                Err(_) => false,
            }
        })
    }

    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(document) = self.active().cloned() {
            self.close(document, window, cx);
        }
    }

    /// Closes one tab, after asking about unsaved changes.
    pub fn close(
        &mut self,
        document: Entity<Document>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !document.read(cx).has_changes() {
            self.remove(&document, window, cx);
            return;
        }
        let name = document.read(cx).name();
        let pane = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let save = {
                let (pane, document) = (pane.clone(), document.clone());
                move |window: &mut Window, cx: &mut App| {
                    _ = pane.update(cx, |pane, cx| {
                        pane.save_and_close(document.clone(), window, cx);
                    });
                }
            };
            let (on_enter, on_click) = (save.clone(), save);
            let (pane, document) = (pane.clone(), document.clone());
            dialog
                .title(format!("Save the changes to {name}?"))
                .w(px(420.))
                .child("Without saving, the changes since the last save are lost.")
                .on_ok(move |_, window, cx| {
                    on_enter(window, cx);
                    true
                })
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            Button::new("drop")
                                .ghost()
                                .label("Don't save")
                                .debug_selector(|| "dont-save".into())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    _ = pane.update(cx, |pane, cx| {
                                        pane.remove(&document, window, cx);
                                    });
                                }),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(Button::new("save").primary().label("Save").on_click(
                            move |_, window, cx| {
                                window.close_dialog(cx);
                                on_click(window, cx);
                            },
                        )),
                )
        });
    }

    fn save_and_close(
        &mut self,
        document: Entity<Document>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saving = self.save_document(document.clone(), window, cx);
        cx.spawn_in(window, async move |this, cx| {
            if saving.await {
                this.update_in(cx, |this, window, cx| this.remove(&document, window, cx))
                    .ok();
            }
        })
        .detach();
    }

    fn remove(&mut self, document: &Entity<Document>, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.documents().position(|open| open == document);
        let Some(index) = found else { return };
        self.open.remove(index);
        document.update(cx, Document::close);
        if let Some(path) = document.read(cx).path() {
            cx.emit(CodeEvent::Closed(path.to_owned()));
        }
        let active = tabs::after_closing(self.active, index, self.open.len());
        self.switch(active, window, cx);
        cx.emit(CodeEvent::Changed);
    }

    fn close_others(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(keep) = self.open.get(index).map(|open| open.document.clone()) else {
            return;
        };
        // Ones with changes stay, rather than asking about each in turn.
        self.open.retain(|open| {
            let stays = open.document == keep || open.document.read(cx).has_changes();
            if !stays {
                open.document.update(cx, Document::close);
            }
            stays
        });
        let index = self.documents().position(|open| *open == keep);
        self.switch(index.unwrap_or(0), window, cx);
        cx.emit(CodeEvent::Changed);
    }

    fn reorder(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        self.active = tabs::reorder(&mut self.open, self.active, from, to);
        cx.emit(CodeEvent::Changed);
        cx.notify();
    }

    /// Files under `from` were moved to `to`.
    pub fn moved(&mut self, from: &Path, to: &Path, window: &mut Window, cx: &mut Context<Self>) {
        for open in &self.open {
            open.document.update(cx, |document, cx| {
                let rest = document
                    .path()
                    .and_then(|path| path.strip_prefix(from).ok());
                if let Some(rest) = rest {
                    let whole = rest.as_os_str().is_empty();
                    let path = if whole { to.to_owned() } else { to.join(rest) };
                    document.set_path(path, window, cx);
                }
            });
        }
    }

    /// These paths changed on disk, maybe through our own saving.
    pub fn changed_on_disk(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for open in &self.open {
            open.document.update(cx, |document, cx| {
                let path = document.path();
                // A folder stands for everything in it.
                if path.is_some_and(|path| paths.iter().any(|changed| path.starts_with(changed))) {
                    document.check_disk(window, cx).detach();
                }
            });
        }
    }

    fn draw_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let pane = cx.entity().downgrade();
        let count = self.open.len();
        TabBar::new("code tabs")
            .small()
            .selected_index(self.active)
            .track_scroll(&self.scroll)
            .max_width(px(220.))
            .children(self.open.iter().enumerate().map(|(index, open)| {
                let document = open.document.read(cx);
                let (this, that) = (open.document.clone(), open.document.clone());
                tabs::tab(
                    index,
                    document.name(),
                    document.has_changes(),
                    cx.listener(move |pane, _, window, cx| pane.close(this.clone(), window, cx)),
                    cx.listener(move |pane, _, window, cx| pane.close(that.clone(), window, cx)),
                    cx,
                )
            }))
            .on_click(cx.listener(|pane, index: &usize, window, cx| {
                pane.switch(*index, window, cx);
            }))
            .on_reorder({
                let pane = pane.clone();
                move |from, to, _, cx| {
                    _ = pane.update(cx, |pane, cx| pane.reorder(from, to, cx));
                }
            })
            .context_menu(move |index, menu, window, cx| {
                let Some(pane) = pane.upgrade() else {
                    return menu;
                };
                let Some(open) = pane.read(cx).open.get(index) else {
                    return menu;
                };
                let document = open.document.clone();
                let path = document.read(cx).path().map(Path::to_owned);
                let menu = menu
                    .item(PopupMenuItem::new("Close").on_click(
                        window.listener_for(&pane, move |pane, _, window, cx| {
                            pane.close(document.clone(), window, cx)
                        }),
                    ))
                    .item(
                        PopupMenuItem::new("Close the others")
                            .disabled(count < 2)
                            .on_click(window.listener_for(&pane, move |pane, _, window, cx| {
                                pane.close_others(index, window, cx);
                            })),
                    );
                let Some(path) = path else { return menu };
                let text = path.to_string_lossy().into_owned();
                menu.separator()
                    .item(PopupMenuItem::new("Copy path").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    }))
                    .item(
                        PopupMenuItem::new("Show in Finder")
                            .on_click(move |_, _, cx| cx.reveal_path(&path)),
                    )
            })
    }
}

impl Render for CodePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The keyboard follows when the tab it was in goes away.
        if self.open.is_empty() && self.focus.is_focused(window) {
            cx.emit(CodeEvent::Switched);
        }
        v_flex()
            .id("code")
            .key_context("Code")
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .on_drop(cx.listener(|pane, paths: &ExternalPaths, window, cx| {
                for path in paths.paths().iter().filter(|path| path.is_file()) {
                    pane.open(path.clone(), Place::default(), window, cx)
                        .detach();
                }
            }))
            .on_drop(
                cx.listener(|pane, dragged: &crate::files::DraggedFile, window, cx| {
                    if dragged.path.is_file() {
                        pane.open(dragged.path.clone(), Place::default(), window, cx)
                            .detach();
                    }
                }),
            )
            .child(self.draw_tabs(cx))
            .child(div().flex_1().min_h_0().children(self.active().cloned()))
    }
}
