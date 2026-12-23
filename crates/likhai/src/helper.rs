//! What a language server does for one open file: it completes words, marks
//! errors, says what something is and knows where it comes from.

use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::highlighter::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{
    DefinitionProvider, EditorState, HoverProvider, InputEdit, InputEditsEvent, InputEvent,
    Position, Rope, RopeExt as _,
};
use gpui_kit::*;
use likhai_lsp::completion::{self, Completion, Item, List};
use likhai_lsp::edits::{self, Encoding};
use likhai_lsp::show::{self, Problem, Severity};
use likhai_lsp::{Client, Language, Manager, RequestId, path_to_uri, uri_to_path};
use lsp_types::request::{GotoDefinition, HoverRequest, Request, ResolveCompletionItem};
use lsp_types::{
    CompletionContext, CompletionParams, CompletionTextEdit, CompletionTriggerKind, DiagnosticTag,
    GotoDefinitionParams, Hover, HoverContents, HoverParams, LocationLink, MarkupContent,
    MarkupKind, TextDocumentIdentifier, TextDocumentPositionParams, Uri,
};

use crate::code;
use crate::completions::{Asked, Menu, NAME};
use crate::places;
use crate::popup::AtCursor;
use crate::servers::{Servers, ServersEvent};

/// A server reads the whole text again after every change, and so do we.
pub const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Waits for a pause in the typing before a server reads the text again. Asking
/// it something doesn't wait for this.
const PAUSE: Duration = Duration::from_millis(120);
/// How long an item is chosen before the server is asked all about it.
const REST: Duration = Duration::from_millis(40);
/// More errors than anyone looks at in one file.
const MOST_MARKS: usize = 500;
const MOST_SNIPPETS: usize = 8;

pub enum HelperEvent {
    GoTo(Target),
    Say(SharedString),
}

/// A place a server knows.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub path: PathBuf,
    pub place: Position,
    pub encoding: Encoding,
}

/// A file a server knows of. It hears that the file is closed when this goes.
struct OpenFile {
    manager: Rc<Manager>,
    path: PathBuf,
    uri: Uri,
    /// The text the server has.
    sent: RefCell<Rope>,
}

impl OpenFile {
    /// The server and what it counts letters in, once it's there and has this
    /// text.
    fn ready(&self, text: &Rope) -> Option<(Arc<Client>, Encoding)> {
        let client = self.manager.client(&self.path)?;
        client.abilities()?;
        self.send(text);
        let encoding = client.encoding();
        Some((client, encoding))
    }

    fn send(&self, text: &Rope) {
        let mut sent = self.sent.borrow_mut();
        if *sent != *text {
            self.manager.change(&self.path, text.to_string());
            *sent = text.clone();
        }
    }

    fn place(&self, text: &Rope, offset: usize, encoding: Encoding) -> TextDocumentPositionParams {
        TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: self.uri.clone(),
            },
            position: places::to_server(text, offset, encoding),
        }
    }
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        self.manager.close(&self.path);
    }
}

/// Asks a server. Dropping the answer takes the question back.
fn ask<R>(
    client: &Arc<Client>,
    params: R::Params,
) -> impl Future<Output = Result<R::Result>> + 'static
where
    R: Request + 'static,
    R::Params: Send + 'static,
    R::Result: Send + 'static,
{
    struct Question(Arc<Client>, RequestId);
    impl Drop for Question {
        fn drop(&mut self) {
            // Does nothing once it's answered.
            self.0.cancel(self.1);
        }
    }
    let (answered, answer) = async_channel::bounded(1);
    let id = client.request::<R>(params, move |result| {
        let _ = answered.try_send(result);
    });
    let question = Question(client.clone(), id);
    async move {
        let _question = question;
        answer.recv().await?
    }
}

/// An error in the text as it is now.
struct Mark {
    range: Range<usize>,
    problem: Problem,
}

/// A snippet whose places Tab goes through.
struct Visit {
    stops: Vec<Vec<Range<usize>>>,
    at: usize,
}

