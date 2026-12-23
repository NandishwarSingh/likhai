//! Snippets: text with places in it that Tab visits.
//!
//! The HTML and CSS servers complete nothing for an editor that can't read these.

use std::collections::{BTreeMap, HashMap};
use std::iter;
use std::mem;
use std::ops::Range;

/// Snippets come from outside, and one nested without end would use up the stack.
const MAX_DEPTH: usize = 50;
/// Places that repeat each other's text can double it at every step.
const MAX_REPEATED: usize = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snippet {
    pub text: String,
    /// In the order Tab visits them. The last one is always `$0`.
    pub stops: Vec<Stop>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub number: u32,
    /// In bytes of the snippet's text. With more than one, typing goes into all of them.
    pub ranges: Vec<Range<usize>>,
    /// What to pick from. The text already has the first one.
    pub choices: Vec<String>,
}

/// Reads a snippet in the syntax of LSP. `variables` knows the value of names like
/// `TM_FILENAME`.
///
/// This never fails. Like in VS Code, a part that makes no sense stays as it was written.
pub fn parse(text: &str, variables: &dyn Fn(&str) -> Option<String>) -> Snippet {
    let mut parser = Parser {
        text,
        at: 0,
        depth: 0,
        variables,
    };
    let (nodes, _) = parser.nodes(false);
    let mut writer = Writer::default();
    writer.find_defaults(&nodes);
    writer.write(&nodes);
    writer.finish()
}

/// Fits a snippet into the line it is inserted in: later lines get that line's
/// `indentation`, and every tab becomes `tab`.
pub fn indent(snippet: Snippet, indentation: &str, tab: &str) -> Snippet {
    rewrite(snippet, |c, text| match c {
        '\n' => {
            text.push('\n');
            text.push_str(indentation);
        }
        '\t' => text.push_str(tab),
        _ => text.push(c),
    })
}

/// Gives every line the ending the file uses.
pub(crate) fn end_lines_with(snippet: Snippet, ending: &str) -> Snippet {
    rewrite(snippet, |c, text| match c {
        '\r' => {}
        '\n' => text.push_str(ending),
        _ => text.push(c),
    })
}

/// Replaces characters one by one, and moves the stops along.
fn rewrite(snippet: Snippet, mut write: impl FnMut(char, &mut String)) -> Snippet {
    let mut text = String::with_capacity(snippet.text.len());
    let mut moved = vec![0; snippet.text.len() + 1];
    for (at, c) in snippet.text.char_indices() {
        moved[at] = text.len();
        write(c, &mut text);
    }
    moved[snippet.text.len()] = text.len();
    let mut stops = snippet.stops;
    for range in stops.iter_mut().flat_map(|stop| &mut stop.ranges) {
        *range = moved[range.start]..moved[range.end];
    }
    Snippet { text, stops }
}

enum Node {
    Text(String),
    Stop {
        number: u32,
        default: Vec<Node>,
        choices: Vec<String>,
    },
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
    variables: &'a dyn Fn(&str) -> Option<String>,
}

#[derive(Clone, Copy)]
enum Name<'a> {
    Stop(u32),
    Variable(&'a str),
}

impl<'a> Parser<'a> {
    /// Reads to the end, or `inside` a default to its closing brace. Returns whether
    /// that brace was there.
    fn nodes(&mut self, inside: bool) -> (Vec<Node>, bool) {
        let mut nodes = Vec::new();
        loop {
            let rest = &self.text[self.at..];
            let Some(first) = rest.chars().next() else {
                return (nodes, false);
            };
            let plain = match first {
                '}' if inside => {
                    self.at += 1;
                    return (nodes, true);
                }
                '$' if self.dollar(&mut nodes) => continue,
                '\\' if rest[1..].starts_with(['$', '}', '\\']) => {
                    self.at += 1;
                    &rest[1..2]
                }
                _ => {
                    let after = first.len_utf8();
                    let next = rest[after..].find(['$', '}', '\\']);
                    &rest[..next.map_or(rest.len(), |next| after + next)]
                }
            };
            self.at += plain.len();
            push_text(&mut nodes, plain);
        }
    }

