//! Copies of unsaved text, kept outside the project, so a crash, a forced kill or a power cut
//! takes at most what was typed since the last one.
//!
//! The copies of a project share one folder, `<folder>/unsaved/<project>/`:
//!
//! - `<session>.lock` is locked for as long as its `Recovery` lives
//! - `<session>.<id>.copy` is one text, a JSON line about it first
//! - `<session>.tmp` is a copy that isn't finished yet
//! - `<session>.<id>.damaged` is a copy that couldn't be read, moved out of the way
//!
//! A session is one `Recovery`, with a random name. So two windows or processes never write to the
//! same file. A session is over when its lock file is gone or can be locked. The system lets go of
//! the lock when the process ends, however that happens.
//!
//! A pid in the name isn't enough to know that. Pids are used again, above all after a restart, so
//! a crashed likhai could seem to run because some other program got its number, and its text would
//! never be offered. A pid also can't tell two windows of one process apart.
//!
//! A later version with another format has to use another ending than `.copy`.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, BufWriter, ErrorKind, Write as _};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::save::{self, Stamp};

const LOCK: &str = "lock";
const COPY: &str = "copy";
const UNFINISHED: &str = "tmp";
const DAMAGED: &str = "damaged";

/// The longest part of a file name made from an id. The system takes 255 bytes for all of it.
const MAX_NAME: usize = 160;

/// The folder with the copies, one for each project.
///
/// Dropping it ends its session: copies that weren't forgotten are leftovers from then on.
pub struct Recovery {
    project: PathBuf,
    unsaved: PathBuf,
    copies: PathBuf,
    /// Starts with the first copy. Held while writing, so copies are made one at a time.
    session: Mutex<Option<Session>>,
}

/// What a crash left behind.
#[derive(Debug, Clone)]
pub struct Leftover {
    /// Names the copy. To take the text over, `keep` it as an open document first and then pass
    /// this to `forget`, so there is a copy at every moment.
    pub id: String,
    /// None for a file that was never saved.
    pub path: Option<PathBuf>,
    pub text: String,
    /// In bytes, always on a character boundary of `text`.
    pub cursor: usize,
    pub kept_at: SystemTime,
    /// The file the text was based on. When another build of likhai wrote this, its hash says
    /// nothing, and the file seems changed.
    pub base: Option<Stamp>,
    /// True when the file on disk is no longer the one the text was based on, also when it's gone
    /// or can't be read. For a text with a path but no base: when there is a file now.
    pub disk_changed: bool,
}

impl Recovery {
    /// `folder` is likhai's own state folder. Doesn't touch the disk yet, so `project` has to be
    /// written the same way each time: the root with its links followed.
    pub fn new(folder: &Path, project: &Path) -> Self {
        let unsaved = folder.join("unsaved");
        Recovery {
            project: project.to_path_buf(),
            copies: unsaved.join(project_name(project)),
            unsaved,
            session: Mutex::new(None),
        }
    }

