//! What the boss waits for: a yes or no, or an answer to a question. Each has
//! numbered choices, so Cmd and a number answers it from the message field.

use std::collections::BTreeSet;
use std::path::Path;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::{clean, describe_tool};
use likhai_chat::{Permission, Question};
use serde_json::Value;

use crate::transcript::tool_name;

/// Picks a choice by its number, from 1.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = chat, no_json)]
pub struct Pick(pub usize);

pub enum Ask {
    Permission(Permission),
    Question(Questions),
}

pub struct Questions {
    pub request: String,
    all: Vec<Question>,
    /// Each question's text with its answer, up to the one on screen.
    answers: Vec<(String, String)>,
    /// What's ticked, when more than one may be.
    ticked: BTreeSet<usize>,
}

/// What a click or a key means for the one who asked.
#[derive(Debug, PartialEq)]
pub enum Decision {
    Allow,
    AllowAlways,
    Deny,
    /// Every question has its answer.
    Answers(Vec<(String, String)>),
}

impl Questions {
    pub fn new(request: String, all: Vec<Question>) -> Self {
        Self {
            request,
            all,
            answers: Vec::new(),
            ticked: BTreeSet::new(),
        }
    }

    pub fn current(&self) -> Option<&Question> {
        self.all.get(self.answers.len())
    }

    /// Takes one choice. More than one may be ticked in some questions, and
    /// those go on with [`Self::done`].
    fn pick(&mut self, index: usize) -> Option<Decision> {
        let question = self.current()?;
        let choice = question.choices.get(index)?;
        if question.multiple {
            if !self.ticked.remove(&index) {
                self.ticked.insert(index);
            }
            return None;
        }
        let label = choice.label.clone();
        self.answer(label)
    }

    /// Goes on with what's ticked.
    pub fn done(&mut self) -> Option<Decision> {
        let question = self.current()?;
        if self.ticked.is_empty() {
            return None;
        }
        let labels = self.ticked.iter().filter_map(|i| question.choices.get(*i));
        let labels: Vec<_> = labels.map(|choice| choice.label.as_str()).collect();
        self.answer(labels.join(", "))
    }

    /// Answers the question on screen, also with words that aren't a choice.
    pub fn answer(&mut self, answer: String) -> Option<Decision> {
        let question = self.current()?.text.clone();
        self.answers.push((question, answer));
        self.ticked.clear();
        self.current()
            .is_none()
            .then(|| Decision::Answers(self.answers.clone()))
    }
}

impl Ask {
    pub fn request(&self) -> &str {
        match self {
            Self::Permission(permission) => &permission.request,
            Self::Question(questions) => &questions.request,
        }
    }

    /// Whether "always" would do more than a plain yes.
    fn can_always(permission: &Permission) -> bool {
        permission
            .suggestions
            .iter()
            .any(|s| s.get("type").and_then(Value::as_str) == Some("addRules"))
    }

    /// The choice with this number, from 1.
    pub fn pick(&mut self, number: usize) -> Option<Decision> {
        match self {
            Self::Permission(permission) => match (number, Self::can_always(permission)) {
                (1, _) => Some(Decision::Allow),
                (2, true) => Some(Decision::AllowAlways),
                (2, false) | (3, true) => Some(Decision::Deny),
                _ => None,
            },
            Self::Question(questions) => questions.pick(number.checked_sub(1)?),
        }
    }

    /// In a few words, for the list of chats and for a notification.
    pub fn in_short(&self, root: &Path) -> String {
        match self {
            Self::Permission(permission) => title(permission, root),
            Self::Question(questions) => questions
                .current()
                .map(|question| question.text.clone())
                .unwrap_or_default(),
        }
    }

