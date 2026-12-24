//! agentNet's workers in a list on the left, always in sight.

use std::ffi::OsString;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::{Check, Task as Job, TaskState, Worker, WorkerKind, WorkerState};

use crate::agentnet::{AgentNet, Link, worker_state};
use crate::chats::heading;
use crate::confirm::confirm;

/// What the middle of the window shows instead of a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    Agent(String),
    Tasks,
    Task(i64),
}

pub enum AgentsEvent {
    Show(Shown),
    /// A login, which needs a terminal.
    Run(Vec<OsString>),
}

struct Adding {
    kind: WorkerKind,
    input: Entity<InputState>,
    _events: Subscription,
}

pub struct Agents {
    net: Entity<AgentNet>,
    /// The one in the middle of the window, set by the window.
    pub shown: Option<Shown>,
    adding: Option<Adding>,
    _net_changes: Subscription,
}

impl EventEmitter<AgentsEvent> for Agents {}

/// The model without its maker, with the effort.
pub fn model(worker: &Worker) -> String {
    let model = worker.model.rsplit('/').next().unwrap_or_default();
    let model = match (&worker.kind, model) {
        (WorkerKind::Claude, "") => "claude",
        (_, "") => "default model",
        (_, model) => model,
    };
    format!("{model} {}", worker.effort).trim_end().to_owned()
}

/// The dot in front of a task or the worker that has it.
pub fn dot(color: Option<Hsla>, cx: &App) -> Div {
    let dot = div().size(px(6.)).flex_none().rounded_full();
    match color {
        Some(color) => dot.bg(color),
        None => dot.border_1().border_color(cx.theme().muted_foreground),
    }
}

pub fn task_color(task: &Job, cx: &App) -> Option<Hsla> {
    let theme = cx.theme();
    match task.state {
        TaskState::Running => Some(theme.link),
        TaskState::NeedsInput => Some(theme.warning),
        TaskState::Failed => Some(theme.danger),
        TaskState::Done if task.check == Check::Failed => Some(theme.danger),
        TaskState::Done => Some(theme.success),
        TaskState::Queued | TaskState::Cancelled | TaskState::Other(_) => None,
    }
}

impl Agents {
    pub fn new(net: Entity<AgentNet>, cx: &mut Context<Self>) -> Self {
        let changes = cx.observe(&net, |_, _, cx| cx.notify());
        Self {
            net,
            shown: None,
            adding: None,
            _net_changes: changes,
        }
    }

    /// Runs a command and says so when it doesn't work.
    fn run(
        &self,
        command: impl FnOnce(&likhai_agentnet::Commands) -> anyhow::Result<String> + Send + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let running = self.net.read(cx).run(command, cx);
        tell_failure(running, window, cx);
    }

    fn start_service(&self, window: &Window, cx: &mut Context<Self>) {
        let starting = self.net.update(cx, AgentNet::start_service);
        tell_failure(starting, window, cx);
    }

    fn login(&self, worker: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.net.read(cx).login_command(worker) {
            Ok(command) => {
                let command = command.into_iter().map(OsString::from).collect();
                cx.emit(AgentsEvent::Run(command));
            }
            Err(error) => {
                window.push_notification(Notification::error(format!("{error:#}.")), cx);
            }
        }
    }

