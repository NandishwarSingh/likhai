//! One task: what was asked, what the agent says, what the check says and
//! what it changed, all on one page.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextViewState;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::{Check, Reader, State, Task as Job, TaskDetails, TaskState, clean};
use likhai_review::{ApplyError, Patch};

use crate::agentnet::{AgentNet, task_state};
use crate::agents::{dot, task_color, tell_failure};
use crate::composer::{Composer, ComposerEvent};
use crate::diff::{Act, Diff, File, OnAct};
use crate::emojis;
use crate::review;
use crate::tasks_view::{can_cancel, cancel, check_text};
use crate::transcript::{markdown, open_web};

actions!(
    task,
    [
        ScrollUp,
        ScrollDown,
        PageUp,
        PageDown,
        ToTop,
        ToBottom,
        /// Puts the changes in the project, or takes them out again.
        PutIn
    ]
);

pub fn bind(cx: &mut App) {
    let here = Some("Task && !Input");
    cx.bind_keys([
        KeyBinding::new("up", ScrollUp, here),
        KeyBinding::new("down", ScrollDown, here),
        KeyBinding::new("pageup", PageUp, Some("Task")),
        KeyBinding::new("pagedown", PageDown, Some("Task")),
        KeyBinding::new("pageup", PageUp, Some("Task > Composer > Input")),
        KeyBinding::new("pagedown", PageDown, Some("Task > Composer > Input")),
        KeyBinding::new("space", PageDown, here),
        KeyBinding::new("home", ToTop, here),
        KeyBinding::new("end", ToBottom, here),
        KeyBinding::new("cmd-enter", PutIn, Some("Task")),
        KeyBinding::new("cmd-enter", PutIn, Some("Task > Composer > Input")),
    ]);
}

const LINE: Pixels = px(60.);
/// The page's parts before the changes.
const ABOVE: usize = 4;
/// How much of the end of a check's output is shown.
const MAX_OUTPUT: u64 = 200 * 1024;
const WIDTH: Pixels = px(780.);

pub enum TaskViewEvent {
    Open { path: PathBuf, line: Option<usize> },
    ShowAgent(String),
    Say(SharedString),
}

/// Whether the changes can go in the project the way it is now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Fit {
    #[default]
    Unknown,
    Yes,
    /// They are in it, and can be taken out.
    In,
    No(SharedString),
}

fn fit(repo: &Path, patch: &Path) -> Fit {
    match likhai_review::check(repo, patch) {
        Ok(()) => Fit::Yes,
        Err(_) if likhai_review::check_back(repo, patch).is_ok() => Fit::In,
        Err(error) => Fit::No(told(&error)),
    }
}

/// What went wrong, for the page.
fn told(error: &ApplyError) -> SharedString {
    let ApplyError::DoesntFit { files, .. } = error else {
        return format!("They can't go in: {error}.").into();
    };
    let Some(first) = files.first() else {
        return format!("They can't go in: {error}.").into();
    };
    let more = match files.len() {
        1 => String::new(),
        count => format!(" and {} more", count - 1),
    };
    format!(
        "They don't fit the project as it is now, because of {}{more}.",
        first.display()
    )
    .into()
}

/// Everything about the task that has to be read from disk.
struct Loaded {
    details: TaskDetails,
    output: SharedString,
    changes: Result<Vec<File>>,
}

pub struct TaskView {
    net: Entity<AgentNet>,
    root: PathBuf,
    id: i64,
    /// What the page was made from, to notice when it's old.
    shown: Option<Job>,
    details: Option<TaskDetails>,
    summary: Entity<TextViewState>,
    instructions: Entity<TextViewState>,
    output: SharedString,
    output_open: bool,
    instructions_open: bool,
    diff: Diff,
    /// Why there are no changes to see.
    no_changes: Option<SharedString>,
    fit: Fit,
    /// Asks git whether they fit.
    looking: Option<Task<()>>,
    /// They are on their way in or out.
    moving: bool,
    list: ListState,
    composer: Entity<Composer>,
    /// The page itself, when there's nothing to write.
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TaskViewEvent> for TaskView {}

impl Focusable for TaskView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.answer() {
            Some(_) => self.composer.focus_handle(cx),
            None => self.focus.clone(),
        }
    }
}

