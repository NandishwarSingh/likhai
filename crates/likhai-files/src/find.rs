//! Finds files by a few characters of their name or path.

use std::cmp::Reverse;
use std::fs::{self, FileType};
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::thread;

use anyhow::Context;
use ignore::WalkState;
use nucleo_matcher::chars::normalize;
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::rules::{Rules, walk};

/// Too few paths to be worth another thread.
const PATHS_PER_THREAD: usize = 4_000;

/// The path of every file in the project that the ignore files don't hide.
pub struct Index {
    root: PathBuf,
    /// Relative to the root and sorted, so that what's in a folder sits together.
    paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Relative to the root of the index.
    pub path: PathBuf,
    /// Higher is better. Only good for comparing matches of the same query.
    pub score: u32,
    /// Where the matched characters start in `path`, in bytes.
    pub positions: Vec<usize>,
}

impl Index {
    pub fn new(root: impl AsRef<Path>) -> anyhow::Result<Index> {
        let mut index = Index::empty(root)?;
        index.scan();
        Ok(index)
    }

    /// One that knows no files until `scan` is called, which takes a moment in a large project.
    pub fn empty(root: impl AsRef<Path>) -> anyhow::Result<Index> {
        let root = root.as_ref();
        let root = root
            .canonicalize()
            .with_context(|| format!("can't open {}", root.display()))?;
        Ok(Index {
            root,
            paths: Vec::new(),
        })
    }

    /// The project folder with every symlink in its path followed.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Takes in what `watch` told, without looking at the rest of the project.
    pub fn update(&mut self, changed: &[PathBuf]) {
        let real_root = self.root.clone();
        let mut changed: Vec<&Path> = changed
            .iter()
            .filter_map(|path| path.strip_prefix(&real_root).ok())
            .map(|path| match path.file_name() {
                // New rules can hide or show anything beside or below them.
                Some(name) if name == ".gitignore" || name == ".ignore" => {
                    path.parent().unwrap_or(path)
                }
                _ => path,
            })
            .collect();
        changed.sort();
        changed.dedup();
        if changed
            .first()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            self.scan();
            return;
        }

        let mut gone = vec![false; self.paths.len()];
        for path in &changed {
            let Some(path) = path.to_str() else { continue };
            if let Ok(at) = self
                .paths
                .binary_search_by(|known| known.as_str().cmp(path))
            {
                gone[at] = true;
            }
            let folder = format!("{path}/");
            let start = self.paths.partition_point(|known| *known < folder);
            let inside = self.paths[start..].iter();
            let count = inside
                .take_while(|known| known.starts_with(&folder))
                .count();
            gone[start..start + count].fill(true);
        }
        let mut gone = gone.into_iter();
        self.paths.retain(|_| gone.next() == Some(false));

        let mut rules = Rules::new(&self.root);
        for path in changed {
            if let Some(path) = on_disk(&self.root.join(path))
                && let Ok(path) = path.strip_prefix(&self.root)
            {
                self.add(path, &mut rules);
            }
        }
        self.paths.sort_unstable();
        self.paths.dedup();
    }

    pub fn scan(&mut self) {
        let (sender, receiver) = channel();
        walk(&self.root).build_parallel().run(|| {
            let sender = sender.clone();
            let root = &self.root;
            Box::new(move |entry| {
                // A folder that can't be read has nothing to offer.
                let Ok(entry) = entry else {
                    return WalkState::Continue;
                };
                let path = entry.path();
                if entry.file_type().is_some_and(|kind| is_file(path, kind))
                    && let Ok(relative) = path.strip_prefix(root)
                    && let Some(relative) = relative.to_str()
                {
                    let _ = sender.send(relative.to_string());
                }
                WalkState::Continue
            })
        });
        drop(sender);
        self.paths = receiver.into_iter().collect();
        self.paths.sort_unstable();
    }

    /// Adds a file, or every file in a folder.
    fn add(&mut self, path: &Path, rules: &mut Rules) {
        let full = self.root.join(path);
        let Ok(metadata) = fs::symlink_metadata(&full) else {
            return;
        };
        if rules.hides(path, metadata.is_dir()) {
            return;
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(&full).into_iter().flatten().flatten() {
                self.add(&path.join(entry.file_name()), rules);
            }
        } else if is_file(&full, metadata.file_type())
            && let Some(path) = path.to_str()
        {
            self.paths.push(path.to_string());
        }
    }

    /// The best matches, best first. Lower case letters match both cases, and capitals only
    /// themselves. Words split by spaces may match in any order. An empty query matches
    /// everything.
    pub fn query(&self, query: &str, limit: usize) -> Vec<Match> {
        // Finder stores é as two characters, and people type one. Without its accent it finds both.
        let query: String = query.chars().map(normalize).collect();
        let query = Pattern::new(
            &query,
            CaseMatching::Smart,
            Normalization::Smart,
            AtomKind::Fuzzy,
        );
        let threads = thread::available_parallelism().map_or(1, usize::from);
        let chunk = self.paths.len().div_ceil(threads).max(PATHS_PER_THREAD);
        let mut best: Vec<Found> = thread::scope(|scope| {
            let (sender, receiver) = channel();
            for paths in self.paths.chunks(chunk) {
                let (sender, query) = (sender.clone(), &query);
                scope.spawn(move || {
                    let mut scorer = Scorer::new();
                    let found = paths.iter().filter_map(|path| {
                        let score = scorer.score(path, query)?;
                        Some(Found { path, score })
                    });
                    // The receiver outlives every sender.
                    let _ = sender.send(keep_best(found.collect(), limit));
                });
            }
            drop(sender);
            receiver.into_iter().flatten().collect()
        });
        best = keep_best(best, limit);

        let mut scorer = Scorer::new();
        best.into_iter()
            .map(|found| Match {
                path: found.path.into(),
                score: found.score,
                positions: scorer.positions(found.path, &query),
            })
            .collect()
    }
}