    /// Reads what starts with the `$` here. Returns false, without having moved, if that
    /// is only a dollar sign.
    fn dollar(&mut self, nodes: &mut Vec<Node>) -> bool {
        let whole = &self.text[self.at..];
        if let Some((name, length)) = name(&whole[1..]) {
            self.at += 1 + length;
            self.push(nodes, name, Vec::new(), Vec::new());
            return true;
        }
        let Some((name, length)) = whole[1..].strip_prefix('{').and_then(name) else {
            return false;
        };
        let after = 2 + length;
        let Some(sign) = whole[after..].chars().next() else {
            return false;
        };
        let body = &whole[after + sign.len_utf8()..];
        match (sign, name) {
            ('}', _) => {
                self.at += after + 1;
                self.push(nodes, name, Vec::new(), Vec::new());
            }
            (':', _) if self.depth < MAX_DEPTH => {
                self.at += after + 1;
                self.depth += 1;
                let (default, closed) = self.nodes(true);
                self.depth -= 1;
                if closed {
                    self.push(nodes, name, default, Vec::new());
                } else {
                    // Going back to read the inside once more would take twice as long for
                    // every level.
                    push_text(nodes, &whole[..=after]);
                    nodes.extend(default);
                }
            }
            ('|', Name::Stop(_)) => {
                let Some((choices, length)) = choices(body) else {
                    return false;
                };
                self.at += after + 1 + length;
                let default = vec![Node::Text(choices[0].clone())];
                self.push(nodes, name, default, choices);
            }
            ('/', _) => {
                let Some(length) = transform(body) else {
                    return false;
                };
                self.at += after + 1 + length;
                self.push(nodes, name, Vec::new(), Vec::new());
            }
            _ => return false,
        }
        true
    }

    fn push(
        &self,
        nodes: &mut Vec<Node>,
        name: Name<'a>,
        default: Vec<Node>,
        choices: Vec<String>,
    ) {
        match name {
            Name::Stop(number) => nodes.push(Node::Stop {
                number,
                default,
                choices,
            }),
            Name::Variable(name) => match (self.variables)(name) {
                Some(value) => push_text(nodes, &value),
                None => nodes.extend(default),
            },
        }
    }
}

fn push_text(nodes: &mut Vec<Node>, more: &str) {
    match nodes.last_mut() {
        Some(Node::Text(text)) => text.push_str(more),
        _ => nodes.push(Node::Text(more.into())),
    }
}

/// The number or variable `text` starts with, and its length.
fn name(text: &str) -> Option<(Name<'_>, usize)> {
    if text.starts_with(|c: char| c.is_ascii_digit()) {
        let end = text.find(|c: char| !c.is_ascii_digit());
        let digits = &text[..end.unwrap_or(text.len())];
        return Some((Name::Stop(digits.parse().ok()?), digits.len()));
    }
    let end = text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
    let name = &text[..end.unwrap_or(text.len())];
    (!name.is_empty()).then_some((Name::Variable(name), name.len()))
}

/// Reads `a,b|}`. There is always at least one choice, if only an empty one.
fn choices(text: &str) -> Option<(Vec<String>, usize)> {
    let mut choices = Vec::new();
    let mut choice = String::new();
    let mut characters = text.char_indices().peekable();
    while let Some((at, c)) = characters.next() {
        match c {
            '\\' => {
                let escaped = characters.next_if(|(_, next)| "$}\\,|".contains(*next));
                choice.push(escaped.map_or('\\', |(_, next)| next));
            }
            ',' => choices.push(mem::take(&mut choice)),
            '|' => {
                choices.push(choice);
                let closed = text[at + 1..].starts_with('}');
                return closed.then_some((choices, at + 2));
            }
            _ => choice.push(c),
        }
    }
    None
}

