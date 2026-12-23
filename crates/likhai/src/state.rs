//! What likhai remembers about each project between runs.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use serde::{Deserialize, Serialize};

/// Everything is optional, so a file from an older version still reads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    /// The folder, because the file's name is only a hash of it.
    pub root: PathBuf,
    pub window: Option<Frame>,
    pub layout: Layout,
    pub files: Vec<File>,
    pub active: usize,
    pub open_folders: BTreeSet<PathBuf>,
    pub chats: Vec<Chat>,
    pub active_chat: usize,
    /// The newest agentNet event the chats have heard of.
    pub last_event: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub side: f32,
    pub code: f32,
    pub terminals: f32,
    /// Heights of the chats and the agents; the files get the rest.
    pub chats: f32,
    pub agents: f32,
    pub side_folded: bool,
    pub chat_folded: bool,
    pub terminals_open: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            side: 240.,
            code: 640.,
            terminals: 260.,
            chats: 150.,
            agents: 220.,
            side_folded: false,
            chat_folded: false,
            terminals_open: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct File {
    pub path: PathBuf,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Chat {
    pub name: String,
    /// Which conversation it picks up. None before its first message.
    pub session: Option<String>,
    /// Typed but not sent.
    pub draft: String,
    /// The agentNet tasks it queued, to know what news belongs to it.
    pub tasks: BTreeSet<i64>,
}

/// What holds for every project.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub light: bool,
    /// The projects that were opened, the last one first.
    pub projects: Vec<PathBuf>,
    /// Language servers that likhai said once how to install.
    pub told_missing: BTreeSet<String>,
    /// Who answers the # commands. Never one that costs money.
    pub model: Option<Model>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    pub provider: String,
    pub id: String,
    pub name: String,
}

/// `~/Library/Application Support/likhai`, or `$LIKHAI_STATE` for checks.
pub fn folder() -> PathBuf {
    if let Some(folder) = env::var_os("LIKHAI_STATE").filter(|folder| !folder.is_empty()) {
        return folder.into();
    }
    let home = env::var_os("HOME").unwrap_or_default();
    Path::new(&home).join("Library/Application Support/likhai")
}

/// Where the app listens for the `likhai` command.
pub fn socket() -> PathBuf {
    match env::var_os("LIKHAI_STATE").filter(|folder| !folder.is_empty()) {
        Some(folder) => Path::new(&folder).join("likhai.sock"),
        None => likhai_cli::default_path(),
    }
}

fn project_file(folder: &Path, root: &Path) -> PathBuf {
    // FNV-1a, because the standard library's hash may change with its version.
    let hash = root
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let name = root.file_name().unwrap_or_default().to_string_lossy();
    folder
        .join("projects")
        .join(format!("{name}-{hash:016x}.json"))
}

impl Project {
    /// What was saved for `root`. A missing or broken file means starting
    /// fresh, which is never worth an error.
    pub fn load(folder: &Path, root: &Path) -> Self {
        let mut project: Self = read(&project_file(folder, root));
        project.root = root.to_owned();
        project
    }

    pub fn save(&self, folder: &Path) -> io::Result<()> {
        write(&project_file(folder, &self.root), self)
    }
}

impl Settings {
    pub fn load(folder: &Path) -> Self {
        read(&folder.join("settings.json"))
    }

    /// Changes one thing, and keeps what other windows wrote.
    pub fn update(folder: &Path, change: impl FnOnce(&mut Self)) -> io::Result<()> {
        let mut settings = Self::load(folder);
        change(&mut settings);
        write(&folder.join("settings.json"), &settings)
    }
}

fn read<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> T {
    let text = fs::read(path).unwrap_or_default();
    serde_json::from_slice(&text).unwrap_or_default()
}

/// Through a second file, so a crash can't leave half of one.
fn write(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder)?;
    let new = path.with_extension(format!("{}.new", std::process::id()));
    let mut file = fs::File::create(&new)?;
    let written = serde_json::to_vec_pretty(value)
        .map_err(io::Error::from)
        .and_then(|text| file.write_all(&text))
        .and_then(|()| fs::rename(&new, path));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comes_back_as_it_was() {
        let folder = tempfile::tempdir().unwrap();
        let project = Project {
            root: "/work/a b".into(),
            files: vec![File {
                path: "/work/a b/x.rs".into(),
                line: 12,
                column: 3,
            }],
            open_folders: ["/work/a b/src".into()].into(),
            ..Project::default()
        };
        project.save(folder.path()).unwrap();
        let again = Project::load(folder.path(), Path::new("/work/a b"));
        assert_eq!(again, project);
        // Another project with the same name has its own.
        let other = Project::load(folder.path(), Path::new("/other/a b"));
        assert!(other.files.is_empty());
    }

    #[test]
    fn broken_or_older_files_start_fresh() {
        let folder = tempfile::tempdir().unwrap();
        let root = Path::new("/work/x");
        let file = project_file(folder.path(), root);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{\"layout\": {\"side\": 300.0}, \"later\": 1}").unwrap();
        let project = Project::load(folder.path(), root);
        assert_eq!(project.layout.side, 300.);
        assert_eq!(project.layout.terminals, Layout::default().terminals);
        fs::write(&file, "{\"layout\"").unwrap();
        assert_eq!(Project::load(folder.path(), root).layout, Layout::default());
    }
}