pub struct Helper {
    editor: Entity<EditorState>,
    file: Rc<OpenFile>,
    language: Language,
    servers: Entity<Servers>,
    /// The text after the last edit that this heard of.
    seen: Rope,
    marks: Vec<Mark>,
    menu: Option<Menu>,
    /// Where the word begins that a server was asked to complete.
    asking: Option<(usize, Task<()>)>,
    looking: Option<Task<()>>,
    /// The places in what was just inserted. The editor's word of that is
    /// still to come.
    inserted: Option<Vec<Vec<Range<usize>>>>,
    visits: Vec<Visit>,
    /// Where the cursor was when an error was shown there.
    shown_at: Option<usize>,
    sending: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<HelperEvent> for Helper {}

impl Helper {
    /// Nothing for a file that no server is for.
    pub fn new(
        path: &Path,
        editor: &Entity<EditorState>,
        servers: &Entity<Servers>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<Self>> {
        let language = Language::from_path(path)?;
        let text = editor.read(cx).text().clone();
        if text.len() > MAX_BYTES {
            return None;
        }
        let manager = servers.read(cx).manager().clone();
        let file = Rc::new(OpenFile {
            uri: path_to_uri(path).ok()?,
            path: path.to_owned(),
            manager,
            sent: RefCell::new(text.clone()),
        });
        file.manager.open(path, text.to_string());
        Some(cx.new(|cx| Self::with_file(file, language, editor, servers, window, cx)))
    }

    fn with_file(
        file: Rc<OpenFile>,
        language: Language,
        editor: &Entity<EditorState>,
        servers: &Entity<Servers>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.subscribe_in(editor, window, |this, _, event, window, cx| {
                this.edited(event, window, cx);
            }),
            cx.subscribe(editor, |this, _, event, cx| {
                if matches!(event, InputEvent::Blur) {
                    this.close_menu(cx);
                }
            }),
            cx.observe(editor, |this, _, cx| this.cursor_moved(cx)),
            cx.subscribe(servers, |this, _, event, cx| {
                if matches!(event, ServersEvent::Problems(path) if *path == this.file.path) {
                    this.mark(cx);
                }
            }),
        ];
        let seen = file.sent.borrow().clone();
        let knows = Rc::new(Knows {
            file: file.clone(),
            helper: cx.weak_entity(),
        });
        let helper = cx.weak_entity();
        editor.update(cx, |editor, _| {
            let lsp = editor.lsp_mut();
            lsp.hover_provider = Some(knows.clone());
            lsp.definition_provider = Some(knows);
            lsp.show_document = Some(Rc::new(move |params, _, cx| {
                let place = params.selection.unwrap_or_default().start;
                _ = helper.update(cx, |this, cx| this.go_to(&params.uri, place, cx));
                true
            }));
        });
        let mut helper = Self {
            editor: editor.clone(),
            seen,
            file,
            language,
            servers: servers.clone(),
            marks: Vec::new(),
            menu: None,
            asking: None,
            looking: None,
            inserted: None,
            visits: Vec::new(),
            shown_at: None,
            sending: None,
            _subscriptions: subscriptions,
        };
        helper.mark(cx);
        helper
    }

    /// Takes everything back that it did to the editor.
    pub fn leave(&mut self, cx: &mut Context<Self>) {
        self.marks.clear();
        self.show_marks(cx);
        self.editor.update(cx, |editor, _| {
            let lsp = editor.lsp_mut();
            lsp.hover_provider = None;
            lsp.definition_provider = None;
            lsp.show_document = None;
        });
    }

    pub fn saved(&self, cx: &App) {
        self.file.send(self.editor.read(cx).text());
        self.file.manager.save(&self.file.path);
    }

    fn go_to(&self, uri: &Uri, place: Position, cx: &mut Context<Self>) {
        let client = self.file.manager.client(&self.file.path);
        match (uri_to_path(uri), client) {
            (Some(path), Some(client)) => cx.emit(HelperEvent::GoTo(Target {
                path,
                place,
                encoding: client.encoding(),
            })),
            _ => cx.emit(HelperEvent::Say(
                "That's in a library without its source.".into(),
            )),
        }
    }

    // Typing.

    fn edited(&mut self, event: &InputEditsEvent, window: &mut Window, cx: &mut Context<Self>) {
        for (edit, text) in event.edits() {
            self.seen = text.clone();
            for mark in &mut self.marks {
                mark.range = moved(&mark.range, edit, Side::Inside).unwrap_or_default();
            }
            self.marks.retain(|mark| !mark.range.is_empty());
            self.visits.retain_mut(|visit| visit.shift(edit));
        }
        if !self.marks.is_empty() {
            self.show_marks(cx);
        }
        self.send_soon(cx);
        if let Some(stops) = self.inserted.take() {
            self.visit(stops);
            return;
        }
        self.follow(event, window, cx);
    }

