//! Tells the editor whether a place in the code is inside a string or a
//! comment, which decides if a quote or bracket gets its other half.
//!
//! The kit's own answer parses the whole file again for every bracket, quote
//! and Enter, for up to 5 ms. This one keeps its last tree and only tells the
//! parser what changed since.

use std::cell::RefCell;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use gpui_kit::base::input::language_config::LanguageConfig;
use gpui_kit::component::highlighter::LanguageRegistry;
use gpui_kit::component::input::{
    AutoClosingPair, BracketPair, IndentationRules, LanguageProvider, Rope, RopeExt as _,
    SyntaxContext, SyntaxContextProvider, set_language_provider,
};
use gpui_kit::{App, SharedString};
use regex::Regex;
use tree_sitter::{InputEdit, ParseOptions, ParseState, Parser, Point, Tree};

/// The most a key may wait for the parser.
const BUDGET: Duration = Duration::from_millis(1);
/// Larger files aren't parsed for this at all.
const MAX_BYTES: usize = 1024 * 1024;

/// Replaces the kit's language service. Call after `gpui_kit::init`.
pub fn install(cx: &mut App) {
    set_language_provider(Rc::new(Languages::new()), cx);
}

struct Languages {
    text: Rc<LanguageConfig>,
    json: Rc<LanguageConfig>,
    python: Rc<LanguageConfig>,
    other: Rc<LanguageConfig>,
}

impl Languages {
    fn new() -> Self {
        let quiet = [SyntaxContext::String, SyntaxContext::Comment];
        let json = LanguageConfig::default()
            .brackets([BracketPair::new("{", "}"), BracketPair::new("[", "]")])
            .auto_closing_pairs(
                [("{", "}"), ("[", "]"), ("\"", "\"")]
                    .map(|(open, close)| AutoClosingPair::new(open, close).not_in(quiet)),
            );
        let mut python = LanguageConfig::default();
        if let (Ok(open), Ok(close)) = (Regex::new(r"[\{\(\[:]\s*$"), Regex::new(r"^\s*[\}\)\]]")) {
            python = python.indentation_rules(IndentationRules::new(open, close));
        }
        Self {
            text: Rc::new(
                LanguageConfig::default()
                    .brackets([])
                    .auto_closing_pairs([]),
            ),
            json: Rc::new(json),
            python: Rc::new(python),
            other: Rc::default(),
        }
    }
}

impl LanguageProvider for Languages {
    fn language_name(&self, name: &str) -> SharedString {
        LanguageRegistry::singleton()
            .language(name)
            .map_or_else(|| name.to_lowercase().into(), |config| config.name)
    }

    fn config(&self, name: &str) -> Rc<LanguageConfig> {
        match name {
            "text" | "" => &self.text,
            "json" => &self.json,
            "python" => &self.python,
            _ => &self.other,
        }
        .clone()
    }

    fn syntax_context_provider(&self, name: &str) -> Option<Rc<dyn SyntaxContextProvider>> {
        let language = LanguageRegistry::singleton().language(name)?.language?;
        Some(Rc::new(Syntax::new(language)?))
    }
}

struct Parsed {
    text: Rope,
    tree: Tree,
}

struct State {
    parser: Parser,
    parsed: Option<Parsed>,
    /// The first parse of a file, which runs beside the window.
    first: Option<Receiver<Parsed>>,
}

struct Syntax {
    language: tree_sitter::Language,
    state: RefCell<State>,
}

impl Syntax {
    fn new(language: tree_sitter::Language) -> Option<Self> {
        let mut parser = Parser::new();
        parser.set_language(&language).ok()?;
        Some(Self {
            language,
            state: RefCell::new(State {
                parser,
                parsed: None,
                first: None,
            }),
        })
    }

    fn start(&self, text: &Rope) -> Option<Receiver<Parsed>> {
        let (sender, receiver) = channel();
        let (language, text) = (self.language.clone(), text.clone());
        std::thread::Builder::new()
            .name("syntax".into())
            .spawn(move || {
                let mut parser = Parser::new();
                if parser.set_language(&language).is_err() {
                    return;
                }
                if let Some(tree) = parse(&mut parser, &text, None, None) {
                    // Nobody is listening when the file was closed meanwhile.
                    let _ = sender.send(Parsed { text, tree });
                }
            })
            .ok()?;
        Some(receiver)
    }
}

