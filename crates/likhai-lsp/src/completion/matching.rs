//! Filters and sorts a completion list by what has been typed.

use std::cmp::Ordering;

use nucleo_matcher::chars::normalize;
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use super::Item;

/// Nobody types a word this long, and the scores would no longer fit their type.
const MAX_TYPED: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Which of the items it is.
    pub index: usize,
    /// Higher is better. Only good for comparing matches of the same text.
    pub score: u32,
    /// Where the matched characters start in the label, in bytes.
    pub positions: Vec<usize>,
}

/// The best items for what has been typed so far, best first.
pub fn matching(items: &[Item], typed: &str, limit: usize) -> Vec<Found> {
    if limit == 0 || typed.len() > MAX_TYPED {
        return Vec::new();
    }
    let mut scorer = Scorer::new(typed);
    let mut candidates: Vec<Candidate> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| scorer.candidate(index, item))
        .collect();
    let compare = |a: &Candidate, b: &Candidate| compare(items, a, b);
    if candidates.len() > limit {
        candidates.select_nth_unstable_by(limit, compare);
        candidates.truncate(limit);
    }
    candidates.sort_unstable_by(compare);
    let found = candidates.into_iter().map(|candidate| Found {
        index: candidate.index,
        score: candidate.score.into(),
        positions: scorer.positions(&items[candidate.index].label),
    });
    found.collect()
}

struct Candidate {
    index: usize,
    prefix: Prefix,
    score: u16,
}

/// Whether an item starts with what was typed. Later ones are better.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Prefix {
    No,
    InAnotherCase,
    Exact,
}

fn compare(items: &[Item], a: &Candidate, b: &Candidate) -> Ordering {
    let (first, second) = (&items[a.index], &items[b.index]);
    let preselect = |item: &Item| item.preselect == Some(true);
    (&b.prefix, b.score)
        .cmp(&(&a.prefix, a.score))
        .then_with(|| compare_text(sort_text(first), sort_text(second)))
        .then_with(|| preselect(second).cmp(&preselect(first)))
        .then_with(|| compare_text(&first.label, &second.label))
        .then_with(|| a.index.cmp(&b.index))
}

/// VS Code doesn't look at the case here either.
fn compare_text(a: &str, b: &str) -> Ordering {
    let shared = a.bytes().zip(b.bytes());
    let different = shared
        .map(|(a, b)| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
        .find(|order| order.is_ne());
    different.unwrap_or(a.len().cmp(&b.len()))
}

fn sort_text(item: &Item) -> &str {
    item.sort_text.as_deref().unwrap_or(&item.label)
}

fn filter_text(item: &Item) -> &str {
    let text = item.filter_text.as_deref();
    text.filter(|text| !text.is_empty()).unwrap_or(&item.label)
}

struct Scorer<'a> {
    typed: &'a str,
    folded: Vec<char>,
    needle: Atom,
    matcher: Matcher,
    characters: Vec<char>,
}

impl<'a> Scorer<'a> {
    fn new(typed: &'a str) -> Self {
        Self {
            typed,
            folded: typed.chars().map(fold).collect(),
            needle: Atom::new(
                typed,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            ),
            matcher: Matcher::new(Config::DEFAULT),
            characters: Vec::new(),
        }
    }

    fn candidate(&mut self, index: usize, item: &Item) -> Option<Candidate> {
        let text = filter_text(item);
        let score = self.score(text)?;
        let prefix = if text.starts_with(self.typed) {
            Prefix::Exact
        } else if text
            .chars()
            .map(fold)
            .take(self.folded.len())
            .eq(self.folded.iter().copied())
        {
            Prefix::InAnotherCase
        } else {
            Prefix::No
        };
        Some(Candidate {
            index,
            prefix,
            score,
        })
    }

    fn score(&mut self, text: &str) -> Option<u16> {
        if self.folded.is_empty() {
            return Some(0);
        }
        if !starts_at_a_word(text, &self.folded) {
            return None;
        }
        let text = haystack(text, &mut self.characters);
        self.needle.score(text, &mut self.matcher)
    }

    fn positions(&mut self, label: &str) -> Vec<usize> {
        if self.folded.is_empty() {
            return Vec::new();
        }
        let mut found = Vec::new();
        let text = haystack(label, &mut self.characters);
        self.needle.indices(text, &mut self.matcher, &mut found);
        found.sort_unstable();
        let mut wanted = found.iter().peekable();
        let starts = label.char_indices().enumerate();
        starts
            .filter(|(index, _)| {
                let is_it = |&&wanted: &&u32| wanted as usize == *index;
                wanted.next_if(is_it).is_some()
            })
            .map(|(_, (at, _))| at)
            .collect()
    }
}

/// Like VS Code, wants the first character at the start of a word: `c` finds `Console` and
/// `WebContext`, but not `description`. The others may follow anywhere.
fn starts_at_a_word(text: &str, typed: &[char]) -> bool {
    let mut left = typed;
    let mut before = None;
    let mut characters = text.chars().peekable();
    while let Some(c) = characters.next() {
        let Some((&wanted, rest)) = left.split_first() else {
            return true;
        };
        let is_first = left.len() == typed.len();
        let next = characters.peek().copied();
        if fold(c) == wanted && (!is_first || starts_word(before, c, next)) {
            left = rest;
        }
        before = Some(c);
    }
    left.is_empty()
}

fn starts_word(before: Option<char>, c: char, next: Option<char>) -> bool {
    let Some(before) = before else {
        return true;
    };
    !before.is_alphanumeric()
        || !c.is_alphanumeric()
        || c.is_numeric() && !before.is_numeric()
        // Also the last capital of `HTMLElement`.
        || c.is_uppercase() && (!before.is_uppercase() || next.is_some_and(char::is_lowercase))
}

/// What the matcher compares: no case, and no accents on Latin letters.
fn fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let plain = normalize(c);
    plain.to_lowercase().next().unwrap_or(plain)
}

/// The same as `Utf32Str::new`, but with one entry for every `char`, so that a position can be
/// turned back into bytes.
fn haystack<'a>(text: &'a str, characters: &'a mut Vec<char>) -> Utf32Str<'a> {
    if text.is_ascii() {
        Utf32Str::Ascii(text.as_bytes())
    } else {
        characters.clear();
        characters.extend(text.chars());
        Utf32Str::Unicode(characters)
    }
}

#[cfg(test)]
mod tests;