    fn send_soon(&mut self, cx: &mut Context<Self>) {
        self.sending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PAUSE).await;
            this.update(cx, |this, cx| {
                this.file.send(this.editor.read(cx).text());
            })
            .ok();
        }));
    }

    /// Opens, narrows or closes the list after a key.
    fn follow(&mut self, event: &InputEditsEvent, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let focused = editor.focus_handle(cx).is_focused(window);
        let ([(edit, text)], true) = (event.edits(), focused) else {
            return self.close_menu(cx);
        };
        let cursor = editor.cursor();
        if edit.new_end_byte == edit.start_byte {
            // Letters were deleted.
            let inside = self.menu.as_ref().is_some_and(|menu| menu.start < cursor);
            return if inside {
                self.narrow(cx);
            } else {
                self.close_menu(cx);
            };
        }
        let typed = text
            .char_at(edit.start_byte)
            // Also a bracket that got its other half.
            .filter(|c| edit.start_byte + c.len_utf8() == cursor)
            .filter(|c| edit.new_end_byte - cursor <= c.len_utf8());
        match typed {
            Some(c) if self.is_word(c) => {
                let word = self.word_start(text, cursor);
                if self.menu.is_some() {
                    self.narrow(cx);
                } else if self.asking.as_ref().is_some_and(|(at, _)| *at == word) {
                    // The answer is on its way, and fits this too.
                } else if text.char_at(word).is_some_and(|c| !c.is_ascii_digit()) {
                    self.complete(None, cx);
                }
            }
            Some(c) if !c.is_whitespace() && self.is_trigger(c) => self.complete(Some(c), cx),
            _ => self.close_menu(cx),
        }
    }

    fn is_word(&self, c: char) -> bool {
        // Names in these have dashes in them.
        let dashes = matches!(self.language, Language::Css | Language::Html);
        c.is_alphanumeric() || c == '_' || c == '$' || (dashes && c == '-')
    }

    fn word_start(&self, text: &Rope, cursor: usize) -> usize {
        let before = text.chars_at(cursor).reversed();
        let word = before.take_while(|c| self.is_word(*c));
        cursor - word.map(char::len_utf8).sum::<usize>()
    }

    fn is_trigger(&self, c: char) -> bool {
        let client = self.file.manager.client(&self.file.path);
        let abilities = client.and_then(|client| client.abilities());
        let completes = abilities
            .as_ref()
            .and_then(|it| it.completion_provider.as_ref());
        let triggers = completes.and_then(|it| it.trigger_characters.as_ref());
        let mut letter = [0; 4];
        let letter = c.encode_utf8(&mut letter);
        triggers.is_some_and(|all| all.iter().any(|trigger| trigger == letter))
    }

    // The list of completions.

    /// Opens the list because the person asked for it.
    pub fn complete_here(&mut self, cx: &mut Context<Self>) {
        self.close_menu(cx);
        let editor = self.editor.read(cx);
        let (text, cursor) = (editor.text().clone(), editor.cursor());
        let word = self.word_start(&text, cursor);
        self.request(text, cursor, word, None, true, cx);
    }

    fn complete(&mut self, trigger: Option<char>, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let (text, cursor) = (editor.text().clone(), editor.cursor());
        let word = match trigger {
            Some(_) => cursor,
            None => self.word_start(&text, cursor),
        };
        if trigger.is_some() {
            self.menu = None;
            cx.notify();
        }
        self.request(text, cursor, word, trigger, trigger.is_some(), cx);
    }

    fn request(
        &mut self,
        text: Rope,
        cursor: usize,
        word: usize,
        trigger: Option<char>,
        wanted: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((client, encoding)) = self.file.ready(&text) else {
            return;
        };
        if client
            .abilities()
            .is_none_or(|can| can.completion_provider.is_none())
        {
            return;
        }
        let again = self.menu.as_ref().is_some_and(|menu| menu.list.incomplete);
        let params = CompletionParams {
            text_document_position: self.file.place(&text, cursor, encoding),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: Some(CompletionContext {
                trigger_kind: match trigger {
                    Some(_) => CompletionTriggerKind::TRIGGER_CHARACTER,
                    None if again => CompletionTriggerKind::TRIGGER_FOR_INCOMPLETE_COMPLETIONS,
                    None => CompletionTriggerKind::INVOKED,
                },
                trigger_character: trigger.map(String::from),
            }),
        };
        let asked = Asked {
            text,
            cursor,
            word,
            encoding,
            wanted,
        };
        let answer = ask::<Completion>(&client, params);
        let task = cx.spawn(async move |this, cx| {
            // Without an answer there is nothing to show, and nothing to say.
            let list = answer.await.ok().flatten().map(completion::items);
            this.update(cx, |this, cx| {
                this.answered(list.unwrap_or_default(), asked, cx)
            })
            .ok();
        });
        self.asking = Some((word, task));
    }

    fn answered(&mut self, list: List, asked: Asked, cx: &mut Context<Self>) {
        self.asking = None;
        let editor = self.editor.read(cx);
        let (text, cursor) = (editor.text(), editor.cursor());
        // More of the word may be there by now, but it has to be that word.
        let same = asked.word <= cursor
            && text
                .slice(asked.word..cursor)
                .chars()
                .all(|c| self.is_word(c));
        if !same {
            return self.close_menu(cx);
        }
        let start = start_of(&list.items, &asked);
        let typed = text.slice(start..cursor).to_string();
        let ask_again = list.incomplete && cursor != asked.cursor;
        let nothing = list.items.is_empty() && asked.wanted;
        self.menu = Menu::new(list, asked, start, &typed);
        if self.menu.is_none() && nothing {
            cx.emit(HelperEvent::Say("Nothing to complete here".into()));
        }
        if ask_again {
            self.complete(None, cx);
        }
        self.look_up(cx);
        cx.notify();
    }

    fn narrow(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let (text, cursor) = (editor.text(), editor.cursor());
        let Some(menu) = &mut self.menu else { return };
        let typed = text.slice(menu.start.min(cursor)..cursor).to_string();
        let more = menu.list.incomplete;
        if !menu.narrow(&typed) {
            self.close_menu(cx);
        }
        if more {
            self.complete(None, cx);
        }
        self.look_up(cx);
        cx.notify();
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        self.asking = None;
        self.looking = None;
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    /// The cursor went somewhere without typing.
    fn cursor_moved(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let cursor = editor.cursor();
        if self.shown_at.is_some_and(|at| at != cursor) {
            self.shown_at = None;
            self.editor
                .update(cx, |editor, cx| editor.clear_diagnostic_popover(cx));
            return;
        }
        let Some(menu) = &self.menu else { return };
        let text = editor.text();
        // The word of an edit comes after this, and says what to do.
        if *text != self.seen {
            return;
        }
        let typed = (menu.start <= cursor).then(|| text.slice(menu.start..cursor));
        if typed.is_none_or(|typed| typed.chars().count() != menu.typed()) {
            self.close_menu(cx);
        }
    }

    pub fn menu(&self) -> Option<&Menu> {
        self.menu.as_ref()
    }

    /// Moves through the list. Gives false when there is none.
    pub fn step(&mut self, rows: isize, cx: &mut Context<Self>) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        menu.step(rows);
        self.look_up(cx);
        cx.notify();
        true
    }

    /// Asks for what the server left out about the chosen item.
    fn look_up(&mut self, cx: &mut Context<Self>) {
        self.looking = None;
        let Some(menu) = &self.menu else { return };
        let (Some(index), Some(item), false) = (menu.index(), menu.item(), menu.is_known()) else {
            return;
        };
        let Some(client) = self.resolver() else {
            return;
        };
        let item = item.clone();
        let label = item.label.clone();
        self.looking = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REST).await;
            let answer = ask::<ResolveCompletionItem>(&client, item).await;
            this.update(cx, |this, cx| {
                let (Ok(full), Some(menu)) = (answer, &mut this.menu) else {
                    return;
                };
                // Another list can have come in between.
                if menu
                    .list
                    .items
                    .get(index)
                    .is_some_and(|it| it.label == label)
                {
                    menu.learn(index, full);
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// The server, if it keeps something back until it's asked.
    fn resolver(&self) -> Option<Arc<Client>> {
        let client = self.file.manager.client(&self.file.path)?;
        let resolves = client
            .abilities()?
            .completion_provider
            .as_ref()?
            .resolve_provider;
        (resolves == Some(true)).then_some(client)
    }

    /// Escape: closes the list, or else ends the snippet. Gives false when
    /// there was neither.
    pub fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        let menu = self.menu.is_some();
        if menu {
            self.close_menu(cx);
        }
        menu || !std::mem::take(&mut self.visits).is_empty()
    }

    /// Enter takes an item only after the arrow keys chose it, so that it can
    /// always end a line.
    pub fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let chosen = self.menu.as_ref().is_some_and(|menu| menu.moved);
        if chosen {
            self.accept(false, window, cx);
        }
        chosen
    }

    /// Takes the chosen item, or goes on to the next place in a snippet.
    pub fn tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.menu.is_some() {
            self.accept(true, window, cx);
            return true;
        }
        self.go_on(1, cx)
    }

    pub fn back_tab(&mut self, cx: &mut Context<Self>) -> bool {
        self.go_on(-1, cx)
    }

    /// With `replace` the rest of the word after the cursor goes too.
    fn accept(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.looking = None;
        self.asking = None;
        let Some(menu) = self.menu.take() else { return };
        cx.notify();
        let Some(item) = menu.item().cloned() else {
            return;
        };
        let editor = self.editor.read(cx);
        let (text, cursor) = (editor.text().to_string(), editor.cursor());
        let tab = tab(&text, crate::languages::of(&self.file.path));
        let settings = completion::Settings {
            encoding: menu.asked.encoding,
            tab: &tab,
            asked_at: menu.asked.cursor,
        };
        let accepted = completion::accept(&item, &text, cursor, replace, &settings);
        // A server that sends edits which can't be made gets nothing done.
        let Ok(new) = edits::apply(&text, &accepted.edits) else {
            return;
        };
        let stops = accepted.snippet.map(|snippet| {
            let place =
                |range: &Range<usize>| accepted.start + range.start..accepted.start + range.end;
            let stops = snippet.stops.iter();
            stops
                .map(|stop| stop.ranges.iter().map(place).collect())
                .collect::<Vec<Vec<_>>>()
        });
        let first = stops.as_ref().and_then(|stops| stops.first()).cloned();
        // The last place is the end, and nothing to go through is left there.
        let stops = stops.filter(|stops| stops.len() > 1).unwrap_or_default();
        if new == text {
            self.visit(stops);
        } else {
            self.inserted = Some(stops);
        }
        self.editor.update(cx, |editor, cx| {
            code::put(editor, &new, window, cx);
            match first {
                Some(ranges) if ranges.len() > 1 => {
                    editor.set_selections(ranges.into_iter().map(|it| (it, false)).collect(), cx);
                }
                _ => editor.set_selected_range(accepted.cursor, cx),
            }
        });

        let command = item.command.as_ref().map(|command| &*command.command);
        if command == Some("editor.action.triggerSuggest") {
            // The value after a CSS property, for example.
            cx.spawn(async move |this, cx| {
                this.update(cx, |this, cx| {
                    if this.menu.is_none() {
                        this.complete(None, cx);
                    }
                })
                .ok();
            })
            .detach();
        } else if item.additional_text_edits.is_none() && !menu.is_known() {
            self.finish(item, menu.asked, window, cx);
        }
    }

    /// Makes the other edits of an item, such as an import, that the server
    /// hadn't sent yet when it was taken.
    fn finish(&self, item: Item, asked: Asked, window: &Window, cx: &mut Context<Self>) {
        let Some(client) = self.resolver() else {
            return;
        };
        let answer = ask::<ResolveCompletionItem>(&client, item);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(full) = answer.await else { return };
            let edits = full.additional_text_edits.unwrap_or_default();
            if edits.is_empty() {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                let old = asked.text.to_string();
                let lines = edits::Lines::new(&old, asked.encoding);
                let changes = edits::changes(&edits, &lines);
                let end = changes.iter().map(|change| change.range.end).max();
                let text = this.editor.read(cx).text().to_string();
                // They count in the text from before, so up to there it has to
                // be the same.
                let same = end.is_some_and(|end| text.get(..end) == old.get(..end));
                if let (true, Ok(new)) = (same, edits::apply(&text, &changes)) {
                    this.editor
                        .update(cx, |editor, cx| code::put(editor, &new, window, cx));
                }
            })
            .ok();
        })
        .detach();
    }

    // Snippets.

    fn visit(&mut self, stops: Vec<Vec<Range<usize>>>) {
        if stops.len() > 1 {
            self.visits.push(Visit { stops, at: 0 });
            let extra = self.visits.len().saturating_sub(MOST_SNIPPETS);
            self.visits.drain(..extra);
        }
    }

    fn go_on(&mut self, step: isize, cx: &mut Context<Self>) -> bool {
        let cursor = self.editor.read(cx).cursor();
        let Some(visit) = self.visits.last_mut() else {
            return false;
        };
        let here = visit.stops[visit.at].iter();
        let here = here
            .clone()
            .any(|it| it.start <= cursor && cursor <= it.end);
        let next = visit.at.checked_add_signed(step);
        let next = next.filter(|next| here && *next < visit.stops.len());
        let Some(next) = next else {
            if !here {
                self.visits.clear();
            }
            return false;
        };
        visit.at = next;
        let ranges = visit.stops[next].clone();
        if next + 1 == visit.stops.len() {
            self.visits.pop();
        }
        self.editor.update(cx, |editor, cx| {
            editor.set_selections(ranges.into_iter().map(|it| (it, false)).collect(), cx);
        });
        true
    }

    // Errors.

    /// Puts the server's errors where they are in the text.
    fn mark(&mut self, cx: &mut Context<Self>) {
        let problems = self.servers.read(cx).problems(&self.file.path);
        let client = self.file.manager.client(&self.file.path);
        let encoding = client.map(|client| client.encoding()).unwrap_or_default();
        let text = self.editor.read(cx).text();
        let marks = problems.iter().take(MOST_MARKS).map(|problem| {
            let place = |at| places::from_server(text, at, encoding);
            let range = place(problem.range.start)..place(problem.range.end);
            Mark {
                range: visible(text, range),
                problem: problem.clone(),
            }
        });
        self.marks = marks.collect();
        self.show_marks(cx);
        cx.notify();
    }

    fn show_marks(&self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let text = editor.text().clone();
            let place = |at| text.offset_to_position(at);
            let diagnostics = self.marks.iter().map(|mark| Diagnostic {
                range: place(mark.range.start)..place(mark.range.end),
                severity: match mark.problem.severity {
                    Severity::Error => DiagnosticSeverity::Error,
                    Severity::Warning => DiagnosticSeverity::Warning,
                    Severity::Info => DiagnosticSeverity::Info,
                    Severity::Hint => DiagnosticSeverity::Hint,
                },
                message: mark.problem.message.clone().into(),
                code: mark.problem.code.clone().map(Into::into),
                source: mark.problem.source.clone().map(Into::into),
                tags: Some(tags(&mark.problem)),
                ..Diagnostic::default()
            });
            if let Some(set) = editor.diagnostics_mut() {
                set.reset(&text);
                set.extend(diagnostics);
            }
            cx.notify();
        });
    }

    /// The error or warning at the cursor, or else on its line.
    pub fn problem_here(&self, cx: &App) -> Option<&Problem> {
        let editor = self.editor.read(cx);
        let (text, cursor) = (editor.text(), editor.cursor());
        let shown = self.marks.iter().filter(is_worth_a_stop);
        let mut near = shown.filter(|mark| {
            let row = |at| text.offset_to_point(at).row;
            (row(mark.range.start)..=row(mark.range.end)).contains(&row(cursor))
        });
        let first = near.clone().next();
        let at = near.find(|mark| mark.range.start <= cursor && cursor <= mark.range.end);
        at.or(first).map(|mark| &mark.problem)
    }

    /// Where the next error is, or the one before. Past the last one comes the
    /// first.
    pub fn next_problem(&self, forward: bool, cx: &App) -> Option<usize> {
        let cursor = self.editor.read(cx).cursor();
        let mut starts: Vec<_> = self
            .marks
            .iter()
            .filter(is_worth_a_stop)
            .map(|mark| mark.range.start)
            .collect();
        starts.sort_unstable();
        let next = if forward {
            starts.iter().find(|at| **at > cursor).or(starts.first())
        } else {
            starts.iter().rfind(|at| **at < cursor).or(starts.last())
        };
        next.copied()
    }

    /// Shows what is wrong at the cursor, until it moves on.
    pub fn show_problem(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let cursor = editor.cursor();
            let entry = editor
                .diagnostics()
                .and_then(|set| set.for_offset(cursor))
                .cloned();
            if let Some(entry) = entry {
                editor.present_diagnostic(entry, cx);
            }
        });
        self.shown_at = Some(self.editor.read(cx).cursor());
    }
}

