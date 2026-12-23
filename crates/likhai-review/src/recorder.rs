//! Who changed what. Chats tell when a tool starts and ends, and this finds
//! out which files it changed and how they were.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result};

use crate::shadow::{Old, Shadow};
use crate::tracker::{FileChange, Scope, Tracker, Undone};

/// What a tool can change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    Nothing,
    /// It names its file.
    File(PathBuf),
    /// A command, which can change anything.
    Anything,
}

/// A place that was just changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touched {
    pub path: PathBuf,
    /// The first line that is different, from 1. None when it was deleted or
    /// isn't text.
    pub line: Option<usize>,
}

struct Running {
    id: String,
    chat: u64,
    message: u64,
    reach: Reach,
    /// How the files were that have changed since it started.
    seen: BTreeMap<PathBuf, Old>,
}

struct State {
    shadow: Shadow,
    running: Vec<Running>,
}

/// One for each project, shared by its chats. Everything here reads the disk,
/// so it belongs on a background thread.
pub struct Recorder {
    root: PathBuf,
    state: Mutex<State>,
    trackers: Mutex<HashMap<u64, Tracker>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    /// Every change since the last look belongs to what is running now. When
    /// that is more than one command, nobody can tell them apart.
    fn look(&mut self) {
        for (path, old) in self.shadow.refresh() {
            for running in &mut self.running {
                if running.reach == Reach::Anything {
                    running
                        .seen
                        .entry(path.clone())
                        .or_insert_with(|| old.clone());
                }
            }
        }
    }
}

impl Recorder {
    /// `folder` is for copies of the project's files, and must be its own.
    /// With `blind` it makes none, for a folder nobody wants to read through.
    /// Then only the edits that name their file are seen.
    pub fn new(root: PathBuf, folder: PathBuf, blind: bool) -> Self {
        Self {
            state: Mutex::new(State {
                shadow: Shadow::new(root.clone(), folder, blind),
                running: Vec::new(),
            }),
            trackers: Mutex::default(),
            root,
        }
    }

    /// Makes the first copies, so that the first command doesn't wait for them.
    pub fn prepare(&self) {
        lock(&self.state).look();
    }

    /// Call it before a tool starts, which has to wait until this returns.
    pub fn before(&self, chat: u64, message: u64, id: &str, reach: Reach) {
        let mut state = lock(&self.state);
        let mut seen = BTreeMap::new();
        match &reach {
            Reach::Nothing => return,
            Reach::File(path) => {
                let path = real(&self.root.join(path));
                if let Some(old) = Old::read(&path) {
                    seen.insert(path, old);
                }
            }
            Reach::Anything => state.look(),
        }
        state.running.push(Running {
            id: id.to_owned(),
            chat,
            message,
            reach,
            seen,
        });
    }

    /// The user let it go on after a while. What changed in the meantime
    /// wasn't its doing.
    pub fn allowed(&self, id: &str) {
        let mut state = lock(&self.state);
        let is_it = |running: &&mut Running| running.id == id;
        let Some(running) = state.running.iter_mut().find(is_it) else {
            return;
        };
        if running.reach != Reach::Anything {
            for (path, old) in &mut running.seen {
                if let Some(now) = Old::read(path) {
                    *old = now;
                }
            }
            return;
        }
        state.look();
        if let Some(running) = state.running.iter_mut().find(is_it) {
            running.seen.clear();
        }
    }

    /// It never ran.
    pub fn denied(&self, id: &str) {
        lock(&self.state).running.retain(|running| running.id != id);
    }

    /// The tool is done, whether it worked or not. Gives what it changed.
    pub fn after(&self, id: &str) -> Vec<Touched> {
        self.end(|running| running.id == id)
    }

    /// A reply is over, also when it was stopped in the middle of something.
    /// The next one may have started already.
    pub fn end_turn(&self, chat: u64, message: u64) -> Vec<Touched> {
        self.end(|running| running.chat == chat && running.message <= message)
    }

