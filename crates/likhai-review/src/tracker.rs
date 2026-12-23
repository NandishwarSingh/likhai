//! What a chat changed on disk, kept so each piece can be undone.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail};

use crate::hunks::{self, Hunk};
use crate::shadow::Old;

/// Files bigger than this are kept whole, without pieces.
const MAX_TEXT_BYTES: u64 = 5 * 1024 * 1024;
/// A NUL byte this early in a file makes it binary.
const NUL_SCAN: usize = 8 * 1024;

/// Which changes to look at: one message, or the whole chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Message(u64),
    Chat,
}

/// What happened to a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Added,
    Deleted,
    Modified,
    Renamed { from: PathBuf },
}

/// One file a chat changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: PathBuf,
    pub kind: Kind,
    pub binary: bool,
    pub hunks: Vec<Hunk>,
}

/// What an undo did, and what is left for the caller to do.
///
/// Undoing a file the chat added moves nothing to the Trash itself: it hands
/// back `delete` and leaves the file alone. For a rename `path` is the name
/// the file goes back to, and the file passed to `undo_file` is the one to
/// move to the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    pub path: PathBuf,
    pub wrote: bool,
    pub delete: bool,
}

/// A file as it was when the chat was about to change it.
#[derive(Debug, Clone)]
struct Stored {
    content: Option<Vec<u8>>,
    perms: Option<fs::Permissions>,
}

/// A file as it is, or as an undo leaves it.
#[derive(Debug, Clone)]
struct State {
    content: Option<Vec<u8>>,
    perms: Option<fs::Permissions>,
}

/// One undo, with both sides kept so it can be taken back.
#[derive(Debug, Clone)]
struct Step {
    entries: Vec<Entry>,
}

#[derive(Debug, Clone)]
struct Entry {
    path: PathBuf,
    before: State,
    after: State,
}

/// One file of a change: what it was, what it is, and where it came from.
struct Pending {
    path: PathBuf,
    old: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
    from: Option<PathBuf>,
}

/// What one chat changed, and what has been undone of it.
#[derive(Debug)]
pub struct Tracker {
    root: PathBuf,
    chat: BTreeMap<PathBuf, Stored>,
    messages: BTreeMap<u64, BTreeMap<PathBuf, Stored>>,
    order: Vec<u64>,
    history: Vec<Step>,
    position: usize,
}

impl Tracker {
    pub fn new(root: PathBuf) -> Self {
        Tracker {
            root,
            chat: BTreeMap::new(),
            messages: BTreeMap::new(),
            order: Vec::new(),
            history: Vec::new(),
            position: 0,
        }
    }

    /// Remembers a file as it is now, just before a message edits it.
    ///
    /// The content is kept once per message and once for the whole chat, so
    /// a second call for the same message changes nothing. A file that is not
    /// there is stored as missing.
    pub fn before(&mut self, message: u64, path: &Path) -> Result<()> {
        let full = self.full_path(path)?;
        let old = Old {
            content: read_content(&full)?,
            perms: perms_of(&full),
        };
        self.before_with(message, &full, old)
    }

    /// The same for a file that has changed already, with what it was.
    pub fn before_with(&mut self, message: u64, path: &Path, old: Old) -> Result<()> {
        let full = self.full_path(path)?;
        let stored = Stored {
            content: old.content,
            perms: old.perms,
        };
        if !self.order.contains(&message) {
            self.order.push(message);
        }
        self.messages
            .entry(message)
            .or_default()
            .entry(full.clone())
            .or_insert_with(|| stored.clone());
        self.chat.entry(full).or_insert(stored);
        Ok(())
    }

    /// Every file that changed, with the pieces of each change.
    pub fn changes(&self, scope: Scope) -> Vec<FileChange> {
        let mut changes: Vec<FileChange> = with_renames(self.pending(scope))
            .into_iter()
            .map(|file| {
                // A rename moved the same bytes, so there is nothing to show.
                let hunks = if file.from.is_some() {
                    Vec::new()
                } else {
                    pieces(&file.old, &file.new)
                };
                FileChange {
                    path: file.path,
                    kind: match file.from {
                        Some(from) => Kind::Renamed { from },
                        None => kind_of(&file.old, &file.new),
                    },
                    binary: looks_binary(&file.old) || looks_binary(&file.new),
                    hunks,
                }
            })
            .collect();
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        changes
    }