/// Answers what the editor asks when the mouse rests on something.
struct Knows {
    file: Rc<OpenFile>,
    helper: WeakEntity<Helper>,
}

impl HoverProvider for Knows {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Option<Hover>>> {
        let Some((client, encoding)) = self.file.ready(text) else {
            return Task::ready(Ok(None));
        };
        let params = HoverParams {
            text_document_position_params: self.file.place(text, offset, encoding),
            work_done_progress_params: Default::default(),
        };
        let answer = ask::<HoverRequest>(&client, params);
        let text = text.clone();
        cx.spawn(async move |_| {
            let Some(hover) = answer.await? else {
                return Ok(None);
            };
            let place = |at| text.offset_to_position(places::from_server(&text, at, encoding));
            Ok(show::hover(&hover).map(|value| Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value,
                }),
                range: hover
                    .range
                    .map(|range| lsp_types::Range::new(place(range.start), place(range.end))),
            }))
        })
    }
}

impl DefinitionProvider for Knows {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<LocationLink>>> {
        let Some((client, encoding)) = self.file.ready(text) else {
            return Task::ready(Ok(Vec::new()));
        };
        let params = GotoDefinitionParams {
            text_document_position_params: self.file.place(text, offset, encoding),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let answer = ask::<GotoDefinition>(&client, params);
        let helper = self.helper.clone();
        cx.spawn(async move |cx| {
            let found = answer.await?.as_ref().map(show::definition);
            let found = found.unwrap_or_default();
            if found.is_empty() {
                _ = helper.update(cx, |_, cx| cx.notify());
            }
            // The columns stay the server's own: only the file they are in can
            // tell what they are in letters.
            let link = |place: show::Place| LocationLink {
                origin_selection_range: None,
                target_uri: place.uri,
                target_range: place.range,
                target_selection_range: place.range,
            };
            Ok(found.into_iter().map(link).collect())
        })
    }
}

impl Visit {
    /// Moves the places along with an edit. Gives false when it broke one.
    fn shift(&mut self, edit: &InputEdit) -> bool {
        for (index, ranges) in self.stops.iter_mut().enumerate() {
            let side = match index.cmp(&self.at) {
                std::cmp::Ordering::Less => Side::Before,
                std::cmp::Ordering::Equal => Side::Inside,
                std::cmp::Ordering::Greater => Side::After,
            };
            for range in ranges {
                let Some(moved) = moved(range, edit, side) else {
                    return false;
                };
                *range = moved;
            }
        }
        true
    }
}

/// Where a range is compared with the one being typed in. It decides who gets
/// a letter that is typed right between two.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Before,
    Inside,
    After,
}

