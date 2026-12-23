//! What a model says about a piece of code, in the place of the chat: an
//! explanation to read, or a change that waits for a yes.

use std::ops::Range;
use std::path::Path;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{
    Input, InputEdit, InputEditsEvent, InputEvent, InputState, Rope, RopeExt as _,
};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::{TextViewMotion, TextViewState};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_commands::ask::AskError;
use likhai_commands::models::Model;
use likhai_commands::{Snippet, explain, fix};
use likhai_review::hunks;

use crate::diff::{Act, Diff, OnAct};
use crate::document::Document;
use crate::emojis::Sieve;
use crate::models::{Models, Piece};
use crate::review;
use crate::transcript::{markdown, open_web};

const WIDTH: Pixels = px(780.);
/// How many lines around the code go along, to understand it by.
const AROUND: usize = 40;
/// More than this isn't a piece of code any more.
const MOST: usize = 64 * 1024;
const SCROLL: Pixels = px(60.);

actions!(
    answer,
    [
        /// Makes the change that is shown.
        Accept,
        Close,
        ScrollUp,
        ScrollDown,
        PageUp,
        PageDown,
        /// To the field at the bottom.
        Reply,
    ]
);

pub fn bind(cx: &mut App) {
    let here = Some("Answer && !Input");
    cx.bind_keys([
        KeyBinding::new("enter", Accept, here),
        KeyBinding::new("up", ScrollUp, here),
        KeyBinding::new("down", ScrollDown, here),
        KeyBinding::new("pageup", PageUp, here),
        KeyBinding::new("pagedown", PageDown, here),
        KeyBinding::new("space", PageDown, here),
        KeyBinding::new("tab", Reply, here),
        KeyBinding::new("escape", Close, Some("Answer")),
        KeyBinding::new("escape", Close, Some("Answer > Input")),
    ]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Explain,
    Fix,
}

pub enum AnswerEvent {
    ChooseModel,
    /// It needs a key first.
    EnterKey,
    /// Shows the code it's about.
    Show(Entity<Document>, u32),
    /// The change was made in this file.
    Changed(Entity<Document>, u32),
    Close,
}

enum State {
    Asking,
    /// The person stopped it.
    Stopped,
    Failed(AskError),
    /// Something is in the way that no other model would change.
    Stuck(SharedString),
    /// An answer that has no usable change in it.
    Unusable(fix::FixError),
    Explained,
    /// The model found nothing to change.
    Fine,
    Change(Change),
}

struct Change {
    /// What comes in the place of the code.
    new: String,
    diff: Diff,
    list: ListState,
}

pub struct AnswerView {
    kind: Kind,
    document: WeakEntity<Document>,
    /// The file as the project calls it.
    path: SharedString,
    language: &'static str,
    /// Where the code is by now.
    range: Range<usize>,
    /// The code the question was about.
    code: String,
    words: SharedString,
    models: Entity<Models>,
    /// The ones that failed since the last answer.
    failed: Vec<Model>,
    state: State,
    text: Entity<TextViewState>,
    wrote: String,
    sieve: Sieve,
    asking: Option<Task<()>>,
    reply: Entity<InputState>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AnswerEvent> for AnswerView {}

impl Focusable for AnswerView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl AnswerView {
    /// Asks right away. `rows` are the lines of the document it's about.
    #[expect(clippy::too_many_arguments, reason = "all of it is the question")]
    pub fn new(
        kind: Kind,
        document: &Entity<Document>,
        rows: Range<usize>,
        words: String,
        root: &Path,
        models: Entity<Models>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (path, language, range) = {
            let document = document.read(cx);
            let text = document.editor().read(cx).text();
            let range = text.line_start_offset(rows.start)
                ..text.line_end_offset(rows.end.max(rows.start + 1) - 1);
            let path = document.path().map_or_else(
                || document.name(),
                |path| {
                    let path = path.strip_prefix(root).unwrap_or(path);
                    path.to_string_lossy().into_owned().into()
                },
            );
            (path, document.language(), range)
        };
        let reply = cx.new(|cx| {
            InputState::new(window, cx).placeholder(match kind {
                Kind::Explain => "Ask something about this code",
                Kind::Fix => "Say what should be different",
            })
        });
        let editor = document.read(cx).editor().clone();
        let subscriptions = vec![
            cx.subscribe(&editor, |this, _, event: &InputEditsEvent, _| {
                for (edit, _) in event.edits() {
                    this.range = moved(&this.range, edit);
                }
            }),
            cx.subscribe_in(&reply, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.reply(window, cx);
                }
            }),
            cx.observe(&models, |_, _, cx| cx.notify()),
        ];
        let mut view = Self {
            kind,
            document: document.downgrade(),
            path,
            language,
            range,
            code: String::new(),
            words: words.into(),
            models,
            failed: Vec::new(),
            state: State::Asking,
            text: cx.new(|cx| {
                TextViewState::markdown("", cx)
                    .motion(TextViewMotion::default().with_stream_fade(crate::transcript::FADE))
            }),
            wrote: String::new(),
            sieve: Sieve::default(),
            asking: None,
            reply,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        view.ask(cx);
        view
    }

    /// What it says so far, for tests.
    pub fn wrote(&self) -> &str {
        &self.wrote
    }

    /// The change that waits for a yes.
    pub fn change(&self) -> Option<&str> {
        match &self.state {
            State::Change(change) => Some(&change.new),
            _ => None,
        }
    }

    pub fn is_asking(&self) -> bool {
        matches!(self.state, State::Asking)
    }

    /// What went wrong, in words.
    pub fn problem(&self) -> Option<String> {
        match &self.state {
            State::Failed(error) => Some(error.to_string()),
            State::Unusable(error) => Some(error.to_string()),
            State::Stuck(text) => Some(text.to_string()),
            State::Stopped => Some("Stopped.".into()),
            State::Asking | State::Explained | State::Fine | State::Change(_) => None,
        }
    }

    /// Someone else can answer now. Asks again if there is no answer yet.
    pub fn model_changed(&mut self, cx: &mut Context<Self>) {
        if self.problem().is_some() {
            self.ask(cx);
        }
    }

    pub fn ask(&mut self, cx: &mut Context<Self>) {
        self.asking = None;
        self.wrote.clear();
        self.sieve = Sieve::default();
        self.text.update(cx, |text, cx| text.set_text("", cx));
        self.scroll.set_offset(Point::default());
        cx.notify();
        let Some(document) = self.document.upgrade() else {
            self.state = State::Stuck("The file was closed. Open it and ask again.".into());
            return;
        };
        let text = document.read(cx).editor().read(cx).text().clone();
        self.range = self.range.start.min(text.len())..self.range.end.min(text.len());
        if self.range.len() > MOST {
            let text = "That's too much code for one question. Select a smaller piece.";
            self.state = State::Stuck(text.into());
            return;
        }
        let snippet = self.snippet(&text);
        self.code.clone_from(&snippet.code);
        let request = match self.kind {
            Kind::Explain => explain::request(&snippet),
            Kind::Fix => fix::request(&snippet),
        };
        self.state = State::Asking;
        let models = self.models.read(cx);
        let model = models.model().clone();
        let answering = models.ask(request, model.clone());
        self.asking = Some(cx.spawn(async move |this, cx| {
            while let Ok(piece) = answering.pieces.recv().await {
                let mut more = String::new();
                let mut piece = Some(piece);
                let mut end = None;
                // All that is there goes on screen at once.
                while let Some(next) = piece {
                    match next {
                        Piece::Text(text) => more.push_str(&text),
                        Piece::End(result) => end = Some(result),
                    }
                    piece = answering.pieces.try_recv().ok();
                }
                let told = this.update(cx, |this, cx| {
                    this.write(&more, cx);
                    match end {
                        Some(Ok(answer)) => this.answered(&answer, cx),
                        Some(Err(error)) => this.fail(model.clone(), error, cx),
                        None => {}
                    }
                });
                if told.is_err() {
                    return;
                }
            }
        }));
    }

    fn snippet(&self, text: &Rope) -> Snippet {
        let first = text.offset_to_point(self.range.start).row;
        let last = text.offset_to_point(self.range.end).row;
        let lines = |rows: Range<usize>| {
            if rows.is_empty() {
                return String::new();
            }
            let range = text.line_start_offset(rows.start)..text.line_end_offset(rows.end - 1);
            // A line can be as long as a file.
            let some = text.slice(range).chars().take(MOST / 4);
            some.collect()
        };
        let rows = text.offset_to_point(text.len()).row + 1;
        Snippet {
            code: text.slice(self.range.clone()).to_string(),
            language: self.language.into(),
            path: self.path.to_string(),
            before: lines(first.saturating_sub(AROUND)..first),
            after: lines(last + 1..(last + 1 + AROUND).min(rows).max(last + 1)),
            words: self.words.to_string(),
        }
    }

    fn write(&mut self, more: &str, cx: &mut Context<Self>) {
        if !more.is_empty() {
            self.wrote.push_str(more);
            let more = self.sieve.sift(more);
            self.text.update(cx, |text, cx| text.push_str(&more, cx));
            cx.notify();
        }
    }

    fn fail(&mut self, model: Model, error: AskError, cx: &mut Context<Self>) {
        self.failed.push(model);
        self.state = State::Failed(error);
        // To know who else there is.
        self.models.update(cx, Models::refresh);
        cx.notify();
    }

    fn answered(&mut self, answer: &str, cx: &mut Context<Self>) {
        self.failed.clear();
        cx.notify();
        if self.kind == Kind::Explain {
            self.state = State::Explained;
            return;
        }
        let new = match fix::replacement(answer, &self.code) {
            Ok(new) if new == self.code => {
                self.state = State::Fine;
                return;
            }
            Ok(new) => new,
            Err(error) => {
                self.state = State::Unusable(error);
                return;
            }
        };
        let Some((text, changed)) = self.changed(&new, cx) else {
            self.state = State::Stuck(CHANGED.into());
            return;
        };
        let path = self.path.to_string();
        let work = cx.background_executor().spawn(async move {
            let hunks = hunks::hunks(&text, &changed);
            Diff::new(vec![review::proposal(Path::new(&path), &hunks)])
        });
        self.asking = Some(cx.spawn(async move |this, cx| {
            let diff = work.await;
            this.update(cx, |this, cx| {
                let list = ListState::new(diff.len(), ListAlignment::Top, px(600.));
                this.state = State::Change(Change { new, diff, list });
                cx.notify();
            })
            .ok();
        }));
    }

    /// The text of the file now and with the change in it. Nothing when the
    /// code isn't any more what the question was about.
    fn changed(&self, new: &str, cx: &App) -> Option<(String, String)> {
        let document = self.document.upgrade()?;
        let text = document.read(cx).editor().read(cx).text().to_string();
        let before = text.get(..self.range.start)?;
        let after = text.get(self.range.end..)?;
        let same = text.get(self.range.clone())? == self.code;
        let changed = [before, new, after].concat();
        same.then_some((text, changed))
    }

    pub fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let State::Change(change) = &self.state else {
            return;
        };
        let stuck = match (self.document.upgrade(), self.changed(&change.new, cx)) {
            (None, _) => "The file was closed. Open it and ask again.",
            (Some(document), _) if !document.read(cx).editor().read(cx).is_editable() => {
                "This file can't be written."
            }
            (Some(_), None) => CHANGED,
            (Some(document), Some((_, text))) => {
                let line = document.update(cx, |document, cx| {
                    document.put(&text, window, cx);
                    let text = document.editor().read(cx).text();
                    text.offset_to_point(self.range.start.min(text.len())).row
                });
                let line = change.diff.first_line().unwrap_or(line + 1);
                let line = u32::try_from(line).unwrap_or(1);
                cx.emit(AnswerEvent::Changed(document, line));
                return;
            }
        };
        self.state = State::Stuck(stuck.into());
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.asking = None;
        self.state = State::Stopped;
        cx.notify();
    }

    /// Asks again with what is in the field.
    fn reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let words = self.reply.read(cx).value();
        if words.trim().is_empty() {
            return;
        }
        self.words = words;
        self.reply
            .update(cx, |reply, cx| reply.set_value("", window, cx));
        self.ask(cx);
        window.focus(&self.focus, cx);
    }

    fn scroll(&self, by: Pixels, cx: &mut Context<Self>) {
        match &self.state {
            State::Change(change) => change.list.scroll_by(by),
            _ => {
                let most = self.scroll.max_offset().y;
                let y = (self.scroll.offset().y - by).clamp(-most, px(0.));
                self.scroll.set_offset(point(px(0.), y));
            }
        }
        cx.notify();
    }

    fn page(&self) -> Pixels {
        match &self.state {
            State::Change(change) => change.list.viewport_bounds().size.height * 0.8,
            _ => self.scroll.bounds().size.height * 0.8,
        }
    }

    /// The first line of the code, from 1.
    fn line(&self, cx: &App) -> Option<(Entity<Document>, u32)> {
        let document = self.document.upgrade()?;
        let text = document.read(cx).editor().read(cx).text();
        let row = text.offset_to_point(self.range.start.min(text.len())).row;
        Some((document.clone(), u32::try_from(row + 1).ok()?))
    }

    fn draw_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let line = self.line(cx).map_or(0, |(_, line)| line);
        let last = line as usize + self.code.lines().count().max(1) - 1;
        let place = if last == line as usize {
            format!("{}:{line}", self.path)
        } else {
            format!("{}:{line}-{last}", self.path)
        };
        let model = self.models.read(cx).model().name.clone();
        h_flex()
            .flex_none()
            .h(px(40.))
            .px_5()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(match self.kind {
                        Kind::Explain => "Explain",
                        Kind::Fix => "Fix",
                    }),
            )
            .child(
                div()
                    .id("place")
                    .min_w_0()
                    .truncate()
                    .text_ellipsis_start()
                    .cursor_pointer()
                    .text_color(muted)
                    .hover(|name| name.underline())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some((document, line)) = this.line(cx) {
                            cx.emit(AnswerEvent::Show(document, line));
                        }
                    }))
                    .child(place),
            )
            .child(div().flex_1())
            .child(
                Button::new("model")
                    .ghost()
                    .small()
                    .label(model)
                    .tooltip("Who answers")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AnswerEvent::ChooseModel))),
            )
            .child(
                Button::new("close")
                    .ghost()
                    .small()
                    .icon(IconName::Close)
                    .tooltip("Close")
                    .accessibility_label("Close")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AnswerEvent::Close))),
            )
    }

    fn draw_body(&self, cx: &mut Context<Self>) -> AnyElement {
        if let State::Change(change) = &self.state {
            let this = cx.entity().downgrade();
            let on_act: OnAct = std::rc::Rc::new(move |act, _, cx| {
                _ = this.update(cx, |this, cx| this.act(act, cx));
            });
            let view = cx.entity();
            return div()
                .size_full()
                .child(
                    list(change.list.clone(), move |part, _, cx| {
                        let view = view.read(cx);
                        let State::Change(change) = &view.state else {
                            return div().into_any_element();
                        };
                        let part = change.diff.draw(part, false, &on_act, cx);
                        div().px_5().child(part).into_any_element()
                    })
                    .size_full(),
                )
                .vertical_scrollbar(&change.list)
                .into_any_element();
        }
        let muted = cx.theme().muted_foreground;
        let waiting = self.wrote.is_empty() && self.is_asking();
        div()
            .id("answer text")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .vertical_scrollbar(&self.scroll)
            .child(
                h_flex().justify_center().px_5().py_4().child(
                    v_flex()
                        .w_full()
                        .max_w(WIDTH)
                        .gap_3()
                        .when(!self.words.trim().is_empty(), |all| {
                            all.child(div().text_sm().text_color(muted).child(self.words.clone()))
                        })
                        .when(waiting, |all| {
                            all.child(div().text_sm().text_color(muted).child("Reading the code"))
                        })
                        .when(!self.wrote.is_empty(), |all| {
                            all.child(markdown(&self.text, open_web))
                        }),
                ),
            )
            .into_any_element()
    }

    fn act(&mut self, act: Act, cx: &mut Context<Self>) {
        match act {
            Act::Open { line, .. } => {
                let line = line.and_then(|line| u32::try_from(line).ok());
                if let Some((document, first)) = self.line(cx) {
                    cx.emit(AnswerEvent::Show(document, line.unwrap_or(first)));
                }
            }
            Act::Fold(file) => {
                if let State::Change(change) = &mut self.state {
                    change.diff.fold(file);
                    change.list.reset(change.diff.len());
                    cx.notify();
                }
            }
            Act::UndoFile(_) | Act::UndoPiece(..) => {}
        }
    }

    /// What there is to say or to decide, over the field.
    fn draw_state(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let line = h_flex().w_full().gap_2().text_sm();
        let again = |label: &'static str| {
            Button::new("again")
                .small()
                .label(label)
                .on_click(cx.listener(|this, _, _, cx| this.ask(cx)))
        };
        let line = match &self.state {
            State::Explained => return None,
            State::Asking => {
                line.child(div().flex_1().text_color(theme.muted_foreground).child(
                    match self.kind {
                        _ if self.wrote.is_empty() => "Waiting for the first words",
                        Kind::Explain => "Explaining",
                        Kind::Fix => "Writing the change. Nothing is touched yet.",
                    },
                ))
                .child(
                    Button::new("stop")
                        .small()
                        .label("Stop")
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            }
            State::Fine => line
                .child(div().flex_1().child("It found nothing to change."))
                .child(again("Ask again")),
            State::Change(_) => line
                .child(
                    div()
                        .flex_1()
                        .text_color(theme.muted_foreground)
                        .child("The file isn't changed yet."),
                )
                .child(
                    Button::new("no")
                        .small()
                        .label("Leave it")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(AnswerEvent::Close))),
                )
                .child(
                    Button::new("yes")
                        .small()
                        .primary()
                        .label("Make the change")
                        .on_click(cx.listener(|this, _, window, cx| this.accept(window, cx))),
                ),
            State::Stopped | State::Stuck(_) | State::Unusable(_) | State::Failed(_) => {
                return Some(self.draw_problem(cx).into_any_element());
            }
        };
        Some(line.into_any_element())
    }

    fn draw_problem(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let bad = !matches!(self.state, State::Stopped);
        let (next, key) = match &self.state {
            State::Failed(error) => (
                self.models.read(cx).next_after(&self.failed, error),
                matches!(error, AskError::NoKey(_) | AskError::KeyRefused(_)),
            ),
            _ => (None, false),
        };
        let can_ask = self.document.upgrade().is_some();
        v_flex()
            .w_full()
            .gap_2()
            .text_sm()
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .when(bad, |line| {
                        line.child(
                            div()
                                .mt(px(7.))
                                .size(px(6.))
                                .flex_none()
                                .rounded_full()
                                .bg(theme.danger),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.problem().unwrap_or_default()),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .when(key, |line| {
                        line.child(
                            Button::new("key")
                                .small()
                                .primary()
                                .label("Enter a key")
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(AnswerEvent::EnterKey)),
                                ),
                        )
                    })
                    .children(next.map(|next| {
                        Button::new("next")
                            .debug_selector(|| "next model".into())
                            .small()
                            .when(!key, |button| button.primary())
                            .label(format!("Ask {}", next.name))
                            .on_click(cx.listener(move |this, _, _, cx| this.use_next(&next, cx)))
                    }))
                    .when(can_ask, |line| {
                        line.child(
                            Button::new("again")
                                .small()
                                .label("Try again")
                                .on_click(cx.listener(|this, _, _, cx| this.ask(cx))),
                        )
                    })
                    .child(
                        Button::new("other")
                            .small()
                            .ghost()
                            .label("Choose a model")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AnswerEvent::ChooseModel))),
                    ),
            )
    }

    fn use_next(&mut self, next: &Model, cx: &mut Context<Self>) {
        // It's one that costs nothing, or it wouldn't have been offered.
        let chosen = self
            .models
            .update(cx, |models, cx| models.choose(next.clone(), cx).is_ok());
        if chosen {
            self.ask(cx);
        }
    }
}