    pub fn draw(
        &self,
        root: &Path,
        on_pick: impl Fn(usize, &mut Window, &mut App) + Clone + 'static,
        on_done: impl Fn(&mut Window, &mut App) + 'static,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let card = v_flex()
            .w_full()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.ring)
            .rounded(theme.radius_lg)
            .text_sm();
        match self {
            Self::Permission(permission) => {
                Self::draw_permission(card, permission, root, on_pick, cx).into_any_element()
            }
            Self::Question(questions) => {
                Self::draw_question(card, questions, on_pick, on_done, on_close, cx)
                    .into_any_element()
            }
        }
    }

    fn draw_permission(
        card: Div,
        permission: &Permission,
        root: &Path,
        on_pick: impl Fn(usize, &mut Window, &mut App) + Clone + 'static,
        cx: &App,
    ) -> Div {
        let theme = cx.theme();
        let always = Self::can_always(permission);
        let choice = |number: usize, label: &'static str| {
            let on_pick = on_pick.clone();
            Button::new(label)
                .small()
                .child(label)
                .child(div().opacity(0.6).text_xs().child(format!("Cmd+{number}")))
                .on_click(move |_, window, cx| on_pick(number, window, cx))
        };
        card.child(
            div()
                .px_3()
                .pt_2p5()
                .font_weight(FontWeight::SEMIBOLD)
                .child(title(permission, root)),
        )
        .when(!permission.description.is_empty(), |card| {
            card.child(
                div()
                    .px_3()
                    .pt_0p5()
                    .text_color(theme.muted_foreground)
                    .child(clean(&permission.description)),
            )
        })
        .child(
            div()
                .id("asked for")
                .mt_2()
                .max_h(px(240.))
                .overflow_y_scrollbar()
                .child(
                    div()
                        .px_3()
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .child(what(permission, cx)),
                ),
        )
        .child(
            h_flex()
                .px_3()
                .py_2p5()
                .gap_2()
                .child(choice(1, "Allow").primary())
                .when(always, |line| line.child(choice(2, "Always allow")))
                .child(choice(if always { 3 } else { 2 }, "Deny"))
                .child(div().flex_1())
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("What you type below goes along with a no"),
                ),
        )
    }

    fn draw_question(
        card: Div,
        questions: &Questions,
        on_pick: impl Fn(usize, &mut Window, &mut App) + Clone + 'static,
        on_done: impl Fn(&mut Window, &mut App) + 'static,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
        cx: &App,
    ) -> Div {
        let theme = cx.theme();
        let (hover, muted, radius) = (theme.list_hover, theme.muted_foreground, theme.radius);
        let Some(question) = questions.current() else {
            return card;
        };
        let count = questions.all.len();
        card.child(
            h_flex()
                .px_3()
                .pt_2p5()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(clean(&question.text)),
                )
                .when(count > 1, |line| {
                    line.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(muted)
                            .child(format!("{} of {count}", questions.answers.len() + 1)),
                    )
                }),
        )
        .child(
            v_flex()
                .id("choices")
                .px_1()
                .pt_1p5()
                .max_h(px(320.))
                .overflow_y_scrollbar()
                .children(question.choices.iter().enumerate().map(|(index, choice)| {
                    let on_pick = on_pick.clone();
                    let ticked = questions.ticked.contains(&index);
                    h_flex()
                        .id(("choice", index))
                        .px_2()
                        .py_1p5()
                        .gap_2()
                        .items_start()
                        .rounded(radius)
                        .cursor_pointer()
                        .hover(move |line| line.bg(hover))
                        .on_click(move |_, window, cx| on_pick(index + 1, window, cx))
                        .when(question.multiple, |line| {
                            line.child(
                                h_flex()
                                    .mt(px(3.))
                                    .size(px(14.))
                                    .flex_none()
                                    .justify_center()
                                    .rounded(px(2.))
                                    .border_1()
                                    .border_color(theme.input)
                                    .when(ticked, |square| {
                                        square.bg(theme.primary).child(
                                            Icon::new(IconName::Check)
                                                .xsmall()
                                                .text_color(theme.primary_foreground),
                                        )
                                    }),
                            )
                        })
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(clean(&choice.label))
                                .when(!choice.description.is_empty(), |text| {
                                    text.child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(clean(&choice.description)),
                                    )
                                }),
                        )
                        .child(key(index + 1, cx))
                })),
        )
        .child(
            h_flex()
                .px_3()
                .py_2p5()
                .gap_2()
                .when(question.multiple, |line| {
                    line.child(
                        Button::new("done")
                            .primary()
                            .small()
                            .label("Answer")
                            .on_click(move |_, window, cx| on_done(window, cx)),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(muted)
                        .child("Or answer in your own words below"),
                )
                .child(
                    Button::new("no answer")
                        .ghost()
                        .small()
                        .label("Don't answer")
                        .on_click(move |_, window, cx| on_close(window, cx)),
                ),
        )
    }
}

fn key(number: usize, cx: &App) -> impl IntoElement + use<> {
    div()
        .flex_none()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(format!("Cmd+{number}"))
}

/// The file a tool is about.
pub fn file_of(input: &Value) -> Option<&str> {
    ["file_path", "notebook_path", "path"]
        .iter()
        .find_map(|key| input.get(*key)?.as_str())
}

