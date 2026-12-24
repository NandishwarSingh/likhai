//! Opening a file and saving it again without ever leaving half of one.
//!
//! The new content goes to a temp file in the same folder, which then takes the old file's place
//! in one step. The temp file starts as a copy of the old one, so permissions, access lists and
//! extended attributes (Finder tags, quarantine) come along. Two things are lost: other hard links
//! keep the old content, and a file owned by someone else becomes yours.

use std::borrow::Cow;
use std::fmt;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::hash::{BuildHasher, DefaultHasher, Hasher, RandomState};
use std::io::{self, ErrorKind, Read, Write};
use std::os::macos::fs::{FileTimesExt, MetadataExt as _};
use std::os::unix::fs::{MetadataExt as _, chown};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::SystemTime;

/// The largest file that opens.
pub const MAX_SIZE: u64 = 64 * 1024 * 1024;

const BOM: &[u8] = b"\xEF\xBB\xBF";

#[derive(Debug, Clone)]
pub struct Loaded {
    /// The content with `\n` as the only line end and without the BOM.
    pub text: String,
    pub stamp: Stamp,
    /// The most common line end in the file.
    pub line_ending: LineEnding,
    pub bom: bool,
    pub read_only: bool,
    mixed: Option<Arc<[Line]>>,
}