    fn end(&self, is_over: impl Fn(&Running) -> bool) -> Vec<Touched> {
        let mut state = lock(&self.state);
        let mut over = state.running.iter().filter(|running| is_over(running));
        if over.any(|running| running.reach == Reach::Anything) {
            state.look();
        }
        let (ended, running) = std::mem::take(&mut state.running)
            .into_iter()
            .partition(is_over);
        state.running = running;
        let mut touched = Vec::new();
        for running in ended {
            let mut trackers = lock(&self.trackers);
            let tracker = trackers
                .entry(running.chat)
                .or_insert_with(|| Tracker::new(self.root.clone()));
            for (path, old) in running.seen {
                let Some(now) = Old::read(&path) else {
                    continue;
                };
                if matches!(running.reach, Reach::File(_)) {
                    state.shadow.update(&path);
                }
                if now.content == old.content {
                    continue;
                }
                let before = old.content.as_deref().unwrap_or_default();
                let text = now.content.filter(|now| std::str::from_utf8(now).is_ok());
                let line = text.map(|now| first_difference(before, &now));
                // Outside the project, which isn't ours to show.
                if tracker.before_with(running.message, &path, old).is_ok() {
                    touched.push(Touched { path, line });
                }
            }
        }
        touched
    }

    /// The user saved this file, so it's nobody else's change.
    pub fn saved(&self, path: &Path) {
        lock(&self.state).shadow.update(path);
    }

    /// Whether the project is too large to see what commands change.
    pub fn is_blind(&self) -> bool {
        lock(&self.state).shadow.is_blind()
    }

    /// Forgets a chat that is closed.
    pub fn forget(&self, chat: u64) {
        lock(&self.state)
            .running
            .retain(|running| running.chat != chat);
        lock(&self.trackers).remove(&chat);
    }

    pub fn changes(&self, chat: u64, scope: Scope) -> Vec<FileChange> {
        let trackers = lock(&self.trackers);
        let tracker = trackers.get(&chat);
        tracker.map_or_else(Vec::new, |tracker| tracker.changes(scope))
    }

    /// How many undos can still be taken back.
    pub fn undone(&self, chat: u64) -> usize {
        lock(&self.trackers).get(&chat).map_or(0, Tracker::undone)
    }

    pub fn undo_piece(&self, chat: u64, scope: Scope, path: &Path, id: u64) -> Result<()> {
        self.undo(chat, |tracker| tracker.undo_hunk(scope, path, id))?;
        self.saved(path);
        Ok(())
    }

    /// See [`Undone`] for what is left to do.
    pub fn undo_file(&self, chat: u64, scope: Scope, path: &Path) -> Result<Undone> {
        let undone = self.undo(chat, |tracker| tracker.undo_file(scope, path))?;
        self.saved(path);
        self.saved(&undone.path);
        Ok(undone)
    }

    /// Takes the last undo back, and gives the files that are different now.
    pub fn redo(&self, chat: u64) -> Result<Vec<PathBuf>> {
        let paths = self.undo(chat, Tracker::redo)?;
        for path in &paths {
            self.saved(path);
        }
        Ok(paths)
    }

    fn undo<T>(&self, chat: u64, act: impl FnOnce(&mut Tracker) -> Result<T>) -> Result<T> {
        let mut trackers = lock(&self.trackers);
        let tracker = trackers.get_mut(&chat);
        act(tracker.context("this chat hasn't changed anything")?)
    }
}

/// The path without links in it, also when the file isn't there yet.
fn real(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => real(parent).join(name),
        _ => path.to_owned(),
    }
}

/// The first line that isn't the same, counted in the new text.
fn first_difference(old: &[u8], new: &[u8]) -> usize {
    let same = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    1 + new[..same].iter().filter(|byte| **byte == b'\n').count()
}
