//! Reads completion lists and turns a picked item into changes to the text.

use std::borrow::Cow;
use std::ops::Range;

use lsp_types::request::Request;
use lsp_types::{
    CompletionItem, CompletionParams, CompletionTextEdit, InsertReplaceEdit, InsertTextFormat,
    InsertTextMode, TextEdit,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::edits::{Encoding, Lines, TextChange, changes};
use crate::snippet::{self, Snippet};

/// More than anyone deletes before the server is asked again. Keeps a wrong number from
/// filling the memory.
const MAX_DELETED: usize = 1000;

mod matching;

pub use matching::{Found, matching};

/// Asks for completions, with [`Client::request`](crate::Client::request).
///
/// Use this and not the request of `lsp-types`, which doesn't know that a list can have
/// defaults and would lose them.
pub enum Completion {}

impl Request for Completion {
    type Params = CompletionParams;
    type Result = Option<CompletionResponse>;
    const METHOD: &'static str = "textDocument/completion";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionResponse {
    Array(Vec<ListedItem>),
    List(CompletionList),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionList {
    #[serde(default)]
    pub is_incomplete: bool,
    #[serde(default)]
    pub item_defaults: ItemDefaults,
    pub items: Vec<ListedItem>,
}

/// An item the way it is sent, which can lack what the list's defaults have.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedItem {
    /// What goes into the default range.
    pub text_edit_text: Option<String>,
    #[serde(flatten)]
    pub item: CompletionItem,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemDefaults {
    pub commit_characters: Option<Vec<String>>,
    pub edit_range: Option<EditRange>,
    pub insert_text_format: Option<InsertTextFormat>,
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EditRange {
    InsertReplace {
        insert: lsp_types::Range,
        replace: lsp_types::Range,
    },
    Range(lsp_types::Range),
}

/// An item with everything in it, ready for `completionItem/resolve` too.
pub type Item = CompletionItem;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct List {
    pub items: Vec<Item>,
    /// The server has more, so it has to be asked again after every key.
    pub incomplete: bool,
}

/// Reads an answer, and gives every item what the list says for all of them.
pub fn items(response: CompletionResponse) -> List {
    let list = match response {
        CompletionResponse::Array(items) => CompletionList {
            is_incomplete: false,
            item_defaults: ItemDefaults::default(),
            items,
        },
        CompletionResponse::List(list) => list,
    };
    let defaults = list.item_defaults;
    let complete = |listed| with_defaults(listed, &defaults);
    List {
        items: list.items.into_iter().map(complete).collect(),
        incomplete: list.is_incomplete,
    }
}

fn with_defaults(listed: ListedItem, defaults: &ItemDefaults) -> Item {
    let mut item = listed.item;
    if item.text_edit.is_none()
        && let Some(range) = defaults.edit_range
    {
        let new_text = listed
            .text_edit_text
            // LSP goes straight to the label, but a server that sends this means it.
            .or_else(|| item.insert_text.clone())
            .unwrap_or_else(|| item.label.clone());
        item.text_edit = Some(match range {
            EditRange::Range(range) => TextEdit { range, new_text }.into(),
            EditRange::InsertReplace { insert, replace } => InsertReplaceEdit {
                new_text,
                insert,
                replace,
            }
            .into(),
        });
    }
    if item.commit_characters.is_none() {
        item.commit_characters
            .clone_from(&defaults.commit_characters);
    }
    if item.data.is_none() {
        item.data.clone_from(&defaults.data);
    }
    item.insert_text_format = item.insert_text_format.or(defaults.insert_text_format);
    item
}

/// What to give to [`matching`]: the text from where the items would start to the cursor.
///
/// That can be more than a word. In CSS it is `background-c`, and in HTML `</di`.
pub fn typed<'a>(items: &[Item], text: &'a str, cursor: usize, encoding: Encoding) -> &'a str {
    let cursor = text.floor_char_boundary(cursor);
    let start = items
        .iter()
        .find_map(|item| match item.text_edit.as_ref()? {
            CompletionTextEdit::Edit(edit) => Some(edit.range.start),
            CompletionTextEdit::InsertAndReplace(edit) => Some(edit.insert.start),
        });
    let lines = Lines::new(text, encoding);
    let start = match start {
        Some(start) if start.line == lines.position(cursor).line => lines.offset(start),
        _ => word_start(text, cursor),
    };
    &text[start.min(cursor)..cursor]
}

/// What [`accept`] has to know about the editor.
#[derive(Debug, Clone, Copy)]
pub struct Settings<'a> {
    /// See [`Client::encoding`](crate::Client::encoding).
    pub encoding: Encoding,
    /// What one step of indentation is in this file.
    pub tab: &'a str,
    /// Where the cursor was when the server was asked. The ranges in the item are for the
    /// text of back then, and since then more of the word may have been typed or deleted.
    pub asked_at: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Accepted {
    /// The completion itself comes first. [`apply`](crate::edits::apply) makes them all at once.
    pub edits: Vec<TextChange>,
    /// The places for Tab to visit. They count from `start`.
    pub snippet: Option<Snippet>,
    /// Where the completion begins once all the edits are made.
    pub start: usize,
    /// What to select once all the edits are made: the first stop, or nothing at the end.
    pub cursor: Range<usize>,
}

/// Turns an item into changes. With `replace` the rest of the word after the cursor goes too.
pub fn accept(
    item: &Item,
    text: &str,
    cursor: usize,
    replace: bool,
    settings: &Settings<'_>,
) -> Accepted {
    let cursor = text.floor_char_boundary(cursor);
    let since = Since::new(text, cursor, settings.asked_at);
    let lines = Lines::new(&since.text, settings.encoding);

    let range = match &item.text_edit {
        Some(edit) => {
            let range = match edit {
                CompletionTextEdit::Edit(edit) => edit.range,
                CompletionTextEdit::InsertAndReplace(edit) if replace => edit.replace,
                CompletionTextEdit::InsertAndReplace(edit) => edit.insert,
            };
            let range = lines.range(range);
            since.before(range.start)..since.after(range.end)
        }
        None if replace => word_start(text, cursor)..word_end(text, cursor),
        None => word_start(text, cursor)..cursor,
    };

    let body = body(item, text, &range, settings.tab);
    let is_snippet = !body.stops.is_empty();
    let mut edits = vec![TextChange {
        range: range.clone(),
        text: body.text.clone(),
    }];
    for mut change in changes(item.additional_text_edits.as_deref().unwrap_or(&[]), &lines) {
        let Range { start, end } = change.range;
        let moved_end = if end <= range.start {
            since.before(end)
        } else {
            since.after(end)
        };
        let moved_start = if start == end {
            moved_end
        } else {
            since.after(start)
        };
        change.range = moved_start..moved_end;
        edits.push(change);
    }

    let start = moved_by(range, &edits[1..]);
    let first = body.stops.first().and_then(|stop| stop.ranges.first());
    let selected = first.cloned().unwrap_or(body.text.len()..body.text.len());
    Accepted {
        edits,
        start,
        cursor: start + selected.start..start + selected.end,
        snippet: is_snippet.then_some(body),
    }
}

/// Where `range` starts after changes to other parts of the text.
fn moved_by(range: Range<usize>, others: &[TextChange]) -> usize {
    let above = others
        .iter()
        // The same order as when they are applied.
        .filter(|other| (other.range.start, other.range.end) < (range.start, range.end));
    let (added, removed) = above.fold((0, 0), |(added, removed), other| {
        (added + other.text.len(), removed + other.range.len())
    });
    (range.start + added).saturating_sub(removed)
}

/// The text to insert, made to fit where it goes. Only a snippet has stops.
fn body(item: &Item, text: &str, range: &Range<usize>, tab: &str) -> Snippet {
    let source = match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => Some(&edit.new_text),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => Some(&edit.new_text),
        None => item.insert_text.as_ref(),
    };
    let line_start = text[..range.start]
        .rfind(['\n', '\r'])
        .map_or(0, |at| at + 1);
    let line = &text[line_start..];
    let line = &line[..line.find(['\n', '\r']).unwrap_or(line.len())];
    let body = match source {
        Some(source) if item.insert_text_format == Some(InsertTextFormat::SNIPPET) => {
            snippet::parse(source, &|name| match name {
                "TM_CURRENT_LINE" => Some(line.into()),
                "TM_CURRENT_WORD" => {
                    let word = word_start(text, range.start)..word_end(text, range.start);
                    Some(text[word].into())
                }
                "TM_LINE_INDEX" => Some(line_index(text, line_start).to_string()),
                "TM_LINE_NUMBER" => Some((line_index(text, line_start) + 1).to_string()),
                _ => None,
            })
        }
        _ => Snippet {
            text: source.unwrap_or(&item.label).clone(),
            stops: Vec::new(),
        },
    };
    let first_end = text.find('\n');
    let is_crlf = first_end.is_some_and(|at| text[..at].ends_with('\r'));
    let body = snippet::end_lines_with(body, if is_crlf { "\r\n" } else { "\n" });
    if item.insert_text_mode == Some(InsertTextMode::AS_IS) {
        return body;
    }
    let before = &text[line_start..range.start];
    let code = before.trim_start_matches([' ', '\t']);
    snippet::indent(body, &before[..before.len() - code.len()], tab)
}

