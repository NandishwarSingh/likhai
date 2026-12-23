//! What a # command on a line of its own is about: the piece of code right
//! under it, or else the one around it.

use std::ops::Range;
use std::time::Duration;

use gpui_kit::component::input::{Rope, RopeExt as _, SyntaxContext};
use likhai_commands::parse::Place;
use tree_sitter::{Node, Tree};

use crate::syntax;

/// Rows of the text, without the command's own line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub place: Place,
    /// Nothing when there is no code at all.
    pub rows: Option<Range<usize>>,
}

/// Nodes that only hold others in a row. The first one inside starts where they
/// do, and is what's meant.
const HOLDERS: [&str; 11] = [
    "block",
    "statement_list",
    "block_mapping",
    "block_sequence",
    "block_node",
    "document",
    "stream",
    "program",
    "module",
    "source_file",
    "declaration_list",
];

/// `text` is what's left without the command, which was above `row` and went
/// in by `indent` letters.
pub fn find(text: &Rope, language: &str, row: usize, indent: usize, budget: Duration) -> Scope {
    let tree = syntax::tree(language, text, budget);
    let start = text.line_start_offset(row.min(last_row(text)));
    let place = match tree.as_ref().map(|tree| syntax::context(tree, text, start)) {
        Some(SyntaxContext::Comment) => Place::Comment,
        Some(SyntaxContext::String) => Place::String,
        _ => Place::Code,
    };
    let rows = match &tree {
        Some(tree) => below(tree, text, row, indent).or_else(|| around(tree, text, row, indent)),
        None => paragraph(text, row),
    };
    Scope {
        place,
        rows: rows.or_else(|| whole(text)),
    }
}

fn last_row(text: &Rope) -> usize {
    text.offset_to_point(text.len()).row
}

fn line(text: &Rope, row: usize) -> String {
    let line = text.line_start_offset(row)..text.line_end_offset(row);
    text.slice(line).to_string()
}

fn is_blank(text: &Rope, row: usize) -> bool {
    let line = text.line_start_offset(row)..text.line_end_offset(row);
    text.slice(line).chars().all(char::is_whitespace)
}

/// How far the first letter of a line is in.
fn indent_of(text: &Rope, row: usize) -> usize {
    let line = line(text, row);
    line.len() - line.trim_start().len()
}

/// Whether there is nothing but empty lines from one row up to another.
pub fn only_blank(text: &Rope, rows: Range<usize>) -> bool {
    rows.into_iter().all(|row| is_blank(text, row))
}

fn whole(text: &Rope) -> Option<Range<usize>> {
    let rows = 0..last_row(text) + 1;
    let first = rows.clone().find(|row| !is_blank(text, *row))?;
    let last = rows.rev().find(|row| !is_blank(text, *row))?;
    Some(first..last + 1)
}

/// The smallest node at the first letter of a row.
fn leaf<'a>(tree: &'a Tree, text: &Rope, row: usize) -> Option<Node<'a>> {
    let start = text.line_start_offset(row) + indent_of(text, row);
    let letter = text.char_at(start)?.len_utf8();
    let root = tree.root_node();
    root.descendant_for_byte_range(start, start + letter)
}

fn closes(node: Node<'_>) -> bool {
    !node.is_named() && matches!(node.kind(), "}" | ")" | "]" | "</" | "end" | "fi" | "done")
}

fn below(tree: &Tree, text: &Rope, row: usize, indent: usize) -> Option<Range<usize>> {
    let first = (row..=last_row(text)).find(|row| !is_blank(text, *row))?;
    let mut node = leaf(tree, text, first)?;
    // Further out than the command: that belongs to something else.
    if closes(node) || indent_of(text, first) < indent {
        return None;
    }
    while let Some(parent) = node.parent()
        && parent.start_byte() == node.start_byte()
        && parent.parent().is_some()
        && !HOLDERS.contains(&parent.kind())
    {
        node = parent;
    }
    // Notes and attributes belong to what they're written over.
    let (mut start, mut end) = (node, node);
    while is_note(start.kind())
        && let Some(before) = start.prev_named_sibling()
        && is_note(before.kind())
        && last_of(before) + 1 == start.start_position().row
        && before.start_position().column == start.start_position().column
    {
        start = before;
    }
    while is_note(end.kind())
        && let Some(next) = after(end)
    {
        end = next;
    }
    let start = start.start_position().row.min(first);
    Some(start..last_of(end).max(first) + 1)
}

