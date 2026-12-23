//! Is this line a likhai command, or just a line that starts with `#`?
//!
//! A command stands alone on its line: only spaces or tabs before the `#`, the
//! name right after it, then a space or the end of the line. There are two
//! ways to write one:
//!
//! - `#fix handle an empty list` is the short form. The menu opens from the
//!   first letter. It only works in the languages in [`takes_short_form`],
//!   where a line can't normally start with `#` and a letter.
//! - `#fix! handle an empty list` works in every language, and is the only form
//!   everywhere else. Nothing opens before the `!`.
//!
//! The `!` is there because the text alone can't settle it. In Python
//! `#explain` may be a command or the start of the comment `#explain why`, and
//! in CSS `#fix` is the start of `#fix {`. Waiting for the whole name, or for a
//! space after it, would still open on those and make Enter run them. No
//! language has a use for a name with `!` stuck to its end, and a person hardly
//! ever starts a comment that way. A language nobody listed gets the strict
//! form, so a new one is quiet until someone decides otherwise.
//!
//! One gap is left: inside Rust's `quote!`, a line may start with `#name`.
//! Being strict for all of Rust because of that would cost more than it saves.

use std::ops::Range;

/// What the syntax tree says about the start of the `#`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Code,
    /// In a comment, or the `#` starts one.
    Comment,
    String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Name {
    Explain,
    Fix,
    Model,
}

impl Name {
    pub const ALL: [Self; 3] = [Self::Explain, Self::Fix, Self::Model];

    /// The name without its `#`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Explain => "explain",
            Self::Fix => "fix",
            Self::Model => "model",
        }
    }
}

/// What the menu shows while a command is being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Typed {
    /// Never empty. Just one once the name is complete.
    pub matches: Vec<Name>,
    /// The bytes from the `#` to the end of the name, for the menu to replace.
    pub range: Range<usize>,
}

/// A complete command, with the rest of its line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Explain(String),
    Fix(String),
    /// Without a name it asks which model to use.
    Model(Option<String>),
}

/// What the menu should show with the cursor at this byte of the line.
pub fn command_at(line: &str, cursor: usize, language: &str, in_code: Place) -> Option<Typed> {
    let (typed, _) = read(line, language, in_code)?;
    let inside = cursor > typed.range.start && line.is_char_boundary(cursor);
    inside.then_some(typed)
}

/// What Enter runs on this line. `None` means Enter is just a new line.
pub fn run(line: &str, language: &str, place: Place) -> Option<Command> {
    let (typed, words) = read(line, language, place)?;
    let written = line[typed.range].trim_matches(['#', '!']);
    let name = typed.matches.into_iter().find(|n| n.word() == written)?;
    let words = words.trim().to_owned();
    Some(match name {
        Name::Explain => Command::Explain(words),
        Name::Fix => Command::Fix(words),
        Name::Model => Command::Model((!words.is_empty()).then_some(words)),
    })
}

/// The command on this line, finished or not, and what follows its name.
fn read<'a>(line: &'a str, language: &str, place: Place) -> Option<(Typed, &'a str)> {
    match place {
        Place::Code => {}
        Place::Comment if hash_starts_comment(language) => {}
        Place::Comment | Place::String => return None,
    }
    let line = line.trim_end_matches(['\r', '\n']);
    let start = line.len() - line.trim_start_matches([' ', '\t']).len();
    let after = line[start..].strip_prefix('#')?;
    let end = after.find(char::is_whitespace).unwrap_or(after.len());
    let (word, words) = after.split_at(end);
    let range = start..start + 1 + end;

    let marked = word.strip_suffix('!');
    if marked.is_none() && !takes_short_form(language) {
        return None;
    }
    let name = marked.unwrap_or(word);
    let unfinished = marked.is_none() && words.is_empty() && !name.is_empty();
    let matches: Vec<_> = Name::ALL
        .into_iter()
        .filter(|n| n.word() == name || unfinished && n.word().starts_with(name))
        .collect();
    (!matches.is_empty()).then_some((Typed { matches, range }, words))
}

/// JavaScript isn't here because of its private fields (`#model = null`), nor
/// is HTML, whose style blocks hold CSS.
fn takes_short_form(language: &str) -> bool {
    matches!(language, "rust" | "go" | "java" | "json" | "zig")
}

/// Whether the tree calls every `#` line a comment, so that being in one says
/// nothing. "text" is any file likhai has no grammar for.
fn hash_starts_comment(language: &str) -> bool {
    matches!(
        language,
        "python" | "bash" | "yaml" | "toml" | "make" | "text"
    )
}
