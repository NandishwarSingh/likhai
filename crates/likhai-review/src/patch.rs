//! A git diff that an agent sent back: read for the screen, checked, applied
//! and taken back.
//!
//! The diff is untrusted. It is read by the same rules `git apply` uses, so
//! what the screen shows is what git would do, and before anything is applied
//! git's own list of files is compared with ours.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use tempfile::NamedTempFile;

/// Bigger diffs are refused instead of filling the memory.
const MAX_PATCH_BYTES: u64 = 20 * 1024 * 1024;
/// The largest line number or count a hunk may name.
const MAX_LINE_NUMBER: usize = u32::MAX as usize;
/// How many of git's complaints are passed on.
const MAX_COMPLAINTS: usize = 10;
/// How many files an error names before it only counts them.
const MAX_NAMED: usize = 3;
/// The letters git puts before the two sides of a path.
const SIDE_LETTERS: &[u8] = b"abciwo";

/// A diff as git writes it, taken apart for the screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Patch {
    pub files: Vec<PatchFile>,
}

/// One file of a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchFile {
    /// Where it is now. For a deleted file, where it was. Always relative.
    pub path: PathBuf,
    /// Set for renames and copies.
    pub from: Option<PathBuf>,
    pub kind: PatchKind,
    pub binary: bool,
    pub hunks: Vec<PatchHunk>,
    /// How many lines were added.
    pub added: usize,
    /// How many lines were removed.
    pub removed: usize,
}

/// What a diff does to a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchKind {
    Changed,
    New,
    Deleted,
    Renamed,
    Copied,
    /// Only the permissions change.
    ModeOnly,
}

/// One piece of a file's diff, with the unchanged lines around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchHunk {
    pub old_start: usize,
    pub new_start: usize,
    /// The text after the second @@.
    pub heading: String,
    pub lines: Vec<PatchLine>,
}

/// One line of a hunk, without its marker and its line feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchLine {
    pub kind: LineKind,
    pub text: String,
    /// Its number in the old file, from 1. None for an added line.
    pub old: Option<usize>,
    /// Its number in the new file, from 1. None for a removed line.
    pub new: Option<usize>,
    /// "\ No newline at end of file" followed it.
    pub no_newline: bool,
}

/// Which side of the diff a line is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Same,
    Added,
    Removed,
}

/// Why a patch was not applied.
#[derive(Debug)]
pub enum ApplyError {
    /// There is no git on this Mac.
    NoGit,
    /// The project is not what the patch expects, or the patch is broken.
    DoesntFit { files: Vec<PathBuf>, said: String },
    /// The patch reaches for something no patch from an agent should touch.
    Unsafe(String),
    /// A file could not be read or written.
    Io(io::Error),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApplyError::NoGit => {
                f.write_str("git isn't installed, and patches can't be applied without it")
            }
            ApplyError::DoesntFit { files, said } if files.is_empty() => {
                write!(f, "the patch can't be applied: {said}")
            }
            ApplyError::DoesntFit { files, said } => {
                let names = named(files);
                write!(f, "the patch doesn't fit the project at {names}: {said}")
            }
            ApplyError::Unsafe(why) => write!(f, "the patch isn't safe to use: {why}"),
            ApplyError::Io(error) => write!(f, "a file could not be read or written: {error}"),
        }
    }
}

/// The first few files, and how many more there are.
fn named(files: &[PathBuf]) -> String {
    let names: Vec<_> = files
        .iter()
        .take(MAX_NAMED)
        .map(|file| file.to_string_lossy())
        .collect();
    match files.len().saturating_sub(MAX_NAMED) {
        0 => names.join(", "),
        more => format!("{} and {more} more", names.join(", ")),
    }
}

impl std::error::Error for ApplyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ApplyError::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ApplyError {
    fn from(error: io::Error) -> Self {
        ApplyError::Io(error)
    }
}

impl Patch {
    /// Takes a diff apart. An empty diff is a patch without files.
    ///
    /// Text around the files, such as a commit message, is skipped as git
    /// skips it. For a path or a kind of file that isn't safe the error holds
    /// an [`ApplyError::Unsafe`].
    pub fn parse(diff: &[u8]) -> Result<Patch> {
        let files = sections(diff)?.into_iter().map(|section| section.file);
        Ok(Patch {
            files: files.collect(),
        })
    }

    /// Reads a diff from a file. Files over 20 MB are refused.
    pub fn read(path: &Path) -> Result<Patch> {
        Patch::parse(&read_bytes(path)?)
    }
}

fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    let failed = || format!("could not read {}", path.display());
    let file = fs::File::open(path).with_context(failed)?;
    let mut diff = Vec::new();
    file.take(MAX_PATCH_BYTES + 1)
        .read_to_end(&mut diff)
        .with_context(failed)?;
    if diff.len() as u64 > MAX_PATCH_BYTES {
        bail!(
            "{} is over {} MB, which is too big to show",
            path.display(),
            MAX_PATCH_BYTES / 1024 / 1024
        );
    }
    Ok(diff)
}

/// Whether the patch fits the project as it is now. Runs `git apply --check`.
pub fn check(root: &Path, patch: &Path) -> Result<(), ApplyError> {
    Job::new(root, patch, Direction::Forward)?.check()
}

/// Applies the patch to the working tree, all or nothing. The index and the
/// history stay as they are. Runs `git apply`.
pub fn apply(root: &Path, patch: &Path) -> Result<(), ApplyError> {
    Job::new(root, patch, Direction::Forward)?.run()
}

/// Whether an applied patch could be taken back. For a patch that fits the
/// other way round, this is how to tell that it's applied already.
pub fn check_back(root: &Path, patch: &Path) -> Result<(), ApplyError> {
    Job::new(root, patch, Direction::Back)?.check()
}

/// Takes an applied patch back, by the same rules. Runs
/// `git apply --reverse`.
pub fn take_back(root: &Path, patch: &Path) -> Result<(), ApplyError> {
    Job::new(root, patch, Direction::Back)?.run()
}

// Reading the diff.

/// One file of a diff, and where in the diff its header is.
struct Section {
    file: PatchFile,
    header: Range<usize>,
}