    /// Asks for a name in the list.
    fn add(&mut self, kind: WorkerKind, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Name of the agent"));
        input.update(cx, |input, cx| input.focus(window, cx));
        let events = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
            match event {
                InputEvent::PressEnter { .. } => {}
                InputEvent::Blur => {
                    this.adding = None;
                    cx.notify();
                    return;
                }
                _ => return,
            }
            let Some(adding) = this.adding.take() else {
                return;
            };
            cx.notify();
            let name = input.read(cx).value().trim().to_owned();
            if name.is_empty() {
                return;
            }
            let worker = name.clone();
            let adding = this.net.read(cx).run(
                move |commands| commands.add_worker(&worker, adding.kind),
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                let added = adding.await;
                this.update_in(cx, |this, window, cx| match added {
                    // A new one can do nothing before it's logged in.
                    Ok(_) => this.login(&name, window, cx),
                    Err(error) => {
                        window.push_notification(Notification::error(format!("{error:#}.")), cx);
                    }
                })
                .ok();
            })
            .detach();
        });
        self.adding = Some(Adding {
            kind,
            input,
            _events: events,
        });
        cx.notify();
    }

    fn remove(&self, worker: String, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let busy = self.net.read(cx).worker(&worker);
        let busy = busy.is_some_and(|worker| worker.current_task.is_some());
        let text = if busy {
            "It's working on a task, which stops. Its sandbox folder stays, with its login."
        } else {
            "Its sandbox folder stays, with its login, so you can add it again."
        };
        confirm(
            format!("Remove {worker}?"),
            text,
            "Remove",
            move |window, cx| {
                let worker = worker.clone();
                _ = this.update(cx, |this, cx| {
                    this.run(move |commands| commands.remove_worker(&worker), window, cx);
                });
            },
            window,
            cx,
        );
    }

    fn menu(
        this: &Entity<Self>,
        worker: &str,
        held: Option<bool>,
        menu: PopupMenu,
        window: &Window,
    ) -> PopupMenu {
        let (one, two, three) = (worker.to_owned(), worker.to_owned(), worker.to_owned());
        let four = worker.to_owned();
        menu.item(PopupMenuItem::new("Watch").on_click(
            window.listener_for(this, move |_, _, _, cx| {
                cx.emit(AgentsEvent::Show(Shown::Agent(one.clone())))
            }),
        ))
        .when_some(held, |menu, held| {
            let name = if held { "Resume" } else { "Pause" };
            menu.item(PopupMenuItem::new(name).on_click(window.listener_for(
                this,
                move |this, _, window, cx| {
                    let worker = four.clone();
                    this.run(
                        move |commands| commands.hold_worker(&worker, !held),
                        window,
                        cx,
                    );
                },
            )))
        })
        .item(PopupMenuItem::new("Log in").on_click(
            window.listener_for(this, move |this, _, window, cx| {
                this.login(&two, window, cx)
            }),
        ))
        .separator()
        .item(PopupMenuItem::new("Remove").on_click(
            window.listener_for(this, move |this, _, window, cx| {
                this.remove(three.clone(), window, cx)
            }),
        ))
    }

    fn draw_worker(
        &self,
        index: usize,
        worker: &Worker,
        task: Option<&Job>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (hover, active, muted) = (theme.list_hover, theme.list_active, theme.muted_foreground);
        let name = worker.name.clone();
        let waits = task.filter(|task| task.state == TaskState::NeedsInput);
        let color = match (&worker.state, waits, worker.current_task) {
            (WorkerState::NeedsLogin, ..) | (_, Some(_), _) => Some(theme.warning),
            (.., Some(_)) => Some(theme.link),
            (WorkerState::Ready, ..) if worker.held != Some(true) => Some(theme.success),
            _ => None,
        };
        // What it works on says more than its model, which the view has too.
        let below = match worker.current_task.and(task) {
            Some(task) => format!("{} · {}", model(worker), first_line(&task.title)),
            None => model(worker),
        };
        let state = match waits {
            Some(task) => format!("task {} asks", task.id).into(),
            None => worker_state(worker),
        };
        let (this, held) = (cx.entity(), worker.held);
        let shown = self.shown == Some(Shown::Agent(name.clone()));
        let (to_show, to_login) = (name.clone(), name.clone());
        v_flex()
            .id(("agent", index))
            .flex_none()
            .py_1()
            .pl_3()
            .pr_2()
            .cursor_pointer()
            .hover(move |line| line.bg(hover))
            .when(shown, |line| line.bg(active))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(AgentsEvent::Show(Shown::Agent(to_show.clone())));
            }))
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(dot(color, cx))
                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                    .map(|line| match worker.state {
                        WorkerState::NeedsLogin => {
                            line.child(Button::new("log in").xsmall().label("Log in").on_click(
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.login(&to_login, window, cx);
                                }),
                            ))
                        }
                        _ => line.child(div().flex_none().text_xs().text_color(muted).child(state)),
                    }),
            )
            .child(
                div()
                    .pl(px(14.))
                    .text_xs()
                    .text_color(muted)
                    .truncate()
                    .child(below),
            )
            .context_menu(move |menu, window, _| Self::menu(&this, &name, held, menu, window))
            .into_any_element()
    }

    /// One line that always says how many tasks there are, and opens them.
    fn draw_queue(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let count = |state: TaskState| {
            let tasks = self.net.read(cx).tasks();
            tasks.iter().filter(|task| task.state == state).count()
        };
        let (running, waiting) = (count(TaskState::Running), count(TaskState::Queued));
        let asking = count(TaskState::NeedsInput);
        let mut parts = Vec::new();
        for (count, word) in [
            (asking, "asking"),
            (running, "running"),
            (waiting, "waiting"),
        ] {
            if count > 0 {
                parts.push(format!("{count} {word}"));
            }
        }
        let theme = cx.theme();
        let (hover, active) = (theme.list_hover, theme.list_active);
        h_flex()
            .id("queue")
            .flex_none()
            .h(px(24.))
            .pl(px(26.))
            .pr_2()
            .text_sm()
            .cursor_pointer()
            .hover(move |line| line.bg(hover))
            .when(self.shown == Some(Shown::Tasks), |line| line.bg(active))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(AgentsEvent::Show(Shown::Tasks))))
            .child(div().flex_1().child("Tasks"))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(parts.join(", ")),
            )
    }

    /// What to know before anything can work.
    fn draw_problem(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let net = self.net.read(cx);
        let mut button = None;
        let text: SharedString =
            match net.link() {
                Link::Looking => return None,
                Link::NotInstalled => {
                    "agentNet isn't set up on this Mac, so chats work without agents.".into()
                }
                Link::Broken(why) => format!("agentNet can't be read: {why}").into(),
                Link::Installed if net.is_starting() => "agentNet is starting.".into(),
                Link::Installed if !net.service_running() => {
                    button = Some(Button::new("start").xsmall().label("Start").on_click(
                        cx.listener(|this, _, window, cx| {
                            this.start_service(window, cx);
                        }),
                    ));
                    "agentNet isn't running, so tasks only wait.".into()
                }
                Link::Installed => return None,
            };
        Some(
            h_flex()
                .flex_none()
                .px_3()
                .py_1()
                .gap_2()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(div().flex_1().min_w_0().child(text))
                .children(button)
                .into_any_element(),
        )
    }
}

