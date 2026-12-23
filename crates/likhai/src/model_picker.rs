//! The box that says which model answers the # commands. It shows what each
//! one costs, takes the key for OpenRouter, and asks before it spends money.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_commands::keys::Secret;
use likhai_commands::models::{CostsMoney, Model, Provider};

use crate::models::{Listing, Models};

const ROW: Pixels = px(26.);
const KEYS_PAGE: &str = "https://openrouter.ai/settings/keys";

actions!(model_picker, [Close, Agree]);

pub fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", Close, Some("Models")),
        KeyBinding::new("escape", Close, Some("Models > Input")),
        KeyBinding::new("cmd-enter", Agree, Some("Models")),
    ]);
}

pub enum ModelPickerEvent {
    Chosen,
    Closed,
}

enum Page {
    List,
    /// For the key of OpenRouter, and the model to use once it's there.
    Key(Option<Model>),
    /// This one costs money.
    Price(CostsMoney),
}

#[derive(Debug, Clone, PartialEq)]
enum Row {
    Model(Model),
    /// Why a provider has no models here.
    Note(SharedString),
    NeedsKey,
}

pub struct ModelPicker {
    models: Entity<Models>,
    page: Page,
    words: Entity<InputState>,
    key: Entity<InputState>,
    /// Why the key wasn't kept.
    key_failed: Option<SharedString>,
    rows: Vec<Row>,
    selected: usize,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ModelPickerEvent> for ModelPicker {}

impl Focusable for ModelPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.page {
            Page::List => self.words.focus_handle(cx),
            Page::Key(_) => self.key.focus_handle(cx),
            Page::Price(_) => self.focus.clone(),
        }
    }
}

