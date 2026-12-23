//! All chats of a project, in a list on the left. They run on while another
//! one is in front.

use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_chat::Session;
use likhai_review::Touched;

use crate::chat::{Chat, ChatEvent, Mark, Setting, ago};
use crate::confirm::confirm;
use crate::{state, tabs};

const ROW: Pixels = px(24.);

pub enum ChatsEvent {
    /// The one in front got a message.
    Sent,
    /// A tool of a chat just changed these places.
    Touched(Entity<Chat>, Vec<Touched>),
    ShowChanges(u64),
    /// Another one is in front.
    Switched,
    /// Something worth writing down is different.
    Changed,
    NeedsYou(Entity<Chat>),
    /// To pass back to [`Chats::resume`], which needs the window.
    Resume(String),
    /// A chat needs agentNet's service from now on.
    Starting,
    Queued(i64),
    OpenFile {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
    /// Something to run in a terminal.
    Run(Vec<OsString>),
}

struct Open {
    chat: Entity<Chat>,
    _events: Vec<Subscription>,
}

struct Renaming {
    chat: Entity<Chat>,
    input: Entity<InputState>,
    _events: Subscription,
}

pub struct Chats {
    setting: Rc<Setting>,
    open: Vec<Open>,
    active: usize,
    renaming: Option<Renaming>,
    /// Whether the active one can be seen. Set by the window.
    in_front: bool,
    /// Whether a chat is in the middle of the window, and not an agent.
    pub shown: bool,
    /// Conversations of this project that aren't open, newest first.
    earlier: Rc<[Session]>,
}

impl EventEmitter<ChatsEvent> for Chats {}

impl Chats {
    pub fn new(
        setting: Rc<Setting>,
        saved: &[state::Chat],
        active: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut chats = Self {
            setting,
            open: Vec::new(),
            active: 0,
            renaming: None,
            in_front: true,
            shown: true,
            earlier: Rc::default(),
        };
        for saved in saved {
            chats.add(saved.clone(), window, cx);
        }
        if chats.open.is_empty() {
            chats.add(state::Chat::default(), window, cx);
        }
        chats.active = active.min(chats.open.len() - 1);
        chats.look_for_earlier(cx);
        chats
    }