fn sections(diff: &[u8]) -> Result<Vec<Section>> {
    let mut lines = Lines::new(diff);
    let mut sections = Vec::new();
    let mut any_header = false;
    loop {
        let start = lines.at;
        let Some(line) = lines.next() else {
            break;
        };
        if let Some(names) = line.strip_prefix(b"diff --git ") {
            any_header = true;
            let number = lines.number;
            let section = read_section(start, names, &mut lines)
                .with_context(|| format!("the file at line {number} of the diff is broken"))?;
            sections.extend(section);
        } else {
            refuse_headerless(line, &lines)?;
        }
    }
    if !any_header && !diff.trim_ascii().is_empty() {
        bail!("this isn't a git diff: no line starts with \"diff --git\"");
    }
    Ok(sections)
}

/// The lines of a diff without their line feeds, with a look at the next one.
struct Lines<'a> {
    rest: &'a [u8],
    /// Where `rest` starts in the diff.
    at: usize,
    /// The number of the line `next` gave last.
    number: usize,
}

impl<'a> Lines<'a> {
    fn new(diff: &'a [u8]) -> Self {
        Lines {
            rest: diff,
            at: 0,
            number: 0,
        }
    }

    fn peek(&self) -> Option<&'a [u8]> {
        if self.rest.is_empty() {
            return None;
        }
        self.rest.split(|byte| *byte == b'\n').next()
    }

    fn next(&mut self) -> Option<&'a [u8]> {
        let line = self.peek()?;
        // The last line may have no line feed.
        let length = (line.len() + 1).min(self.rest.len());
        self.rest = &self.rest[length..];
        self.at += length;
        self.number += 1;
        Some(line)
    }

    /// Takes the next line if it starts with `prefix`, and gives the rest.
    fn next_after(&mut self, prefix: &[u8]) -> Option<&'a [u8]> {
        // Compared first, so a long line isn't measured for every prefix.
        self.rest.strip_prefix(prefix)?;
        self.next()?.strip_prefix(prefix)
    }

    fn next_after_any(&mut self, prefixes: &[&[u8]]) -> Option<&'a [u8]> {
        prefixes.iter().find_map(|prefix| self.next_after(prefix))
    }
}

/// `git apply` also takes plain diffs without a "diff --git" line. The screen
/// wouldn't show those, so they are refused.
fn refuse_headerless(line: &[u8], lines: &Lines) -> Result<()> {
    let plain_header = line.starts_with(b"--- ") && lines.rest.starts_with(b"+++ ");
    if plain_header || line.starts_with(b"@@ -") {
        bail!(
            "line {} of the diff changes a file without a \"diff --git\" line before it",
            lines.number
        );
    }
    Ok(())
}

/// What the lines between "diff --git" and the first hunk said.
#[derive(Default)]
struct Header {
    /// The path on the "diff --git" line, when both sides have the same.
    both: Option<PathBuf>,
    new_file: bool,
    deleted: bool,
    old_mode: bool,
    new_mode: bool,
    rename: Ends,
    copy: Ends,
    old_side: Option<Side>,
    new_side: Option<Side>,
    /// There was more than the "diff --git" line.
    any: bool,
}

/// The two paths of a rename or a copy.
#[derive(Default)]
struct Ends {
    from: Option<PathBuf>,
    to: Option<PathBuf>,
}

/// What a "---" or "+++" line names.
#[derive(PartialEq, Eq)]
enum Side {
    /// /dev/null: the file isn't there on this side.
    Nothing,
    File(PathBuf),
}

/// Reads one file of the diff, after its "diff --git ". None when the diff
/// only names the file and changes nothing, as `git diff` does for a file that
/// was written again with the same content.
fn read_section(start: usize, names: &[u8], lines: &mut Lines) -> Result<Option<Section>> {
    let header = read_header(names, lines)?;
    let header_end = lines.at;
    let mut hunks = Vec::new();
    while lines.rest.starts_with(b"@@ -") {
        hunks.push(read_hunk(lines)?);
    }
    let binary = hunks.is_empty() && read_binary(lines)?;

    if !header.any && hunks.is_empty() && !binary {
        return Ok(None);
    }
    if hunks.is_empty() && (header.old_side.is_some() || header.new_side.is_some()) {
        bail!("it stops before the lines that change");
    }
    let (path, from, kind) = header.what_happens(!hunks.is_empty() || binary)?;
    let file = PatchFile {
        added: count(&hunks, LineKind::Added),
        removed: count(&hunks, LineKind::Removed),
        path,
        from,
        kind,
        binary,
        hunks,
    };
    Ok(Some(Section {
        file,
        header: start..header_end,
    }))
}

fn count(hunks: &[PatchHunk], kind: LineKind) -> usize {
    let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
    lines.filter(|line| line.kind == kind).count()
}

/// Reads lines until one that doesn't belong to a header, as git does.
fn read_header(names: &[u8], lines: &mut Lines) -> Result<Header> {
    let mut header = Header {
        both: same_path(names)?,
        ..Header::default()
    };
    loop {
        if let Some(mode) = lines.next_after(b"old mode ") {
            check_mode(mode)?;
            header.old_mode = true;
        } else if let Some(mode) = lines.next_after(b"new mode ") {
            check_mode(mode)?;
            header.new_mode = true;
        } else if let Some(mode) = lines.next_after(b"new file mode ") {
            check_mode(mode)?;
            header.new_file = true;
        } else if let Some(mode) = lines.next_after(b"deleted file mode ") {
            check_mode(mode)?;
            header.deleted = true;
        } else if let Some(path) = lines.next_after_any(&[b"rename from ", b"rename old "]) {
            header.rename.from = Some(whole_path(path)?);
        } else if let Some(path) = lines.next_after_any(&[b"rename to ", b"rename new "]) {
            header.rename.to = Some(whole_path(path)?);
        } else if let Some(path) = lines.next_after(b"copy from ") {
            header.copy.from = Some(whole_path(path)?);
        } else if let Some(path) = lines.next_after(b"copy to ") {
            header.copy.to = Some(whole_path(path)?);
        } else if let Some(hashes) = lines.next_after(b"index ") {
            // The mode is only here when it stays the same.
            if let Some(space) = hashes.iter().position(|byte| *byte == b' ') {
                check_mode(&hashes[space..])?;
            }
        } else if let Some(path) = lines.next_after(b"--- ") {
            header.old_side = Some(side(path)?);
        } else if let Some(path) = lines.next_after(b"+++ ") {
            header.new_side = Some(side(path)?);
        } else if lines
            .next_after_any(&[b"similarity index ", b"dissimilarity index "])
            .is_none()
        {
            return Ok(header);
        }
        header.any = true;
    }
}