impl Loaded {
    /// What `save` needs to write the text back the way it was.
    pub fn format(&self) -> Format {
        Format {
            line_ending: self.line_ending,
            bom: self.bom,
            mixed: self.mixed.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
}

/// How a file is written: its line ends and BOM. The default is `\n` and no BOM.
///
/// A file with mixed line ends remembers the end of every line. On saving, the lines above the
/// first change and below the last one get theirs back, and the lines between get `line_ending`.
/// So an unedited file comes back byte for byte, and a small edit stays a small diff.
#[derive(Debug, Clone, Default)]
pub struct Format {
    pub line_ending: LineEnding,
    pub bom: bool,
    mixed: Option<Arc<[Line]>>,
}

#[derive(Debug, Clone, Copy)]
struct Line {
    hash: u64,
    end: &'static str,
}

/// Tells one version of a file from another. Only good while the app runs, since the hash may
/// differ between builds.
#[derive(Debug, Clone, Copy)]
pub struct Stamp {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hash: u64,
}

impl Stamp {
    /// True when both have the same content. A new time alone is not a change.
    pub fn same_content(&self, other: &Stamp) -> bool {
        self.size == other.size && self.hash == other.hash
    }

    fn new(bytes: &[u8], modified: Option<SystemTime>) -> Stamp {
        Stamp {
            size: bytes.len() as u64,
            modified,
            hash: hash(bytes),
        }
    }

    /// Reads in pieces, so it works for a file that has grown past `MAX_SIZE`.
    pub(crate) fn of(path: &Path) -> io::Result<Stamp> {
        let mut file = File::open(path)?;
        let modified = file.metadata()?.modified().ok();
        let mut hasher = DefaultHasher::new();
        let mut size = 0;
        let mut buffer = vec![0; 256 * 1024];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    hasher.write(&buffer[..count]);
                    size += count as u64;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Stamp {
            size,
            modified,
            hash: hasher.finish(),
        })
    }
}

pub(crate) fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Why a file can't be opened. `load` returns it inside the `anyhow::Error`, where
/// `downcast_ref::<LoadError>()` finds it.
#[derive(Debug)]
pub enum LoadError {
    NotUtf8,
    Binary,
    TooLarge {
        size: u64,
    },
    Folder,
    /// A pipe, socket or device.
    NotAFile,
    Io(io::Error),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::NotUtf8 => write!(f, "the file isn't UTF-8 text"),
            LoadError::Binary => write!(f, "the file is binary"),
            LoadError::TooLarge { size } => write!(
                f,
                "the file is {} MB, and the limit is {} MB",
                size.div_ceil(1024 * 1024),
                MAX_SIZE / (1024 * 1024)
            ),
            LoadError::Folder => write!(f, "this is a folder"),
            LoadError::NotAFile => write!(f, "this isn't a regular file"),
            LoadError::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LoadError {}

impl From<io::Error> for LoadError {
    fn from(error: io::Error) -> Self {
        LoadError::Io(error)
    }
}

#[derive(Debug)]
pub enum SaveError {
    /// The file has other content than expected. `current` is what it holds now.
    ChangedOnDisk {
        current: Loaded,
    },
    /// The file has other content than expected, and it can't be opened as text.
    ChangedToUnreadable(LoadError),
    DeletedOnDisk,
    ReadOnly,
    /// The path leads to a folder or a device.
    NotAFile,
    Io(io::Error),
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::ChangedOnDisk { .. } => write!(f, "the file was changed on disk"),
            SaveError::ChangedToUnreadable(error) => {
                write!(f, "the file was changed on disk: {error}")
            }
            SaveError::DeletedOnDisk => write!(f, "the file was deleted on disk"),
            SaveError::ReadOnly => write!(f, "the file is read-only"),
            SaveError::NotAFile => write!(f, "this isn't a regular file"),
            SaveError::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SaveError {}

impl From<io::Error> for SaveError {
    fn from(error: io::Error) -> Self {
        SaveError::Io(error)
    }
}

pub fn load(path: impl AsRef<Path>) -> anyhow::Result<Loaded> {
    Ok(read(path.as_ref())?)
}

/// Saves `text` if the file still holds what `expected` says.
pub fn save(
    path: impl AsRef<Path>,
    text: &str,
    format: &Format,
    expected: &Stamp,
) -> Result<Stamp, SaveError> {
    replace(path.as_ref(), text, format, Some(expected), &|_| Ok(()))
}

/// Saves `text` whatever the file holds now, and also when it's gone.
pub fn save_anyway(
    path: impl AsRef<Path>,
    text: &str,
    format: &Format,
) -> Result<Stamp, SaveError> {
    replace(path.as_ref(), text, format, None, &|_| Ok(()))
}

fn read(path: &Path) -> Result<Loaded, LoadError> {
    // Looked at before opening, because opening a pipe waits for a writer.
    let metadata = fs::metadata(path)?;
    if metadata.is_dir() {
        return Err(LoadError::Folder);
    }
    if !metadata.is_file() {
        return Err(LoadError::NotAFile);
    }
    if metadata.len() > MAX_SIZE {
        return Err(LoadError::TooLarge {
            size: metadata.len(),
        });
    }

    let file = File::open(path)?;
    let modified = file.metadata()?.modified().ok();
    let mut bytes = Vec::with_capacity(metadata.len() as usize + 1);
    file.take(MAX_SIZE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SIZE {
        return Err(LoadError::TooLarge {
            size: bytes.len() as u64,
        });
    }
    if is_binary(&bytes) {
        return Err(LoadError::Binary);
    }

    let stamp = Stamp::new(&bytes, modified);
    let bom = bytes.starts_with(BOM);
    if bom {
        bytes.drain(..BOM.len());
    }
    let text = String::from_utf8(bytes).map_err(|_| LoadError::NotUtf8)?;
    let (line_ending, mixed) = line_ends(&text);
    let text = match with_lf(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(converted) => converted,
    };
    Ok(Loaded {
        text,
        stamp,
        line_ending,
        bom,
        read_only: is_read_only(path, &metadata),
        mixed,
    })
}

pub(crate) fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8 * 1024)].contains(&0)
}

/// Turns every `\r\n` and every lone `\r` into `\n`.
pub(crate) fn with_lf(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// The most common line end, and the end of every line if they aren't all the same.
fn line_ends(text: &str) -> (LineEnding, Option<Arc<[Line]>>) {
    if !text.contains('\r') {
        return (LineEnding::Lf, None);
    }
    let mut lines = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(['\r', '\n']) {
        let end = if rest[at..].starts_with("\r\n") {
            "\r\n"
        } else if rest[at..].starts_with('\r') {
            "\r"
        } else {
            "\n"
        };
        lines.push(Line {
            hash: hash(&rest.as_bytes()[..at]),
            end,
        });
        rest = &rest[at + end.len()..];
    }
    let crlf = lines.iter().filter(|line| line.end == "\r\n").count();
    let line_ending = if crlf * 2 > lines.len() {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    };
    let mixed = (crlf != lines.len()).then(|| lines.into());
    (line_ending, mixed)
}

fn to_bytes(text: &str, format: &Format) -> Vec<u8> {
    // Pasted text may still bring its own line ends.
    let text = with_lf(text);
    let mut bytes = Vec::with_capacity(text.len() + text.len() / 16 + BOM.len());
    if format.bom {
        bytes.extend_from_slice(BOM);
    }
    let usual = match format.line_ending {
        LineEnding::Lf => "\n",
        LineEnding::Crlf => "\r\n",
    };
    let old = format.mixed.as_deref().unwrap_or_default();
    if old.is_empty() && usual == "\n" {
        bytes.extend_from_slice(text.as_bytes());
        return bytes;
    }

    let mut lines: Vec<&str> = text.split('\n').collect();
    // What follows the last line end has no end of its own.
    let last = lines.pop().unwrap_or_default();
    let same = |(line, old): (&&str, &Line)| hash(line.as_bytes()) == old.hash;
    let above = lines.iter().zip(old).take_while(|&pair| same(pair)).count();
    let below = lines[above..]
        .iter()
        .rev()
        .zip(old[above..].iter().rev())
        .take_while(|&pair| same(pair))
        .count();
    for (index, line) in lines.iter().enumerate() {
        let from_bottom = lines.len() - index;
        let end = if index < above {
            old[index].end
        } else if from_bottom <= below {
            old[old.len() - from_bottom].end
        } else {
            usual
        };
        bytes.extend_from_slice(line.as_bytes());
        bytes.extend_from_slice(end.as_bytes());
    }
    bytes.extend_from_slice(last.as_bytes());
    bytes
}

/// The points in a save where the tests make it fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Copied,
    Written,
    Synced,
    Checked,
}

fn replace(
    path: &Path,
    text: &str,
    format: &Format,
    expected: Option<&Stamp>,
    reached: &dyn Fn(Step) -> io::Result<()>,
) -> Result<Stamp, SaveError> {
    let target = follow_links(path)?;
    let old = match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_file() => Some(metadata),
        Ok(_) => return Err(SaveError::NotAFile),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if old.is_none() && expected.is_some() {
        return Err(SaveError::DeletedOnDisk);
    }
    // Replacing a file only needs a writable folder, so this has to be asked.
    if old.as_ref().is_some_and(|old| is_read_only(&target, old)) {
        return Err(SaveError::ReadOnly);
    }

    let bytes = to_bytes(text, format);
    let mut temp = TempFile::beside(&target)?;
    if old.is_some() {
        // Copying onto an existing file keeps the access list. A clone to a new file drops it.
        fs::copy(&target, &temp.path)?;
    }
    reached(Step::Copied)?;

    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&temp.path)?;
    file.write_all(&bytes)?;
    reached(Step::Written)?;