pub fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or_default()
}

/// Shows an error when something that was started doesn't work out.
pub fn tell_failure<T: 'static, V: 'static>(
    running: Task<anyhow::Result<T>>,
    window: &Window,
    cx: &mut Context<V>,
) {
    cx.spawn_in(window, async move |_, cx| {
        if let Err(error) = running.await {
            cx.update(|window, cx| {
                window.push_notification(Notification::error(format!("{error:#}.")), cx);
            })
            .ok();
        }
    })
    .detach();
}

impl Render for Agents {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let net = self.net.read(cx);
        let installed = *net.link() == Link::Installed;
        let workers: Vec<_> = net
            .workers()
            .iter()
            .map(|worker| (worker.clone(), net.task_of(worker).cloned()))
            .collect();
        v_flex()
            .size_full()
            .child(heading("Agents", cx).when(installed, |line| {
                line.child(
                    Button::new("add an agent")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Plus)
                        .tooltip("Add an agent")
                        .dropdown_menu(move |menu, window, _| {
                            let add = |kind: WorkerKind| {
                                window.listener_for(&this, move |this: &mut Self, _, window, cx| {
                                    this.add(kind.clone(), window, cx);
                                })
                            };
                            menu.item(
                                PopupMenuItem::new("Command Code agent")
                                    .on_click(add(WorkerKind::CommandCode)),
                            )
                            .item(
                                PopupMenuItem::new("Claude Code agent")
                                    .on_click(add(WorkerKind::Claude)),
                            )
                        }),
                )
            }))
            .children(self.draw_problem(cx))
            .when(installed, |all| all.child(self.draw_queue(cx)))
            .child(
                v_flex()
                    .id("agents")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .children(self.adding.as_ref().map(|adding| {
                        div()
                            .px_2()
                            .py_1()
                            .child(Input::new(&adding.input).xsmall())
                    }))
                    .children(
                        workers
                            .iter()
                            .enumerate()
                            .map(|(index, (worker, task))| {
                                self.draw_worker(index, worker, task.as_ref(), cx)
                            })
                            .collect::<Vec<_>>(),
                    ),
            )
    }
}