/// Where a range is after an edit. Nothing when the edit cut into it.
fn moved(range: &Range<usize>, edit: &InputEdit, side: Side) -> Option<Range<usize>> {
    let (start, old, new) = (edit.start_byte, edit.old_end_byte, edit.new_end_byte);
    let shift = |at: usize| at - old + new;
    let inside = range.start <= start && old <= range.end;
    if side == Side::Inside && inside {
        Some(range.start..shift(range.end))
    } else if start >= range.end && side != Side::After {
        Some(range.clone())
    } else if old <= range.start {
        Some(shift(range.start)..shift(range.end))
    } else if start >= range.end {
        Some(range.clone())
    } else if inside {
        Some(range.start..shift(range.end))
    } else {
        None
    }
}

/// Where what the items replace starts.
fn start_of(items: &[Item], asked: &Asked) -> usize {
    let start = items.iter().find_map(|item| {
        Some(match item.text_edit.as_ref()? {
            CompletionTextEdit::Edit(edit) => edit.range.start,
            CompletionTextEdit::InsertAndReplace(edit) => edit.insert.start,
        })
    });
    let start = start.map(|at| places::from_server(&asked.text, at, asked.encoding));
    let row = |at| asked.text.offset_to_point(at).row;
    start
        .filter(|at| *at <= asked.cursor && row(*at) == row(asked.cursor))
        .unwrap_or(asked.word)
}

