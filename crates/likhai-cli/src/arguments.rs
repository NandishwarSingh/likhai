//! Reads what was typed after `likhai`.

use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::ffi::OsStrExt as _,
    path::{Component, Path, PathBuf},
};

pub const HELP: &str = "\
Usage: likhai [--wait] [file or folder]...

  likhai                 open the current folder
  likhai file            open a file, or start a new one
  likhai file:120        open a file at line 120
  likhai file:120:7      open a file at line 120, column 7

  -w, --wait             return only when the files are closed in likhai
  -h, --help             show this text
  -V, --version          show the version
      --                 read everything after this as a file name

To write commit messages in likhai:
  git config --global core.editor \"likhai --wait\"
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Open(Request),
    Help,
    Version,
}

/// What the app is asked to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub paths: Vec<Target>,
    /// Whether the terminal stays busy until the files are closed.
    pub wait: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Always absolute, because the app runs in another folder.
    pub path: PathBuf,
    /// Counted from 1.
    pub line: Option<u32>,
    /// Counted from 1, and only there together with a line.
    pub column: Option<u32>,
}

/// Reads the arguments, without the program's own name. `folder` is the
/// absolute current folder. An error is ready to be shown to the user.
pub fn parse(args: impl IntoIterator<Item = OsString>, folder: &Path) -> Result<Command, String> {
    let mut wait = false;
    let mut flags_ended = false;
    let mut names = Vec::new();
    for arg in args {
        if flags_ended || !arg.as_bytes().starts_with(b"-") {
            names.push(arg);
            continue;
        }
        match arg.as_bytes() {
            b"--" => flags_ended = true,
            b"-w" | b"--wait" => wait = true,
            b"-h" | b"--help" => return Ok(Command::Help),
            b"-V" | b"--version" => return Ok(Command::Version),
            _ => {
                return Err(format!(
                    "unknown option {}, see likhai --help",
                    arg.display()
                ));
            }
        }
    }
    if names.is_empty() {
        names.push(".".into());
    }
    let paths = names
        .iter()
        .map(|name| target(name, folder))
        .collect::<Result<Vec<_>, _>>()?;
    if wait && let Some(target) = paths.iter().find(|target| target.path.is_dir()) {
        return Err(format!(
            "--wait needs a file, and {} is a folder",
            target.path.display()
        ));
    }
    Ok(Command::Open(Request { paths, wait }))
}

fn target(name: &OsStr, folder: &Path) -> Result<Target, String> {
    if name.is_empty() {
        return Err("a file name can't be empty".into());
    }
    let (name, line, column) = split_position(name, folder);
    let path = absolute(name, folder);
    if path.is_dir() {
        if line.is_some() {
            return Err(format!(
                "{} is a folder, so it has no lines",
                path.display()
            ));
        }
    } else if name.as_bytes().ends_with(b"/") {
        return Err(format!("there is no folder {}", path.display()));
    } else if let Some(parent) = path.parent()
        && !parent.is_dir()
    {
        return Err(format!(
            "can't open {}: there is no folder {}",
            path.display(),
            parent.display()
        ));
    }
    Ok(Target { path, line, column })
}

/// Takes `:line` or `:line:column` off the end. The longest name that is
/// really there wins, since a file may well be called `notes:120`.
fn split_position<'a>(name: &'a OsStr, folder: &Path) -> (&'a OsStr, Option<u32>, Option<u32>) {
    let exists = |name: &OsStr| fs::symlink_metadata(absolute(name, folder)).is_ok();
    if exists(name) {
        return (name, None, None);
    }
    let Some((shorter, last)) = split_number(name) else {
        return (name, None, None);
    };
    if !exists(shorter)
        && let Some((shortest, first)) = split_number(shorter)
    {
        return (shortest, Some(first), Some(last));
    }
    (shorter, Some(last), None)
}

fn split_number(name: &OsStr) -> Option<(&OsStr, u32)> {
    let bytes = name.as_bytes();
    let colon = bytes.iter().rposition(|&byte| byte == b':')?;
    let (stem, digits) = (&bytes[..colon], &bytes[colon + 1..]);
    if stem.is_empty()
        || stem.ends_with(b"/")
        || digits.is_empty()
        || !digits.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let number = digits.iter().fold(0_u32, |number, digit| {
        number
            .saturating_mul(10)
            .saturating_add(u32::from(digit - b'0'))
    });
    // Some tools count from 0, and the start is what they mean by it.
    Some((OsStr::from_bytes(stem), number.max(1)))
}

/// Resolves `.` and `..` by hand, because `canonicalize` fails for a file that
/// isn't there yet.
fn absolute(name: &OsStr, folder: &Path) -> PathBuf {
    let mut path = PathBuf::new();
    for part in folder.join(name).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                // The folder above a link is the one above where it leads.
                if path.is_symlink()
                    && let Ok(real) = path.canonicalize()
                {
                    path = real;
                }
                path.pop();
            }
            _ => path.push(part),
        }
    }
    path
}