    /// Puts one piece of a change back on disk.
    pub fn undo_hunk(&mut self, scope: Scope, path: &Path, id: u64) -> Result<()> {
        let full = self.full_path(path)?;
        let stored = self
            .stored_for(scope, &full)
            .ok_or_else(|| anyhow!("{} was not changed by this chat", full.display()))?;
        let current = read_content(&full)?
            .ok_or_else(|| anyhow!("{} is not on disk any more", full.display()))?;
        if looks_binary(&stored.content) || looks_binary(&Some(current.clone())) {
            bail!("{} is binary and has no pieces", full.display());
        }

        // The pieces shown are those between the two sides of the change. The
        // file on disk is the new side, unless something changed it later.
        let old = text_of(&stored.content)?;
        let now = text_of(&Some(current.clone()))?;
        let shown = self
            .new_side(scope, &full)
            .ok_or_else(|| anyhow!("{} can't be read", full.display()))?;
        let new = text_of(&shown)?;
        let undone = if new == now {
            hunks::undo(&old, &new, id)?
        } else {
            let piece = hunks::hunks(&old, &new)
                .into_iter()
                .find(|hunk| hunk.id == id)
                .ok_or(hunks::UndoError::UnknownHunk)?;
            hunks::undo_in_edited(&piece, &now)?
        };

        let perms = perms_of(&full);
        self.write_step(Step {
            entries: vec![Entry {
                path: full,
                before: State {
                    content: Some(current),
                    perms: perms.clone(),
                },
                after: State {
                    content: Some(undone.into_bytes()),
                    perms,
                },
            }],
        })
    }

    /// Puts a whole file back as it was before the change.
    pub fn undo_file(&mut self, scope: Scope, path: &Path) -> Result<Undone> {
        let full = self.full_path(path)?;
        let change = self
            .changes(scope)
            .into_iter()
            .find(|change| change.path == full)
            .ok_or_else(|| anyhow!("{} has not changed", full.display()))?;

        // A rename goes back to its old name; every other file stays put.
        let restored = match &change.kind {
            Kind::Renamed { from } => Some(from.clone()),
            _ => None,
        };

        let mut entries: Vec<Entry> = Vec::new();
        if let Some(from) = &restored {
            let stored = self
                .stored_for(scope, from)
                .ok_or_else(|| anyhow!("{} was not changed by this chat", from.display()))?;
            entries.push(Entry {
                path: from.clone(),
                before: State {
                    content: read_content(from)?,
                    perms: perms_of(from),
                },
                after: State {
                    content: stored.content,
                    perms: stored.perms,
                },
            });
            entries.push(Entry {
                path: full.clone(),
                before: State {
                    content: read_content(&full)?,
                    perms: perms_of(&full),
                },
                after: State {
                    content: None,
                    perms: None,
                },
            });
        } else {
            let stored = self
                .stored_for(scope, &full)
                .ok_or_else(|| anyhow!("{} was not changed by this chat", full.display()))?;
            entries.push(Entry {
                path: full.clone(),
                before: State {
                    content: read_content(&full)?,
                    perms: perms_of(&full),
                },
                after: State {
                    content: stored.content.clone(),
                    perms: perms_of(&full).or(stored.perms),
                },
            });
        }

        let undone = Undone {
            path: restored.unwrap_or(full),
            wrote: entries.iter().any(|entry| entry.after.content.is_some()),
            delete: entries.iter().any(|entry| entry.after.content.is_none()),
        };
        self.write_step(Step { entries })?;
        Ok(undone)
    }