/// One step of indentation in this file.
fn tab(text: &str, language: &str) -> String {
    let size = code::indentation(text, language);
    if size.hard_tabs {
        "\t".into()
    } else {
        " ".repeat(size.tab_size)
    }
}

/// An error can be about nothing, like a bracket that is missing. Then the
/// letter next to it is marked.
fn visible(text: &Rope, range: Range<usize>) -> Range<usize> {
    if !range.is_empty() {
        return range;
    }
    let at = range.start.min(text.len());
    let row = text.offset_to_point(at).row;
    let next = text.char_at(at).filter(|c| *c != '\n' && *c != '\r');
    if let Some(next) = next {
        return at..at + next.len_utf8();
    }
    let before = text.chars_at(at).reversed().next();
    match before.filter(|_| at > text.line_start_offset(row)) {
        Some(before) => at - before.len_utf8()..at,
        // An empty line. Its end is all there is.
        None => at..(at + 1).min(text.len()),
    }
}

fn is_worth_a_stop(mark: &&Mark) -> bool {
    matches!(
        mark.problem.severity,
        Severity::Error | Severity::Warning | Severity::Info
    )
}

fn tags(problem: &Problem) -> Vec<DiagnosticTag> {
    let unnecessary = problem.unnecessary.then_some(DiagnosticTag::UNNECESSARY);
    let deprecated = problem.deprecated.then_some(DiagnosticTag::DEPRECATED);
    unnecessary.into_iter().chain(deprecated).collect()
}