/// The next node, also when code that's broken above it holds this one.
fn after(node: Node<'_>) -> Option<Node<'_>> {
    node.next_named_sibling().or_else(|| {
        let broken = node.parent().filter(Node::is_error)?;
        broken.next_named_sibling()
    })
}

fn is_note(kind: &str) -> bool {
    kind.contains("comment") || kind.contains("attribute_item") || kind == "decorator"
}

/// The last row a node has letters in.
fn last_of(node: Node<'_>) -> usize {
    let end = node.end_position();
    if end.column == 0 && end.row > node.start_position().row {
        end.row - 1
    } else {
        end.row
    }
}

/// What the command is inside of.
fn around(tree: &Tree, text: &Rope, row: usize, indent: usize) -> Option<Range<usize>> {
    let before = (0..row.min(last_row(text) + 1)).rev();
    let near = before.into_iter().find(|row| !is_blank(text, *row))?;
    let mut node = leaf(tree, text, near)?;
    let out = |node: Node<'_>| indent_of(text, node.start_position().row);
    let here = text.line_start_offset(row);
    // In Python only the indentation says that the command is still inside.
    while node.end_byte() <= here && out(node) >= indent {
        node = node.parent()?;
    }
    // A block that opens in the last line of what it belongs to.
    while let Some(parent) = node.parent()
        && parent.parent().is_some()
        && parent.end_byte() == node.end_byte()
        && out(parent) == out(node)
        && !HOLDERS.contains(&parent.kind())
    {
        node = parent;
    }
    node.parent()?;
    let start = node.start_position().row;
    Some(start..last_of(node) + 1)
}

/// Without a grammar: the lines up to the next empty one.
fn paragraph(text: &Rope, row: usize) -> Option<Range<usize>> {
    let end = last_row(text) + 1;
    let first = (row..end).find(|row| !is_blank(text, *row))?;
    let last = (first..end).find(|row| is_blank(text, *row));
    Some(first..last.unwrap_or(end))
}

#[cfg(test)]
mod tests {
    use super::{Duration, Place, Rope, Scope, find, only_blank};

    /// `|` is the line where the command was, indented the way it was.
    fn scope(language: &str, text: &str) -> (Scope, String) {
        let row = text.lines().position(|line| line.trim() == "|").unwrap();
        let indent = text.lines().nth(row).unwrap().len() - 1;
        let lines: Vec<_> = text.lines().filter(|line| line.trim() != "|").collect();
        let rope = Rope::from(lines.join("\n") + "\n");
        let scope = find(&rope, language, row, indent, Duration::from_secs(5));
        let about = scope.rows.clone().map(|rows| lines[rows].join("\n"));
        (scope, about.unwrap_or_default())
    }

    fn about(language: &str, text: &str) -> String {
        scope(language, text).1
    }

    #[test]
    fn takes_the_piece_right_under_it() {
        let rust = "|\n#[test]\n/// Adds.\nfn a(\n    x: i32,\n) -> i32 {\n    x\n}\n\nfn b() {}\n";
        assert_eq!(
            about("rust", rust),
            "#[test]\n/// Adds.\nfn a(\n    x: i32,\n) -> i32 {\n    x\n}"
        );
        let inside =
            "fn a() {\n    let x = 1;\n    |\n\n    if x > 0 {\n        b();\n    }\n    c();\n}\n";
        assert_eq!(about("rust", inside), "    if x > 0 {\n        b();\n    }");
        let python = "class A:\n    |\n    @cached\n    def a(self):\n        return 1\n\n    def b(self):\n        pass\n";
        assert_eq!(
            about("python", python),
            "    @cached\n    def a(self):\n        return 1"
        );
        let tsx = "|\nexport function A() {\n  return <b>hi</b>;\n}\nexport const b = 1;\n";
        assert_eq!(
            about("tsx", tsx),
            "export function A() {\n  return <b>hi</b>;\n}"
        );
        let css = "a { color: red; }\n|\n#menu {\n  top: 0;\n}\n";
        assert_eq!(about("css", css), "#menu {\n  top: 0;\n}");
        let java = "class A {\n    |\n    @Override\n    int a() {\n        return 1;\n    }\n    int b;\n}\n";
        assert_eq!(
            about("java", java),
            "    @Override\n    int a() {\n        return 1;\n    }"
        );
        let yaml = "a:\n  b: 1\n|\nc:\n  d: 2\ne: 3\n";
        assert_eq!(about("yaml", yaml), "c:\n  d: 2");
    }

    #[test]
    fn a_doc_comment_goes_with_its_function() {
        let whole = "/// One.\n///\n/// Two.\npub fn a() {\n    b();\n}";
        for command in 0..3 {
            let mut lines: Vec<_> = whole.lines().collect();
            lines.insert(command, "|");
            let text = format!("fn z() {{}}\n\n{}\n\nfn c() {{}}\n", lines.join("\n"));
            let (scope, about) = scope("rust", &text);
            assert_eq!((scope.place, about.as_str()), (Place::Code, whole));
        }
        // Something that can't be read above it is no reason to stop early.
        let broken = format!("/// Zero.\n#explain what is it\n|\n{whole}\n");
        assert_eq!(about("rust", &broken), whole);
        // A comment at the end of a line of code isn't part of the next ones.
        let end = "let a = 1; // one\n|\n// two\nlet b = 2;\n";
        assert_eq!(about("rust", end), "// two\nlet b = 2;");
    }

    #[test]
    fn takes_what_is_around_it_when_nothing_is_under_it() {
        let rust = "fn z() {}\nfn a(\n    x: i32,\n) {\n    b();\n    |\n}\nfn c() {}\n";
        assert_eq!(about("rust", rust), "fn a(\n    x: i32,\n) {\n    b();\n}");
        let python = "def a():\n    if x:\n        b()\n    |\n\ndef c():\n    pass\n";
        assert_eq!(about("python", python), "def a():\n    if x:\n        b()");
        let html = "<div>\n  <p>a</p>\n  |\n</div>\n";
        assert_eq!(about("html", html), "<div>\n  <p>a</p>\n</div>");
        // At the end of a file it's about all of it.
        assert_eq!(
            about("rust", "\nfn a() {}\nfn b() {}\n|\n"),
            "fn a() {}\nfn b() {}"
        );
        assert_eq!(about("rust", "|\n").len(), 0);
    }

    #[test]
    fn text_without_a_grammar_goes_by_its_empty_lines() {
        assert_eq!(about("text", "a\n|\n\nb\nc\n\nd\n"), "b\nc");
    }

    #[test]
    fn knows_comments_and_strings() {
        let place = |language, text| scope(language, text).0.place;
        assert_eq!(place("rust", "/*\n|\n*/\nfn a() {}\n"), Place::Comment);
        assert_eq!(place("rust", "let a = \"\n|\n\";\n"), Place::String);
        assert_eq!(place("python", "a = '''\n|\n'''\n"), Place::String);
        assert_eq!(place("python", "a = 1\n|\nb = 2\n"), Place::Code);
        assert_eq!(place("rust", "// a\n|\nfn a() {}\n"), Place::Code);
    }

    #[test]
    fn broken_code_and_odd_rows_are_no_trouble() {
        for text in ["", "\n\n", "fn a( {", "}}}\n", "é\n"] {
            for row in 0..4 {
                for indent in [0, 4] {
                    let rope = Rope::from(text);
                    find(&rope, "rust", row, indent, Duration::from_secs(5));
                }
            }
        }
        let rope = Rope::from("a\n\n  \nb");
        assert!(only_blank(&rope, 1..3));
        assert!(!only_blank(&rope, 1..4));
    }
}
