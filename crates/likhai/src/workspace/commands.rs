//! What the window does for the # commands: it puts the answer where the chat
//! is, and asks who should answer.

use std::ops::Range;

use gpui_kit::*;
use likhai_commands::models::Model;
use likhai_commands::parse::Command;

use super::{Middle, Workspace};
use crate::answer_view::{AnswerEvent, AnswerView, Kind};
use crate::command_line::Run;
use crate::document::Document;
use crate::keymap::{ChooseModel, ExplainCode, FixCode};
use crate::model_picker::{ModelPicker, ModelPickerEvent};
use crate::models::Models;

impl Workspace {
    pub fn models(&self) -> &Entity<Models> {
        &self.models
    }

    pub fn answer(&self) -> Option<&Entity<AnswerView>> {
        match &self.middle {
            Middle::Answer(view) => Some(view),
            _ => None,
        }
    }

    pub fn model_picker(&self) -> Option<&Entity<ModelPicker>> {
        self.model_picker.as_ref().map(|(picker, _)| picker)
    }

    /// Runs a command that was typed in a file.
    pub(super) fn run(
        &mut self,
        document: &Entity<Document>,
        run: &Run,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = run.rows.clone();
        match &run.command {
            Command::Explain(words) => {
                self.ask(Kind::Explain, document, rows, words.clone(), window, cx);
            }
            Command::Fix(words) => {
                self.ask(Kind::Fix, document, rows, words.clone(), window, cx);
            }
            Command::Model(None) => self.pick_model("", window, cx),
            Command::Model(Some(name)) => self.use_model(name, window, cx),
        }
    }

    pub(super) fn explain_code(
        &mut self,
        _: &ExplainCode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask_here(Kind::Explain, window, cx);
    }

    pub(super) fn fix_code(&mut self, _: &FixCode, window: &mut Window, cx: &mut Context<Self>) {
        self.ask_here(Kind::Fix, window, cx);
    }

    pub(super) fn choose_model(
        &mut self,
        _: &ChooseModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The same key again closes it.
        if self.model_picker.is_some() {
            self.close_model_picker(window, cx);
        } else {
            self.pick_model("", window, cx);
        }
    }

    /// About what is selected, or the piece of code at the cursor.
    fn ask_here(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        match self.code.read(cx).active().cloned() {
            Some(document) => {
                let rows = document.read(cx).rows_here(cx);
                self.ask(kind, &document, rows, String::new(), window, cx);
            }
            None => self.say("Open a file first", cx),
        }
    }

    fn ask(
        &mut self,
        kind: Kind,
        document: &Entity<Document>,
        rows: Option<Range<usize>>,
        words: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rows) = rows else {
            return self.say("There is no code here", cx);
        };
        self.keep_draft(cx);
        if self.answer().is_none() {
            self.folded_before_answer = self.project.layout.chat_folded;
        }
        let (models, root) = (self.models.clone(), self.root.clone());
        let view =
            cx.new(|cx| AnswerView::new(kind, document, rows, words, &root, models, window, cx));
        let events = cx.subscribe_in(&view, window, Self::on_answer);
        window.focus(&view.focus_handle(cx), cx);
        self.middle = Middle::Answer(view);
        self.middle_events = Some(events);
        self.agents.update(cx, |agents, cx| {
            agents.shown = None;
            cx.notify();
        });
        self.project.layout.chat_folded = false;
        self.tell_chats(window, cx);
        cx.notify();
    }

    fn on_answer(
        &mut self,
        _: &Entity<AnswerView>,
        event: &AnswerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AnswerEvent::ChooseModel => self.pick_model("", window, cx),
            AnswerEvent::EnterKey => {
                self.pick_model("", window, cx);
                if let Some(picker) = self.model_picker().cloned() {
                    picker.update(cx, |picker, cx| picker.ask_for_key(window, cx));
                }
            }
            AnswerEvent::Show(document, line) => self.bring(document, *line, window, cx),
            AnswerEvent::Changed(document, line) => {
                self.close_answer(window, cx);
                self.bring(document, *line, window, cx);
                self.say("Changed, and not saved yet. Ctrl+Z takes it back.", cx);
            }
            AnswerEvent::Close => self.close_answer(window, cx),
        }
    }

    fn bring(
        &mut self,
        document: &Entity<Document>,
        line: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reviewing = false;
        self.code
            .update(cx, |code, cx| code.bring(document, line, window, cx));
        cx.notify();
    }

    /// The chat comes back, and the keyboard goes to the code.
    pub(super) fn close_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_chat(window, cx);
        if !self.code.read(cx).is_empty() {
            self.project.layout.chat_folded = self.folded_before_answer;
            self.focus_main(window, cx);
            self.tell_chats(window, cx);
        }
    }

    // Who answers.

    fn pick_model(&mut self, words: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.model_picker.is_none() && self.picker.is_none() {
            self.before_picker = window.focused(cx);
        }
        self.picker = None;
        let models = self.models.clone();
        let picker = cx.new(|cx| ModelPicker::new(models, words, window, cx));
        let events = cx.subscribe_in(&picker, window, |this, _, event, window, cx| {
            this.close_model_picker(window, cx);
            if matches!(event, ModelPickerEvent::Chosen) {
                this.model_chosen(cx);
            }
        });
        self.model_picker = Some((picker, events));
        cx.notify();
    }

    fn close_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model_picker = None;
        self.close_picker(window, cx);
    }

    fn model_chosen(&mut self, cx: &mut Context<Self>) {
        match self.answer().cloned() {
            Some(answer) => answer.update(cx, AnswerView::model_changed),
            None => {
                let name = &self.models.read(cx).model().name;
                self.say(format!("{name} answers the # commands now"), cx);
            }
        }
    }

    /// `#model` with a name: takes the one that's meant, or shows what fits.
    fn use_model(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let known = self.models.read(cx).known();
        let Some(model) = meant(name, &known).cloned() else {
            return self.pick_model(name, window, cx);
        };
        let result = self
            .models
            .update(cx, |models, cx| models.choose(model, cx));
        match result {
            Ok(()) => self.model_chosen(cx),
            Err(costs) => {
                self.pick_model(name, window, cx);
                if let Some(picker) = self.model_picker().cloned() {
                    picker.update(cx, |picker, cx| picker.ask_about(costs, window, cx));
                }
            }
        }
    }
}

/// The model with this very name, or the only one that has all the words.
fn meant<'a>(name: &str, known: &'a [Model]) -> Option<&'a Model> {
    let name = name.to_lowercase();
    let words: Vec<_> = name.split_whitespace().collect();
    let exact =
        |model: &&Model| model.id.to_lowercase() == name || model.name.to_lowercase() == name;
    if let Some(model) = known.iter().find(exact) {
        return Some(model);
    }
    let mut fits = known.iter().filter(|model| {
        let text = format!("{} {}", model.id, model.name).to_lowercase();
        words.iter().all(|word| text.contains(word))
    });
    let only = fits.next();
    only.filter(|_| fits.next().is_none())
}

#[cfg(test)]
mod tests {
    use likhai_commands::models;

    use super::meant;

    #[test]
    fn a_model_is_found_by_its_name_or_by_a_part_only_it_has() {
        let known = models::claude();
        let id = |name| meant(name, &known).map(|model| model.id.as_str());
        assert_eq!(id("Opus"), Some("opus"));
        assert_eq!(id("claude haiku"), Some("haiku"));
        assert_eq!(id("son"), Some("sonnet"));
        assert_eq!(id("claude"), None);
        assert_eq!(id("nobody"), None);
    }
}