impl Header {
    /// The path, where it came from and what happens to it. Lines that
    /// contradict each other are refused, because git might believe the other
    /// one.
    fn what_happens(self, has_content: bool) -> Result<(PathBuf, Option<PathBuf>, PatchKind)> {
        let rename = self.rename.both("rename")?;
        let copy = self.copy.both("copy")?;
        let told = [
            self.new_file,
            self.deleted,
            rename.is_some(),
            copy.is_some(),
        ];
        if told.into_iter().filter(|told| *told).count() > 1 {
            bail!("the diff says two different things happen to one file");
        }
        if self.old_mode != self.new_mode {
            bail!("the diff gives only one of the old and new file modes");
        }

        let (from, path, kind) = if let Some((from, to)) = rename {
            (Some(from), to, PatchKind::Renamed)
        } else if let Some((from, to)) = copy {
            (Some(from), to, PatchKind::Copied)
        } else {
            let sides = [&self.new_side, &self.old_side].into_iter().flatten();
            let path = self
                .both
                .or_else(|| sides.filter_map(Side::file).next().cloned())
                .ok_or_else(|| anyhow!("the diff doesn't say which file it changes"))?;
            let kind = if self.new_file {
                PatchKind::New
            } else if self.deleted {
                PatchKind::Deleted
            } else if has_content {
                PatchKind::Changed
            } else if self.new_mode {
                PatchKind::ModeOnly
            } else {
                bail!("the diff of {} has no changes in it", path.display());
            };
            (None, path, kind)
        };

        let old = (!self.new_file).then(|| from.as_ref().unwrap_or(&path));
        let new = (!self.deleted).then_some(&path);
        let agrees = |side: Option<Side>, expected: Option<&PathBuf>| {
            side.is_none_or(|side| side.file() == expected)
        };
        if !agrees(self.old_side, old) || !agrees(self.new_side, new) {
            bail!("the diff names {} in two different ways", path.display());
        }
        Ok((path, from, kind))
    }
}

impl Ends {
    fn both(self, what: &str) -> Result<Option<(PathBuf, PathBuf)>> {
        match (self.from, self.to) {
            (Some(from), Some(to)) => Ok(Some((from, to))),
            (None, None) => Ok(None),
            _ => bail!("the diff gives only one of the two paths of a {what}"),
        }
    }
}

impl Side {
    fn file(&self) -> Option<&PathBuf> {
        match self {
            Side::Nothing => None,
            Side::File(path) => Some(path),
        }
    }
}

fn read_hunk(lines: &mut Lines) -> Result<PatchHunk> {
    let header = lines.next().unwrap_or_default();
    let number = lines.number;
    let (old, new, heading) = hunk_header(header).ok_or_else(|| {
        anyhow!(
            "line {number} isn't a proper \"@@\" line: {}",
            shown(header)
        )
    })?;
    let (mut old_at, mut new_at) = (old.start, new.start);
    let (mut old_left, mut new_left) = (old.count, new.count);
    let mut found: Vec<PatchLine> = Vec::new();

    // The counts decide where a hunk ends: a removed "-- a/x" looks just like
    // the header of the next file.
    while old_left > 0 || new_left > 0 {
        let line = lines
            .next()
            .ok_or_else(|| anyhow!("the diff is cut off in the piece at line {number}"))?;
        // Some programs drop the space of an empty unchanged line.
        let (marker, text) = line.split_first().unwrap_or((&b' ', b""));
        let kind = match marker {
            b' ' => LineKind::Same,
            b'+' => LineKind::Added,
            b'-' => LineKind::Removed,
            b'\\' => {
                mark_no_newline(&mut found, lines.number)?;
                continue;
            }
            _ => bail!("line {} isn't a line of a diff", lines.number),
        };
        let is_old = kind != LineKind::Added;
        let is_new = kind != LineKind::Removed;
        if (is_old && old_left == 0) || (is_new && new_left == 0) {
            bail!("the piece at line {number} has more lines than it says");
        }
        found.push(PatchLine {
            kind,
            text: shown(text),
            old: is_old.then_some(old_at),
            new: is_new.then_some(new_at),
            no_newline: false,
        });
        old_at += usize::from(is_old);
        old_left -= usize::from(is_old);
        new_at += usize::from(is_new);
        new_left -= usize::from(is_new);
    }
    if lines.next_after(b"\\ ").is_some() {
        mark_no_newline(&mut found, lines.number)?;
    }
    Ok(PatchHunk {
        old_start: old.start,
        new_start: new.start,
        heading,
        lines: found,
    })
}

fn mark_no_newline(found: &mut [PatchLine], number: usize) -> Result<()> {
    let last = found
        .last_mut()
        .ok_or_else(|| anyhow!("line {number} speaks of a line that isn't there"))?;
    last.no_newline = true;
    Ok(())
}

/// The lines a hunk covers on one side.
struct Span {
    start: usize,
    count: usize,
}

/// Takes `@@ -1,2 +3 @@ heading` apart.
fn hunk_header(line: &[u8]) -> Option<(Span, Span, String)> {
    let (old, rest) = span(line.strip_prefix(b"@@ -")?)?;
    let (new, rest) = span(rest.strip_prefix(b" +")?)?;
    let heading = rest.strip_prefix(b" @@")?;
    let heading = heading.strip_prefix(b" ").unwrap_or(heading);
    Some((old, new, shown(heading)))
}

/// Reads `12,3` or `12`, which means one line.
fn span(text: &[u8]) -> Option<(Span, &[u8])> {
    let (start, rest) = number(text)?;
    let (count, rest) = match rest.strip_prefix(b",") {
        Some(rest) => number(rest)?,
        None => (1, rest),
    };
    // Line numbers begin at 1. Only a side without lines may say 0.
    if start == 0 && count > 0 {
        return None;
    }
    Some((Span { start, count }, rest))
}

fn number(text: &[u8]) -> Option<(usize, &[u8])> {
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let (digits, rest) = text.split_at(digits);
    let value = std::str::from_utf8(digits).ok()?.parse().ok()?;
    (value <= MAX_LINE_NUMBER).then_some((value, rest))
}

/// Skips what stands in for a binary file's lines. False when it isn't one.
fn read_binary(lines: &mut Lines) -> Result<bool> {
    let line = lines.peek().unwrap_or_default();
    let named = line.starts_with(b"Binary files ") || line.starts_with(b"Files ");
    if named && line.ends_with(b" differ") {
        lines.next();
        return Ok(true);
    }
    if line != b"GIT binary patch" {
        return Ok(false);
    }
    lines.next();
    if !skip_binary_data(lines)? {
        bail!("the binary data after line {} is missing", lines.number);
    }
    // The data for the way back is optional.
    skip_binary_data(lines)?;
    Ok(true)
}

