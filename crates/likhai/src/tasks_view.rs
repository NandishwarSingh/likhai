//! Every task agentNet knows, newest first.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::{Check, Task as Job, TaskState};

use crate::agentnet::{AgentNet, task_state};
use crate::agents::{dot, first_line, task_color, tell_failure};

actions!(tasks, [Previous, Next, Open, CancelTask]);

pub fn bind(cx: &mut App) {
    let here = Some("Tasks");
    cx.bind_keys([
        KeyBinding::new("up", Previous, here),
        KeyBinding::new("down", Next, here),
        KeyBinding::new("enter", Open, here),
        KeyBinding::new("backspace", CancelTask, here),
        KeyBinding::new("delete", CancelTask, here),
    ]);
}

pub struct ShowTask(pub i64);

pub struct TasksView {
    net: Entity<AgentNet>,
    /// The task the keys are for. It stays when new ones come above it.
    chosen: Option<i64>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    _net_changes: Subscription,
}

impl EventEmitter<ShowTask> for TasksView {}

impl Focusable for TasksView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Whether there's still something to cancel.
pub fn can_cancel(task: &Job) -> bool {
    matches!(
        task.state,
        TaskState::Queued | TaskState::Running | TaskState::NeedsInput
    )
}

pub fn check_text(check: Check) -> &'static str {
    match check {
        Check::None => "",
        Check::Passed => "check passed",
        Check::Failed => "check failed",
    }
}

pub fn cancel<V: 'static>(net: &Entity<AgentNet>, task: i64, window: &Window, cx: &mut Context<V>) {
    let net = net.read(cx);
    let cancelling = net.run(move |commands| commands.cancel_task(task), cx);
    tell_failure(cancelling, window, cx);
}

impl TasksView {
    /// `chosen` is where it was left the last time.
    pub fn new(net: Entity<AgentNet>, chosen: Option<i64>, cx: &mut Context<Self>) -> Self {
        let changes = cx.observe(&net, |_, _, cx| cx.notify());
        Self {
            net,
            chosen,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            _net_changes: changes,
        }
    }

    /// The chosen task, or the newest when none was chosen.
    fn chosen(&self, cx: &App) -> Option<(usize, Job)> {
        let tasks = self.net.read(cx).tasks();
        let index = tasks.iter().position(|task| Some(task.id) == self.chosen);
        let index = index.unwrap_or_default();
        Some((index, tasks.get(index)?.clone()))
    }

    fn step(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some((index, _)) = self.chosen(cx) else {
            return;
        };
        let tasks = self.net.read(cx).tasks();
        let next = if down {
            (index + 1).min(tasks.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        self.chosen = Some(tasks[next].id);
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn open(&mut self, _: &Open, _: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, task)) = self.chosen(cx) {
            cx.emit(ShowTask(task.id));
        }
    }

    fn cancel_chosen(&mut self, _: &CancelTask, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, task)) = self.chosen(cx)
            && can_cancel(&task)
        {
            cancel(&self.net, task.id, window, cx);
        }
    }

    fn draw_row(
        &self,
        task: &Job,
        chosen: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, hover, border) = (theme.muted_foreground, theme.list_hover, theme.border);
        let active = theme.list_active;
        let id = task.id;
        let check = match task.check {
            Check::Failed => theme.danger,
            _ => muted,
        };
        let who = task.worker.as_ref().or(task.want_worker.as_ref());
        let who = who.cloned().unwrap_or_else(|| "any agent".into());
        let small = |width: f32, color: Hsla, text: SharedString| {
            div()
                .w(px(width))
                .flex_none()
                .truncate()
                .text_xs()
                .text_color(color)
                .child(text)
        };
        let cancel = can_cancel(task).then(|| {
            Button::new("cancel")
                .ghost()
                .xsmall()
                .label("Cancel")
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    cancel(&this.net, id, window, cx);
                }))
        });
        h_flex()
            .id(ElementId::Integer(id.try_into().unwrap_or_default()))
            .w_full()
            .h(px(34.))
            .px_5()
            .gap_3()
            .border_b_1()
            .border_color(border)
            .text_sm()
            .cursor_pointer()
            .hover(move |line| line.bg(hover))
            .when(chosen, |line| line.bg(active))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(ShowTask(id))))
            .child(dot(task_color(task, cx), cx))
            .child(small(28., muted, id.to_string().into()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(first_line(&task.title).to_owned()),
            )
            .child(small(80., muted, who.into()))
            .child(small(90., muted, task_state(&task.state)))
            .child(small(80., check, check_text(task.check).into()))
            .child(h_flex().w(px(56.)).flex_none().children(cancel))
    }
}

impl Render for TasksView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.net.read(cx).tasks().len();
        let muted = cx.theme().muted_foreground;
        v_flex()
            .id("tasks")
            .key_context("Tasks")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Previous, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &Next, _, cx| this.step(true, cx)))
            .on_action(cx.listener(Self::open))
            .on_action(cx.listener(Self::cancel_chosen))
            .size_full()
            .bg(cx.theme().background)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(40.))
                    .px_5()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Tasks"),
            )
            .child(if count == 0 {
                h_flex()
                    .flex_1()
                    .justify_center()
                    .text_sm()
                    .text_color(muted)
                    .child("No tasks yet. Ask for something in a chat, or give one to an agent.")
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        uniform_list(
                            "task rows",
                            count,
                            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                let tasks = this.net.read(cx).tasks();
                                let tasks: Vec<_> = tasks.get(range).unwrap_or_default().to_vec();
                                let chosen = this.chosen(cx).map(|(_, task)| task.id);
                                tasks
                                    .iter()
                                    .map(|task| this.draw_row(task, Some(task.id) == chosen, cx))
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.scroll),
                    )
                    .vertical_scrollbar(&self.scroll)
                    .into_any_element()
            })
    }
}
