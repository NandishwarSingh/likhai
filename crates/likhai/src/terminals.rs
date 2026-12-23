//! The terminals at the bottom, in tabs.

use std::ffi::OsString;
use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tab::TabBar;
use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::*;

use crate::tabs;
use crate::terminal::{Terminal, TerminalEvent};

pub enum TerminalsEvent {
    /// The last one closed.
    Empty,
    Open {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
    Fold,
}

struct Open {
    terminal: Entity<Terminal>,
    /// It rang while another one was in front.
    rang: bool,
    _events: Subscription,
}

pub struct Terminals {
    root: PathBuf,
    open: Vec<Open>,
    active: usize,
    scroll: ScrollHandle,
    focus: FocusHandle,
}

impl EventEmitter<TerminalsEvent> for Terminals {}

impl Focusable for Terminals {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.open.get(self.active) {
            Some(open) => open.terminal.focus_handle(cx),
            None => self.focus.clone(),
        }
    }
}

impl Terminals {
    pub fn new(root: PathBuf, cx: &mut Context<Self>) -> Self {
        Self {
            root,
            open: Vec::new(),
            active: 0,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    pub fn active(&self) -> Option<&Entity<Terminal>> {
        self.open.get(self.active).map(|open| &open.terminal)
    }

    /// A new tab with the person's shell, or with `command`.
    pub fn start(
        &mut self,
        command: Option<Vec<OsString>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let started = Terminal::start(command, self.root.clone(), Vec::new(), window, cx);
        let terminal = match started {
            Ok(terminal) => terminal,
            Err(error) => {
                let message = format!("The terminal didn't start: {error:#}.");
                window.push_notification(Notification::error(message), cx);
                return;
            }
        };
        let events = cx.subscribe_in(&terminal, window, Self::on_event);
        self.open.push(Open {
            terminal,
            rang: false,
            _events: events,
        });
        self.switch(self.open.len() - 1, window, cx);
    }

    fn on_event(
        &mut self,
        terminal: &Entity<Terminal>,
        event: &TerminalEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalEvent::TitleChanged => {}
            TerminalEvent::Bell => {
                let active = self.active;
                for (index, open) in self.open.iter_mut().enumerate() {
                    open.rang |= open.terminal == *terminal && index != active;
                }
            }
            // A shell that was left with `exit` takes its tab along. One that
            // failed stays, so its last words can be read.
            TerminalEvent::Ended(Some(0)) => self.remove(terminal, window, cx),
            TerminalEvent::Ended(_) => {}
            TerminalEvent::OpenUrl(url) => cx.open_url(url),
            TerminalEvent::OpenFile { path, line, column } => cx.emit(TerminalsEvent::Open {
                path: path.clone(),
                line: *line,
                column: *column,
            }),
        }
        cx.notify();
    }

    pub fn switch(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.open.get_mut(index) {
            open.rang = false;
            self.active = index;
            self.scroll.scroll_to_item(index);
            window.focus(&self.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.switch(tabs::next(self.active, self.open.len()), window, cx);
    }

    pub fn previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.switch(tabs::previous(self.active, self.open.len()), window, cx);
    }

    /// What runs in the terminals, for asking before the window closes.
    pub fn running(&self, cx: &App) -> Vec<String> {
        self.open
            .iter()
            .filter_map(|open| open.terminal.read(cx).running())
            .collect()
    }

    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(terminal) = self.active().cloned() {
            self.close(terminal, window, cx);
        }
    }

    /// Closes a tab, after asking when a program is still running in it.
    fn close(&mut self, terminal: Entity<Terminal>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(program) = terminal.read(cx).running() else {
            self.remove(&terminal, window, cx);
            return;
        };
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let stop = {
                let (this, terminal) = (this.clone(), terminal.clone());
                move |window: &mut Window, cx: &mut App| {
                    _ = this.update(cx, |this, cx| this.remove(&terminal, window, cx));
                }
            };
            let (on_enter, on_click) = (stop.clone(), stop);
            dialog
                .title(format!("Stop {program}?"))
                .w(px(420.))
                .child("It's still running in this terminal, and closing the tab stops it.")
                .on_ok(move |_, window, cx| {
                    on_enter(window, cx);
                    true
                })
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("stop")
                                .danger()
                                .label("Stop and close")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    on_click(window, cx);
                                }),
                        ),
                )
        });
    }

    /// Dropping the terminal ends what runs in it.
    fn remove(&mut self, terminal: &Entity<Terminal>, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.open.iter().position(|open| open.terminal == *terminal);
        let Some(index) = found else { return };
        self.open.remove(index);
        if self.open.is_empty() {
            self.active = 0;
            cx.emit(TerminalsEvent::Empty);
            cx.notify();
        } else {
            let active = tabs::after_closing(self.active, index, self.open.len());
            self.switch(active, window, cx);
        }
    }

    fn draw_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        TabBar::new("terminal tabs")
            .small()
            .selected_index(self.active)
            .track_scroll(&self.scroll)
            .max_width(px(220.))
            .children(self.open.iter().enumerate().map(|(index, open)| {
                let (one, two) = (open.terminal.clone(), open.terminal.clone());
                tabs::tab(
                    index,
                    open.terminal.read(cx).title(),
                    open.rang,
                    cx.listener(move |this, _, window, cx| this.close(one.clone(), window, cx)),
                    cx.listener(move |this, _, window, cx| this.close(two.clone(), window, cx)),
                    cx,
                )
            }))
            .on_click(cx.listener(|this, index: &usize, window, cx| {
                this.switch(*index, window, cx);
            }))
            .on_reorder(move |from, to, _, cx| {
                _ = this.update(cx, |this, cx| {
                    this.active = tabs::reorder(&mut this.open, this.active, from, to);
                    cx.notify();
                });
            })
            .suffix(
                h_flex()
                    .px_1()
                    .gap_0p5()
                    .child(
                        Button::new("new terminal")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("New terminal")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.start(None, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("fold terminals")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronDown)
                            .tooltip("Fold the terminals")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(TerminalsEvent::Fold))),
                    ),
            )
    }
}

impl Render for Terminals {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("terminals")
            .key_context("Terminals")
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .child(self.draw_tabs(cx))
            .child(div().flex_1().min_h_0().children(self.active().cloned()))
    }
}