/// True for a file and for a link to one.
pub(crate) fn is_file(path: &Path, kind: FileType) -> bool {
    let is_link_to_file = || fs::metadata(path).is_ok_and(|target| target.is_file());
    kind.is_file() || kind.is_symlink() && is_link_to_file()
}

/// The path as the disk spells it. After `readme` became `README`, both seem to exist.
fn on_disk(path: &Path) -> Option<PathBuf> {
    if !fs::symlink_metadata(path).ok()?.is_symlink() {
        return path.canonicalize().ok();
    }
    let folder = path.parent()?.canonicalize().ok()?;
    let mut entries = fs::read_dir(&folder).ok()?.flatten();
    let link = entries.find(|entry| Some(&*entry.file_name()) == path.file_name());
    link.map(|link| link.path())
}

struct Found<'a> {
    path: &'a str,
    score: u32,
}

fn keep_best(mut found: Vec<Found<'_>>, limit: usize) -> Vec<Found<'_>> {
    // Among equals the shortest name wins, since the query covers more of it.
    found.sort_unstable_by_key(|found| {
        let name = found.path.len() - name_start(found.path);
        (Reverse(found.score), name, found.path.len(), found.path)
    });
    found.truncate(limit);
    found
}

fn name_start(path: &str) -> usize {
    path.rfind('/').map_or(0, |slash| slash + 1)
}

struct Scorer {
    matcher: Matcher,
    characters: Vec<char>,
}

impl Scorer {
    fn new() -> Scorer {
        Scorer {
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            characters: Vec::new(),
        }
    }

    fn score(&mut self, path: &str, query: &Pattern) -> Option<u32> {
        let mut total = 0;
        for word in &query.atoms {
            total += self.score_word(path, word)?.0;
        }
        Some(total)
    }

    /// The score, and whether the match in the file name is the one that counts.
    fn score_word(&mut self, path: &str, word: &Atom) -> Option<(u32, bool)> {
        let characters = &mut self.characters;
        let in_path = word.score(haystack(path, characters), &mut self.matcher)?;
        let name = &path[name_start(path)..];
        let in_name = word.score(haystack(name, characters), &mut self.matcher);
        // Just over what nucleo gives for matching the start of a word. So the middle of the file
        // name wins against the start of a folder name, but a few scattered letters don't.
        let bonus = 16 + 5 * word.needle_text().len() as u32;
        let in_path = u32::from(in_path);
        Some(match in_name.map(|score| u32::from(score) + bonus) {
            Some(in_name) if in_name >= in_path => (in_name, true),
            _ => (in_path, false),
        })
    }

    fn positions(&mut self, path: &str, query: &Pattern) -> Vec<usize> {
        let mut positions = Vec::new();
        let mut found = Vec::new();
        for word in &query.atoms {
            let start = match self.score_word(path, word) {
                Some((_, true)) => name_start(path),
                _ => 0,
            };
            let text = haystack(&path[start..], &mut self.characters);
            found.clear();
            word.indices(text, &mut self.matcher, &mut found);
            found.sort_unstable();
            let mut wanted = found.iter().peekable();
            for (index, (at, _)) in path[start..].char_indices().enumerate() {
                if wanted
                    .next_if(|&&wanted| wanted as usize == index)
                    .is_some()
                {
                    positions.push(start + at);
                }
            }
        }
        positions.sort_unstable();
        positions.dedup();
        positions
    }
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