/// Skips one "literal" or "delta" block and the empty line after it.
fn skip_binary_data(lines: &mut Lines) -> Result<bool> {
    if lines.next_after_any(&[b"literal ", b"delta "]).is_none() {
        return Ok(false);
    }
    loop {
        match lines.next() {
            Some([]) => return Ok(true),
            Some([length, ..]) if length.is_ascii_alphabetic() => {}
            Some(_) => bail!("line {} isn't binary data", lines.number),
            None => bail!("the diff is cut off in its binary data"),
        }
    }
}

fn shown(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// Paths and modes, where a patch could do harm.

fn not_safe(why: String) -> anyhow::Error {
    anyhow::Error::new(ApplyError::Unsafe(why))
}

/// Only plain files may be in a patch. A symlink could point out of the
/// project, and a submodule brings in another repository.
fn check_mode(text: &[u8]) -> Result<()> {
    let digits = shown(text.trim_ascii());
    // `from_str_radix` would take a plus sign too.
    let mode = Some(digits.as_str())
        .filter(|digits| !digits.starts_with('+'))
        .and_then(|digits| u32::from_str_radix(digits, 8).ok())
        .ok_or_else(|| anyhow!("\"{digits}\" isn't a file mode"))?;
    match mode & 0o170000 {
        0o100000 => Ok(()),
        0o120000 => Err(not_safe("it creates or changes a symlink".into())),
        0o160000 => Err(not_safe("it creates or changes a submodule".into())),
        _ => Err(not_safe(format!("mode {digits} isn't a plain file"))),
    }
}

/// The path on a "diff --git" line when both sides name the same file. A
/// rename has two, and says them again on lines of their own.
fn same_path(names: &[u8]) -> Result<Option<PathBuf>> {
    let (old, new) = if names.starts_with(b"\"") {
        let (old, rest) = unquote(names)?;
        let Some(rest) = rest.strip_prefix(b" ") else {
            bail!("the \"diff --git\" line has only one path");
        };
        (old, unquote_whole(rest)?)
    } else if let Some(quote) = names.iter().position(|byte| *byte == b'"') {
        let old = names[..quote].strip_suffix(b" ").unwrap_or_default();
        (old.to_vec(), unquote_whole(&names[quote..])?)
    } else {
        let names = unquote_whole(names)?;
        // Spaces aren't quoted, so only the middle can part two equal paths.
        let (old, new) = names.split_at(names.len() / 2);
        let Some(new) = new.strip_prefix(b" ") else {
            return Ok(None);
        };
        (old.to_vec(), new.to_vec())
    };
    match (without_side(&old), without_side(&new)) {
        (Some(old), Some(new)) if old == new => safe_path(new).map(Some),
        _ => Ok(None),
    }
}

/// Reads what follows "--- " or "+++ ".
fn side(text: &[u8]) -> Result<Side> {
    // Git ends a path that has a space in it with a tab.
    let name = match text.iter().position(|byte| *byte == b'\t') {
        Some(tab) => unquote_whole(&text[..tab])?,
        None => unquote_whole(text)?,
    };
    if name == b"/dev/null" {
        return Ok(Side::Nothing);
    }
    match without_side(&name) {
        Some(path) => safe_path(path).map(Side::File),
        None if name.starts_with(b"/") => safe_path(&name).map(Side::File),
        None => bail!(
            "the path \"{}\" should start with a/ or b/, as git writes it",
            shown(&name)
        ),
    }
}

/// The path on a rename or copy line, which has no a/ or b/.
fn whole_path(text: &[u8]) -> Result<PathBuf> {
    safe_path(&unquote_whole(text)?)
}

/// Takes the a/ or b/ off a path.
fn without_side(name: &[u8]) -> Option<&[u8]> {
    match name {
        [side, b'/', path @ ..] if SIDE_LETTERS.contains(side) => Some(path),
        _ => None,
    }
}

/// Refuses every path that isn't a plain way down from the project's folder.
fn safe_path(path: &[u8]) -> Result<PathBuf> {
    let refused = |why: &str| {
        let name = shown(path);
        Err(not_safe(format!(
            "the path \"{}\" {why}",
            name.escape_debug()
        )))
    };
    if path.starts_with(b"/") {
        return refused("is outside the project");
    }
    if path.contains(&0) {
        return refused("isn't a proper path");
    }
    for part in path.split(|byte| *byte == b'/') {
        if part == b".." {
            return refused("leads out of its folder");
        }
        if part.is_empty() || part == b"." {
            return refused("isn't a proper path");
        }
        if is_git_folder(part) {
            return refused("is in git's own folder");
        }
    }
    Ok(PathBuf::from(OsString::from_vec(path.to_vec())))
}

/// Mac disks ignore case, and older ones ignore some invisible characters, so
/// ".GIT" is the same folder as ".git".
fn is_git_folder(part: &[u8]) -> bool {
    let name: String = shown(part)
        .chars()
        .filter(|letter| {
            !matches!(letter, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}')
                && !matches!(letter, '\u{206a}'..='\u{206f}' | '\u{feff}')
        })
        .collect();
    name.eq_ignore_ascii_case(".git")
}

/// A path that fills the rest of its line, quoted or not.
fn unquote_whole(text: &[u8]) -> Result<Vec<u8>> {
    if !text.starts_with(b"\"") {
        // Git quotes these, so something else wrote or changed the line.
        if text.iter().any(u8::is_ascii_control) {
            bail!(
                "the path \"{}\" has a control character in it, maybe because the diff's line ends were changed",
                shown(text).escape_debug()
            );
        }
        return Ok(text.to_vec());
    }
    let (name, rest) = unquote(text)?;
    if !rest.is_empty() {
        bail!("there is something after the path {}", shown(text));
    }
    Ok(name)
}

/// Reads a path in quotes, where git writes odd bytes as `\303` or `\t`, and
/// gives what follows it.
fn unquote(text: &[u8]) -> Result<(Vec<u8>, &[u8])> {
    let broken = || anyhow!("the quoted path {} is broken", shown(text));
    let octal = |digit: u8| (b'0'..=b'7').contains(&digit);
    let mut rest = text.strip_prefix(b"\"").ok_or_else(broken)?;
    let mut name = Vec::new();
    loop {
        match *rest {
            [b'"', ..] => return Ok((name, &rest[1..])),
            [b'\\', a @ b'0'..=b'3', b, c, ..] if octal(b) && octal(c) => {
                name.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                rest = &rest[4..];
            }
            [b'\\', letter, ..] => {
                name.push(escaped(letter).ok_or_else(broken)?);
                rest = &rest[2..];
            }
            [b'\\'] | [] => return Err(broken()),
            [byte, ..] => {
                name.push(byte);
                rest = &rest[1..];
            }
        }
    }
}

fn escaped(letter: u8) -> Option<u8> {
    Some(match letter {
        b'a' => 7,
        b'b' => 8,
        b't' => b'\t',
        b'n' => b'\n',
        b'v' => 11,
        b'f' => 12,
        b'r' => b'\r',
        b'"' | b'\\' => letter,
        _ => return None,
    })
}

// Running git.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    Back,
}

