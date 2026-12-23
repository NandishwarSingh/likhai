//! The project's folders, and creating, renaming, moving and trashing what's in them.

use std::cmp::Ordering;
use std::ffi::{CString, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind};
use std::os::raw::{c_char, c_int, c_uint};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use trash::TrashContext;
use trash::macos::{DeleteMethod, TrashContextExtMacos};

use crate::rules::Rules;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
    pub ignored: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    Link,
}

/// Reads one folder at a time, straight from disk, so it can't be out of date.
///
/// Every path it takes may be absolute or relative to the root, and must lead to something inside
/// the root once its symlinks are followed. A link itself can be renamed, moved and trashed
/// wherever it points.
pub struct Tree {
    root: PathBuf,
    show_ignored: bool,
    trash: Arc<dyn TrashBin>,
}

impl Tree {
    pub fn open(root: impl AsRef<Path>) -> Result<Tree> {
        Tree::with_trash(root, Arc::new(MacTrash))
    }

    pub fn with_trash(root: impl AsRef<Path>, trash: Arc<dyn TrashBin>) -> Result<Tree> {
        let root = root.as_ref();
        let root = root
            .canonicalize()
            .with_context(|| format!("can't open {}", root.display()))?;
        if !root.is_dir() {
            bail!("{} isn't a folder", root.display());
        }
        Ok(Tree {
            root,
            show_ignored: false,
            trash,
        })
    }