    fn look_for_earlier(&self, cx: &mut Context<Self>) {
        let config = self.setting.programs.claude_config.clone();
        let root = self.setting.root.clone();
        let looking = cx
            .background_executor()
            .spawn(async move { likhai_chat::list_sessions(&config, &root) });
        cx.spawn(async move |this, cx| {
            let mut found = looking.await;
            this.update(cx, |this, cx| {
                found.retain(|session| {
                    let id = Some(session.id.as_str());
                    !this.all().any(|chat| chat.read(cx).session() == id)
                });
                this.earlier = found.into();
                for open in &this.open {
                    let earlier = this.earlier.clone();
                    open.chat
                        .update(cx, |chat, cx| chat.set_earlier(earlier, cx));
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn active(&self) -> &Entity<Chat> {
        &self.open[self.active].chat
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn all(&self) -> impl Iterator<Item = &Entity<Chat>> {
        self.open.iter().map(|open| &open.chat)
    }

    /// The one that queued a task, so nobody else hears about it.
    pub fn owner_of(&self, task: i64, cx: &App) -> Option<Entity<Chat>> {
        let mut all = self.all();
        all.find(|chat| chat.read(cx).owns_task(task)).cloned()
    }

    /// What to bring back next time.
    pub fn saved(&self, cx: &App) -> Vec<state::Chat> {
        self.all().map(|chat| chat.read(cx).saved(cx)).collect()
    }

    fn add(
        &mut self,
        saved: state::Chat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Chat> {
        let chat = cx.new(|cx| Chat::new(self.setting.clone(), saved, window, cx));
        let events = vec![
            cx.subscribe(&chat, Self::on_chat),
            cx.observe(&chat, |_, _, cx| cx.notify()),
        ];
        self.open.push(Open {
            chat: chat.clone(),
            _events: events,
        });
        chat
    }

    fn on_chat(&mut self, chat: Entity<Chat>, event: &ChatEvent, cx: &mut Context<Self>) {
        match event {
            ChatEvent::Changed => cx.emit(ChatsEvent::Changed),
            ChatEvent::Sent => cx.emit(ChatsEvent::Sent),
            ChatEvent::Touched(places) => {
                cx.emit(ChatsEvent::Touched(chat, places.clone()));
            }
            ChatEvent::ShowChanges(reply) => cx.emit(ChatsEvent::ShowChanges(*reply)),
            ChatEvent::NeedsYou => {
                if self.in_front && *self.active() == chat {
                    chat.update(cx, |chat, cx| chat.seen(cx));
                }
                cx.emit(ChatsEvent::NeedsYou(chat));
            }
            ChatEvent::OpenFile { path, line, column } => {
                cx.emit(ChatsEvent::OpenFile {
                    path: path.clone(),
                    line: *line,
                    column: *column,
                });
            }
            ChatEvent::Resume(session) => cx.emit(ChatsEvent::Resume(session.clone())),
            ChatEvent::Starting => cx.emit(ChatsEvent::Starting),
            ChatEvent::Queued(task) => cx.emit(ChatsEvent::Queued(*task)),
            ChatEvent::Run(command) => cx.emit(ChatsEvent::Run(command.clone())),
        }
        cx.notify();
    }

    /// The window says whether the chat in front is on screen.
    pub fn set_in_front(&mut self, in_front: bool, cx: &mut Context<Self>) {
        self.in_front = in_front;
        cx.notify();
        if in_front {
            self.active().clone().update(cx, |chat, cx| chat.seen(cx));
        }
    }

    pub fn switch(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.open.len() {
            return;
        }
        self.active = index;
        let chat = self.active().clone();
        chat.update(cx, |chat, cx| chat.seen(cx));
        window.focus(&chat.focus_handle(cx), cx);
        cx.emit(ChatsEvent::Switched);
        cx.notify();
    }

    pub fn show(&mut self, chat: &Entity<Chat>, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.all().position(|one| one == chat);
        if let Some(index) = index {
            self.switch(index, window, cx);
        }
    }

    pub fn next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.switch(tabs::next(self.active, self.open.len()), window, cx);
    }

    pub fn previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.switch(tabs::previous(self.active, self.open.len()), window, cx);
    }

    /// A new chat, or the one that is still empty.
    pub fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fresh = self.all().position(|chat| chat.read(cx).is_fresh(cx));
        if let Some(index) = fresh {
            self.switch(index, window, cx);
            return;
        }
        self.add(state::Chat::default(), window, cx);
        self.switch(self.open.len() - 1, window, cx);
        self.look_for_earlier(cx);
        cx.emit(ChatsEvent::Changed);
    }

    /// Opens a conversation from before, or shows it when it's open already.
    pub fn resume(&mut self, session: String, window: &mut Window, cx: &mut Context<Self>) {
        let there = self
            .all()
            .position(|chat| chat.read(cx).session() == Some(&session));
        if let Some(index) = there {
            self.switch(index, window, cx);
            return;
        }
        if self.active().read(cx).is_fresh(cx) {
            let chat = self.active().clone();
            chat.update(cx, |chat, cx| chat.load(session, cx));
        } else {
            let saved = state::Chat {
                session: Some(session),
                ..state::Chat::default()
            };
            self.add(saved, window, cx);
            self.switch(self.open.len() - 1, window, cx);
        }
        self.look_for_earlier(cx);
        cx.emit(ChatsEvent::Changed);
    }

    /// The names of chats that are in the middle of something.
    pub fn working(&self, cx: &App) -> Vec<SharedString> {
        self.all()
            .map(|chat| chat.read(cx))
            .filter(|chat| chat.is_working())
            .map(|chat| chat.name().clone())
            .collect()
    }

    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close(self.active().clone(), window, cx);
    }

    /// Takes a chat off the list. The conversation itself stays, under the
    /// earlier chats. Asks first when it's still working.
    fn close(&mut self, chat: Entity<Chat>, window: &mut Window, cx: &mut Context<Self>) {
        if !chat.read(cx).is_working() {
            self.remove(&chat, window, cx);
            return;
        }
        let this = cx.entity().downgrade();
        let name = chat.read(cx).name().clone();
        confirm(
            "Stop this chat?",
            format!(
                "{name} is still working, and closing it stops that. The conversation stays \
                 under the earlier chats."
            ),
            "Stop and close",
            move |window, cx| {
                _ = this.update(cx, |this, cx| this.remove(&chat, window, cx));
            },
            window,
            cx,
        );
    }

    /// Dropping the chat ends its program.
    fn remove(&mut self, chat: &Entity<Chat>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.all().position(|one| one == chat) else {
            return;
        };
        self.open.remove(index);
        if self.open.is_empty() {
            self.add(state::Chat::default(), window, cx);
        }
        let active = tabs::after_closing(self.active, index, self.open.len());
        self.switch(active, window, cx);
        self.look_for_earlier(cx);
        cx.emit(ChatsEvent::Changed);
    }

    fn rename(&mut self, chat: Entity<Chat>, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| {
            input.set_value(chat.read(cx).name().clone(), window, cx);
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let events = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur)
                && let Some(renaming) = this.renaming.take()
            {
                let name = input.read(cx).value();
                renaming.chat.update(cx, |chat, cx| chat.rename(&name, cx));
                if matches!(event, InputEvent::PressEnter { .. }) {
                    window.focus(&renaming.chat.focus_handle(cx), cx);
                }
                cx.notify();
            }
        });
        self.renaming = Some(Renaming {
            chat,
            input,
            _events: events,
        });
        cx.notify();
    }

    fn menu(
        this: &Entity<Self>,
        chat: &Entity<Chat>,
        menu: PopupMenu,
        window: &Window,
    ) -> PopupMenu {
        let (renamed, closed) = (chat.clone(), chat.clone());
        menu.item(PopupMenuItem::new("Rename").on_click(
            window.listener_for(this, move |this, _, window, cx| {
                this.rename(renamed.clone(), window, cx)
            }),
        ))
        .item(PopupMenuItem::new("Close").on_click(
            window.listener_for(this, move |this, _, window, cx| {
                this.close(closed.clone(), window, cx)
            }),
        ))
    }

    fn earlier_menu(this: &Entity<Self>, menu: PopupMenu, window: &Window, cx: &App) -> PopupMenu {
        let sessions = this.read(cx).earlier.clone();
        if sessions.is_empty() {
            return menu.label("No earlier chats");
        }
        let mut menu = menu.max_h(px(420.)).scrollable(true);
        for session in sessions.iter().take(40).cloned() {
            let label = format!("{}  ({})", session.title, ago(session.modified));
            menu = menu.item(PopupMenuItem::new(label).on_click(
                window.listener_for(this, move |this, _, window, cx| {
                    this.resume(session.id.clone(), window, cx)
                }),
            ));
        }
        menu
    }

    fn draw_row(&self, index: usize, open: &Open, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let chat = open.chat.clone();
        let (one, two, three) = (chat.clone(), chat.clone(), chat.clone());
        let (active_color, hover) = (theme.list_active, theme.list_hover);
        if let Some(renaming) = self.renaming.as_ref().filter(|r| r.chat == chat) {
            return div()
                .px_2()
                .child(Input::new(&renaming.input).xsmall())
                .into_any_element();
        }
        let mark = chat.read(cx).mark();
        let dot = div().size(px(6.)).flex_none().rounded_full();
        let dot = match mark {
            Mark::None => dot,
            Mark::Working => dot.border_1().border_color(theme.link),
            Mark::Unseen => dot.bg(theme.link),
            Mark::Asks => dot.bg(theme.warning),
        };
        let this = cx.entity();
        h_flex()
            .id(("chat", index))
            .group("chat row")
            .h(ROW)
            .flex_none()
            .pl_3()
            .pr_1()
            .gap_2()
            .text_sm()
            .cursor_pointer()
            .hover(move |line| line.bg(hover))
            .when(self.shown && index == self.active, |line| {
                line.bg(active_color)
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    this.rename(one.clone(), window, cx);
                } else {
                    this.show(&one, window, cx);
                }
            }))
            .on_aux_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.is_middle_click() {
                    this.close(two.clone(), window, cx);
                }
            }))
            .child(dot)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(chat.read(cx).name().clone()),
            )
            .when(mark == Mark::Asks, |line| {
                line.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme.warning)
                        .child("asks"),
                )
            })
            .child(
                div()
                    .invisible()
                    .group_hover("chat row", |button| button.visible())
                    .child(
                        Button::new(("close chat", index))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .accessibility_label("Close")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close(three.clone(), window, cx);
                            })),
                    ),
            )
            .context_menu(move |menu, window, _| Self::menu(&this, &chat, menu, window))
            .into_any_element()
    }
}

/// The line above a list on the left.
pub fn heading(text: &'static str, cx: &App) -> Div {
    h_flex()
        .h(px(28.))
        .flex_none()
        .pl_3()
        .pr_1()
        .gap_0p5()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(div().flex_1().child(text))
}

impl Render for Chats {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        v_flex()
            .size_full()
            .child(
                heading("Chats", cx)
                    .child(
                        Button::new("earlier chats")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::ClockArrowLeft)
                            .tooltip("Earlier chats")
                            .dropdown_menu(move |menu, window, cx| {
                                Self::earlier_menu(&this, menu, window, cx)
                            }),
                    )
                    .child(
                        Button::new("new chat")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("New chat (Ctrl+N)")
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .id("chats")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .children(
                        self.open
                            .iter()
                            .enumerate()
                            .map(|(index, open)| self.draw_row(index, open, cx))
                            .collect::<Vec<_>>(),
                    ),
            )
    }
}