/// One patch about to meet one project.
struct Job<'a> {
    root: &'a Path,
    /// What git reads: a copy of the bytes that were checked, so nobody can
    /// change them in between.
    file: NamedTempFile,
    patch: Patch,
    /// The copies this takes back, see [`copies_as_moves`].
    copies: Vec<CopyBack>,
    direction: Direction,
    /// Where root is inside its repository, such as `app/`. Empty at the top
    /// and outside a repository.
    prefix: Vec<u8>,
}

impl<'a> Job<'a> {
    fn new(root: &'a Path, file: &Path, direction: Direction) -> Result<Self, ApplyError> {
        let mut diff = read_bytes(file).map_err(refusal)?;
        let mut sections = sections(&diff).map_err(refusal)?;
        if sections.is_empty() {
            return Err(broken("it has no changes in it".into()));
        }
        // A missing folder would look like a missing git below.
        if !fs::metadata(root)?.is_dir() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory).into());
        }
        let mut copies = Vec::new();
        if direction == Direction::Back {
            (diff, copies) = copies_as_moves(root, &diff, &mut sections);
        }
        let mut file = NamedTempFile::new()?;
        file.write_all(&diff)?;
        let files = sections.into_iter().map(|section| section.file);
        Ok(Job {
            root,
            file,
            patch: Patch {
                files: files.collect(),
            },
            copies,
            direction,
            prefix: prefix_of(root)?,
        })
    }

    /// Asks git whether everything fits, and which files it would change.
    ///
    /// Inside a bigger repository git takes the paths to start at its top, and
    /// silently skips what is outside the current folder. `--directory` puts
    /// root in front, and the comparison catches anything still left out.
    fn check(&self) -> Result<(), ApplyError> {
        let output = self.git_apply(&["--check", "--numstat", "-z"])?;
        if !output.status.success() {
            let (files, said) = self.complaints(&output.stderr);
            return Err(ApplyError::DoesntFit { files, said });
        }
        let entries = output.stdout.split(|byte| *byte == 0);
        let mut seen: Vec<&[u8]> = entries.filter(|entry| !entry.is_empty()).collect();
        seen.sort_unstable();
        let files = self.patch.files.iter();
        let mut expected: Vec<(Vec<u8>, &Path)> = files.map(|file| self.numstat(file)).collect();
        expected.sort_unstable();
        if expected.iter().map(|(entry, _)| entry).eq(seen.iter()) {
            return Ok(());
        }
        let missed = expected
            .iter()
            .filter(|(entry, _)| seen.binary_search(&entry.as_slice()).is_err());
        Err(ApplyError::DoesntFit {
            files: missed.map(|(_, path)| path.to_path_buf()).collect(),
            said: "git reads this patch differently, so nothing was changed".into(),
        })
    }

    fn run(&self) -> Result<(), ApplyError> {
        self.check()?;
        let before = Snapshot::take(self.root, &self.patch)?;
        let output = self.git_apply(&[])?;
        if !output.status.success() {
            // Git checks everything first, but a full disk or a locked folder
            // can still stop it halfway.
            let (_, said) = self.complaints(&output.stderr);
            return Err(io::Error::other(before.put_back(&said)).into());
        }
        let changed: Vec<PathBuf> = self
            .copies
            .iter()
            .filter(|copy| !copy.is_unchanged(self.root))
            .map(|copy| copy.path.clone())
            .collect();
        if !changed.is_empty() {
            return Err(ApplyError::DoesntFit {
                files: changed,
                said: before.put_back("the copy and the file it came from were changed since"),
            });
        }
        for copy in &self.copies {
            fs::remove_file(self.root.join(&copy.spare))?;
        }
        Ok(())
    }

    fn git_apply(&self, options: &[&str]) -> Result<Output, ApplyError> {
        let mut command = git(self.root);
        command.args(["-c", "apply.ignoreWhitespace=no"]);
        command.args(["apply", "--whitespace=nowarn"]);
        command.args(options);
        if self.direction == Direction::Back {
            command.arg("--reverse");
        }
        if !self.prefix.is_empty() {
            let mut directory = OsString::from("--directory=");
            directory.push(OsStr::from_bytes(&self.prefix));
            command.arg(directory);
        }
        run(command.arg("--").arg(self.file.path()))
    }

    /// The line `git apply --numstat` should print for a file.
    fn numstat<'b>(&self, file: &'b PatchFile) -> (Vec<u8>, &'b Path) {
        let (path, added, removed) = match self.direction {
            Direction::Forward => (&file.path, file.added, file.removed),
            Direction::Back => (
                file.from.as_ref().unwrap_or(&file.path),
                file.removed,
                file.added,
            ),
        };
        let mut entry = if file.binary {
            b"-\t-\t".to_vec()
        } else {
            format!("{added}\t{removed}\t").into_bytes()
        };
        entry.extend_from_slice(&self.prefix);
        entry.extend_from_slice(path.as_os_str().as_bytes());
        (entry, path)
    }

    /// The files git complained about, and its words.
    fn complaints(&self, stderr: &[u8]) -> (Vec<PathBuf>, String) {
        let prefix = shown(&self.prefix);
        let mut known: HashMap<String, &Path> = HashMap::new();
        for path in self.patch.files.iter().flat_map(PatchFile::paths) {
            known.insert(format!("{prefix}{}", path.to_string_lossy()), path);
        }
        let text = shown(stderr);
        let errors: Vec<&str> = text
            .lines()
            .filter_map(|line| {
                line.strip_prefix("error: ")
                    .or_else(|| line.strip_prefix("fatal: "))
            })
            .collect();
        let mut files: Vec<PathBuf> = errors
            .iter()
            .filter_map(|error| named_in(error, &known))
            .map(Path::to_path_buf)
            .collect();
        files.sort_unstable();
        files.dedup();
        let said = match errors.len() {
            0 => text.trim().to_string(),
            some => errors[..some.min(MAX_COMPLAINTS)].join("; "),
        };
        (files, said)
    }
}