    /// The project folder with every symlink in its path followed.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn show_ignored(&self) -> bool {
        self.show_ignored
    }

    /// Shows what the ignore files hide, marked as `ignored`. `.git` stays hidden.
    pub fn set_show_ignored(&mut self, show: bool) {
        self.show_ignored = show;
    }

    /// What's in one folder: folders first, then by name with `file2` before `file10`.
    pub fn children(&self, folder: impl AsRef<Path>) -> Result<Vec<Entry>> {
        let folder = self.folder(folder.as_ref())?;
        let cannot_read = || format!("can't read {}", folder.display());
        let mut rules = Rules::new(&self.root);
        let mut entries = Vec::new();
        for entry in fs::read_dir(&folder).with_context(cannot_read)? {
            let entry = entry.with_context(cannot_read)?;
            if entry.file_name() == ".git" {
                continue;
            }
            // It can be gone again by now.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let relative = path.strip_prefix(&self.root)?;
            let ignored = rules.hides(relative, file_type.is_dir());
            if ignored && !self.show_ignored {
                continue;
            }
            entries.push(Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                kind: if file_type.is_dir() {
                    Kind::Folder
                } else if file_type.is_symlink() {
                    Kind::Link
                } else {
                    Kind::File
                },
                path,
                ignored,
            });
        }
        entries.sort_by(|a, b| {
            let folders_first = (a.kind != Kind::Folder).cmp(&(b.kind != Kind::Folder));
            folders_first.then_with(|| natural_order(&a.name, &b.name))
        });
        Ok(entries)
    }

    pub fn create_file(&self, folder: impl AsRef<Path>, name: &str) -> Result<Undo> {
        let path = self.new_path(folder.as_ref(), name)?;
        File::create_new(&path).map_err(|error| explain(error, "create", &path))?;
        Undo::create(path)
    }

    pub fn create_folder(&self, folder: impl AsRef<Path>, name: &str) -> Result<Undo> {
        let path = self.new_path(folder.as_ref(), name)?;
        fs::create_dir(&path).map_err(|error| explain(error, "create", &path))?;
        Undo::create(path)
    }

    pub fn rename(&self, path: impl AsRef<Path>, name: &str) -> Result<Undo> {
        let from = self.item(path.as_ref())?;
        check_name(name)?;
        let to = from.with_file_name(name);
        Undo::rename(from, to)
    }

    pub fn move_into(&self, path: impl AsRef<Path>, folder: impl AsRef<Path>) -> Result<Undo> {
        let from = self.item(path.as_ref())?;
        let folder = self.folder(folder.as_ref())?;
        if folder.starts_with(&from) {
            bail!("a folder can't be moved into itself");
        }
        let name = from.file_name().context("the file has no name")?;
        let to = folder.join(name);
        Undo::rename(from, to)
    }

    /// Copies something from outside the project into `folder`, under a free name. Undoing it puts
    /// the copy in the Trash.
    pub fn copy_into(&self, source: impl AsRef<Path>, folder: impl AsRef<Path>) -> Result<Undo> {
        let source = source.as_ref();
        let folder = self.folder(folder.as_ref())?;
        let name = source.file_name().context("this has no name to copy")?;
        if folder.starts_with(source) {
            bail!("{} can't be copied into itself", source.display());
        }
        let target = free_name(&folder, Path::new(name));
        if let Err(error) = copy(source, &target) {
            // Half a copy helps nobody.
            let _ = fs::remove_dir_all(&target).or_else(|_| fs::remove_file(&target));
            return Err(explain(error, "copy", source));
        }
        Ok(Undo(Action::Trash {
            path: target,
            trash: self.trash.clone(),
        }))
    }

    pub fn trash(&self, path: impl AsRef<Path>) -> Result<Undo> {
        let path = self.item(path.as_ref())?;
        let metadata = fs::symlink_metadata(&path)?;
        self.trash
            .put(&path)
            .with_context(|| format!("can't move {} to the Trash", path.display()))?;
        Ok(Undo(Action::Restore {
            item: Trashed {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            trash: self.trash.clone(),
        }))
    }

    /// The real path of a folder inside the root.
    fn folder(&self, path: &Path) -> Result<PathBuf> {
        let path = self.root.join(path);
        let real = path
            .canonicalize()
            .with_context(|| format!("can't open {}", path.display()))?;
        if !real.starts_with(&self.root) {
            bail!("{} is outside the project", path.display());
        }
        if !real.is_dir() {
            bail!("{} isn't a folder", path.display());
        }
        Ok(real)
    }

    /// The real path of something inside the root, but of a link itself, not of its target.
    fn item(&self, path: &Path) -> Result<PathBuf> {
        let path = self.root.join(path);
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            bail!("{} can't be changed", path.display());
        };
        let path = self.folder(parent)?.join(name);
        fs::symlink_metadata(&path).with_context(|| format!("can't find {}", path.display()))?;
        Ok(path)
    }

    fn new_path(&self, folder: &Path, name: &str) -> Result<PathBuf> {
        check_name(name)?;
        Ok(self.folder(folder)?.join(name))
    }
}

fn check_name(name: &str) -> Result<()> {
    match name {
        "" => bail!("the name is empty"),
        "." | ".." => bail!("{name:?} can't be used as a name"),
        _ if name.contains('/') => bail!("a name can't contain /"),
        _ if name.contains('\0') => bail!("a name can't contain NUL"),
        _ => Ok(()),
    }
}

fn explain(error: io::Error, action: &str, path: &Path) -> anyhow::Error {
    let path = path.display();
    if error.kind() == ErrorKind::AlreadyExists {
        anyhow::Error::new(error).context(format!("{path} already exists"))
    } else {
        anyhow::Error::new(error).context(format!("can't {action} {path}"))
    }
}

/// Reverses one change. If that fails, nothing has changed and it can be tried again.
#[derive(Debug)]
pub struct Undo(Action);

#[derive(Debug)]
enum Action {
    Remove {
        path: PathBuf,
        inode: u64,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
    },
    Restore {
        item: Trashed,
        trash: Arc<dyn TrashBin>,
    },
    Trash {
        path: PathBuf,
        trash: Arc<dyn TrashBin>,
    },
}