impl SyntaxContextProvider for Syntax {
    fn context_at(&self, text: &Rope, offset: usize) -> SyntaxContext {
        if text.len() > MAX_BYTES {
            return SyntaxContext::Code;
        }
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        if state.parsed.is_none() {
            match &state.first {
                None => state.first = self.start(text),
                Some(first) => state.parsed = first.try_recv().ok(),
            }
        }
        let Some(parsed) = &mut state.parsed else {
            return SyntaxContext::Code;
        };
        state.first = None;
        if parsed.text != *text {
            parsed.tree.edit(&difference(&parsed.text, text));
            // Out of time, the old tree still answers: it was moved along with
            // the change, so only what's inside the change can be wrong.
            match parse(&mut state.parser, text, Some(&parsed.tree), Some(BUDGET)) {
                Some(tree) => parsed.tree = tree,
                None => state.parser.reset(),
            }
            parsed.text = text.clone();
        }
        context(&parsed.tree, text, offset.min(text.len()))
    }
}

/// The tree of a whole text, unless there is no grammar for it or it takes
/// longer than `budget`.
pub(crate) fn tree(language: &str, text: &Rope, budget: Duration) -> Option<Tree> {
    if text.len() > MAX_BYTES {
        return None;
    }
    let grammar = LanguageRegistry::singleton().language(language)?.language?;
    let mut parser = Parser::new();
    parser.set_language(&grammar).ok()?;
    parse(&mut parser, text, None, Some(budget))
}

fn parse(
    parser: &mut Parser,
    text: &Rope,
    old: Option<&Tree>,
    budget: Option<Duration>,
) -> Option<Tree> {
    let begun = Instant::now();
    let mut progress = |_: &ParseState| match budget {
        Some(budget) if begun.elapsed() > budget => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    };
    parser.parse_with_options(
        &mut |offset, _| {
            if offset >= text.len() {
                return &[][..];
            }
            let (chunk, start) = text.chunk(offset);
            &chunk.as_bytes()[offset - start..]
        },
        old,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    )
}

/// The one stretch that differs, as an edit.
pub(crate) fn difference(old: &Rope, new: &Rope) -> InputEdit {
    let start = same_start(old, new);
    let end = same_end(old, new, old.len().min(new.len()) - start);
    let point = |rope: &Rope, offset: usize| {
        let point = rope.offset_to_point(offset);
        Point::new(point.row, point.column)
    };
    let (old_end, new_end) = (old.len() - end, new.len() - end);
    InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position: point(new, start),
        old_end_position: point(old, old_end),
        new_end_position: point(new, new_end),
    }
}

/// How many bytes at the start are the same, on a character's edge.
fn same_start(old: &Rope, new: &Rope) -> usize {
    let limit = old.len().min(new.len());
    let mut at = 0;
    while at < limit {
        let ((a, a_start), (b, b_start)) = (old.chunk(at), new.chunk(at));
        let (a, b) = (&a.as_bytes()[at - a_start..], &b.as_bytes()[at - b_start..]);
        let length = a.len().min(b.len());
        // Ropes made from one another share most chunks.
        if std::ptr::eq(a.as_ptr(), b.as_ptr()) || a[..length] == b[..length] {
            at += length;
            continue;
        }
        at += a.iter().zip(b).take_while(|(a, b)| a == b).count();
        break;
    }
    while !(old.is_char_boundary(at) && new.is_char_boundary(at)) {
        at -= 1;
    }
    at
}

/// How many bytes at the end are the same, at most `limit`.
fn same_end(old: &Rope, new: &Rope, limit: usize) -> usize {
    let mut same = 0;
    while same < limit {
        let (a_end, b_end) = (old.len() - same, new.len() - same);
        let ((a, a_start), (b, b_start)) = (old.chunk(a_end - 1), new.chunk(b_end - 1));
        let (a, b) = (
            &a.as_bytes()[..a_end - a_start],
            &b.as_bytes()[..b_end - b_start],
        );
        let length = a.len().min(b.len()).min(limit - same);
        if a[a.len() - length..] == b[b.len() - length..] {
            same += length;
            continue;
        }
        same += a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        break;
    }
    while !(old.is_char_boundary(old.len() - same) && new.is_char_boundary(new.len() - same)) {
        same -= 1;
    }
    same
}