fn load(database: &Path, id: i64, changes: &Path, output: &Path) -> Result<Loaded> {
    let State::Installed(reader) = Reader::open(database)? else {
        anyhow::bail!("agentNet isn't set up on this Mac");
    };
    let details = reader.task(id)?;
    Ok(Loaded {
        details: details.with_context(|| format!("there is no task {id}"))?,
        output: end_of(output).into(),
        changes: read_changes(changes),
    })
}

/// The end of a file, which is where a test's result is.
fn end_of(path: &Path) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(MAX_OUTPUT)))?;
        let mut bytes = Vec::new();
        file.take(MAX_OUTPUT).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    clean(&String::from_utf8_lossy(&read().unwrap_or_default()))
}

fn read_changes(path: &Path) -> Result<Vec<File>> {
    // A task that changed nothing, or that isn't there yet.
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(review::sent_back(Patch::read(path)?))
}

impl TaskView {
    pub fn new(
        net: Entity<AgentNet>,
        root: PathBuf,
        id: i64,
        draft: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let composer =
            cx.new(|cx| Composer::new(&root, "What should be different", draft, window, cx));
        let subscriptions = vec![
            cx.observe_in(&net, window, |this, _, window, cx| {
                let writes = this.composer.focus_handle(cx).contains_focused(window, cx);
                this.refresh(cx);
                // The field goes away with the question, and the keyboard
                // may not go with it.
                if writes && this.answer().is_none() {
                    window.focus(&this.focus, cx);
                }
            }),
            cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
                if matches!(event, ComposerEvent::Send) {
                    this.send(window, cx);
                }
            }),
        ];
        let mut view = Self {
            net,
            root,
            id,
            shown: None,
            details: None,
            summary: cx.new(|cx| TextViewState::markdown("", cx)),
            instructions: cx.new(|cx| TextViewState::markdown("", cx)),
            output: SharedString::default(),
            output_open: false,
            instructions_open: false,
            diff: Diff::default(),
            no_changes: None,
            fit: Fit::Unknown,
            looking: None,
            moving: false,
            list: ListState::new(ABOVE, ListAlignment::Top, px(600.)),
            composer,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        view.refresh(cx);
        view
    }

    pub fn id(&self) -> i64 {
        self.id
    }

    pub fn composer(&self) -> &Entity<Composer> {
        &self.composer
    }

    /// What happens with what is written here. None when nothing can be.
    fn answer(&self) -> Option<&'static str> {
        match self.shown.as_ref()?.state {
            TaskState::NeedsInput => Some("It has a question. What you send is the answer."),
            TaskState::Done | TaskState::Failed => {
                Some("What you send goes back to the agent, and it works on it again.")
            }
            _ => None,
        }
    }

    fn scroll(&self, down: bool, page: bool, cx: &mut Context<Self>) {
        let far = if page {
            self.list.viewport_bounds().size.height - LINE
        } else {
            LINE
        };
        self.list.scroll_by(if down { far } else { -far });
        cx.notify();
    }

    pub fn details(&self) -> Option<&TaskDetails> {
        self.details.as_ref()
    }

    /// Reads the task again when it moved on.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let net = self.net.read(cx);
        let now = net.task(self.id).cloned();
        if now.is_none() && self.shown.is_some() || now.is_some() && now == self.shown {
            return;
        }
        self.shown = now;
        let (database, files, id) = (net.database(), net.files(self.id), self.id);
        let loading = cx
            .background_executor()
            .spawn(async move { load(&database, id, &files.changes(), &files.verify()) });
        cx.spawn(async move |this, cx| {
            let loaded = loading.await;
            this.update(cx, |this, cx| match loaded {
                Ok(loaded) => this.fill(loaded, cx),
                Err(error) => {
                    this.no_changes = Some(format!("{error:#}.").into());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn fill(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        let first = self.details.is_none();
        let (result, asked) = (
            clean(&loaded.details.result),
            clean(&loaded.details.instructions),
        );
        self.summary
            .update(cx, |text, cx| text.set_text(&emojis::without(&result), cx));
        self.instructions
            .update(cx, |text, cx| text.set_text(&emojis::without(&asked), cx));
        self.output = loaded.output;
        if first {
            self.output_open = loaded.details.task.check == Check::Failed;
            // Without an answer yet, the question is what there is to read.
            self.instructions_open = result.trim().is_empty();
        }
        self.details = Some(loaded.details);
        match loaded.changes {
            Ok(files) => {
                self.no_changes = files.is_empty().then(|| "It changed no files.".into());
                self.diff.replace(files);
            }
            Err(error) => {
                self.no_changes = Some(format!("The changes can't be shown: {error:#}.").into());
                self.diff.replace(Vec::new());
            }
        }
        self.list.reset(ABOVE + self.diff.len());
        self.look(cx);
        cx.notify();
    }

    pub fn fit(&self) -> &Fit {
        &self.fit
    }

    /// The project the task was for, which may be another than this window's.
    fn repo(&self) -> &Path {
        match &self.details {
            Some(details) => Path::new(&details.task.repo),
            None => &self.root,
        }
    }

    /// Finds out whether the changes fit, also after files changed.
    pub fn look(&mut self, cx: &mut Context<Self>) {
        let over = |task: &Job| matches!(task.state, TaskState::Done | TaskState::Failed);
        if self.diff.is_empty() || self.moving || !self.shown.as_ref().is_some_and(over) {
            self.looking = None;
            self.set_fit(Fit::Unknown, cx);
            return;
        }
        let (repo, patch) = (self.repo().to_owned(), self.changes_file(cx));
        let looking = cx
            .background_executor()
            .spawn(async move { fit(&repo, &patch) });
        self.looking = Some(cx.spawn(async move |this, cx| {
            let fit = looking.await;
            this.update(cx, |this, cx| this.set_fit(fit, cx)).ok();
        }));
    }

    fn changes_file(&self, cx: &App) -> PathBuf {
        self.net.read(cx).files(self.id).changes()
    }

    fn set_fit(&mut self, fit: Fit, cx: &mut Context<Self>) {
        if self.fit != fit {
            self.fit = fit;
            self.list.splice(ABOVE - 1..ABOVE, 1);
            cx.notify();
        }
    }

    /// Puts the changes in the project, or takes them out when they are in it.
    fn put_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let back = match &self.fit {
            Fit::Yes => false,
            Fit::In => true,
            Fit::Unknown | Fit::No(_) => return,
        };
        let (repo, patch) = (self.repo().to_owned(), self.changes_file(cx));
        let act = if back {
            likhai_review::take_back
        } else {
            likhai_review::apply
        };
        self.moving = true;
        let work = cx
            .background_executor()
            .spawn(async move { act(&repo, &patch) });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            this.update_in(cx, |this, window, cx| {
                this.moving = false;
                this.look(cx);
                match result {
                    Ok(()) => cx.emit(TaskViewEvent::Say(this.moved(back))),
                    Err(error) => {
                        window.push_notification(Notification::error(told(&error)), cx);
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn moved(&self, back: bool) -> SharedString {
        let (id, what) = (self.id, self.diff.summary());
        match back {
            false => format!("Task {id} is in the project: {what}").into(),
            true => format!("Task {id} is out of the project again").into(),
        }
    }

    fn act(&mut self, act: Act, cx: &mut Context<Self>) {
        match act {
            Act::Open { path, line } => cx.emit(TaskViewEvent::Open {
                path: self.repo().join(path),
                line,
            }),
            Act::Fold(file) => {
                let before = self.diff.len();
                self.diff.fold(file);
                self.list.splice(ABOVE..ABOVE + before, self.diff.len());
                cx.notify();
            }
            Act::UndoFile(_) | Act::UndoPiece(..) => {}
        }
    }

    /// An answer to its question, or feedback that sends it back to work.
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let message = self
            .composer
            .update(cx, |composer, cx| composer.take(window, cx));
        let Some(message) = message else { return };
        let (id, text) = (self.id, message.text);
        let net = self.net.read(cx);
        let sending = net.run(move |commands| commands.answer_task(id, &text), cx);
        tell_failure(sending, window, cx);
    }

    fn draw_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let task = self.shown.as_ref();
        let id = self.id;
        let worker = task.and_then(|task| task.worker.clone());
        h_flex()
            .flex_none()
            .h(px(40.))
            .px_5()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .children(task.map(|task| dot(task_color(task, cx), cx)))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("Task {id}")),
            )
            .children(task.map(|task| {
                let parts = [task_state(&task.state), check_text(task.check).into()];
                let parts: Vec<_> = parts.iter().filter(|part| !part.is_empty()).collect();
                let text = parts
                    .iter()
                    .map(|part| part.as_ref())
                    .collect::<Vec<&str>>();
                div().text_color(muted).child(text.join(", "))
            }))
            .children(worker.map(|worker| {
                let name = worker.clone();
                div()
                    .id("worker")
                    .cursor_pointer()
                    .text_color(muted)
                    .hover(|name| name.underline())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(TaskViewEvent::ShowAgent(name.clone()));
                    }))
                    .child(worker)
            }))
            .child(div().flex_1())
            .children(self.draw_move(cx))
            .children(task.filter(|task| can_cancel(task)).map(|_| {
                Button::new("cancel")
                    .small()
                    .label("Cancel the task")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cancel(&this.net, id, window, cx);
                    }))
            }))
    }

    /// The button that puts the changes in the project or takes them out.
    fn draw_move(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let label = match self.fit {
            Fit::Yes => "Put in the project",
            Fit::In => "Take out again",
            Fit::Unknown | Fit::No(_) => return None,
        };
        let failed = |task: &Job| task.check == Check::Failed;
        // What failed its check can go in, but it isn't what's asked for.
        let good = self.fit == Fit::Yes && !self.shown.as_ref().is_some_and(failed);
        Some(
            Button::new("put in")
                .debug_selector(|| "put in".into())
                .small()
                .label(label)
                .when(good, |button| button.primary())
                .disabled(self.moving)
                .on_click(cx.listener(|this, _, window, cx| this.put_in(window, cx))),
        )
    }

    /// How many files, and what git thinks of them.
    fn draw_changes(&self, muted: Hsla) -> impl IntoElement + use<> {
        let text = match &self.no_changes {
            Some(text) => text.clone(),
            None => self.diff.summary().into(),
        };
        let elsewhere = self.repo() != self.root;
        let line = div().text_sm().text_color(muted);
        v_flex()
            .pb_2()
            .gap_1()
            .child(line.child(text))
            .when(elsewhere && !self.diff.is_empty(), |all| {
                let text = format!("They are for {}.", self.repo().display());
                all.child(div().text_sm().text_color(muted).child(text))
            })
            .when_some(
                match &self.fit {
                    Fit::No(why) => Some(why.clone()),
                    Fit::In => Some("They are in the project.".into()),
                    Fit::Unknown | Fit::Yes => None,
                },
                |all, text| all.child(div().text_sm().child(text)),
            )
    }

    fn draw_part(&self, part: usize, cx: &mut Context<Self>) -> AnyElement {
        if part >= ABOVE {
            let this = cx.entity().downgrade();
            let on_act: OnAct = std::rc::Rc::new(move |act, _, cx| {
                _ = this.update(cx, |this, cx| this.act(act, cx));
            });
            let change = self.diff.draw(part - ABOVE, false, &on_act, cx);
            return div().px_5().child(change).into_any_element();
        }
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let Some(details) = &self.details else {
            return div().into_any_element();
        };
        let title = |text: &'static str| {
            div()
                .pt_4()
                .pb_1()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(text)
        };
        let folding = |id: &'static str, text: &'static str, open: bool| {
            h_flex()
                .id(id)
                .pt_4()
                .pb_1()
                .gap_1()
                .text_sm()
                .cursor_pointer()
                .font_weight(FontWeight::SEMIBOLD)
                .child(text)
                .child(
                    gpui_kit::component::Icon::new(if open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .text_color(muted),
                )
        };
        let body = match part {
            0 => v_flex()
                .child(
                    folding("instructions", "What was asked", self.instructions_open).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.instructions_open = !this.instructions_open;
                            this.list.splice(0..1, 1);
                            cx.notify();
                        }),
                    ),
                )
                .when(self.instructions_open, |all| {
                    all.text_sm().child(markdown(&self.instructions, open_web))
                }),
            1 if details.result.trim().is_empty() => v_flex(),
            1 => v_flex()
                .child(title("What it says"))
                .child(div().text_sm().child(markdown(&self.summary, open_web))),
            2 if details.test_cmd.is_empty() => v_flex().child(title("Check")).child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("There is no command that checks it."),
            ),
            2 => v_flex()
                .child(
                    folding("check", "Check", self.output_open).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.output_open = !this.output_open;
                            this.list.splice(2..3, 1);
                            cx.notify();
                        },
                    )),
                )
                .child(
                    div()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(match details.task.check {
                            Check::Failed => theme.danger,
                            _ => muted,
                        })
                        .child(clean(&details.test_cmd)),
                )
                .when(self.output_open && !self.output.is_empty(), |all| {
                    all.child(
                        div()
                            .id("output")
                            .mt_1()
                            .p_2()
                            .max_h(px(320.))
                            .overflow_y_scrollbar()
                            .rounded(theme.radius)
                            .bg(theme.secondary)
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .child(self.output.clone()),
                    )
                }),
            _ => v_flex()
                .child(title("Changes"))
                .child(self.draw_changes(muted)),
        };
        div().px_5().child(body).into_any_element()
    }
}