/// `name`, or `name 2` and so on when it's taken.
fn free_name(folder: &Path, name: &Path) -> PathBuf {
    let first = folder.join(name);
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    let stem = name.file_stem().unwrap_or(name.as_os_str());
    let mut number = 2_u32;
    loop {
        let mut next = stem.to_owned();
        next.push(format!(" {number}"));
        if let Some(extension) = name.extension() {
            next.push(".");
            next.push(extension);
        }
        let path = folder.join(next);
        if fs::symlink_metadata(&path).is_err() {
            return path;
        }
        number += 1;
    }
}

fn copy(source: &Path, target: &Path) -> io::Result<()> {
    let kind = fs::symlink_metadata(source)?.file_type();
    if kind.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(source)?, target)
    } else if kind.is_dir() {
        fs::create_dir(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy(&entry.path(), &target.join(entry.file_name()))?;
        }
        Ok(())
    } else if kind.is_file() {
        fs::copy(source, target).map(|_| ())
    } else {
        // A pipe or a device would never end.
        Err(io::Error::new(ErrorKind::Unsupported, "not a file"))
    }
}

impl Undo {
    fn create(path: PathBuf) -> Result<Undo> {
        let inode = fs::symlink_metadata(&path)?.ino();
        Ok(Undo(Action::Remove { path, inode }))
    }

    fn rename(from: PathBuf, to: PathBuf) -> Result<Undo> {
        rename_new(&from, &to)?;
        Ok(Undo(Action::Rename { from: to, to: from }))
    }

    pub fn undo(&self) -> Result<()> {
        match &self.0 {
            Action::Remove { path, inode } => remove_empty(path, *inode),
            Action::Rename { from, to } => rename_new(from, to),
            Action::Restore { item, trash } => rename_new(&trash.find(item)?, &item.path),
            Action::Trash { path, trash } => trash.put(path).map(|_| ()),
        }
    }
}

/// Undoing a creation only removes what is still empty, so no work gets lost.
fn remove_empty(path: &Path, inode: u64) -> Result<()> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("can't find {}", path.display()))?;
    if metadata.ino() != inode {
        bail!("{} was replaced since", path.display());
    }
    let removed = if metadata.is_dir() {
        fs::remove_dir(path)
    } else if metadata.len() == 0 {
        fs::remove_file(path)
    } else {
        Err(ErrorKind::DirectoryNotEmpty.into())
    };
    removed.map_err(|error| match error.kind() {
        ErrorKind::DirectoryNotEmpty => {
            anyhow::anyhow!("{} isn't empty any more", path.display())
        }
        _ => explain(error, "remove", path),
    })
}

/// Renames, and fails if there is already something at `to`.
fn rename_new(from: &Path, to: &Path) -> Result<()> {
    let result = match rename_exclusive(from, to) {
        // macOS calls that a success, but there would be nothing to undo.
        Ok(()) if from == to => Err(ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists && only_case_differs(from, to) => {
            fs::rename(from, to)
        }
        // Some network and USB disks can't do it in one step.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::Unsupported | ErrorKind::InvalidInput
            ) =>
        {
            if fs::symlink_metadata(to).is_ok() && !only_case_differs(from, to) {
                Err(ErrorKind::AlreadyExists.into())
            } else {
                fs::rename(from, to)
            }
        }
        result => result,
    };
    result.map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => explain(error, "rename", to),
        _ => explain(error, "rename", from),
    })
}

/// `std::fs::rename` replaces an existing file, and looking first would leave a moment for an
/// agent to create one. This call does both in one step.
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    const RENAME_EXCL: c_uint = 4;
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both strings end in NUL and live until the call returns.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// True when `to` is found only because the disk takes it for another spelling of `from`.
fn only_case_differs(from: &Path, to: &Path) -> bool {
    let id = |path: &Path| fs::symlink_metadata(path).map(|found| (found.dev(), found.ino()));
    let same_file = matches!((id(from), id(to)), (Ok(from), Ok(to)) if from == to);
    if !same_file || from.parent() != to.parent() {
        return false;
    }
    // Two hard links are the same file too, but then the folder lists both names.
    let Some(Ok(mut entries)) = to.parent().map(fs::read_dir) else {
        return false;
    };
    !entries.any(|entry| entry.is_ok_and(|entry| Some(&*entry.file_name()) == to.file_name()))
}