impl Render for Helper {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(menu) = &self.menu else {
            return Empty.into_any_element();
        };
        let theme = cx.theme();
        let system = window.text_system();
        let family = system.resolve_font(&font(theme.mono_font_family.clone()));
        let letter = |size| system.ch_advance(family, size).unwrap_or(size * 0.6);
        // It stays where it opened while more of the word is typed.
        let back = letter(theme.mono_font_size) * menu.typed() as f32 + px(NAME);
        let small = letter(px(12.));
        let about = menu.draw_about(cx);
        let pick = |this: &mut Self, row, window: &mut Window, cx: &mut Context<Self>| {
            if let Some(menu) = &mut this.menu {
                menu.select(row);
            }
            this.accept(true, window, cx);
        };
        let list = menu.draw(small, pick, |this: &Self| this.menu.as_ref(), cx);
        // Without `flex` it would be as wide as the window.
        let list = div()
            .flex()
            .child(list)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)));
        let popup = AtCursor::new(self.editor.clone(), back, list).side(about);
        deferred(popup).with_priority(1).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::input::Point;

    use super::{InputEdit, Range, Rope, Side, Visit, moved, visible};

    fn edit(start: usize, old: usize, new: usize) -> InputEdit {
        InputEdit {
            start_byte: start,
            old_end_byte: old,
            new_end_byte: new,
            start_position: Point::new(0, start),
            old_end_position: Point::new(0, old),
            new_end_position: Point::new(0, new),
        }
    }

    #[test]
    fn a_range_moves_with_the_text() {
        let after = |start, old, new| moved(&(10..14), &edit(start, old, new), Side::Inside);
        // Before it, after it, inside of it and at its ends.
        assert_eq!(after(2, 2, 5), Some(13..17));
        assert_eq!(after(2, 6, 2), Some(6..10));
        assert_eq!(after(20, 22, 20), Some(10..14));
        assert_eq!(after(11, 12, 15), Some(10..17));
        assert_eq!(after(10, 10, 11), Some(10..15));
        assert_eq!(after(14, 14, 15), Some(10..15));
        // Replaced as a whole, and cut into.
        assert_eq!(after(10, 14, 10), Some(10..10));
        assert_eq!(after(8, 12, 8), None);
        assert_eq!(after(12, 20, 12), None);
    }

    #[test]
    fn what_is_typed_goes_to_the_place_being_visited() {
        // f(|a|, |b|)| with the last two right next to each other.
        let place = |start, end| vec![Range { start, end }];
        let mut visit = Visit {
            stops: vec![place(2, 3), place(4, 5), place(5, 5)],
            at: 1,
        };
        assert!(visit.shift(&edit(4, 5, 7)));
        assert_eq!(visit.stops, [place(2, 3), place(4, 7), place(7, 7)]);
        assert!(visit.shift(&edit(7, 7, 8)));
        assert_eq!(visit.stops, [place(2, 3), place(4, 8), place(8, 8)]);
        assert!(visit.shift(&edit(0, 0, 10)));
        assert_eq!(visit.stops, [place(12, 13), place(14, 18), place(18, 18)]);
        assert!(!visit.shift(&edit(13, 16, 13)));
    }

    #[test]
    fn an_error_about_nothing_still_shows() {
        let text = Rope::from("aé\n\nx");
        assert_eq!(visible(&text, 0..1), 0..1);
        assert_eq!(visible(&text, 1..1), 1..3);
        assert_eq!(visible(&text, 3..3), 1..3);
        assert_eq!(visible(&text, 4..4), 4..5);
        assert_eq!(visible(&text, 6..6), 5..6);
    }
}