    /// Takes back the last undo, and after that the one before it. Gives the
    /// files it wrote.
    pub fn redo(&mut self) -> Result<Vec<PathBuf>> {
        if self.position == 0 {
            return Ok(Vec::new());
        }
        let step = self.history[self.position - 1].clone();
        for entry in &step.entries {
            // What was left for the Trash may be there or not. Anything else
            // that isn't as the undo left it was changed since.
            let now = read_content(&entry.path)?;
            if entry.after.content.is_some() && now != entry.after.content {
                bail!("{} was changed after the undo", entry.path.display());
            }
        }
        for entry in &step.entries {
            apply(&entry.path, &entry.before, true)?;
        }
        self.position -= 1;
        Ok(step.entries.into_iter().map(|entry| entry.path).collect())
    }

    /// How many undos can still be taken back.
    pub fn undone(&self) -> usize {
        self.position
    }

    /// Applies an undo, and forgets the undos a redo has already taken back.
    fn write_step(&mut self, step: Step) -> Result<()> {
        for entry in &step.entries {
            apply(&entry.path, &entry.after, false)?;
        }
        self.history.truncate(self.position);
        self.history.push(step);
        self.position += 1;
        Ok(())
    }

    /// The files of a change, with what they were and what they are now.
    fn pending(&self, scope: Scope) -> Vec<Pending> {
        let known: Vec<(&PathBuf, &Stored)> = match scope {
            Scope::Chat => self.chat.iter().collect(),
            Scope::Message(message) => match self.messages.get(&message) {
                Some(per_message) => per_message.iter().collect(),
                None => Vec::new(),
            },
        };
        known
            .into_iter()
            .filter_map(|(path, stored)| {
                let new = self.new_side(scope, path)?;
                if stored.content == new {
                    return None;
                }
                Some(Pending {
                    path: path.clone(),
                    old: stored.content.clone(),
                    new,
                    from: None,
                })
            })
            .collect()
    }

    /// What a change is compared with: the next message's copy, or the disk.
    fn new_side(&self, scope: Scope, path: &Path) -> Option<Option<Vec<u8>>> {
        match scope {
            Scope::Chat => read_content(path).ok(),
            Scope::Message(message) => match self.next_stored(message, path) {
                Some(content) => Some(content),
                None => read_content(path).ok(),
            },
        }
    }

    /// What the next message stored for a file, if another one did.
    fn next_stored(&self, message: u64, path: &Path) -> Option<Option<Vec<u8>>> {
        let at = self.order.iter().position(|id| *id == message)?;
        self.order[at + 1..]
            .iter()
            .find_map(|id| self.messages.get(id)?.get(path))
            .map(|stored| stored.content.clone())
    }

    fn stored_for(&self, scope: Scope, path: &Path) -> Option<Stored> {
        match scope {
            Scope::Chat => self.chat.get(path).cloned(),
            Scope::Message(message) => self.messages.get(&message)?.get(path).cloned(),
        }
    }

    /// The path a file is known by, refused when it leaves the root.
    fn full_path(&self, path: &Path) -> Result<PathBuf> {
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.root.join(path)
        };
        check_inside(&self.root, &full)?;
        Ok(full)
    }
}

fn kind_of(old: &Option<Vec<u8>>, new: &Option<Vec<u8>>) -> Kind {
    match (old, new) {
        (None, Some(_)) => Kind::Added,
        (Some(_), None) => Kind::Deleted,
        _ => Kind::Modified,
    }
}

/// A deleted file and an added file with the same content become one rename.
fn with_renames(mut files: Vec<Pending>) -> Vec<Pending> {
    let mut added: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
    for (index, file) in files.iter().enumerate() {
        if file.old.is_none()
            && let Some(bytes) = file.new.as_ref().filter(|bytes| !bytes.is_empty())
        {
            added.entry(bytes.clone()).or_default().push(index);
        }
    }
    if added.is_empty() {
        return files;
    }

    let mut gone: Vec<usize> = Vec::new();
    let mut taken: Vec<usize> = Vec::new();
    for index in 0..files.len() {
        if files[index].new.is_some() {
            continue;
        }
        let Some(old) = files[index].old.clone() else {
            continue;
        };
        let Some(waiting) = added.get_mut(&old) else {
            continue;
        };
        let Some(place) = waiting.iter().position(|at| !taken.contains(at)) else {
            continue;
        };
        let at = waiting.remove(place);
        taken.push(at);
        gone.push(index);
        let from = files[index].path.clone();
        files[at].from = Some(from);
    }

    let mut kept: Vec<Pending> = Vec::new();
    for (index, file) in files.into_iter().enumerate() {
        if !gone.contains(&index) {
            kept.push(file);
        }
    }
    kept
}