const CHANGED: &str = "The code has changed since the question. Ask again.";

/// Where the code is after an edit. What's typed in it belongs to it.
fn moved(range: &Range<usize>, edit: &InputEdit) -> Range<usize> {
    let (start, old, new) = (edit.start_byte, edit.old_end_byte, edit.new_end_byte);
    let shift = |at: usize| at - old + new;
    if old <= range.start {
        shift(range.start)..shift(range.end)
    } else if start >= range.end {
        range.clone()
    } else {
        range.start.min(start)..if old <= range.end {
            shift(range.end)
        } else {
            new
        }
    }
}

impl Render for AnswerView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let line = SCROLL;
        v_flex()
            .id("answer")
            .key_context("Answer")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Accept, window, cx| this.accept(window, cx)))
            .on_action(cx.listener(|_, _: &Close, _, cx| cx.emit(AnswerEvent::Close)))
            .on_action(cx.listener(move |this, _: &ScrollUp, _, cx| this.scroll(-line, cx)))
            .on_action(cx.listener(move |this, _: &ScrollDown, _, cx| this.scroll(line, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.scroll(-this.page(), cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.scroll(this.page(), cx)))
            .on_action(cx.listener(|this, _: &Reply, window, cx| {
                window.focus(&this.reply.focus_handle(cx), cx);
            }))
            .size_full()
            .bg(cx.theme().background)
            .child(self.draw_header(cx))
            .child(div().flex_1().min_h_0().child(self.draw_body(cx)))
            .child(
                h_flex()
                    .flex_none()
                    .justify_center()
                    .px_5()
                    .pb_4()
                    .pt_3()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(WIDTH)
                            .gap_3()
                            .children(self.draw_state(cx))
                            .child(Input::new(&self.reply)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::input::Point;

    use super::{InputEdit, moved};

    #[test]
    fn the_code_is_followed_while_the_file_changes() {
        let after = |start, old, new| {
            let edit = InputEdit {
                start_byte: start,
                old_end_byte: old,
                new_end_byte: new,
                start_position: Point::new(0, start),
                old_end_position: Point::new(0, old),
                new_end_position: Point::new(0, new),
            };
            moved(&(10..20), &edit)
        };
        // Before it, after it, and in it.
        assert_eq!(after(2, 2, 5), 13..23);
        assert_eq!(after(2, 5, 2), 7..17);
        assert_eq!(after(10, 10, 12), 12..22);
        assert_eq!(after(20, 20, 25), 10..20);
        assert_eq!(after(12, 14, 13), 10..19);
        // Over its edges.
        assert_eq!(after(5, 12, 5), 5..13);
        assert_eq!(after(18, 25, 18), 10..18);
        assert_eq!(after(0, 30, 0), 0..0);
    }
}