    /// Keeps a copy of `text`. `id` stays the same for one open document, and its last copy is
    /// replaced in one step, so a kill in the middle leaves the old one.
    ///
    /// Waits for the disk, so it doesn't belong on the main thread.
    pub fn keep<'a>(
        &self,
        id: &str,
        path: Option<&Path>,
        base: Option<&Stamp>,
        text: impl Iterator<Item = &'a str>,
        cursor: usize,
    ) -> Result<()> {
        let chunks: Vec<&str> = text.collect();
        let about = About {
            path: path.map(PathLine::new),
            base: base.map(Base::new),
            cursor,
            // A time before 1970 can't be written down.
            kept_at: SystemTime::now().max(SystemTime::UNIX_EPOCH),
            length: chunks.iter().map(|chunk| chunk.len()).sum(),
        };
        let mut current = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        // The lock file may have been deleted, and then others take these copies for leftovers.
        let session = match current.take().filter(Session::is_visible) {
            Some(session) => session,
            None => self.start_session()?,
        };
        let session = current.insert(session);

        let unfinished = self.copies.join(format!("{}.{UNFINISHED}", session.name));
        let copy = self.file_of(&session.name, &encode(id));
        let result = write_copy(&unfinished, about, &chunks)
            .and_then(|()| fs::rename(&unfinished, &copy))
            // Without this a power cut can undo the rename.
            .and_then(|()| save::sync(&File::open(&self.copies)?));
        if result.is_err() {
            let _ = fs::remove_file(&unfinished);
        }
        result.context("can't keep a copy of the unsaved text")
    }

    /// The text was saved or thrown away on purpose. Fine when there is no copy.
    ///
    /// Takes the id of an open document or of a leftover.
    pub fn forget(&self, id: &str) -> Result<()> {
        let current = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(session) = &*current {
            remove(&self.file_of(&session.name, &encode(id)))?;
        }
        if let Some((session, name)) = split_leftover(id) {
            let copy = self.file_of(session, name);
            if copy.exists() && self.is_running(session) {
                bail!("this copy belongs to a likhai that is still running");
            }
            remove(&copy)?;
        }
        Ok(())
    }

    /// Copies left by a likhai that is no longer running, newest first. Another window's or
    /// process's copies are not listed. A damaged copy is moved aside and never deleted.
    pub fn leftovers(&self) -> Vec<Leftover> {
        // Without a folder there was never a copy.
        let Ok(entries) = fs::read_dir(&self.copies) else {
            return Vec::new();
        };
        let mut sessions = HashMap::new();
        let mut leftovers = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some((stem, ending)) = name.to_str().and_then(|name| name.rsplit_once('.')) else {
                continue;
            };
            let session = stem.split('.').next().unwrap_or_default();
            if !is_session(session) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            // Asked after its file was seen: a session makes its lock before anything else.
            let running = *sessions
                .entry(session.to_owned())
                .or_insert_with(|| self.is_running(session));
            if running {
                continue;
            }
            match ending {
                COPY => leftovers.extend(self.read_leftover(stem, &entry.path())),
                // The kill came before it was whole, and the copy before it is still there.
                UNFINISHED => {
                    let _ = fs::remove_file(entry.path());
                }
                _ => {}
            }
        }
        leftovers.sort_by_key(|leftover| Reverse(leftover.kept_at));
        leftovers
    }

    fn read_leftover(&self, id: &str, copy: &Path) -> Option<Leftover> {
        // A copy that can't be read right now isn't damaged. It stays for the next time.
        let bytes = fs::read(copy).ok()?;
        let Some((about, text)) = decode(bytes) else {
            let _ = fs::rename(copy, copy.with_extension(DAMAGED));
            return None;
        };
        let path = about.path.map(PathLine::into_path);
        let disk_changed = path
            .as_ref()
            .is_some_and(|path| is_changed(&self.project.join(path), about.base.as_ref()));
        Some(Leftover {
            id: id.to_owned(),
            path,
            cursor: text.floor_char_boundary(about.cursor),
            text,
            kept_at: about.kept_at,
            base: about.base.as_ref().map(Base::stamp),
            disk_changed,
        })
    }

    fn file_of(&self, session: &str, name: &str) -> PathBuf {
        self.copies.join(format!("{session}.{name}.{COPY}"))
    }

    fn start_session(&self) -> Result<Session> {
        self.make_folders()
            .and_then(|()| Session::start(&self.copies))
            .with_context(|| format!("can't keep copies in {}", self.copies.display()))
    }

    fn make_folders(&self) -> io::Result<()> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.copies)?;
        // They may be older than this run, and opened up by a backup or by hand.
        for folder in [&self.unsaved, &self.copies] {
            if fs::metadata(folder)?.mode() & 0o077 != 0 {
                fs::set_permissions(folder, Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    /// Also clears away the lock file of a session that is over.
    fn is_running(&self, session: &str) -> bool {
        let path = self.copies.join(format!("{session}.{LOCK}"));
        let file = match File::open(&path) {
            Ok(file) => file,
            // When in doubt it's running: better to offer its text later than to take it away.
            Err(error) => return error.kind() != ErrorKind::NotFound,
        };
        // Shared, so two windows that look at the same moment don't take each other for the owner.
        if try_lock(&file, FlockOperation::NonBlockingLockShared).is_err() {
            return true;
        }
        let _ = fs::remove_file(&path);
        false
    }
}

struct Session {
    name: String,
    path: PathBuf,
    /// Rust closes it in programs that are started from here, so a terminal can't hold on to it.
    lock: File,
}

impl Session {
    fn start(copies: &Path) -> io::Result<Session> {
        // Another likhai can find the new file before it's locked, and clears it away.
        for _ in 0..100 {
            let name = format!("{:016x}", RandomState::new().build_hasher().finish());
            let path = copies.join(format!("{name}.{LOCK}"));
            let lock = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            let session = Session { name, path, lock };
            match try_lock(&session.lock, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) if session.is_visible() => return Ok(session),
                Ok(()) | Err(Errno::WOULDBLOCK) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::other("the lock was taken away every time"))
    }

    /// Whether the lock file is still in its folder, where others look for it.
    fn is_visible(&self) -> bool {
        self.lock.metadata().is_ok_and(|lock| lock.nlink() > 0)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn try_lock(file: &File, how: FlockOperation) -> rustix::io::Result<()> {
    loop {
        match flock(file, how) {
            Err(Errno::INTR) => {}
            result => return result,
        }
    }
}

fn is_session(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The session and file name in a leftover's id. None for anything that could lead elsewhere.
fn split_leftover(id: &str) -> Option<(&str, &str)> {
    let (session, name) = id.split_once('.')?;
    let safe = |byte| is_plain(byte) || matches!(byte, b'%' | b'~');
    (is_session(session) && name.bytes().all(safe)).then_some((session, name))
}

fn is_plain(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_')
}

/// Turns an id into a file name that can't leave the folder. Capitals are written as numbers too,
/// because the Mac's disk takes `A` and `a` for the same file.
fn encode(id: &str) -> String {
    let mut name = String::new();
    for byte in id.bytes() {
        if is_plain(byte) {
            name.push(char::from(byte));
        } else {
            // Writing to a String can't fail.
            let _ = write!(name, "%{byte:02x}");
        }
    }
    if name.len() > MAX_NAME {
        name.truncate(MAX_NAME);
        let _ = write!(name, "~{:016x}", Checksum::of(id.as_bytes()));
    }
    name
}

/// Starts with the project's own name, so a person can find it. The rest tells apart projects with
/// the same name.
fn project_name(project: &Path) -> String {
    // Putting the parts together again drops a slash at the end.
    let project: PathBuf = project.components().collect();
    let name = project.file_name().unwrap_or_default().to_string_lossy();
    let name: String = name
        .chars()
        .map(|letter| match letter {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => letter,
            _ => '_',
        })
        .take(40)
        .collect();
    let sum = Checksum::of(project.as_os_str().as_bytes());
    format!("{name}-{sum:016x}")
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("can't remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The first line of a copy.
#[derive(Serialize, Deserialize)]
struct Header {
    about: About,
    /// Of `about` as it's written here, and then the text.
    checksum: u64,
}

#[derive(Serialize, Deserialize)]
struct About {
    path: Option<PathLine>,
    base: Option<Base>,
    cursor: usize,
    kept_at: SystemTime,
    /// Of the text, in bytes.
    length: usize,
}

/// A name that isn't valid UTF-8 doesn't fit in a JSON string.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum PathLine {
    Text(String),
    Bytes(Vec<u8>),
}

impl PathLine {
    fn new(path: &Path) -> Self {
        match path.to_str() {
            Some(text) => Self::Text(text.to_owned()),
            None => Self::Bytes(path.as_os_str().as_bytes().to_vec()),
        }
    }

    fn into_path(self) -> PathBuf {
        match self {
            Self::Text(text) => text.into(),
            Self::Bytes(bytes) => OsString::from_vec(bytes).into(),
        }
    }
}

/// A `Stamp` that can be read by another build of likhai.
#[derive(Serialize, Deserialize)]
struct Base {
    size: u64,
    modified: Option<SystemTime>,
    hash: u64,
    /// What this build's hash makes of a fixed text. Another build may hash differently, and then
    /// `hash` says nothing.
    hasher: u64,
}

impl Base {
    fn new(stamp: &Stamp) -> Self {
        Base {
            size: stamp.size,
            // A time before 1970 can't be written down.
            modified: stamp
                .modified
                .filter(|&time| time >= SystemTime::UNIX_EPOCH),
            hash: stamp.hash,
            hasher: this_hasher(),
        }
    }

    fn stamp(&self) -> Stamp {
        Stamp {
            size: self.size,
            modified: self.modified,
            hash: self.hash,
        }
    }
}

fn this_hasher() -> u64 {
    save::hash(b"likhai")
}

fn is_changed(file: &Path, base: Option<&Base>) -> bool {
    let now = fs::metadata(file);
    let Some(base) = base else {
        return !matches!(now, Err(error) if error.kind() == ErrorKind::NotFound);
    };
    // Looked at before opening, because opening a pipe waits for a writer.
    let Ok(now) = now else {
        return true;
    };
    if !now.is_file() || now.len() != base.size {
        return true;
    }
    if base.hasher != this_hasher() {
        return base.modified.is_none() || now.modified().ok() != base.modified;
    }
    !Stamp::of(file).is_ok_and(|now| now.same_content(&base.stamp()))
}

fn write_copy(path: &Path, about: About, chunks: &[&str]) -> io::Result<()> {
    let mut checksum = Checksum::default();
    checksum.add(&serde_json::to_vec(&about)?);
    for chunk in chunks {
        checksum.add(chunk.as_bytes());
    }
    let header = Header {
        about,
        checksum: checksum.finish(),
    };

    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    let mut file = BufWriter::with_capacity(256 * 1024, file);
    serde_json::to_writer(&mut file, &header)?;
    file.write_all(b"\n")?;
    for chunk in chunks {
        file.write_all(chunk.as_bytes())?;
    }
    file.flush()?;
    save::sync(file.get_ref())
}

/// None when anything at all is different from what was written.
fn decode(mut bytes: Vec<u8>) -> Option<(About, String)> {
    let end = bytes.iter().position(|&byte| byte == b'\n')?;
    let text = bytes.split_off(end + 1);
    let line = &bytes[..end];
    let header: Header = serde_json::from_slice(line).ok()?;
    // The same values can be spelled in other ways, but not by likhai.
    if serde_json::to_vec(&header).ok()? != line || header.about.length != text.len() {
        return None;
    }
    let mut checksum = Checksum::default();
    checksum.add(&serde_json::to_vec(&header.about).ok()?);
    checksum.add(&text);
    if checksum.finish() != header.checksum {
        return None;
    }
    Some((header.about, String::from_utf8(text).ok()?))
}

/// Finds damage, not bad intent. The standard library's hash won't do, because it may differ
/// between builds. Every step can be undone, so a change within one word always shows. How the
/// bytes are cut into pieces makes no difference.
#[derive(Default)]
struct Checksum {
    state: u64,
    length: u64,
    /// Bytes that don't fill a word yet.
    partial: u64,
}

impl Checksum {
    fn of(bytes: &[u8]) -> u64 {
        let mut checksum = Checksum::default();
        checksum.add(bytes);
        checksum.finish()
    }

    fn add(&mut self, bytes: &[u8]) {
        let missing = (8 - self.length % 8) as usize % 8;
        let (first, rest) = bytes.split_at(missing.min(bytes.len()));
        let (words, last) = rest.as_chunks::<8>();
        self.add_bytes(first);
        for word in words {
            self.mix(u64::from_le_bytes(*word));
        }
        self.length += words.len() as u64 * 8;
        self.add_bytes(last);
    }

    fn add_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.partial |= u64::from(byte) << (self.length % 8 * 8);
            self.length += 1;
            if self.length.is_multiple_of(8) {
                let word = std::mem::take(&mut self.partial);
                self.mix(word);
            }
        }
    }

    fn mix(&mut self, word: u64) {
        // An odd number, so that multiplying loses nothing.
        self.state = (self.state ^ word)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29);
    }

    fn finish(mut self) -> u64 {
        self.mix(self.partial);
        self.mix(self.length);
        self.state
    }
}

#[cfg(test)]
mod tests;