/// Something that was moved to the Trash, and how to know it again there.
#[derive(Debug, Clone)]
pub struct Trashed {
    /// Where it was before.
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
}

/// The Trash, so that tests can use another one.
pub trait TrashBin: Send + Sync + std::fmt::Debug {
    fn put(&self, path: &Path) -> Result<()>;
    /// Where an item that was put in is now.
    fn find(&self, item: &Trashed) -> Result<PathBuf>;
}

/// The Trash of the Mac.
#[derive(Debug)]
pub struct MacTrash;

impl TrashBin for MacTrash {
    fn put(&self, path: &Path) -> Result<()> {
        let mut context = TrashContext::new();
        // The other way asks Finder, which plays a sound and needs the user's permission.
        context.set_delete_method(DeleteMethod::NsFileManager);
        Ok(context.delete(path)?)
    }

    /// macOS doesn't say where an item went, but it keeps its inode number there.
    fn find(&self, item: &Trashed) -> Result<PathBuf> {
        let home = std::env::home_dir().context("there is no home folder")?;
        let owner = fs::metadata(&home)?;
        let folder = if owner.dev() == item.device {
            home.join(".Trash")
        } else {
            let on_same_disk =
                |folder: &&Path| fs::metadata(folder).is_ok_and(|found| found.dev() == item.device);
            let ancestors = item.path.ancestors().skip(1);
            let disk = ancestors.take_while(on_same_disk).last();
            disk.context("the disk isn't there any more")?
                .join(".Trashes")
                .join(owner.uid().to_string())
        };
        find_in(&folder, item)
    }
}

fn find_in(folder: &Path, item: &Trashed) -> Result<PathBuf> {
    let is_item = |found: io::Result<Metadata>| {
        found.is_ok_and(|found| (found.dev(), found.ino()) == (item.device, item.inode))
    };
    let name: OsString = item.path.file_name().unwrap_or_default().to_owned();
    // It usually keeps its name, and macOS can refuse to list the Trash.
    let same_name = folder.join(&name);
    if is_item(fs::symlink_metadata(&same_name)) {
        return Ok(same_name);
    }
    let entries = fs::read_dir(folder).with_context(|| {
        format!(
            "macOS doesn't let likhai look in the Trash. Drag {} out of it by hand",
            name.display()
        )
    })?;
    entries
        .flatten()
        .find(|entry| is_item(entry.metadata()))
        .map(|entry| entry.path())
        .with_context(|| format!("{} isn't in the Trash any more", name.display()))
}

/// Compares names without case, and runs of digits by their value.
fn natural_order(a: &str, b: &str) -> Ordering {
    parts(a).cmp(parts(b)).then_with(|| a.cmp(b))
}

/// A character, or a whole number as `0`, its length and its digits, so that a longer number is
/// a bigger one and numbers sort among other characters where digits do.
fn parts(name: &str) -> impl Iterator<Item = (char, usize, &str)> {
    let mut rest = name;
    let mut lowercase = None::<std::char::ToLowercase>;
    std::iter::from_fn(move || {
        if let Some(character) = lowercase.as_mut().and_then(Iterator::next) {
            return Some((character, 0, ""));
        }
        let first = rest.chars().next()?;
        if first.is_ascii_digit() {
            let end = rest
                .find(|character: char| !character.is_ascii_digit())
                .unwrap_or(rest.len());
            let digits = rest[..end].trim_start_matches('0');
            rest = &rest[end..];
            return Some(('0', digits.len(), digits));
        }
        rest = &rest[first.len_utf8()..];
        let mut characters = first.to_lowercase();
        let character = characters.next()?;
        lowercase = Some(characters);
        Some((character, 0, ""))
    })
}

#[cfg(test)]
mod tests;
