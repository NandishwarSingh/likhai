//! One agent at work: what it says and does as it happens, and a place to
//! talk to it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::{Change, EntryKind, LogReader, Task as Job, TaskState, WorkerState};

use crate::agentnet::{AgentNet, until, worker_state};
use crate::agents::{first_line, model, tell_failure};
use crate::composer::{Composer, ComposerEvent};
use crate::transcript::{Transcript, TranscriptEvent};

const LOOK_EVERY: Duration = Duration::from_millis(250);
const WIDTH: Pixels = px(780.);

pub enum AgentViewEvent {
    ShowTask(i64),
    OpenFile {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
}

pub struct AgentView {
    net: Entity<AgentNet>,
    root: PathBuf,
    worker: String,
    /// The one whose log is on screen.
    task: Option<i64>,
    transcript: Entity<Transcript>,
    /// How much of each limit is used, from 0 to 1, where the agent says so.
    limits: BTreeMap<String, f32>,
    composer: Entity<Composer>,
    check: Entity<InputState>,
    reading: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AgentViewEvent> for AgentView {}

impl Focusable for AgentView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }
}

impl AgentView {
    pub fn new(
        net: Entity<AgentNet>,
        root: PathBuf,
        worker: String,
        draft: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let transcript = cx.new(|cx| Transcript::new(&root, cx));
        let composer = cx.new(|cx| Composer::new(&root, "Give it a new task", draft, window, cx));
        let check = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Command that checks the work, like make test")
        });
        let subscriptions = vec![
            cx.observe(&net, |this, _, cx| {
                this.follow(cx);
                cx.notify();
            }),
            cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
                if matches!(event, ComposerEvent::Send) {
                    this.send(window, cx);
                }
            }),
            cx.subscribe(&transcript, |_, _, event, cx| {
                let TranscriptEvent::OpenFile { path, line, column } = event else {
                    return;
                };
                cx.emit(AgentViewEvent::OpenFile {
                    path: path.clone(),
                    line: *line,
                    column: *column,
                });
            }),
        ];
        let mut view = Self {
            net,
            root,
            worker,
            task: None,
            transcript,
            limits: BTreeMap::new(),
            composer,
            check,
            reading: None,
            _subscriptions: subscriptions,
        };
        view.follow(cx);
        view
    }

    pub fn worker(&self) -> &str {
        &self.worker
    }

    pub fn transcript(&self) -> &Entity<Transcript> {
        &self.transcript
    }

    pub fn composer(&self) -> &Entity<Composer> {
        &self.composer
    }

    fn job(&self, cx: &App) -> Option<Job> {
        let net = self.net.read(cx);
        net.task_of(net.worker(&self.worker)?).cloned()
    }

    /// Goes to the log of the task it has now.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let task = self.job(cx).map(|task| task.id);
        if task.is_none() || task == self.task {
            return;
        }
        self.task = task;
        self.transcript.update(cx, |all, cx| all.clear(cx));
        let path = self.net.read(cx).files(task.unwrap_or_default()).events();
        self.reading = Some(cx.spawn(async move |this, cx| {
            let mut log = LogReader::new(path);
            let mut first = true;
            loop {
                let read;
                (log, read) = cx
                    .background_executor()
                    .spawn(async move {
                        let read = log.read_new();
                        (log, read)
                    })
                    .await;
                let told = this.update(cx, |this, cx| {
                    // Without a log yet there's nothing to show, and that's
                    // no problem.
                    let changes = read.unwrap_or_default();
                    if !changes.is_empty() {
                        this.take_in(changes, cx);
                        if std::mem::take(&mut first) {
                            this.transcript.update(cx, |all, cx| all.show_end(cx));
                        }
                    }
                });
                if told.is_err() {
                    return;
                }
                cx.background_executor().timer(LOOK_EVERY).await;
            }
        }));
    }

    fn take_in(&mut self, changes: Vec<Change>, cx: &mut Context<Self>) {
        for change in &changes {
            let (Change::Added(entry) | Change::Updated(entry)) = change;
            if let EntryKind::Limit { name, used } = &entry.kind {
                self.limits.insert(name.clone(), *used);
            }
        }
        self.transcript.update(cx, |all, cx| all.apply(changes, cx));
        cx.notify();
    }

    /// An answer when it asked something, otherwise a new task for it.
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let asks = self
            .job(cx)
            .filter(|task| task.state == TaskState::NeedsInput);
        let message = self
            .composer
            .update(cx, |composer, cx| composer.take(window, cx));
        let Some(message) = message else { return };
        let text = message.text;
        let net = self.net.read(cx);
        if let Some(task) = asks {
            let answering = net.run(move |commands| commands.answer_task(task.id, &text), cx);
            tell_failure(answering, window, cx);
            return;
        }
        let (root, worker) = (self.root.clone(), self.worker.clone());
        let check = self.check.read(cx).value().to_string();
        let queueing = net.run(
            move |commands| commands.new_task(&text, &root, &worker, &check),
            cx,
        );
        let (typed, composer) = (message.typed, self.composer.clone());
        cx.spawn_in(window, async move |_, cx| {
            let queued = queueing.await;
            cx.update(|window, cx| match queued {
                Ok(said) => window.push_notification(Notification::info(said), cx),
                Err(error) => {
                    // It wasn't taken, so it goes back where it was typed.
                    composer.update(cx, |composer, cx| composer.set_text(&typed, window, cx));
                    window.push_notification(Notification::error(format!("{error:#}.")), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn hold(&self, hold: bool, window: &Window, cx: &mut Context<Self>) {
        let worker = self.worker.clone();
        let net = self.net.read(cx);
        let running = net.run(move |commands| commands.hold_worker(&worker, hold), cx);
        tell_failure(running, window, cx);
    }

    /// What happens with a message sent now, when it isn't read right away.
    fn waits(&self, cx: &App) -> Option<String> {
        let net = self.net.read(cx);
        let worker = net.worker(&self.worker)?;
        let task = net.task_of(worker);
        if task.is_some_and(|task| task.state == TaskState::NeedsInput) {
            return None;
        }
        if worker.held == Some(true) {
            return Some("You paused it. A new task waits until you resume it.".into());
        }
        if let Some(task) = worker.current_task {
            return Some(format!(
                "It's busy with task {task}. A new task waits until that is done."
            ));
        }
        match worker.state {
            WorkerState::Paused { until: Some(time) } => Some(format!(
                "It's out of its limit for {}. A new task waits until then.",
                until(time)
            )),
            WorkerState::Paused { until: None } => {
                Some("It's paused. A new task waits until it goes on.".into())
            }
            WorkerState::NeedsLogin => {
                Some("It's logged out. A new task waits until you log it in.".into())
            }
            _ if !net.service_running() => {
                Some("agentNet isn't running. A new task waits until it's started.".into())
            }
            _ => None,
        }
    }

    fn draw_limits(&self, cx: &App) -> impl IntoElement + use<> {
        let text = if self.limits.is_empty() {
            "limit not known".to_owned()
        } else {
            let limits = self.limits.iter().map(|(name, used)| {
                let name = match name.as_str() {
                    "five_hour" => "5 hours",
                    "seven_day" => "week",
                    name => name,
                };
                format!("{name} {:.0}%", used * 100.)
            });
            format!("limit used: {}", limits.collect::<Vec<_>>().join(", "))
        };
        div()
            .flex_none()
            .text_color(cx.theme().muted_foreground)
            .child(text)
    }

    fn draw_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let net = self.net.read(cx);
        let worker = net.worker(&self.worker);
        let job = worker.and_then(|worker| net.task_of(worker));
        v_flex()
            .flex_none()
            .px_5()
            .py_2()
            .gap_0p5()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .text_sm()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.worker.clone()),
                    )
                    .children(worker.map(|worker| {
                        div().text_color(muted).child(format!(
                            "{} · {}",
                            model(worker),
                            worker_state(worker)
                        ))
                    }))
                    .child(div().flex_1())
                    .child(self.draw_limits(cx))
                    .children(worker.and_then(|worker| worker.held).map(|held| {
                        let (icon, label) = if held {
                            (Lucide::Play, "Resume")
                        } else {
                            (Lucide::Pause, "Pause")
                        };
                        Button::new("hold")
                            .xsmall()
                            .icon(icon)
                            .label(label)
                            .debug_selector(|| "hold".into())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.hold(!held, window, cx);
                            }))
                    })),
            )
            .children(job.map(|job| {
                let id = job.id;
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(muted)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(format!("Task {id}: {}", first_line(&job.title))),
                    )
                    .child(
                        Button::new("show task")
                            .xsmall()
                            .label("Show the task")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(AgentViewEvent::ShowTask(id));
                            })),
                    )
            }))
    }
}

