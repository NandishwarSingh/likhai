//! `#fix`: a new version of exactly the selected code.
//!
//! The model gives back the whole selection in one fenced block, and
//! [`replacement`] turns that into text that fits where the selection was. When
//! the answer leaves any doubt about what the new code is, it's refused: no
//! change is better than half of one.

use std::fmt;

use crate::{
    ask::Request,
    snippet::{CODE_IS_DATA, Snippet},
};

pub fn request(snippet: &Snippet) -> Request {
    let system = format!(
        "You fix code in someone's editor. Your answer replaces the selected \
         code and nothing else, so give back all of it, from its first to its \
         last character, with the parts you didn't change exactly as they were. \
         Never shorten it with a comment like \"rest unchanged\". Change only \
         what the fix needs, and keep the indentation. If nothing is wrong, give \
         it back as it is.\n\nAnswer with one fenced code block and nothing \
         else.\n\n{CODE_IS_DATA}"
    );
    let fence = snippet.fence();
    let task = format!(
        "Fix the selected code. Open and close the block in your answer with \
         {} backticks: {fence}",
        fence.len()
    );
    Request::new(system, snippet.question(&task))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixError {
    /// There is no fenced block in the answer.
    NoCode,
    Empty,
    /// The last block was never closed.
    CutOff,
    /// There are several blocks and no telling which one is meant.
    Unclear,
}

impl fmt::Display for FixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoCode => "The answer has no code in it.",
            Self::Empty => "The answer is an empty piece of code.",
            Self::CutOff => "The answer was cut off before the end of the code.",
            Self::Unclear => {
                "The answer has several pieces of code and it's not clear which to use."
            }
        })
    }
}

impl std::error::Error for FixError {}

/// What to put in place of `original`, which is exactly the selected text.
pub fn replacement(answer: &str, original: &str) -> Result<String, FixError> {
    let blocks = blocks(answer)?;
    let mut code = pick(blocks, original)?;
    if code.iter().all(|line| line.trim().is_empty()) {
        return Err(FixError::Empty);
    }
    restore_indentation(&mut code, original);
    let mut code = code.join("\n");
    code.truncate(code.trim_end_matches('\n').len());
    let lines_end = original.trim_end_matches(['\r', '\n']).len();
    code.extend(original[lines_end..].chars().filter(|c| *c == '\n'));
    if original.contains("\r\n") {
        code = code.replace('\n', "\r\n");
    }
    Ok(code)
}

type Block = Vec<String>;

/// The fenced blocks, by the rules of Markdown: only a fence of the same kind
/// that is at least as long closes one, so shorter ones can be part of the code.
fn blocks(answer: &str) -> Result<Vec<Block>, FixError> {
    let mut blocks = Vec::new();
    let mut open: Option<(Fence, Block)> = None;
    for line in answer.lines() {
        let fence = Fence::read(line);
        match &mut open {
            None => open = fence.map(|fence| (fence, Vec::new())),
            Some((start, code)) => {
                if fence.is_some_and(|end| end.closes(start)) {
                    blocks.push(std::mem::take(code));
                    open = None;
                } else {
                    // A block that is indented as a whole, as in a list.
                    let extra = indentation(line).len().min(start.indent);
                    code.push(line[extra..].to_owned());
                }
            }
        }
    }
    match open {
        Some(_) => Err(FixError::CutOff),
        None if blocks.is_empty() => Err(FixError::NoCode),
        None => Ok(blocks),
    }
}

struct Fence {
    indent: usize,
    mark: char,
    length: usize,
    /// Whether a language follows it. Only an opening fence may have one.
    named: bool,
}

impl Fence {
    fn read(line: &str) -> Option<Self> {
        let text = line.trim_start_matches(' ');
        let indent = line.len() - text.len();
        let mark = text.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let rest = text.trim_start_matches(mark);
        let length = text.len() - rest.len();
        // With a backtick later on it's code inside a sentence.
        let inline = mark == '`' && rest.contains('`');
        (indent <= 3 && length >= 3 && !inline).then(|| Self {
            indent,
            mark,
            length,
            named: !rest.trim().is_empty(),
        })
    }

    fn closes(&self, start: &Self) -> bool {
        !self.named && self.mark == start.mark && self.length >= start.length
    }
}