fn line_index(text: &str, line_start: usize) -> usize {
    Lines::new(&text[..line_start], Encoding::Utf8)
        .position(line_start)
        .line as usize
}

/// What has been typed or deleted at the cursor since the server was asked.
struct Since<'a> {
    /// The text the server saw. In place of what was deleted it has spaces.
    text: Cow<'a, str>,
    asked_at: usize,
    cursor: usize,
}

impl<'a> Since<'a> {
    fn new(text: &'a str, cursor: usize, asked_at: usize) -> Self {
        let (asked_at, then) = if asked_at < cursor {
            let asked_at = text.floor_char_boundary(asked_at);
            let then = [&text[..asked_at], &text[cursor..]].concat();
            (asked_at, then.into())
        } else if asked_at > cursor {
            let asked_at = asked_at.min(cursor + MAX_DELETED);
            let deleted = " ".repeat(asked_at - cursor);
            let then = [&text[..cursor], &deleted, &text[cursor..]].concat();
            (asked_at, then.into())
        } else {
            (cursor, text.into())
        };
        Self {
            text: then,
            asked_at,
            cursor,
        }
    }

    /// Where a byte of the old text is now. At the old cursor, that is before what was typed.
    fn before(&self, at: usize) -> usize {
        if at > self.asked_at {
            at - self.asked_at + self.cursor
        } else {
            at.min(self.cursor)
        }
    }

    /// The same, but after what was typed.
    fn after(&self, at: usize) -> usize {
        if at == self.asked_at {
            self.cursor
        } else {
            self.before(at)
        }
    }
}

/// Like in VS Code, everything outside of ASCII counts, so that no word is cut at a
/// combining mark.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii() && !c.is_whitespace()
}

fn word_start(text: &str, cursor: usize) -> usize {
    text[..cursor].trim_end_matches(is_word).len()
}

fn word_end(text: &str, cursor: usize) -> usize {
    text.len() - text[cursor..].trim_start_matches(is_word).len()
}

#[cfg(test)]
mod tests;