impl ModelPicker {
    pub fn new(
        models: Entity<Models>,
        words: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        models.update(cx, Models::refresh);
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Who answers the # commands")
                .default_value(words.to_owned())
        });
        let key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("sk-or-...")
                .masked(true)
        });
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                InputEvent::Change => {
                    this.selected = 0;
                    this.arrange(cx);
                }
                InputEvent::PressEnter { .. } => this.take(this.selected, window, cx),
                _ => {}
            }),
            cx.subscribe_in(&key, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.keep_key(window, cx);
                }
            }),
            cx.observe(&models, |this, _, cx| this.arrange(cx)),
        ];
        let mut picker = Self {
            models,
            page: Page::List,
            words: input,
            key,
            key_failed: None,
            rows: Vec::new(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        picker.arrange(cx);
        // The one in use, so that Enter changes nothing.
        let now = picker.models.read(cx).model().clone();
        let at = picker.rows.iter().position(|row| is(row, &now));
        picker.selected = at.unwrap_or(0);
        window.focus(&picker.focus_handle(cx), cx);
        picker
    }

    /// Opens on the page for the key.
    pub fn ask_for_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.turn_to(Page::Key(None), window, cx);
    }

    /// Asks about this model's price.
    pub fn ask_about(&mut self, costs: CostsMoney, window: &mut Window, cx: &mut Context<Self>) {
        self.turn_to(Page::Price(costs), window, cx);
    }

    fn turn_to(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        self.key_failed = None;
        window.focus(&self.focus_handle(cx), cx);
        cx.notify();
    }

    fn arrange(&mut self, cx: &mut Context<Self>) {
        let words = self.words.read(cx).value().to_lowercase();
        let words: Vec<_> = words.split_whitespace().collect();
        let fits = |model: &Model| {
            let text = format!("{} {} {}", model.name, model.id, model.price).to_lowercase();
            words.iter().all(|word| text.contains(word))
        };
        let models = self.models.read(cx);
        let mut rows = Vec::new();
        let known = models.known();
        for provider in [Provider::Claude, Provider::Local, Provider::OpenRouter] {
            let note = match models.listing(provider) {
                Listing::Here(all) if all.is_empty() => Some(match provider {
                    Provider::Local => "The local server has no model yet".into(),
                    _ => "There are no models".into(),
                }),
                Listing::Here(_) => None,
                Listing::Asking => Some(match provider {
                    Provider::OpenRouter => "Asking OpenRouter what it has".into(),
                    _ => "Looking for a local server".into(),
                }),
                Listing::Failed(error) => Some(error.to_string().into()),
            };
            // Notes are only in the way of someone who looks for a name.
            if words.is_empty() {
                rows.extend(note.map(Row::Note));
                let no_key = models.has_key() == Some(false);
                if provider == Provider::OpenRouter && no_key {
                    rows.push(Row::NeedsKey);
                }
            }
            let same = known.iter().filter(|model| model.provider == provider);
            rows.extend(same.filter(|model| fits(model)).cloned().map(Row::Model));
        }
        let before = self.rows.get(self.selected).cloned();
        let at = before.and_then(|before| rows.iter().position(|row| *row == before));
        self.selected = at.unwrap_or(self.selected.min(rows.len().saturating_sub(1)));
        self.rows = rows;
        cx.notify();
    }

    /// What there is to choose from, for tests.
    pub fn names(&self) -> Vec<String> {
        let name = |row: &Row| match row {
            Row::Model(model) => format!("{}: {}", model.name, model.price),
            Row::Note(text) => text.to_string(),
            Row::NeedsKey => "key".into(),
        };
        self.rows.iter().map(name).collect()
    }

    /// The price that waits for a yes.
    pub fn price(&self) -> Option<String> {
        match &self.page {
            Page::Price(costs) => Some(costs.to_string()),
            _ => None,
        }
    }

    pub fn wants_key(&self) -> bool {
        matches!(self.page, Page::Key(_))
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if !matches!(self.page, Page::List) {
            return;
        }
        let last = self.rows.len().saturating_sub(1);
        let mut at = self.selected;
        loop {
            let next = if forward {
                (at + 1).min(last)
            } else {
                at.saturating_sub(1)
            };
            if next == at {
                break;
            }
            at = next;
            if !matches!(self.rows[at], Row::Note(_)) {
                self.selected = at;
                break;
            }
        }
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn take(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        match self.rows.get(row).cloned() {
            Some(Row::Model(model)) => self.choose(model, window, cx),
            Some(Row::NeedsKey) => self.turn_to(Page::Key(None), window, cx),
            Some(Row::Note(_)) | None => {}
        }
    }

    fn choose(&mut self, model: Model, window: &mut Window, cx: &mut Context<Self>) {
        let no_key = self.models.read(cx).has_key() != Some(true);
        if model.provider == Provider::OpenRouter && no_key {
            return self.turn_to(Page::Key(Some(model)), window, cx);
        }
        let result = self
            .models
            .update(cx, |models, cx| models.choose(model, cx));
        match result {
            Ok(()) => cx.emit(ModelPickerEvent::Chosen),
            Err(costs) => self.turn_to(Page::Price(costs), window, cx),
        }
    }

    fn agree(&mut self, cx: &mut Context<Self>) {
        let Page::Price(costs) = std::mem::replace(&mut self.page, Page::List) else {
            return;
        };
        self.models
            .update(cx, |models, cx| models.accept(costs, cx));
        cx.emit(ModelPickerEvent::Chosen);
    }

    fn keep_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = Secret::new(&self.key.read(cx).value());
        if key.expose().is_empty() {
            return;
        }
        // It's in no field any more, whatever comes of it.
        self.key
            .update(cx, |field, cx| field.set_value("", window, cx));
        self.save_key(Some(key), window, cx);
    }

    fn save_key(&mut self, key: Option<Secret>, window: &mut Window, cx: &mut Context<Self>) {
        let saving = self.models.update(cx, |models, cx| models.set_key(key, cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = saving.await;
            this.update_in(cx, |this, window, cx| {
                if let Err(error) = result {
                    this.key_failed = Some(format!("{error:#}.").into());
                    cx.notify();
                    return;
                }
                let page = std::mem::replace(&mut this.page, Page::List);
                this.turn_to(Page::List, window, cx);
                if let Page::Key(Some(model)) = page {
                    this.choose(model, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn close(&mut self, _: &Close, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.page, Page::List) {
            cx.emit(ModelPickerEvent::Closed);
        } else {
            self.turn_to(Page::List, window, cx);
        }
    }

    fn draw_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let line = h_flex()
            .id(("model", index))
            .w_full()
            .h(ROW)
            .px_3()
            .gap_3()
            .text_sm();
        let row = &self.rows[index];
        if let Row::Note(text) = row {
            return line
                .text_color(muted)
                .child(div().truncate().child(text.clone()))
                .into_any_element();
        }
        let selected = index == self.selected;
        let hover = theme.list_hover;
        let line = line
            .when(selected, |row| row.bg(theme.list_active))
            .when(!selected, |row| row.hover(move |style| style.bg(hover)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected = index;
                this.take(index, window, cx);
            }));
        match row {
            Row::Model(model) => {
                let used = is(row, self.models.read(cx).model());
                let dot = div().size(px(6.)).flex_none().rounded_full();
                line.child(if used { dot.bg(theme.primary) } else { dot })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(model.name.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(muted)
                            .child(model.price.to_string()),
                    )
                    .into_any_element()
            }
            _ => line
                .child(div().size(px(6.)).flex_none())
                .child("Enter a key to use OpenRouter")
                .into_any_element(),
        }
    }

    fn draw_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let has_key = self.models.read(cx).has_key() == Some(true);
        let rows = self.rows.len();
        v_flex()
            .child(div().p_2().child(Input::new(&self.words).appearance(false)))
            .child(
                div()
                    .h(ROW * rows.clamp(1, 14) as f32)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        uniform_list(
                            "models",
                            rows,
                            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                range.map(|index| this.draw_row(index, cx)).collect()
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.scroll),
                    )
                    .vertical_scrollbar(&self.scroll),
            )
            .when(has_key, |all| {
                all.child(
                    h_flex()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .text_xs()
                        .border_t_1()
                        .border_color(theme.border)
                        .text_color(theme.muted_foreground)
                        .child(
                            div()
                                .flex_1()
                                .child("The key for OpenRouter is in the Mac's Keychain."),
                        )
                        .child(
                            Button::new("change key")
                                .ghost()
                                .xsmall()
                                .label("Change it")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.turn_to(Page::Key(None), window, cx);
                                })),
                        )
                        .child(
                            Button::new("remove key")
                                .ghost()
                                .xsmall()
                                .label("Remove it")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_key(None, window, cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn draw_key(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .p_4()
            .gap_3()
            .text_sm()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("A key for OpenRouter"),
            )
            .child(div().text_color(theme.muted_foreground).child(
                "It's kept in the Mac's Keychain and only ever sent to OpenRouter. \
                 A model that costs money is never used without asking you.",
            ))
            .child(Input::new(&self.key))
            .children(
                self.key_failed
                    .clone()
                    .map(|text| div().text_color(theme.danger).child(text)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("get a key")
                            .small()
                            .ghost()
                            .label("Get one on openrouter.ai")
                            .on_click(|_, _, cx| cx.open_url(KEYS_PAGE)),
                    )
                    .child(div().flex_1())
                    .child(Button::new("back").small().label("Back").on_click(
                        cx.listener(|this, _, window, cx| this.close(&Close, window, cx)),
                    ))
                    .child(
                        Button::new("keep")
                            .small()
                            .primary()
                            .label("Keep it")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.keep_key(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn draw_price(&self, costs: &CostsMoney, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .p_4()
            .gap_3()
            .text_sm()
            .child(costs.to_string())
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child("Every # command uses it until you choose another one or close likhai."),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("back").small().label("Back").on_click(
                        cx.listener(|this, _, window, cx| this.close(&Close, window, cx)),
                    ))
                    .child(
                        Button::new("agree")
                            .small()
                            .label("Use it and pay (Cmd+Enter)")
                            .on_click(cx.listener(|this, _, _, cx| this.agree(cx))),
                    ),
            )
            .into_any_element()
    }
}

fn is(row: &Row, model: &Model) -> bool {
    matches!(row, Row::Model(it) if it.provider == model.provider && it.id == model.id)
}

impl Render for ModelPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match &self.page {
            Page::List => self.draw_list(cx),
            Page::Key(_) => self.draw_key(cx),
            Page::Price(costs) => self.draw_price(costs, cx),
        };
        let theme = cx.theme();
        div()
            .key_context("Models")
            .track_focus(&self.focus)
            .occlude()
            .w(px(560.))
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius_lg)
            .overflow_hidden()
            .shadow_md()
            .on_action(cx.listener(Self::close))
            .on_action(cx.listener(|this, _: &Agree, _, cx| this.agree(cx)))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.step(true, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.step(false, cx);
                cx.stop_propagation();
            }))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(ModelPickerEvent::Closed)))
            .child(page)
    }
}