impl Render for TaskView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let answer = self.answer();
        let muted = cx.theme().muted_foreground;
        v_flex()
            .id("task")
            .key_context("Task")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ScrollUp, _, cx| this.scroll(false, false, cx)))
            .on_action(cx.listener(|this, _: &ScrollDown, _, cx| this.scroll(true, false, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.scroll(false, true, cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.scroll(true, true, cx)))
            .on_action(cx.listener(|this, _: &PutIn, window, cx| this.put_in(window, cx)))
            .on_action(cx.listener(|this, _: &ToTop, _, cx| {
                this.list.scroll_to(ListOffset::default());
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToBottom, _, cx| {
                this.list.scroll_to_end();
                cx.notify();
            }))
            .size_full()
            .bg(cx.theme().background)
            .child(self.draw_header(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        list(self.list.clone(), move |part, _, cx| {
                            this.update(cx, |this, cx| this.draw_part(part, cx))
                        })
                        .size_full(),
                    )
                    .vertical_scrollbar(&self.list),
            )
            .children(answer.map(|answer| {
                h_flex()
                    .flex_none()
                    .justify_center()
                    .px_5()
                    .pb_4()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(WIDTH)
                            .gap_2()
                            .child(div().text_xs().text_color(muted).child(answer))
                            .child(self.composer.clone()),
                    )
            }))
    }
}
