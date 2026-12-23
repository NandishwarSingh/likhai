//! What a chat changed, file by file and piece by piece, with a way back for
//! each. It has the place of the code while it's open.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, IconName, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_review::{FileChange, Recorder, Scope, hunks};

use crate::chat::Chat;
use crate::code_pane::CodePane;
use crate::diff::{Act, Diff, OnAct};
use crate::files::Files;
use crate::review;

actions!(
    changes,
    [
        Previous,
        Next,
        Open,
        Fold,
        Undo,
        /// Takes the last undo back.
        Redo,
        /// Between one reply and the whole chat.
        Switch,
        Close,
    ]
);

pub fn bind(cx: &mut App) {
    let here = Some("Changes");
    cx.bind_keys([
        KeyBinding::new("up", Previous, here),
        KeyBinding::new("down", Next, here),
        KeyBinding::new("enter", Open, here),
        KeyBinding::new("space", Fold, here),
        KeyBinding::new("backspace", Undo, here),
        KeyBinding::new("cmd-z", Redo, here),
        KeyBinding::new("ctrl-z", Redo, here),
        KeyBinding::new("tab", Switch, here),
        KeyBinding::new("escape", Close, here),
    ]);
}

/// A program can write many files in a row. They're read once.
const SETTLE: Duration = Duration::from_millis(80);

pub enum ChangesEvent {
    Open { path: PathBuf, line: Option<usize> },
    Close,
}

pub struct ChangesView {
    recorder: Arc<Recorder>,
    root: PathBuf,
    chat: WeakEntity<Chat>,
    key: u64,
    /// The reply to look at, when it isn't the whole chat.
    reply: u64,
    whole: bool,
    code: Entity<CodePane>,
    files: Entity<Files>,
    changes: Vec<FileChange>,
    diff: Diff,
    chosen: usize,
    list: ListState,
    /// Whether the changes on screen were read at all.
    ready: bool,
    blind: bool,
    /// How many undos can be taken back.
    undone: usize,
    reading: Option<Task<()>>,
    focus: FocusHandle,
}

impl EventEmitter<ChangesEvent> for ChangesView {}

impl Focusable for ChangesView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ChangesView {
    /// Shows one reply, or the whole chat without one.
    pub fn new(
        chat: &Entity<Chat>,
        reply: Option<u64>,
        root: PathBuf,
        code: Entity<CodePane>,
        files: Entity<Files>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (recorder, last) = {
            let chat = chat.read(cx);
            (chat.recorder().clone(), chat.reply())
        };
        let mut view = Self {
            recorder,
            root,
            chat: chat.downgrade(),
            key: chat.entity_id().as_u64(),
            reply: reply.unwrap_or(last),
            whole: reply.is_none(),
            code,
            files,
            changes: Vec::new(),
            diff: Diff::default(),
            chosen: 0,
            list: ListState::new(0, ListAlignment::Top, px(600.)),
            ready: false,
            blind: false,
            undone: 0,
            reading: None,
            focus: cx.focus_handle(),
        };
        view.read(Duration::ZERO, cx);
        view
    }

    pub fn chat(&self) -> &WeakEntity<Chat> {
        &self.chat
    }

    pub fn diff(&self) -> &Diff {
        &self.diff
    }

    /// Another reply of the same chat, or all of it.
    pub fn look_at(&mut self, reply: Option<u64>, cx: &mut Context<Self>) {
        self.whole = reply.is_none();
        self.reply = reply.unwrap_or(self.reply);
        self.chosen = 0;
        self.list.scroll_to(ListOffset::default());
        self.read(Duration::ZERO, cx);
    }

    fn scope(&self) -> Scope {
        if self.whole {
            Scope::Chat
        } else {
            Scope::Message(self.reply)
        }
    }