impl Render for AgentView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let asks = self
            .job(cx)
            .is_some_and(|task| task.state == TaskState::NeedsInput);
        let muted = cx.theme().muted_foreground;
        let nothing = self.transcript.read(cx).is_empty();
        v_flex()
            .id("agent")
            .key_context("Agent")
            .size_full()
            .bg(cx.theme().background)
            .child(self.draw_header(cx))
            .child(div().flex_1().min_h_0().map(|middle| {
                if nothing {
                    middle.child(
                        h_flex()
                            .size_full()
                            .justify_center()
                            .text_sm()
                            .text_color(muted)
                            .child(if self.task.is_some() {
                                "Nothing written yet"
                            } else {
                                "It hasn't had a task yet"
                            }),
                    )
                } else {
                    middle.child(self.transcript.clone())
                }
            }))
            .child(
                h_flex()
                    .flex_none()
                    .justify_center()
                    .px_5()
                    .pb_4()
                    .pt_1()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(WIDTH)
                            .gap_2()
                            .child(div().text_xs().text_color(muted).child(if asks {
                                "It has a question. What you send is the answer.".to_owned()
                            } else {
                                self.waits(cx)
                                    .unwrap_or_else(|| "What you send is a new task for it.".into())
                            }))
                            .child(self.composer.clone())
                            .when(!asks, |all| all.child(Input::new(&self.check).small())),
                    ),
            )
    }
}
