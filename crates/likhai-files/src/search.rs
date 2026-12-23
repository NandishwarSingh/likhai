//! Searches the text of every file in the project.

use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{DirEntry, WalkState};
use regex::{Regex, RegexBuilder};

use crate::rules::walk;
use crate::save::{is_binary, with_lf};

/// Larger files are skipped.
pub const MAX_FILE_SIZE: u64 = 5 * 1024 * 1024;
/// A search ends after this many hits.
pub const MAX_HITS: usize = 10_000;
/// The most characters of a line that a hit carries.
pub const MAX_LINE: usize = 400;

const CANCEL_CHECK: Duration = Duration::from_millis(10);

/// Every line is searched by itself, so a match never spans two.
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub text: String,
    /// `text` is a regular expression.
    pub regex: bool,
    /// Capitals have to match.
    pub case: bool,
    pub whole_word: bool,
    /// Only files that match one of these, written like lines of a `.gitignore`: `*.rs`, `src/`.
    pub include: Vec<String>,
    /// No files that match one of these.
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHits {
    /// Relative to the root.
    pub path: PathBuf,
    pub hits: Vec<Hit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Counted from 1.
    pub line: usize,
    /// Where the match is in its line, in bytes from 0.
    pub bytes: Range<usize>,
    /// The same in UTF-16 units, as language servers count.
    pub utf16: Range<usize>,
    /// The line, or the part around the match if it's longer than `MAX_LINE` characters.
    pub text: String,
    /// Where the match is in `text`, in bytes.
    pub in_text: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub hits: usize,
    /// There were more than `MAX_HITS`.
    pub cut_off: bool,
    pub cancelled: bool,
}

/// Searches until done or cancelled, so call it off the main thread. `on_results` gets each file
/// as soon as it's searched, in no particular order.
///
/// Skips what the ignore files hide, links, large and binary files, and files that aren't UTF-8,
/// which likhai can't open either.
pub fn search(
    root: impl AsRef<Path>,
    query: &Query,
    cancel: Arc<AtomicBool>,
    on_results: impl Fn(Vec<FileHits>) + Send + Sync,
) -> Result<Summary> {
    let root = root.as_ref();
    let root = root
        .canonicalize()
        .with_context(|| format!("can't open {}", root.display()))?;
    let (sender, receiver) = channel();
    let searcher = Searcher {
        root,
        regex: build_regex(query)?,
        include: build_globs(&query.include)?,
        exclude: build_globs(&query.exclude)?,
        cancel: cancel.clone(),
        total: Arc::default(),
        sender,
    };
    let total = searcher.total.clone();
    let mut hits = 0;

    // Without this, an empty pattern would match everywhere.
    if !query.text.is_empty() {
        let worker = thread::Builder::new()
            .name("likhai search".into())
            .spawn(move || searcher.run())?;
        // A slow pattern on a very long line can't be interrupted. When cancelled, the threads are
        // left to finish their line by themselves.
        while !cancel.load(Ordering::Relaxed) {
            match receiver.recv_timeout(CANCEL_CHECK) {
                Ok(file) => {
                    hits += file.hits.len();
                    on_results(vec![file]);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if worker.join().is_err() {
                        bail!("the search broke off");
                    }
                    break;
                }
            }
        }
    }

    Ok(Summary {
        hits,
        cut_off: total.load(Ordering::Relaxed) > MAX_HITS,
        cancelled: cancel.load(Ordering::Relaxed),
    })
}

#[derive(Clone)]
struct Searcher {
    root: PathBuf,
    regex: Regex,
    include: Gitignore,
    exclude: Gitignore,
    cancel: Arc<AtomicBool>,
    /// Every hit found so far, also those over the limit.
    total: Arc<AtomicUsize>,
    sender: Sender<FileHits>,
}

impl Searcher {
    fn run(self) {
        walk(&self.root).build_parallel().run(|| {
            // Each thread gets its own regex, since they would wait for each other over one.
            let searcher = self.clone();
            let mut buffer = Vec::new();
            Box::new(move |entry| match entry {
                _ if searcher.should_stop() => WalkState::Quit,
                Ok(entry) => searcher.visit(&entry, &mut buffer),
                Err(_) => WalkState::Continue,
            })
        });
    }

    fn should_stop(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.total.load(Ordering::Relaxed) > MAX_HITS
    }

    fn visit(&self, entry: &DirEntry, buffer: &mut Vec<u8>) -> WalkState {
        let (Ok(path), Some(kind)) = (entry.path().strip_prefix(&self.root), entry.file_type())
        else {
            return WalkState::Continue;
        };
        if self.exclude.matched(path, kind.is_dir()).is_ignore() {
            return WalkState::Skip;
        }
        let include = &self.include;
        let is_included =
            || include.is_empty() || include.matched_path_or_any_parents(path, false).is_ignore();
        if !kind.is_file() || !is_included() {
            return WalkState::Continue;
        }
        let Some(text) = read(entry.path(), buffer) else {
            return WalkState::Continue;
        };
        let mut hits = search_text(text, &self.regex, || self.should_stop());
        let before = self.total.fetch_add(hits.len(), Ordering::Relaxed);
        hits.truncate(MAX_HITS.saturating_sub(before));
        if !hits.is_empty() {
            // This only fails after a cancel, when nobody wants the hits.
            let _ = self.sender.send(FileHits {
                path: path.to_path_buf(),
                hits,
            });
        }
        WalkState::Continue
    }
}