/// The length of `regex/format/options}`. The format may have slashes of its own, as in
/// `${1:/upcase}`.
fn transform(text: &str) -> Option<usize> {
    let mut slashes = 0;
    let mut in_braces = false;
    let mut characters = text.char_indices().peekable();
    while let Some((at, c)) = characters.next() {
        match c {
            '}' if slashes == 2 => return Some(at + 1),
            _ if slashes == 2 && !c.is_ascii_alphabetic() => return None,
            _ if slashes == 2 => {}
            '\\' => {
                characters.next();
            }
            '$' if slashes == 1 && !in_braces => {
                in_braces = characters.next_if(|(_, next)| *next == '{').is_some();
            }
            '}' => in_braces = false,
            '/' if !in_braces => slashes += 1,
            _ => {}
        }
    }
    None
}

#[derive(Default)]
struct Writer<'a> {
    text: String,
    stops: BTreeMap<u32, Stop>,
    /// The stops being written right now, from the outside in.
    open: Vec<u32>,
    /// For each number, the first default that has something in it.
    defaults: HashMap<u32, &'a [Node]>,
    /// The text of those defaults, for the stops that repeat them.
    repeats: HashMap<u32, String>,
    repeated: usize,
    depth: usize,
}

impl<'a> Writer<'a> {
    fn find_defaults(&mut self, nodes: &'a [Node]) {
        for node in nodes {
            if let Node::Stop {
                number, default, ..
            } = node
                && !default.is_empty()
            {
                self.defaults.entry(*number).or_insert(default);
                self.find_defaults(default);
            }
        }
    }

    fn write(&mut self, nodes: &'a [Node]) {
        for node in nodes {
            let (number, default, choices) = match node {
                Node::Text(text) => {
                    self.text.push_str(text);
                    continue;
                }
                Node::Stop {
                    number,
                    default,
                    choices,
                } => (*number, default, choices),
            };
            let start = self.text.len();
            // Typing into a place and into a part of it at once can't work.
            let inside_itself = self.open.contains(&number);
            if !default.is_empty() {
                self.open.push(number);
                self.write(default);
                self.open.pop();
            } else if !inside_itself {
                let text = self.repeat(number);
                self.text.push_str(&text);
            }
            if inside_itself {
                continue;
            }
            let stop = self.stops.entry(number).or_insert_with(|| Stop {
                number,
                ranges: Vec::new(),
                choices: Vec::new(),
            });
            stop.ranges.push(start..self.text.len());
            if stop.choices.is_empty() {
                stop.choices.clone_from(choices);
            }
        }
    }

    /// What `$1` shows when there is a `${1:default}` elsewhere.
    fn repeat(&mut self, number: u32) -> String {
        if !self.repeats.contains_key(&number) {
            // Stands in for it while it is worked out, in case it repeats itself.
            self.repeats.insert(number, String::new());
            if let Some(default) = self.defaults.get(&number).copied() {
                let text = self.plain(default);
                self.repeats.insert(number, text);
            }
        }
        let text = &self.repeats[&number];
        if self.repeated + text.len() > MAX_REPEATED {
            return String::new();
        }
        self.repeated += text.len();
        text.clone()
    }

    fn plain(&mut self, nodes: &'a [Node]) -> String {
        let mut text = String::new();
        if self.depth >= MAX_DEPTH {
            return text;
        }
        self.depth += 1;
        for node in nodes {
            match node {
                Node::Text(part) => text.push_str(part),
                Node::Stop {
                    number, default, ..
                } => text.push_str(&if default.is_empty() {
                    self.repeat(*number)
                } else {
                    self.plain(default)
                }),
            }
        }
        self.depth -= 1;
        text
    }

    fn finish(mut self) -> Snippet {
        let end = self.text.len();
        let last = self.stops.remove(&0).unwrap_or(Stop {
            number: 0,
            ranges: iter::once(end..end).collect(),
            choices: Vec::new(),
        });
        let mut stops: Vec<Stop> = self.stops.into_values().collect();
        stops.push(last);
        Snippet {
            text: self.text,
            stops,
        }
    }
}

#[cfg(test)]
mod tests;