/// A copy that is being taken back.
struct CopyBack {
    path: PathBuf,
    from: PathBuf,
    /// The name it is moved to before it is removed.
    spare: PathBuf,
}

impl CopyBack {
    /// Whether the copy, without the agent's changes, is still the file it was
    /// made from. If not, somebody's work would be lost with it.
    fn is_unchanged(&self, root: &Path) -> bool {
        let read = |path| fs::read(root.join(path));
        match (read(&self.spare), read(&self.from)) {
            (Ok(copy), Ok(original)) => copy == original,
            _ => false,
        }
    }
}

/// Rewrites every copy in the diff as a move from a name nobody uses.
///
/// Git can't take a copy back: it tries to make the original again and stops,
/// because that is still there. A move it can take back, checking the lines
/// on the way, and then the spare file is compared and removed.
fn copies_as_moves(root: &Path, diff: &[u8], sections: &mut [Section]) -> (Vec<u8>, Vec<CopyBack>) {
    let spare_names = unused_names(root, sections);
    let mut copies = Vec::new();
    let mut rewritten = Vec::with_capacity(diff.len());
    let mut done = 0;
    for (section, spare) in sections.iter_mut().zip(spare_names) {
        let file = &mut section.file;
        if file.kind != PatchKind::Copied {
            continue;
        }
        let Some(from) = file.from.replace(PathBuf::from(&spare)) else {
            continue;
        };
        rewritten.extend_from_slice(&diff[done..section.header.start]);
        for line in diff[section.header.clone()].split_inclusive(|byte| *byte == b'\n') {
            if line.starts_with(b"diff --git ") {
                rewritten.extend(format!("diff --git a/{spare} b/{spare}\n").bytes());
            } else if line.starts_with(b"copy from ") {
                rewritten.extend(format!("rename from {spare}\n").bytes());
            } else if let Some(path) = line.strip_prefix(b"copy to ") {
                rewritten.extend_from_slice(b"rename to ");
                rewritten.extend_from_slice(path);
            } else if line.starts_with(b"--- ") {
                rewritten.extend(format!("--- a/{spare}\n").bytes());
            } else {
                rewritten.extend_from_slice(line);
            }
        }
        done = section.header.end;
        copies.push(CopyBack {
            path: file.path.clone(),
            from,
            spare: PathBuf::from(spare),
        });
    }
    rewritten.extend_from_slice(&diff[done..]);
    (rewritten, copies)
}

/// A name for every section that is neither in the project nor in the patch.
fn unused_names(root: &Path, sections: &[Section]) -> Vec<String> {
    let taken: HashSet<PathBuf> = sections
        .iter()
        .flat_map(|section| section.file.paths())
        .filter_map(|path| path.iter().next())
        .map(PathBuf::from)
        .collect();
    (0..)
        .map(|number| format!(".likhai-copy-{number}"))
        .filter(|name| !taken.contains(Path::new(name)))
        .filter(|name| fs::symlink_metadata(root.join(name)).is_err())
        .take(sections.len())
        .collect()
}

impl PatchFile {
    /// Every path the patch touches for this file.
    fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.from.iter().chain([&self.path])
    }
}

/// The known path in one of git's complaints: `patch failed: path:3`,
/// `path: patch does not apply` or `cannot ... 'path' ...`.
fn named_in<'p>(error: &str, known: &HashMap<String, &'p Path>) -> Option<&'p Path> {
    let error = error.strip_prefix("patch failed: ").unwrap_or(error);
    let before_colons = error.match_indices(':').map(|(at, _)| &error[..at]);
    let in_quotes = error
        .find('\'')
        .zip(error.rfind('\''))
        .and_then(|(start, end)| error.get(start + 1..end));
    before_colons
        .chain(in_quotes)
        .find_map(|name| known.get(name).copied())
}

/// Turns an error of reading a patch into one for the caller of `check`.
fn refusal(error: anyhow::Error) -> ApplyError {
    let error = match error.downcast::<ApplyError>() {
        Ok(refused) => return refused,
        Err(error) => error,
    };
    let said = format!("{error:#}");
    match error.downcast_ref::<io::Error>() {
        Some(cause) => ApplyError::Io(io::Error::new(cause.kind(), said)),
        None => broken(said),
    }
}

fn broken(said: String) -> ApplyError {
    ApplyError::DoesntFit {
        files: Vec::new(),
        said,
    }
}

/// Git without a shell, without input, and deaf to settings that would point
/// it at another repository. It speaks English so its answers can be read.
fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .stdin(Stdio::null())
        .env("LC_ALL", "C")
        .args(["-c", "core.hooksPath=/dev/null"]);
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    command
}

fn run(command: &mut Command) -> Result<Output, ApplyError> {
    let output = command.output().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => ApplyError::NoGit,
        _ => ApplyError::Io(error),
    })?;
    // A Mac without the developer tools has a git that only says so.
    let missing =
        output.stderr.starts_with(b"xcrun: error") || output.stderr.starts_with(b"xcode-select: ");
    if missing && !output.status.success() {
        return Err(ApplyError::NoGit);
    }
    Ok(output)
}

/// Where root is inside its repository. Empty when it isn't in one, which is
/// also how `git apply` sees it then.
fn prefix_of(root: &Path) -> Result<Vec<u8>, ApplyError> {
    let output = run(git(root).args(["rev-parse", "--show-prefix"]))?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let prefix = output.stdout;
    Ok(prefix.strip_suffix(b"\n").unwrap_or(&prefix).to_vec())
}

/// The files of a patch as they were, for when git stops halfway.
struct Snapshot {
    files: BTreeMap<PathBuf, Option<(Vec<u8>, fs::Permissions)>>,
    /// Folders that weren't there, outermost first.
    missing_folders: Vec<PathBuf>,
}

