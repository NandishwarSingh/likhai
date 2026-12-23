//! Where a message is written, with the files, code and pictures that go
//! along.

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{self, InputEvent, Textarea, TextareaState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::message::{Attached, Picture, compose, is_picture};

const CONTEXT: &str = "Composer";
const MAX_ROWS: usize = 12;

actions!(
    composer,
    [
        /// Stops the reply that is being written.
        StopReply,
        AttachFiles,
        /// Brings back the last message, when nothing is written yet.
        LastMessage,
    ]
);

pub fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", StopReply, Some(CONTEXT)),
        KeyBinding::new("escape", StopReply, Some("Composer > Input")),
        KeyBinding::new("cmd-shift-a", AttachFiles, Some(CONTEXT)),
        KeyBinding::new("up", LastMessage, Some("Composer && empty > Input")),
    ]);
}

pub enum ComposerEvent {
    Send,
    Stop,
    /// The text or what goes along changed.
    Changed,
}

/// A message ready to go.
pub struct Message {
    /// What was typed.
    pub typed: String,
    pub names: Vec<SharedString>,
    /// The typed text and everything that goes along as text.
    pub text: String,
    pub images: Vec<likhai_chat::Image>,
}

pub struct Composer {
    root: PathBuf,
    input: Entity<TextareaState>,
    attached: Vec<Attached>,
    /// Pictures that are still being read.
    reading: usize,
    /// Shows the button to stop.
    pub busy: bool,
    last: SharedString,
    _events: Subscription,
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Composer {
    pub fn new(
        root: &Path,
        placeholder: &'static str,
        draft: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(1, MAX_ROWS)
                .submit_on_enter(true)
                .placeholder(placeholder);
            input.set_value(draft.to_owned(), window, cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |_, _, event, _, cx| match event {
            InputEvent::Change => {
                cx.emit(ComposerEvent::Changed);
                cx.notify();
            }
            InputEvent::PressEnter { shift: false, .. } => cx.emit(ComposerEvent::Send),
            _ => {}
        });
        Self {
            root: root.to_owned(),
            input,
            attached: Vec::new(),
            reading: 0,
            busy: false,
            last: SharedString::default(),
            _events: events,
        }
    }

    pub fn text(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_value(text.to_owned(), window, cx);
        });
        cx.emit(ComposerEvent::Changed);
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        self.attached.is_empty() && self.text(cx).trim().is_empty()
    }

    pub fn attached(&self) -> &[Attached] {
        &self.attached
    }

    /// The message, and an empty field for the next one. None when there is
    /// nothing to send yet.
    pub fn take(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Message> {
        if self.is_empty(cx) || self.reading > 0 {
            return None;
        }
        let typed = self.text(cx).trim().to_owned();
        let attached = std::mem::take(&mut self.attached);
        self.last = typed.clone().into();
        self.set_text("", window, cx);
        Some(Message {
            text: compose(&typed, &attached, &self.root),
            typed,
            names: attached
                .iter()
                .map(|one| one.name(&self.root).into())
                .collect(),
            images: attached
                .iter()
                .filter_map(|one| match one {
                    Attached::Picture(picture) => Some(picture.to_send()),
                    _ => None,
                })
                .collect(),
        })
    }

    pub fn attach(&mut self, new: Attached, cx: &mut Context<Self>) {
        if !self.attached.contains(&new) {
            self.attached.push(new);
        }
        cx.emit(ComposerEvent::Changed);
        cx.notify();
    }

    /// Files as a path, pictures as what's on them.
    pub fn attach_paths(&mut self, paths: &[PathBuf], window: &Window, cx: &mut Context<Self>) {
        for path in paths {
            if !is_picture(path) {
                self.attach(Attached::File(path.clone()), cx);
                continue;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let path = path.clone();
            self.read_picture(name.into_owned(), move || std::fs::read(path), window, cx);
        }
    }

    fn read_picture(
        &mut self,
        name: String,
        bytes: impl FnOnce() -> std::io::Result<Vec<u8>> + Send + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.reading += 1;
        cx.notify();
        let reading = cx
            .background_executor()
            .spawn(async move { Picture::new(&name, bytes()?) });
        cx.spawn_in(window, async move |this, cx| {
            let picture = reading.await;
            this.update_in(cx, |this, window, cx| {
                this.reading -= 1;
                match picture {
                    Ok(picture) => this.attach(Attached::Picture(picture), cx),
                    Err(error) => {
                        window.push_notification(Notification::error(format!("{error:#}.")), cx);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Takes pictures and files off the clipboard. False when it only holds
    /// text, which goes in the field like anywhere else.
    fn paste(&mut self, item: &ClipboardItem, window: &Window, cx: &mut Context<Self>) -> bool {
        let mut taken = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    let name = format!("pasted.{}", image.format.extension());
                    let bytes = image.bytes.clone();
                    self.read_picture(name, move || Ok(bytes), window, cx);
                    taken = true;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    self.attach_paths(paths.paths(), window, cx);
                    taken = true;
                }
                ClipboardEntry::String(_) => {}
            }
        }
        taken
    }

    fn attach_files(&mut self, _: &AttachFiles, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                this.update_in(cx, |this, window, cx| {
                    this.attach_paths(&paths, window, cx);
                    window.focus(&this.focus_handle(cx), cx);
                })
                .ok();
            }
        })
        .detach();
    }

    fn last_message(&mut self, _: &LastMessage, window: &mut Window, cx: &mut Context<Self>) {
        let last = self.last.clone();
        self.set_text(&last, window, cx);
    }

    fn draw_attached(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (border, radius, muted) = (theme.border, theme.radius, theme.muted_foreground);
        h_flex()
            .flex_wrap()
            .px_3()
            .pt_2()
            .gap_1p5()
            .children(self.attached.iter().enumerate().map(|(index, one)| {
                let icon = match one {
                    Attached::File(path) if path.is_dir() => Lucide::Folder,
                    Attached::File(_) => Lucide::File,
                    Attached::Code(_) => Lucide::Code,
                    Attached::Picture(_) => Lucide::Image,
                };
                h_flex()
                    .pl_1p5()
                    .gap_1()
                    .rounded(radius)
                    .border_1()
                    .border_color(border)
                    .text_xs()
                    .child(Icon::new(icon).xsmall().text_color(muted))
                    .child(one.name(&self.root))
                    .child(
                        Button::new(("remove", index))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .accessibility_label("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.attached.remove(index);
                                cx.emit(ComposerEvent::Changed);
                                cx.notify();
                            })),
                    )
            }))
            .when(self.reading > 0, |line| {
                line.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("Reading the picture"),
                )
            })
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.is_empty(cx);
        let mut context = KeyContext::default();
        context.add(CONTEXT);
        if self.text(cx).is_empty() && !self.last.is_empty() {
            context.add("empty");
        }
        let focused = self.focus_handle(cx).is_focused(window);
        let theme = cx.theme();
        let border = if focused { theme.ring } else { theme.input };
        let this = cx.entity().downgrade();
        v_flex()
            .key_context(context)
            .w_full()
            .bg(theme.popover)
            .border_1()
            .border_color(border)
            .rounded(theme.radius_lg)
            .on_action(cx.listener(|this, _: &StopReply, _, cx| {
                if this.busy {
                    cx.emit(ComposerEvent::Stop);
                } else {
                    // Then it's for whatever this is part of.
                    cx.propagate();
                }
            }))
            // The field passes Enter on after sending, and unhandled it would
            // type a new line.
            .on_action(|_: &input::Enter, _, _| {})
            .on_action(cx.listener(Self::attach_files))
            .on_action(cx.listener(Self::last_message))
            .when(!self.attached.is_empty() || self.reading > 0, |all| {
                all.child(self.draw_attached(cx))
            })
            .child(
                div().px_1().pt_1().text_size(px(14.)).child(
                    Textarea::new(&self.input)
                        .appearance(false)
                        .bordered(false)
                        .on_paste(move |item, window, cx| {
                            this.update(cx, |this, cx| this.paste(item, window, cx))
                                .unwrap_or(false)
                        }),
                ),
            )
            .child(
                h_flex()
                    .px_2()
                    .pb_2()
                    .gap_1()
                    .child(
                        Button::new("attach")
                            .ghost()
                            .small()
                            .icon(Lucide::Paperclip)
                            .tooltip("Attach files (Cmd+Shift+A)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.attach_files(&AttachFiles, window, cx);
                            })),
                    )
                    .child(div().flex_1())
                    .when(self.busy, |line| {
                        line.child(
                            Button::new("stop")
                                .small()
                                .icon(Lucide::CircleStop)
                                .label("Stop")
                                .tooltip("Stop the reply (Esc)")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(ComposerEvent::Stop))),
                        )
                    })
                    .child(
                        Button::new("send")
                            .primary()
                            .small()
                            .icon(IconName::ArrowUp)
                            .tooltip("Send (Enter)")
                            .disabled(empty || self.reading > 0)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ComposerEvent::Send))),
                    ),
            )
    }
}