fn pieces(old: &Option<Vec<u8>>, new: &Option<Vec<u8>>) -> Vec<Hunk> {
    if looks_binary(old) || looks_binary(new) {
        return Vec::new();
    }
    match (text_of(old), text_of(new)) {
        (Ok(old), Ok(new)) => hunks::hunks(&old, &new),
        _ => Vec::new(),
    }
}

fn text_of(content: &Option<Vec<u8>>) -> Result<String> {
    match content {
        None => Ok(String::new()),
        Some(bytes) => String::from_utf8(bytes.clone()).context("the file is not text"),
    }
}

fn looks_binary(content: &Option<Vec<u8>>) -> bool {
    content.as_deref().is_some_and(|bytes| {
        bytes.len() as u64 > MAX_TEXT_BYTES
            || bytes[..bytes.len().min(NUL_SCAN)].contains(&0)
            || std::str::from_utf8(bytes).is_err()
    })
}

/// Refuses a path outside the root, and a symlink that leaves it.
fn check_inside(root: &Path, path: &Path) -> Result<()> {
    let real_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut existing = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    let real = loop {
        match fs::canonicalize(&existing) {
            Ok(real) => break real,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let name = existing
                    .file_name()
                    .ok_or_else(|| anyhow!("{} is not inside the project", path.display()))?
                    .to_os_string();
                let parent = existing
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .ok_or_else(|| anyhow!("{} is not inside the project", path.display()))?;
                tail.push(name);
                existing = parent.to_path_buf();
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", existing.display()));
            }
        }
    };

    let mut full = real;
    for name in tail.iter().rev() {
        full.push(name);
    }
    if !full.starts_with(&real_root) {
        bail!("{} is outside the project", path.display());
    }
    // A link whose target is missing cannot be checked, so it is refused.
    if fs::symlink_metadata(&full).is_ok_and(|meta| meta.file_type().is_symlink()) {
        bail!("{} is a link that cannot be followed", path.display());
    }
    Ok(())
}