pub(crate) fn context(tree: &Tree, text: &Rope, offset: usize) -> SyntaxContext {
    let root = tree.root_node();
    let mut node = root.descendant_for_byte_range(offset, offset);
    while let Some(n) = node {
        if n.is_named()
            && let Some(found) = kind(n.kind())
        {
            // Right before the opening quote or slash is still outside. The
            // closing quote and the text are nodes of their own in some
            // languages, and what they're part of starts earlier.
            let before = found != SyntaxContext::Code && offset == n.start_byte();
            // Rust's doc comments end after the line break.
            let after = found == SyntaxContext::Comment
                && offset == n.end_byte()
                && at_line_start(text, offset)
                && line_comment(text, n.start_byte());
            if !before && !after {
                return found;
            }
        }
        node = n.parent();
    }
    // At the end of a line comment the tree gives what's around it, but typing
    // there still adds to the comment.
    if offset > 0
        && !at_line_start(text, offset)
        && let Some(before) = root.named_descendant_for_byte_range(offset - 1, offset - 1)
        && kind(before.kind()) == Some(SyntaxContext::Comment)
        && before.end_byte() == offset
        && line_comment(text, before.start_byte())
    {
        return SyntaxContext::Comment;
    }
    SyntaxContext::Code
}

fn at_line_start(text: &Rope, offset: usize) -> bool {
    offset == 0 || matches!(text.byte(offset - 1), b'\n' | b'\r')
}

fn kind(name: &str) -> Option<SyntaxContext> {
    match name {
        "interpolation" | "template_substitution" => Some(SyntaxContext::Code),
        _ if name.contains("comment") => Some(SyntaxContext::Comment),
        _ if name.contains("string") => Some(SyntaxContext::String),
        _ => None,
    }
}

fn line_comment(text: &Rope, start: usize) -> bool {
    match text.get_byte(start) {
        Some(b'#') => true,
        Some(b'/') => text.get_byte(start + 1) == Some(b'/'),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rust() -> Syntax {
        let language = LanguageRegistry::singleton().language("rust").unwrap();
        Syntax::new(language.language.unwrap()).unwrap()
    }

    /// Asks until the first parse is in.
    fn ready(syntax: &Syntax, text: &Rope) {
        let begun = Instant::now();
        while syntax.state.borrow().parsed.is_none() {
            syntax.context_at(text, 0);
            assert!(begun.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn at(syntax: &Syntax, text: &str) -> SyntaxContext {
        let offset = text.find('|').unwrap();
        syntax.context_at(&Rope::from(text.replace('|', "")), offset)
    }

    #[test]
    fn strings_and_comments_are_told_from_code() {
        let syntax = rust();
        ready(&syntax, &Rope::from("fn a() {}"));
        for (text, expected) in [
            ("fn a() { | }", SyntaxContext::Code),
            ("fn a() { let b = \"x|y\"; }", SyntaxContext::String),
            ("fn a() { let b = |\"xy\"; }", SyntaxContext::Code),
            ("// a note|\nfn a() {}", SyntaxContext::Comment),
            ("/* a */| fn a() {}", SyntaxContext::Code),
            ("fn a() {} // é|", SyntaxContext::Comment),
            ("/// a\n|\nfn a() {}", SyntaxContext::Code),
            ("/// a\n|/// b\nfn a() {}", SyntaxContext::Code),
            ("/// a|\nfn a() {}", SyntaxContext::Comment),
            ("fn a() { let b = \"|xy\"; }", SyntaxContext::String),
            ("fn a() { let b = \"xy|\"; }", SyntaxContext::String),
        ] {
            assert_eq!(at(&syntax, text), expected, "{text}");
        }
    }

    #[test]
    fn the_difference_is_the_changed_stretch() {
        for (old, new, expected) in [
            ("abc", "abXc", (2, 2, 3)),
            ("abc", "ac", (1, 2, 1)),
            ("", "x", (0, 0, 1)),
            ("aaa", "aaaa", (3, 3, 4)),
            // Two characters that share their first byte.
            ("xéy", "xèy", (1, 3, 3)),
            ("same", "same", (4, 4, 4)),
        ] {
            let edit = difference(&Rope::from(old), &Rope::from(new));
            assert_eq!(
                (edit.start_byte, edit.old_end_byte, edit.new_end_byte),
                expected,
                "{old} -> {new}"
            );
        }
    }

    #[test]
    fn a_large_file_answers_within_a_few_milliseconds_after_an_edit() {
        let mut text = Rope::from(
            "fn a() { let b = \"text\"; } // note\n"
                .repeat(8_000)
                .as_str(),
        );
        let syntax = rust();
        ready(&syntax, &text);
        let middle = text.line_start_offset(4_000);
        text.insert(middle, "let c = \"(\n");
        let begun = Instant::now();
        syntax.context_at(&text, middle + 3);
        assert!(
            begun.elapsed() < Duration::from_millis(50),
            "{:?}",
            begun.elapsed()
        );
    }
}