fn build_regex(query: &Query) -> Result<Regex> {
    if !query.regex && query.text.contains(['\n', '\r']) {
        bail!("the search text can't contain a line break");
    }
    let pattern = if query.regex {
        query.text.clone()
    } else {
        regex::escape(&query.text)
    };
    let build = |pattern: &str| {
        RegexBuilder::new(pattern)
            .case_insensitive(!query.case)
            .build()
            .map_err(explain)
    };
    // Built by itself first, so that an error is about what the user typed.
    let regex = build(&pattern)?;
    if !query.whole_word {
        return Ok(regex);
    }
    // Half boundaries only look outwards, so that a text like `foo(` can be a whole word too.
    build(&format!(r"\b{{start-half}}(?:{pattern})\b{{end-half}}"))
}

fn explain(error: regex::Error) -> anyhow::Error {
    if matches!(error, regex::Error::CompiledTooBig(_)) {
        return anyhow!("the regular expression is too large");
    }
    // The full message repeats the pattern over several lines and gives the reason last.
    let message = error.to_string();
    let reason = message.rsplit("error: ").next().unwrap_or(&message);
    anyhow!("the regular expression isn't valid: {}", reason.trim())
}

fn build_globs(globs: &[String]) -> Result<Gitignore> {
    let mut builder = GitignoreBuilder::new("");
    builder.case_insensitive(true)?;
    for glob in globs {
        let glob = glob.trim();
        let glob = glob.strip_prefix("./").unwrap_or(glob);
        // In a .gitignore this would be a comment.
        let escaped = glob.starts_with('#').then(|| format!("\\{glob}"));
        builder
            .add_line(None, escaped.as_deref().unwrap_or(glob))
            .with_context(|| format!("can't use {glob:?} to pick files"))?;
    }
    Ok(builder.build()?)
}

/// The text of a file, or `None` if it can't be read or isn't searched.
fn read<'a>(path: &Path, buffer: &'a mut Vec<u8>) -> Option<&'a str> {
    let mut file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_FILE_SIZE {
        return None;
    }
    buffer.clear();
    (&mut file).take(8 * 1024).read_to_end(buffer).ok()?;
    if is_binary(buffer) {
        return None;
    }
    file.take(MAX_FILE_SIZE).read_to_end(buffer).ok()?;
    str::from_utf8(buffer).ok()
}

/// The hits in one file, up to one more than allowed.
fn search_text(text: &str, regex: &Regex, stop: impl Fn() -> bool) -> Vec<Hit> {
    // As `load` does it, so that lines and columns fit the opened file.
    let text = with_lf(text.strip_prefix('\u{feff}').unwrap_or(text));
    let mut hits = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        if stop() {
            break;
        }
        // Counting on from the last hit keeps a long line with many hits fast.
        let (mut counted, mut units) = (0, 0);
        for found in regex.find_iter(line) {
            if hits.len() > MAX_HITS || stop() {
                return hits;
            }
            // `x*` matches nothing at every place without an x.
            if found.is_empty() {
                continue;
            }
            let start = units + line[counted..found.start()].encode_utf16().count();
            units = start + found.as_str().encode_utf16().count();
            counted = found.end();
            let (text, in_text) = excerpt(line, found.range());
            hits.push(Hit {
                line: index + 1,
                bytes: found.range(),
                utf16: start..units,
                text,
                in_text,
            });
        }
    }
    hits
}

/// At most `MAX_LINE` characters of the line with the match in the middle, and where it is there.
fn excerpt(line: &str, found: Range<usize>) -> (String, Range<usize>) {
    // Only ever looks at characters near the match, since the line can be megabytes long.
    let back = |from: usize, count: usize| {
        let before = line[..from].char_indices().rev().take(count).last();
        before.map_or(from, |(at, _)| at)
    };
    let ahead = |from: usize, count: usize| {
        let after = line[from..].char_indices().nth(count);
        after.map_or(line.len(), |(at, _)| from + at)
    };
    let length = line[found.clone()].chars().take(MAX_LINE).count();
    let end = ahead(back(found.start, (MAX_LINE - length) / 2), MAX_LINE);
    // Near the end of the line there is room for more before the match.
    let start = back(end, MAX_LINE);
    let in_text = found.start - start..found.end.min(end) - start;
    (line[start..end].to_string(), in_text)
}

#[cfg(test)]
mod tests;