    if let Some(old) = &old {
        keep_metadata(&file, &temp.path, old)?;
    }
    sync(&file)?;
    let stamp = Stamp::new(&bytes, file.metadata()?.modified().ok());
    reached(Step::Synced)?;

    // Checked last, to leave another program the least time to slip in a change.
    if let Some(expected) = expected {
        check_unchanged(&target, expected)?;
    }
    reached(Step::Checked)?;
    fs::rename(&temp.path, &target)?;
    temp.renamed = true;
    Ok(stamp)
}

/// Where a chain of symlinks ends, even if nothing is there.
fn follow_links(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_path_buf();
    // The same limit as the kernel's.
    for _ in 0..32 {
        match fs::read_link(&path) {
            Ok(target) => {
                path.pop();
                path.push(target);
            }
            // Not a link, or nothing there.
            Err(_) => return Ok(path),
        }
    }
    Err(io::Error::other("too many symlinks in a row"))
}

fn check_unchanged(target: &Path, expected: &Stamp) -> Result<(), SaveError> {
    match Stamp::of(target) {
        Ok(now) if now.same_content(expected) => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(SaveError::DeletedOnDisk),
        Err(error) => return Err(error.into()),
    }
    match read(target) {
        // It was changed and changed back in between.
        Ok(current) if current.stamp.same_content(expected) => Ok(()),
        Ok(current) => Err(SaveError::ChangedOnDisk { current }),
        Err(LoadError::Io(error)) if error.kind() == ErrorKind::NotFound => {
            Err(SaveError::DeletedOnDisk)
        }
        Err(error) => Err(SaveError::ChangedToUnreadable(error)),
    }
}

fn is_read_only(path: &Path, metadata: &Metadata) -> bool {
    // uchg, uappnd, schg and sappnd: what Finder calls "locked", and its stricter relatives.
    const LOCKED: u32 = 0x2 | 0x4 | 0x20000 | 0x40000;
    if metadata.permissions().readonly() || metadata.st_flags() & LOCKED != 0 {
        return true;
    }
    // Opening also asks the access list, the owner and the disk. Nothing is written.
    match OpenOptions::new().write(true).open(path) {
        Ok(_) => false,
        Err(error) => matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        ),
    }
}

/// Gives the new file what copying and writing didn't keep.
fn keep_metadata(file: &File, path: &Path, old: &Metadata) -> io::Result<()> {
    let new = file.metadata()?;
    if (new.uid(), new.gid()) != (old.uid(), old.gid()) {
        // Only root may give a file away, so this often fails, and the save is still good.
        let _ = chown(path, Some(old.uid()), Some(old.gid()));
    }
    file.set_permissions(old.permissions())?;
    if let Ok(created) = old.created() {
        // Some disks don't keep a creation date.
        let _ = file.set_times(FileTimes::new().set_created(created));
    }
    Ok(())
}

pub(crate) fn sync(file: &File) -> io::Result<()> {
    const ENOTTY: i32 = 25;
    match file.sync_all() {
        // Network disks may not know how to sync, and refusing to save there helps nobody.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::Unsupported | ErrorKind::InvalidInput
            ) || error.raw_os_error() == Some(ENOTTY) =>
        {
            Ok(())
        }
        result => result,
    }
}

/// A file that is removed again unless it was renamed into place.
struct TempFile {
    path: PathBuf,
    renamed: bool,
}

impl TempFile {
    fn beside(target: &Path) -> io::Result<TempFile> {
        let random = RandomState::new().build_hasher().finish();
        let path = target.with_file_name(format!(".likhai-save-{random:016x}"));
        File::create_new(&path)?;
        Ok(TempFile {
            path,
            renamed: false,
        })
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.renamed || fs::remove_file(&self.path).is_ok() {
            return;
        }
        // The copied access list can forbid deleting. Only chmod can clear it without unsafe code.
        let _ = Command::new("/bin/chmod")
            .arg("-N")
            .arg(&self.path)
            .status();
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests;