    /// Something is different on disk.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.read(SETTLE, cx);
    }

    fn read(&mut self, after: Duration, cx: &mut Context<Self>) {
        let (recorder, key, scope) = (self.recorder.clone(), self.key, self.scope());
        let root = self.root.clone();
        self.reading = Some(cx.spawn(async move |this, cx| {
            if !after.is_zero() {
                cx.background_executor().timer(after).await;
            }
            let reading = cx.background_executor().spawn(async move {
                let changes = recorder.changes(key, scope);
                let files = review::files(&changes, &root);
                (changes, files, recorder.is_blind(), recorder.undone(key))
            });
            let (changes, files, blind, undone) = reading.await;
            this.update(cx, |this, cx| {
                this.changes = changes;
                this.blind = blind;
                this.undone = undone;
                if !this.ready || this.diff.files() != files {
                    this.ready = true;
                    this.diff.replace(files);
                    this.arranged();
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// The list has other parts now, and stays where it was.
    fn arranged(&mut self) {
        let top = self.list.logical_scroll_top();
        let count = self.diff.len();
        self.list.reset(count);
        if top.item_ix < count {
            self.list.scroll_to(top);
        }
        self.chosen = self.chosen.min(count.saturating_sub(1));
        // Never in the middle of a piece.
        self.chosen = self.diff.step(self.chosen + 1, false).unwrap_or(0);
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(next) = self.diff.step(self.chosen, forward) {
            self.chosen = next;
            self.list.scroll_to_reveal_item(next);
            cx.notify();
        }
    }

    fn act(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            Act::Open { path, line } => cx.emit(ChangesEvent::Open {
                path: self.root.join(path),
                line,
            }),
            Act::Fold(file) => {
                self.diff.fold(file);
                self.arranged();
                cx.notify();
            }
            Act::UndoFile(path) => self.undo_file(self.root.join(path), window, cx),
            Act::UndoPiece(path, id) => self.undo_piece(self.root.join(path), id, window, cx),
        }
    }

    fn undo_piece(&mut self, path: PathBuf, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        // What's typed and not saved must survive, so then it's undone there.
        if let Some(document) = self.changed_document(&path, cx) {
            let change = self.changes.iter().find(|change| change.path == path);
            let piece = change.and_then(|change| change.hunks.iter().find(|hunk| hunk.id == id));
            let Some(piece) = piece else { return };
            let text = document.read(cx).editor().read(cx).text().to_string();
            match hunks::undo_in_edited(piece, &text) {
                Ok(text) => {
                    document.update(cx, |document, cx| document.put(&text, window, cx));
                    let name = document.read(cx).name();
                    window.push_notification(
                        Notification::info(format!(
                            "Undone in {name}, which has changes that aren't saved yet."
                        )),
                        cx,
                    );
                }
                Err(error) => fail(&error.into(), window, cx),
            }
            return;
        }
        let (recorder, key, scope) = (self.recorder.clone(), self.key, self.scope());
        let there = path.clone();
        self.change(
            async move { recorder.undo_piece(key, scope, &there, id) },
            move |this, (), window, cx| {
                this.written(&[path], window, cx);
            },
            window,
            cx,
        );
    }

    fn undo_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(document) = self.changed_document(&path, cx) {
            let name = document.read(cx).name();
            let message = format!("{name} has changes that aren't saved. Save or undo them first.");
            window.push_notification(Notification::warning(message), cx);
            return;
        }
        let (recorder, key, scope) = (self.recorder.clone(), self.key, self.scope());
        let there = path.clone();
        self.change(
            async move { recorder.undo_file(key, scope, &there) },
            move |this, undone, window, cx| {
                let mut written = vec![undone.path];
                // One that is new goes to the Trash and not away for good.
                if undone.delete && path.exists() {
                    this.files.update(cx, |files, cx| {
                        files.trash(path.clone(), window, cx);
                    });
                    written.push(path);
                }
                this.written(&written, window, cx);
            },
            window,
            cx,
        );
    }

    fn redo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.undone == 0 {
            return;
        }
        let (recorder, key) = (self.recorder.clone(), self.key);
        self.change(
            async move { recorder.redo(key) },
            |this, paths: Vec<PathBuf>, window, cx| this.written(&paths, window, cx),
            window,
            cx,
        );
    }

    /// Does something to the files, away from the window, and goes on here
    /// when it worked.
    fn change<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
        then: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let work = cx.background_executor().spawn(work);
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(done) => then(this, done, window, cx),
                Err(error) => {
                    fail(&error.context("That can't be undone"), window, cx);
                    this.refresh(cx);
                }
            })
            .context("the window is gone")
        })
        .detach_and_log_err(cx);
    }

    /// These files are different now, because of us.
    fn written(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        self.code
            .update(cx, |code, cx| code.changed_on_disk(paths, window, cx));
        let (recorder, paths) = (self.recorder.clone(), paths.to_vec());
        cx.background_executor()
            .spawn(async move { paths.iter().for_each(|path| recorder.saved(path)) })
            .detach();
        self.read(Duration::ZERO, cx);
        // The line under each reply counts what is left of it.
        _ = self.chat.update(cx, |chat, cx| chat.count_again(cx));
    }

    /// The file when it's open with changes that aren't saved.
    fn changed_document(&self, path: &Path, cx: &App) -> Option<Entity<crate::document::Document>> {
        let document = self.code.read(cx).find(path, cx)?;
        document.read(cx).has_changes().then(|| document.clone())
    }

    fn draw_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let side = |id: &'static str, label: &'static str, whole: bool, hint: &'static str| {
            Button::new(id)
                .ghost()
                .small()
                .label(label)
                .tooltip(hint)
                .selected(self.whole == whole)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let reply = (!whole).then_some(this.reply);
                    this.look_at(reply, cx);
                    window.focus(&this.focus, cx);
                }))
        };
        h_flex()
            .flex_none()
            .h(px(36.))
            .px_2()
            .gap_1()
            .child(side("reply", "One reply", false, "Tab switches"))
            .child(side("whole", "Whole chat", true, "Tab switches"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .truncate()
                    .text_sm()
                    .text_color(muted)
                    .when(!self.diff.is_empty(), |line| {
                        line.child(self.diff.summary())
                    }),
            )
            .when(self.undone > 0, |line| {
                line.child(
                    Button::new("redo")
                        .ghost()
                        .small()
                        .label("Take back undo")
                        .tooltip("Cmd+Z")
                        .on_click(cx.listener(|this, _, window, cx| this.redo(window, cx))),
                )
            })
            .child(
                Button::new("close changes")
                    .ghost()
                    .small()
                    .icon(IconName::Close)
                    .tooltip("Close (Esc)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ChangesEvent::Close))),
            )
    }

    fn draw_nothing(&self, cx: &App) -> impl IntoElement + use<> {
        let text = match (self.ready, self.whole) {
            (false, _) => "",
            (true, true) => "This chat has no changes to files.",
            (true, false) => "This reply has no changes to files left.",
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(text)
    }
}

fn fail(error: &anyhow::Error, window: &mut Window, cx: &mut App) {
    window.push_notification(Notification::error(format!("{error:#}.")), cx);
}

impl Render for ChangesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let on_act: OnAct = Rc::new(move |act, window, cx| {
            _ = this.update(cx, |this, cx| this.act(act, window, cx));
        });
        let this = cx.entity();
        let muted = cx.theme().muted_foreground;
        v_flex()
            .id("changes")
            .key_context("Changes")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Previous, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &Next, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &Open, window, cx| {
                if let Some(act) = this.diff.open_at(this.chosen) {
                    this.act(act, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Fold, window, cx| {
                if let Some(file) = this.diff.file_at(this.chosen) {
                    this.act(Act::Fold(file), window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Undo, window, cx| {
                if let Some(act) = this.diff.undo_at(this.chosen) {
                    this.act(act, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Redo, window, cx| this.redo(window, cx)))
            .on_action(cx.listener(|this, _: &Switch, _, cx| {
                let reply = this.whole.then_some(this.reply);
                this.look_at(reply, cx);
            }))
            .on_action(cx.listener(|_, _: &Close, _, cx| cx.emit(ChangesEvent::Close)))
            .size_full()
            .bg(cx.theme().background)
            .child(self.draw_header(cx))
            .when(self.blind, |all| {
                all.child(div().flex_none().px_4().pb_2().text_xs().text_color(muted).child(
                    "This folder is too large to watch, so changes that commands made are missing \
                     here.",
                ))
            })
            .child(div().flex_1().min_h_0().map(|body| {
                if self.diff.is_empty() {
                    return body.child(self.draw_nothing(cx));
                }
                body.child(
                    list(self.list.clone(), move |part, _, cx| {
                        let view = this.read(cx);
                        view.diff.draw(part, part == view.chosen, &on_act, cx)
                    })
                    .size_full(),
                )
                .vertical_scrollbar(&self.list)
            }))
    }
}