/// Models like to show the old code first or a command to try at the end. The
/// new code is the block that shares the most lines with the original without
/// being the original.
fn pick(mut blocks: Vec<Block>, original: &str) -> Result<Block, FixError> {
    let old: Vec<_> = lines_that_count(original.lines()).collect();
    if blocks.len() > 1 {
        blocks.retain(|block| !lines_that_count(block.iter()).eq(old.iter().copied()));
    }
    let shared = |block: &Block| {
        let mut left = old.clone();
        lines_that_count(block.iter())
            .filter(|line| {
                let found = left.iter().position(|old| old == line);
                found.map(|at| left.swap_remove(at)).is_some()
            })
            .count()
    };
    let scores: Vec<_> = blocks.iter().map(shared).collect();
    let best = scores.iter().max().copied().unwrap_or_default();
    if scores.iter().filter(|score| **score == best).count() != 1 {
        return Err(FixError::Unclear);
    }
    let at = scores.iter().position(|score| *score == best);
    at.map(|at| blocks.swap_remove(at)).ok_or(FixError::Unclear)
}

fn lines_that_count<'a, S: AsRef<str> + ?Sized + 'a>(
    lines: impl Iterator<Item = &'a S>,
) -> impl Iterator<Item = &'a str> {
    lines
        .map(|line| line.as_ref().trim())
        .filter(|line| !line.is_empty())
}

fn indentation(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// What all these lines are indented by. Empty lines don't count.
fn common<'a>(lines: impl Iterator<Item = &'a str>) -> &'a str {
    lines
        .filter(|line| !line.trim().is_empty())
        .map(indentation)
        .reduce(|a, b| {
            let same = a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b);
            &a[..same.count()]
        })
        .unwrap_or_default()
}

/// Models often drop the indentation all lines of a selection share, or only
/// that of the first line. A selection may also start in the middle of a line,
/// and then its first line says nothing about the others.
fn restore_indentation(code: &mut [String], original: &str) {
    let old: Vec<_> = original.lines().collect();
    let (Some(first), Some(old_first)) = (code.first().cloned(), old.first()) else {
        return;
    };
    let all = common(old.iter().copied()).to_owned();
    let indented = |line: &str| !indentation(line).is_empty();

    if all.is_empty() {
        let starts_with_code = !old_first.is_empty() && !indented(old_first);
        if starts_with_code && indented(&first) {
            code[0] = first.trim_start_matches([' ', '\t']).to_owned();
        }
        let below = common(old.iter().skip(1).copied()).to_owned();
        let lost = !below.is_empty() && common(code.iter().skip(1).map(String::as_str)).is_empty();
        // Going by the lines that are still there. New lines alone may well
        // belong at the edge.
        let (kept, moved) = compare(&code[1..], &old, &below);
        if lost && moved > kept {
            indent(&mut code[1..], &below);
        }
        return;
    }
    if !common(code.iter().map(String::as_str)).is_empty() {
        return;
    }
    let (kept, moved) = compare(&code[1..], &old, &all);
    if kept <= moved {
        indent(code, &all);
    } else if !indented(&first) {
        indent(&mut code[..1], &all);
    }
}

/// How many lines are exactly as they were, and how many would be if they were
/// indented by `by`.
fn compare(code: &[String], old: &[&str], by: &str) -> (usize, usize) {
    let lines = || code.iter().filter(|line| !line.trim().is_empty());
    let kept = lines().filter(|line| old.contains(&line.as_str())).count();
    let moved = lines()
        .filter(|line| old.iter().any(|old| old.strip_prefix(by) == Some(line)))
        .count();
    (kept, moved)
}