fn title(permission: &Permission, root: &Path) -> String {
    let file = file_of(&permission.input).map(|path| {
        let path = Path::new(path);
        let inside = path.strip_prefix(root).unwrap_or(path);
        clean(&inside.to_string_lossy())
    });
    match (permission.tool.as_str(), file) {
        ("Bash", _) => "Run this command?".into(),
        ("Edit" | "MultiEdit" | "NotebookEdit", Some(file)) => format!("Change {file}?"),
        ("Write", Some(file)) => format!("Write {file}?"),
        ("Read", Some(file)) => format!("Read {file}?"),
        ("WebFetch", _) => "Read this page?".into(),
        ("ExitPlanMode", _) => "Go ahead with this plan?".into(),
        (tool, _) => format!("Use {}?", tool_name(tool)),
    }
}

/// The part that matters for a yes or no, whole: what isn't shown can't be
/// agreed to.
fn what(permission: &Permission, cx: &App) -> AnyElement {
    let input = &permission.input;
    let text = |key: &str| input.get(key).and_then(Value::as_str).map(clean);
    let changes: Vec<(String, String)> = match permission.tool.as_str() {
        "Edit" => text("old_string")
            .zip(text("new_string"))
            .into_iter()
            .collect(),
        "MultiEdit" => {
            let edits = input.get("edits").and_then(Value::as_array);
            let text = |edit: &Value, key: &str| edit.get(key)?.as_str().map(clean);
            let pair = |edit: &Value| text(edit, "old_string").zip(text(edit, "new_string"));
            edits.into_iter().flatten().filter_map(pair).collect()
        }
        "Write" => text("content")
            .map(|content| (String::new(), content))
            .into_iter()
            .collect(),
        "Bash" => return div().children(text("command")).into_any_element(),
        "ExitPlanMode" => return div().children(text("plan")).into_any_element(),
        _ => Vec::new(),
    };
    if changes.is_empty() {
        return div().child(describe_tool(input).1).into_any_element();
    }
    let theme = cx.theme();
    let lines = |text: &str, sign: &'static str, color: Hsla| {
        let lines = text.lines().map(move |line| format!("{sign} {line}"));
        let text = lines.collect::<Vec<_>>().join("\n");
        (!text.is_empty()).then(|| div().bg(color.opacity(0.12)).child(text))
    };
    v_flex()
        .gap_2()
        .children(changes.iter().map(|(old, new)| {
            v_flex()
                .children(lines(old, "-", theme.danger))
                .children(lines(new, "+", theme.success))
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use likhai_chat::{Permission, QuestionChoice};
    use serde_json::{Value, json};

    use super::{Ask, Decision, Question, Questions};

    fn question(text: &str, multiple: bool) -> Question {
        let choice = |label: &str| QuestionChoice {
            label: label.into(),
            description: String::new(),
        };
        Question {
            header: "h".into(),
            text: text.into(),
            multiple,
            choices: vec![choice("one"), choice("two"), choice("three")],
        }
    }

    #[test]
    fn questions_come_one_after_the_other() {
        let all = vec![
            question("a?", false),
            question("b?", true),
            question("c?", false),
        ];
        let mut ask = Ask::Question(Questions::new("r".into(), all));
        assert_eq!(ask.pick(9), None);
        assert_eq!(ask.pick(2), None);
        assert_eq!(ask.in_short(Path::new("/")), "b?");
        assert_eq!(ask.pick(1), None);
        assert_eq!(ask.pick(2), None);
        // Again takes the tick away.
        assert_eq!(ask.pick(2), None);
        assert_eq!(ask.pick(3), None);
        let Ask::Question(questions) = &mut ask else {
            unreachable!()
        };
        assert_eq!(questions.done(), None);
        assert_eq!(questions.done(), None, "nothing is ticked in the next one");
        let answers = questions.answer("my own words".into());
        let pairs = [("a?", "two"), ("b?", "one, three"), ("c?", "my own words")];
        let pairs = pairs.map(|(q, a)| (q.to_owned(), a.to_owned())).to_vec();
        assert_eq!(answers, Some(Decision::Answers(pairs)));
    }

    #[test]
    fn numbers_mean_what_the_card_says() {
        let permission = |suggestions: Vec<Value>| {
            Ask::Permission(Permission {
                request: "r".into(),
                tool: "Edit".into(),
                description: String::new(),
                input: json!({"file_path": "/work/x/src/a.rs"}),
                tool_use: String::new(),
                suggestions,
            })
        };
        let mut once = permission(vec![json!({"type": "setMode"})]);
        assert_eq!(once.pick(1), Some(Decision::Allow));
        assert_eq!(once.pick(2), Some(Decision::Deny));
        assert_eq!(once.pick(3), None);
        assert_eq!(once.in_short(Path::new("/work/x")), "Change src/a.rs?");
        let mut always = permission(vec![json!({"type": "addRules"})]);
        assert_eq!(always.pick(2), Some(Decision::AllowAlways));
        assert_eq!(always.pick(3), Some(Decision::Deny));
    }
}
