//! Copies of a project's files, to know what a command changed. A command can
//! change anything, and nobody says what it will be.
//!
//! On a Mac's own disk a copy shares its data with the file until one of them
//! changes, so the copies take next to no time or space.

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

/// With more files than this only the edits that name their file are seen.
const MAX_FILES: usize = 40_000;
/// Nobody reads a change in a file larger than this.
const MAX_BYTES: u64 = 20 * 1024 * 1024;
const THREADS: usize = 8;

/// A file as it was. Without content it wasn't there.
#[derive(Debug, Clone, Default)]
pub struct Old {
    pub content: Option<Vec<u8>>,
    pub perms: Option<Permissions>,
}

impl Old {
    /// The file as it is now.
    pub fn read(path: &Path) -> Option<Self> {
        match fs::read(path) {
            Ok(content) => Some(Self {
                content: Some(content),
                perms: fs::metadata(path).ok().map(|data| data.permissions()),
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(Self::default()),
            Err(_) => None,
        }
    }
}

/// Differs whenever a file was written, replaced, moved or had its rights
/// changed, also when a program puts the old time back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    inode: u64,
    size: u64,
    written: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(data: &Metadata) -> Self {
        Self {
            inode: data.ino(),
            size: data.size(),
            written: (data.mtime(), data.mtime_nsec()),
            changed: (data.ctime(), data.ctime_nsec()),
        }
    }
}

struct Kept {
    stamp: Stamp,
    perms: Permissions,
    /// None when the file is too large, or can't be read.
    copy: Option<PathBuf>,
}

pub struct Shadow {
    root: PathBuf,
    /// Belongs to this alone, and goes away with it.
    folder: PathBuf,
    kept: HashMap<PathBuf, Kept>,
    names: AtomicU64,
    /// When the copies were last brought up to date.
    looked: Option<(i64, i64)>,
    too_many: bool,
}

impl Shadow {
    /// Nothing is read or written before the first [`Shadow::refresh`], and
    /// never when it's `blind`.
    pub fn new(root: PathBuf, folder: PathBuf, blind: bool) -> Self {
        Self {
            root,
            folder,
            kept: HashMap::new(),
            names: AtomicU64::new(0),
            looked: None,
            too_many: blind,
        }
    }

    /// Whether the project is too large to copy.
    pub fn is_blind(&self) -> bool {
        self.too_many
    }

    /// Brings the copies up to date, and tells which files changed since the
    /// last time and how they were. The first time tells nothing.
    pub fn refresh(&mut self) -> Vec<(PathBuf, Old)> {
        if self.too_many || fs::create_dir_all(&self.folder).is_err() {
            return Vec::new();
        }
        let now = file_time(&self.folder);
        let Some(files) = likhai_files::listing::list(&self.root, MAX_FILES) else {
            self.too_many = true;
            self.kept.clear();
            _ = fs::remove_dir_all(&self.folder);
            return Vec::new();
        };
        let mut changed = Vec::new();
        let mut to_copy = Vec::new();
        let mut there = HashSet::with_capacity(files.len());
        for (path, data) in files {
            let stamp = Stamp::of(&data);
            match self.kept.get(&path) {
                Some(kept) if kept.stamp == stamp => {}
                Some(kept) => {
                    if let Some(content) = kept.copy.as_ref().and_then(|copy| fs::read(copy).ok()) {
                        let old = Old {
                            content: Some(content),
                            perms: Some(kept.perms.clone()),
                        };
                        changed.push((path.clone(), old));
                    }
                    to_copy.push((path.clone(), data));
                }
                None => {
                    // A file can also turn up because it isn't ignored any
                    // more. That one didn't change.
                    if self.looked.is_some_and(|looked| stamp.changed >= looked) {
                        changed.push((path.clone(), Old::default()));
                    }
                    to_copy.push((path.clone(), data));
                }
            }
            there.insert(path);
        }
        let gone: Vec<PathBuf> = self
            .kept
            .keys()
            .filter(|path| !there.contains(*path))
            .cloned()
            .collect();
        for path in gone {
            let Some(kept) = self.kept.remove(&path) else {
                continue;
            };
            // Still there means it's ignored now.
            let is_gone = path.symlink_metadata().is_err();
            if let Some(copy) = kept.copy {
                if is_gone && let Ok(content) = fs::read(&copy) {
                    let old = Old {
                        content: Some(content),
                        perms: Some(kept.perms),
                    };
                    changed.push((path, old));
                }
                _ = fs::remove_file(copy);
            }
        }
        self.copy(to_copy);
        self.looked = now;
        changed.sort_by(|a, b| a.0.cmp(&b.0));
        changed
    }

    /// Takes in a change whose maker is known, so nobody else gets it.
    pub fn update(&mut self, path: &Path) {
        // Before the first look there's nothing to compare with.
        if self.looked.is_none() || self.too_many {
            return;
        }
        match path.metadata() {
            // An ignored file must not come in this way.
            Ok(data) if self.kept.contains_key(path) => {
                self.copy(vec![(path.to_owned(), data)]);
            }
            Ok(data) => {
                let listed = likhai_files::listing::is_listed(&self.root, path);
                if listed {
                    self.copy(vec![(path.to_owned(), data)]);
                }
            }
            Err(_) => {
                if let Some(copy) = self.kept.remove(path).and_then(|kept| kept.copy) {
                    _ = fs::remove_file(copy);
                }
            }
        }
    }

    /// The stamps are from before the copying, so a file that is written at
    /// the same moment counts as changed the next time.
    fn copy(&mut self, files: Vec<(PathBuf, Metadata)>) {
        let (folder, names) = (&self.folder, &self.names);
        let copy = |(path, data): (PathBuf, Metadata)| {
            let name = folder.join(names.fetch_add(1, Ordering::Relaxed).to_string());
            let copied = data.len() <= MAX_BYTES && fs::copy(&path, &name).is_ok();
            let kept = Kept {
                stamp: Stamp::of(&data),
                perms: data.permissions(),
                copy: copied.then_some(name),
            };
            (path, kept)
        };
        let each = files.len().div_ceil(THREADS).max(16);
        let mut files = files;
        let mut parts = Vec::new();
        while !files.is_empty() {
            let rest = files.split_off(files.len().min(each));
            parts.push(std::mem::replace(&mut files, rest));
        }
        let copied: Vec<_> = thread::scope(|scope| {
            let working: Vec<_> = parts
                .into_iter()
                .map(|part| scope.spawn(|| part.into_iter().map(copy).collect::<Vec<_>>()))
                .collect();
            working
                .into_iter()
                .flat_map(|part| part.join().unwrap_or_default())
                .collect()
        });
        for (path, kept) in copied {
            let before = self.kept.insert(path, kept);
            if let Some(copy) = before.and_then(|before| before.copy) {
                _ = fs::remove_file(copy);
            }
        }
    }
}

impl Drop for Shadow {
    fn drop(&mut self) {
        if self.looked.is_some() {
            // Thousands of files take a moment, and nobody has to wait.
            let folder = std::mem::take(&mut self.folder);
            thread::spawn(move || fs::remove_dir_all(folder));
        }
    }
}

/// The disk's own idea of now, which is what files are stamped with.
fn file_time(folder: &Path) -> Option<(i64, i64)> {
    let probe = folder.join("now");
    fs::write(&probe, "").ok()?;
    let data = fs::metadata(&probe).ok()?;
    Some((data.ctime(), data.ctime_nsec()))
}