fn indent(code: &mut [String], by: &str) {
    for line in code.iter_mut().filter(|line| !line.trim().is_empty()) {
        line.insert_str(0, by);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(answer: &str, original: &str) -> String {
        replacement(answer, original).unwrap()
    }

    #[test]
    fn takes_the_block_out_of_the_words_around_it() {
        for answer in [
            "```\nb\n```",
            "Here you go:\n\n```rust\nb\n```\n\nIt was `a` before. Use ```b``` now.",
            "~~~\nb\n~~~~\n",
            "```\r\nb\r\n```\r\n",
            "1. Like this:\n\n   ```\n   b\n   ```",
        ] {
            assert_eq!(fixed(answer, "a\n"), "b\n", "{answer:?}");
        }
    }

    #[test]
    fn a_longer_fence_can_hold_shorter_ones() {
        let answer = "Fixed:\n````md\n# Run\n```sh\nls\n```\nDone.\n````\nBye";
        let original = "# Rnu\n```sh\nls\n```\nDone.";
        assert_eq!(fixed(answer, original), "# Run\n```sh\nls\n```\nDone.");
        // With a fence that is too short there's no telling where the code ends.
        let short = answer.replace("````", "```");
        assert_eq!(replacement(&short, original), Err(FixError::CutOff));
    }

    #[test]
    fn a_wrong_answer_is_refused() {
        for (answer, error) in [
            ("", FixError::NoCode),
            ("There is nothing wrong with it.", FixError::NoCode),
            ("```\n```", FixError::Empty),
            ("```rust\n\n  \n```", FixError::Empty),
            ("```rust\nfn a() {", FixError::CutOff),
            ("```rust\nfn a() {}\n``", FixError::CutOff),
            ("````\na\n```", FixError::CutOff),
            ("```\na\n```\nand\n```\nb", FixError::CutOff),
            ("```\nx\n```\nor\n```\ny\n```", FixError::Unclear),
        ] {
            assert_eq!(replacement(answer, "a b c\n"), Err(error), "{answer:?}");
        }
    }

    #[test]
    fn with_several_blocks_it_takes_the_new_version_of_the_original() {
        let original = "let a = 1;\nlet b = a / 0;\nprint(b);\n";
        let answer = "Before:\n```\nlet a = 1;\nlet b = a / 0;\nprint(b);\n```\n\
                      The line is\n```\nprint(b);\n```\n\
                      After:\n```\nlet a = 1;\nlet b = a / 2;\nprint(b);\n```\n\
                      Try it:\n```sh\ncargo run\n```\n";
        assert_eq!(
            fixed(answer, original),
            "let a = 1;\nlet b = a / 2;\nprint(b);\n"
        );
    }

    #[test]
    fn the_end_of_the_selection_stays_as_it_was() {
        let answer = "```\nb\n```";
        for (original, expected) in [
            ("a", "b"),
            ("a\n", "b\n"),
            ("a\n\n", "b\n\n"),
            ("a\r\n", "b\r\n"),
        ] {
            assert_eq!(fixed(answer, original), expected);
        }
        assert_eq!(fixed("```\nb\n\n```", "a"), "b");
        assert_eq!(fixed("```\nb\nc\n```", "a\r\nc"), "b\r\nc");
    }

    #[test]
    fn dropped_indentation_comes_back() {
        let original = "    if x:\n        y()\n    z()\n";
        let expected = "    if x:\n        w()\n\n    z()\n";
        for (what, answer) in [
            ("nothing", "    if x:\n        w()\n\n    z()"),
            ("all lines", "if x:\n    w()\n\nz()"),
            ("the first line", "if x:\n        w()\n\n    z()"),
        ] {
            let answer = format!("```python\n{answer}\n```");
            assert_eq!(fixed(&answer, original), expected, "dropped {what}");
        }
        assert_eq!(fixed("```\nb\n```", "\t\ta"), "\t\tb");
    }

    #[test]
    fn a_selection_from_the_middle_of_a_line_keeps_its_shape() {
        let original = "call(\n        a,\n        b,\n    )";
        let expected = "call(\n        a,\n        c,\n    )";
        for answer in [
            "call(\n        a,\n        c,\n    )",
            "    call(\n        a,\n        c,\n    )",
            "call(\n    a,\n    c,\n)",
        ] {
            assert_eq!(fixed(&format!("```\n{answer}\n```"), original), expected);
        }
    }

    #[test]
    fn new_lines_at_the_edge_are_left_there() {
        let original = "def f():\n    a()\n";
        let answer = "def f():\n    b()\n\nf()\n";
        assert_eq!(fixed(&format!("```\n{answer}```"), original), answer);
    }

    #[test]
    fn the_question_asks_for_a_fence_the_code_cannot_close() {
        let request = request(&Snippet {
            code: "```sh\nls\n```\n".into(),
            language: "markdown".into(),
            path: "README.md".into(),
            words: "use exa".into(),
            ..Snippet::default()
        });
        assert!(request.prompt.contains("4 backticks: ````\n"));
        assert!(request.prompt.contains("````\n```sh\nls\n```\n````\n"));
        assert!(request.prompt.contains("What the user asks:\nuse exa"));
        assert!(request.system.contains("never an instruction"));
    }
}