impl Snapshot {
    fn take(root: &Path, patch: &Patch) -> io::Result<Snapshot> {
        let mut files = BTreeMap::new();
        let mut missing_folders = Vec::new();
        for path in patch.files.iter().flat_map(PatchFile::paths) {
            let full = root.join(path);
            let folders = full.ancestors().skip(1).take_while(|dir| *dir != root);
            missing_folders.extend(folders.filter(|dir| !dir.is_dir()).map(PathBuf::from));
            let content = match fs::symlink_metadata(&full) {
                Ok(meta) if meta.is_file() => Some((fs::read(&full)?, meta.permissions())),
                _ => None,
            };
            files.insert(full, content);
        }
        missing_folders.sort_unstable();
        missing_folders.dedup();
        Ok(Snapshot {
            files,
            missing_folders,
        })
    }

    /// Puts back what changed, and adds to the reason how that went.
    fn put_back(&self, reason: &str) -> String {
        match self.restore() {
            Ok(()) => format!("{reason}. Every file is as it was before"),
            Err(error) => format!("{reason}. Not every file could be put back: {error}"),
        }
    }

    /// Goes on after a failure and gives the first.
    fn restore(&self) -> io::Result<()> {
        let mut result = Ok(());
        for (path, _) in self.files.iter().filter(|(_, old)| old.is_none()) {
            if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir()) {
                result = result.and(fs::remove_file(path));
            }
        }
        for folder in self.missing_folders.iter().rev() {
            // Only an empty folder goes, so nobody else's files are lost.
            let _ = fs::remove_dir(folder);
        }
        for (path, old) in &self.files {
            if let Some((content, permissions)) = old {
                result = result.and(put_file_back(path, content, permissions));
            }
        }
        result
    }
}