fn read_content(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn perms_of(path: &Path) -> Option<fs::Permissions> {
    fs::metadata(path).ok().map(|meta| meta.permissions())
}

/// Writes a file in one piece: a temp file beside it, synced, then renamed.
fn write_atomic(path: &Path, content: &[u8], perms: Option<&fs::Permissions>) -> Result<()> {
    // A link stays a link: the file it points at is the one replaced.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("{} has no folder", path.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} is not a file", path.display()))?;
    let temp = dir.join(format!(
        ".{}.{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        next_temp_number()
    ));

    let written = (|| -> Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(content)?;
        file.sync_all()?;
        if let Some(perms) = perms {
            fs::set_permissions(&temp, perms.clone())?;
        }
        fs::rename(&temp, path)?;
        if let Ok(folder) = fs::File::open(dir) {
            let _ = folder.sync_all();
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written.with_context(|| format!("cannot write {}", path.display()))
}

fn next_temp_number() -> u64 {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    COUNT.fetch_add(1, Ordering::Relaxed)
}

/// Puts one file into a state. Deleting is left to the caller unless asked.
fn apply(path: &Path, state: &State, delete: bool) -> Result<()> {
    match &state.content {
        Some(bytes) => write_atomic(path, bytes, state.perms.as_ref()),
        None if delete => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("cannot remove {}", path.display())),
        },
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    struct Project {
        dir: tempfile::TempDir,
        tracker: Tracker,
    }

    fn project() -> Project {
        let dir = tempfile::tempdir().unwrap();
        let tracker = Tracker::new(dir.path().to_path_buf());
        Project { dir, tracker }
    }

    impl Project {
        fn at(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn read(&self, name: &str) -> Option<String> {
            fs::read_to_string(self.at(name)).ok()
        }

        /// What a chat does: say which file is next, then change it.
        fn edit(&mut self, message: u64, name: &str, text: Option<&str>) {
            let path = self.at(name);
            self.tracker.before(message, &path).unwrap();
            match text {
                Some(text) => fs::write(path, text).unwrap(),
                None => fs::remove_file(path).unwrap(),
            }
        }

        fn kinds(&self, scope: Scope) -> Vec<(String, Kind)> {
            self.tracker
                .changes(scope)
                .into_iter()
                .map(|c| {
                    let name = c.path.strip_prefix(self.dir.path()).unwrap();
                    (name.to_string_lossy().into_owned(), c.kind)
                })
                .collect()
        }

        fn leftovers(&self) -> usize {
            fs::read_dir(self.dir.path())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                .count()
        }
    }

    #[test]
    fn a_change_is_seen_per_message_and_for_the_whole_chat() {
        let mut p = project();
        fs::write(p.at("a"), "one\ntwo\n").unwrap();
        p.edit(1, "a", Some("ONE\ntwo\n"));
        p.edit(2, "a", Some("ONE\nTWO\n"));
        let texts = |scope| {
            let changes = p.tracker.changes(scope);
            assert_eq!(changes.len(), 1);
            changes[0]
                .hunks
                .iter()
                .map(|h| (h.old_text.clone(), h.new_text.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts(Scope::Message(1)),
            [("one\n".to_owned(), "ONE\n".to_owned())]
        );
        assert_eq!(
            texts(Scope::Message(2)),
            [("two\n".to_owned(), "TWO\n".to_owned())]
        );
        assert_eq!(
            texts(Scope::Chat),
            [("one\ntwo\n".to_owned(), "ONE\nTWO\n".to_owned())]
        );
    }

    #[test]
    fn new_deleted_and_renamed_files_are_told_apart() {
        let mut p = project();
        fs::write(p.at("gone"), "bye\n").unwrap();
        fs::write(p.at("old name"), "same text\n").unwrap();
        fs::write(p.at("untouched"), "x\n").unwrap();
        p.edit(1, "new", Some("hello\n"));
        p.edit(1, "gone", None);
        p.edit(1, "old name", None);
        p.edit(1, "new name", Some("same text\n"));
        p.tracker
            .before(1, &p.dir.path().join("untouched"))
            .unwrap();
        let from = p.at("old name");
        assert_eq!(
            p.kinds(Scope::Chat),
            [
                ("gone".to_owned(), Kind::Deleted),
                ("new".to_owned(), Kind::Added),
                ("new name".to_owned(), Kind::Renamed { from }),
            ]
        );
    }

    #[test]
    fn one_piece_goes_back_and_can_be_redone() {
        let mut p = project();
        let old = "a\nb\nc\nd\ne\n";
        let new = "A\nb\nc\nd\nE\n";
        fs::write(p.at("f"), old).unwrap();
        p.edit(1, "f", Some(new));
        let path = p.at("f");
        let first = p.tracker.changes(Scope::Chat)[0].hunks[0].id;
        p.tracker.undo_hunk(Scope::Chat, &path, first).unwrap();
        assert_eq!(p.read("f").unwrap(), "a\nb\nc\nd\nE\n");
        p.tracker.redo().unwrap();
        assert_eq!(p.read("f").unwrap(), new);
        // Nothing left to take back.
        p.tracker.redo().unwrap();
        assert_eq!(p.read("f").unwrap(), new);
        assert_eq!(p.leftovers(), 0);
    }

    #[test]
    fn a_piece_goes_back_in_a_file_edited_since() {
        let mut p = project();
        fs::write(p.at("f"), "a\nb\nc\nd\ne\n").unwrap();
        p.edit(1, "f", Some("a\nB\nc\nd\ne\n"));
        fs::write(p.at("f"), "mine\na\nB\nc\nd\ne\nmine too\n").unwrap();
        let path = p.at("f");
        let changes = p.tracker.changes(Scope::Chat);
        let id = changes[0]
            .hunks
            .iter()
            .find(|h| h.new_text == "B\n")
            .unwrap()
            .id;
        p.tracker.undo_hunk(Scope::Chat, &path, id).unwrap();
        assert_eq!(p.read("f").unwrap(), "mine\na\nb\nc\nd\ne\nmine too\n");
    }

    #[test]
    fn a_piece_of_an_earlier_message_goes_back_alone() {
        let mut p = project();
        fs::write(p.at("f"), "a\nb\nc\nd\ne\n").unwrap();
        p.edit(1, "f", Some("a\nB\nc\nd\ne\n"));
        p.edit(2, "f", Some("top\na\nB\nc\nD\ne\n"));
        let path = p.at("f");
        let id = p.tracker.changes(Scope::Message(1))[0].hunks[0].id;
        p.tracker.undo_hunk(Scope::Message(1), &path, id).unwrap();
        assert_eq!(p.read("f").unwrap(), "top\na\nb\nc\nD\ne\n");
    }

    #[test]
    fn redo_refuses_a_file_that_changed_after_the_undo() {
        let mut p = project();
        fs::write(p.at("f"), "a\nb\n").unwrap();
        p.edit(1, "f", Some("a\nB\n"));
        let path = p.at("f");
        p.tracker.undo_file(Scope::Chat, &path).unwrap();
        fs::write(&path, "a\nb\nwritten by hand\n").unwrap();
        assert!(p.tracker.redo().is_err());
        assert_eq!(p.read("f").unwrap(), "a\nb\nwritten by hand\n");
    }

    #[test]
    fn whole_files_go_back_whatever_happened_to_them() {
        let mut p = project();
        fs::write(p.at("gone"), "bye\n").unwrap();
        fs::write(p.at("old"), "same\n").unwrap();
        p.edit(1, "new", Some("hello\n"));
        p.edit(1, "gone", None);
        p.edit(1, "old", None);
        p.edit(1, "moved", Some("same\n"));

        let gone = p.at("gone");
        let undone = p.tracker.undo_file(Scope::Chat, &gone).unwrap();
        assert!(undone.wrote && !undone.delete);
        assert_eq!(p.read("gone").unwrap(), "bye\n");

        // The caller moves what has to go to the Trash.
        let new = p.at("new");
        let undone = p.tracker.undo_file(Scope::Chat, &new).unwrap();
        assert!(undone.delete && !undone.wrote);
        assert!(new.exists());

        let moved = p.at("moved");
        let undone = p.tracker.undo_file(Scope::Chat, &moved).unwrap();
        assert_eq!(undone.path, p.at("old"));
        assert_eq!(p.read("old").unwrap(), "same\n");
    }

    #[test]
    fn permissions_and_links_survive() {
        let mut p = project();
        fs::write(p.at("run.sh"), "echo a\n").unwrap();
        fs::set_permissions(p.at("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("run.sh", p.at("link")).unwrap();
        p.edit(1, "link", Some("echo b\n"));
        let link = p.at("link");
        p.tracker.undo_file(Scope::Chat, &link).unwrap();
        assert_eq!(p.read("run.sh").unwrap(), "echo a\n");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        let mode = fs::metadata(p.at("run.sh")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn nothing_outside_the_project_is_touched() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "x").unwrap();
        let mut p = project();
        std::os::unix::fs::symlink(outside.path(), p.at("way-out")).unwrap();
        for path in [
            outside.path().join("secret"),
            p.at("../escape"),
            p.at("way-out/secret"),
        ] {
            assert!(p.tracker.before(1, &path).is_err(), "{}", path.display());
        }
    }

    #[test]
    fn binary_files_change_without_pieces() {
        let mut p = project();
        fs::write(p.at("b"), [0, 159, 146, 150]).unwrap();
        let path = p.at("b");
        p.tracker.before(1, &path).unwrap();
        fs::write(&path, [0, 1, 2]).unwrap();
        let changes = p.tracker.changes(Scope::Chat);
        assert!(changes[0].binary && changes[0].hunks.is_empty());
        p.tracker.undo_file(Scope::Chat, &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), [0, 159, 146, 150]);
    }
}