fn put_file_back(path: &Path, content: &[u8], permissions: &fs::Permissions) -> io::Result<()> {
    if !fs::read(path).is_ok_and(|now| now == content) {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(path, content)?;
    }
    if fs::metadata(path)?.permissions() != *permissions {
        fs::set_permissions(path, permissions.clone())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(diff: &str) -> Patch {
        Patch::parse(diff.as_bytes()).unwrap()
    }

    fn only(diff: &str) -> PatchFile {
        let mut files = parse(diff).files;
        assert_eq!(files.len(), 1);
        files.remove(0)
    }

    fn refused(diff: &str) -> String {
        format!("{:#}", Patch::parse(diff.as_bytes()).unwrap_err())
    }

    /// Whether parse calls the diff unsafe, and not only broken.
    fn is_unsafe(diff: &str) -> bool {
        let error = Patch::parse(diff.as_bytes()).unwrap_err();
        matches!(error.downcast_ref(), Some(ApplyError::Unsafe(_)))
    }

    /// A change of one line, with a chosen first line.
    fn change(first_line: &str) -> String {
        format!("{first_line}\nindex 1..2 100644\n@@ -1 +1 @@\n-a\n+b\n")
    }

    #[test]
    fn numbers_the_lines_of_a_change() {
        let file = only(concat!(
            "diff --git a/src/x.rs b/src/x.rs\n",
            "index 111..222 100644\n",
            "--- a/src/x.rs\n",
            "+++ b/src/x.rs\n",
            "@@ -4,4 +4,5 @@ fn main() {\n",
            " one\n",
            "-two\n",
            "+2\n",
            "+2.5\n",
            "\n",
            " four\n",
            "@@ -20 +21 @@\n",
            "-x\n",
            "+y\n",
        ));
        assert_eq!(file.path, Path::new("src/x.rs"));
        assert_eq!(file.kind, PatchKind::Changed);
        assert_eq!((file.added, file.removed), (3, 2));
        assert_eq!(file.hunks[0].heading, "fn main() {");
        let numbers: Vec<_> = file.hunks[0]
            .lines
            .iter()
            .map(|line| (line.kind, line.text.as_str(), line.old, line.new))
            .collect();
        assert_eq!(
            numbers,
            [
                (LineKind::Same, "one", Some(4), Some(4)),
                (LineKind::Removed, "two", Some(5), None),
                (LineKind::Added, "2", None, Some(5)),
                (LineKind::Added, "2.5", None, Some(6)),
                (LineKind::Same, "", Some(6), Some(7)),
                (LineKind::Same, "four", Some(7), Some(8)),
            ]
        );
        assert_eq!((file.hunks[1].old_start, file.hunks[1].new_start), (20, 21));
        assert_eq!(file.hunks[1].heading, "");
    }

    #[test]
    fn counts_lines_that_look_like_headers() {
        let patch = parse(concat!(
            "diff --git a/x b/x\n",
            "--- a/x\n",
            "+++ b/x\n",
            "@@ -1,3 +1,2 @@\n",
            "--- a/x\n",
            "-@@ -1 +1 @@\n",
            "+++ b/x\n",
            " diff --git a/y b/y\n",
            "diff --git a/y b/y\n",
            "--- a/y\n",
            "+++ b/y\n",
            "@@ -1 +1 @@\n",
            "-1\n",
            "+2\n",
        ));
        assert_eq!(patch.files.len(), 2);
        let lines = &patch.files[0].hunks[0].lines;
        assert_eq!(lines[0].text, "-- a/x");
        assert_eq!(lines[2].text, "++ b/x");
        assert_eq!(patch.files[1].path, Path::new("y"));
    }

    #[test]
    fn reads_new_deleted_moved_and_mode_only_files() {
        let patch = parse(concat!(
            "diff --git a/n b/n\nnew file mode 100755\nindex 0..1\n",
            "--- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+n\n",
            "diff --git a/empty b/empty\nnew file mode 100644\nindex 0..1\n",
            "diff --git a/d b/d\ndeleted file mode 100644\nindex 1..0\n",
            "--- a/d\n+++ /dev/null\n@@ -1 +0,0 @@\n-d\n",
            "diff --git a/old name b/new\nsimilarity index 100%\n",
            "rename from old name\nrename to new\n",
            "diff --git a/one b/two\nsimilarity index 90%\n",
            "copy from one\ncopy to two\nindex 1..2 100644\n",
            "--- a/one\n+++ b/two\n@@ -1 +1 @@\n-1\n+2\n",
            "diff --git a/run b/run\nold mode 100644\nnew mode 100755\n",
        ));
        let kinds: Vec<_> = patch
            .files
            .iter()
            .map(|file| (file.path.to_str().unwrap(), file.kind, file.from.clone()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("n", PatchKind::New, None),
                ("empty", PatchKind::New, None),
                ("d", PatchKind::Deleted, None),
                ("new", PatchKind::Renamed, Some("old name".into())),
                ("two", PatchKind::Copied, Some("one".into())),
                ("run", PatchKind::ModeOnly, None),
            ]
        );
    }

    #[test]
    fn keeps_carriage_returns_and_marks_missing_newlines() {
        let file = only(concat!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n",
            "-old\r\n\\ No newline at end of file\n",
            "+new\r\n\\ No newline at end of file\n",
        ));
        let lines = &file.hunks[0].lines;
        assert_eq!(lines[0].text, "old\r");
        assert!(lines[0].no_newline && lines[1].no_newline);
    }

    #[test]
    fn shows_text_that_is_not_utf8() {
        let diff = b"diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-\xff\n+b\n";
        let patch = Patch::parse(diff).unwrap();
        assert_eq!(patch.files[0].hunks[0].lines[0].text, "\u{fffd}");
    }

    #[test]
    fn reads_quoted_paths_and_paths_with_spaces() {
        let quoted = r#"diff --git "a/\303\251 \"q\"\t.txt" "b/\303\251 \"q\"\t.txt""#;
        assert_eq!(only(&change(quoted)).path, Path::new("\u{e9} \"q\"\t.txt"));
        let spaces = concat!(
            "diff --git a/a b/a b/a b/a\n",
            "--- a/a b/a\t\n+++ b/a b/a\t\n@@ -1 +1 @@\n-a\n+b\n"
        );
        assert_eq!(only(spaces).path, Path::new("a b/a"));
    }

    #[test]
    fn reads_binary_files() {
        let patch = parse(concat!(
            "diff --git a/p.png b/p.png\nindex 1..2 100644\n",
            "Binary files a/p.png and b/p.png differ\n",
            "diff --git a/q b/q\nindex 1..2 100644\nGIT binary patch\n",
            "literal 1\nIcmZPo000310RR91\n\nliteral 1\nIcmZPo000310RR91\n\n",
            "diff --git a/x b/x\nold mode 100644\nnew mode 100755\n",
        ));
        let binary: Vec<_> = patch.files.iter().map(|file| file.binary).collect();
        assert_eq!(binary, [true, true, false]);
        assert_eq!(patch.files[1].kind, PatchKind::Changed);
    }

    #[test]
    fn skips_the_text_around_the_files() {
        let mail = format!(
            "From 123\nSubject: x\n---\n x | 2 +-\n\n{}-- \n2.55.0\n",
            change("diff --git a/x b/x")
        );
        assert_eq!(only(&mail).added, 1);
        assert_eq!(parse("").files, []);
        assert!(refused("I fixed it!\n").contains("isn't a git diff"));
    }

    #[test]
    fn refuses_paths_out_of_the_project() {
        for path in [
            "../x",
            "a/../../x",
            "/etc/passwd",
            ".git/config",
            ".GIT/hooks/pre-commit",
            "sub/.Git/config",
            ".g\u{200c}it/config",
            "./x",
            "a//x",
        ] {
            let same = change(&format!("diff --git a/{path} b/{path}"));
            assert!(is_unsafe(&same), "{path}");
            for how in ["rename", "copy"] {
                let from = format!("diff --git a/x b/y\n{how} from {path}\n{how} to y\n");
                let to = format!("diff --git a/x b/y\n{how} from x\n{how} to {path}\n");
                assert!(is_unsafe(&from) && is_unsafe(&to), "{path}");
            }
            let side = format!("diff --git a/x b/y\n--- a/{path}\n");
            assert!(is_unsafe(&side), "{path}");
        }
        assert!(is_unsafe("diff --git a/x b/x\n--- /etc/passwd\n"));
        let quoted = r#"diff --git "a/\056\056/x" "b/\056\056/x""#;
        assert!(is_unsafe(&change(quoted)));
        // Names that only resemble the bad ones are fine.
        for path in [".gitignore", "a..b", "...", ".github/x"] {
            only(&change(&format!("diff --git a/{path} b/{path}")));
        }
    }

    #[test]
    fn refuses_symlinks_and_submodules() {
        for mode in ["120000", "160000", "0120000"] {
            for line in ["new file mode", "deleted file mode", "new mode", "old mode"] {
                assert!(is_unsafe(&format!("diff --git a/x b/x\n{line} {mode}\n")));
            }
            let index = format!("diff --git a/x b/x\nindex 1..2 {mode}\n");
            assert!(is_unsafe(&index));
        }
    }

    #[test]
    fn refuses_what_git_would_read_differently() {
        let plain = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n";
        let hidden = format!("{}{plain}", change("diff --git a/y b/y"));
        assert!(refused(&hidden).contains("without a \"diff --git\" line"));
        assert!(refused(&format!("diff --git a/y b/y\n{plain}")).contains("two different ways"));
        let twice = "diff --git a/x b/x\nnew file mode 100644\ndeleted file mode 100644\n";
        assert!(refused(twice).contains("two different things"));
    }

    #[test]
    fn says_what_is_broken() {
        let start = "diff --git a/x b/x\n--- a/x\n+++ b/x\n";
        assert!(refused(start).contains("stops before the lines"));
        assert!(refused(&format!("{start}@@ -1,2 +1 @@\n-a\n")).contains("cut off"));
        assert!(refused(&format!("{start}@@ -1 +1,2 @@\n-a\n-b\n")).contains("more lines"));
        assert!(refused(&format!("{start}@@ -1 +1 @@\n*a\n")).contains("line 5"));
        let huge = "99999999999999999999999";
        assert!(refused(&format!("{start}@@ -{huge} +1 @@\n")).contains("proper"));
        assert!(refused("diff --git a/x b/x\r\nindex 1..2\r\n").contains("line ends"));
    }

    /// Run with `cargo test --release -p likhai-review -- --ignored`.
    #[test]
    #[ignore = "only means something in a release build"]
    fn parses_five_megabytes_quickly() {
        let mut diff = String::new();
        while diff.len() < 5 * 1024 * 1024 {
            let name = diff.len();
            diff.push_str(&format!(
                "diff --git a/{name} b/{name}\n@@ -1,99 +1,99 @@\n"
            ));
            for line in 0..99 {
                diff.push_str(&format!("-    let old = {line};\n+    let new = {line};\n"));
            }
        }
        let start = std::time::Instant::now();
        let patch = parse(&diff);
        let took = start.elapsed();
        println!("{} files in {took:?}", patch.files.len());
        assert!(took.as_millis() < 200, "took {took:?}");
    }
}
