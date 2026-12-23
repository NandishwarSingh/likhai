//! Earlier chats, read from the session files Claude Code keeps.
//!
//! Each session is a file of JSON lines in a folder named after the project's
//! path. The format isn't documented, so anything unknown is skipped.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Context as _;
use serde_json::Value;

use crate::protocol::{Event, blocks, message_event};

/// How much of each end of a file is read to find a title for the list.
const TITLE_WINDOW: u64 = 64 * 1024;
const MAX_TITLE: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub modified: SystemTime,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HistoryEntry {
    User(String),
    Boss(Event),
}

/// Where Claude Code keeps the sessions of `folder`. `config` is its config
/// folder, normally `~/.claude`.
pub fn sessions_folder(config: &Path, folder: &Path) -> PathBuf {
    let folder = folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf());
    let name: String = folder
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    config.join("projects").join(name)
}

/// The chats held in `folder`, newest first. Empty when there are none yet.
pub fn list_sessions(config: &Path, folder: &Path) -> Vec<Session> {
    let Ok(entries) = std::fs::read_dir(sessions_folder(config, folder)) else {
        return Vec::new();
    };
    let mut sessions: Vec<Session> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "jsonl" {
                return None;
            }
            Some(Session {
                id: path.file_stem()?.to_str()?.to_owned(),
                title: title(&path)?,
                modified: entry.metadata().ok()?.modified().ok()?,
                path,
            })
        })
        .collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.modified));
    sessions
}

/// A name for the list: the one given to the chat, else what was asked first.
/// `None` for a session nobody wrote in.
fn title(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let mut start = Vec::new();
    file.by_ref()
        .take(TITLE_WINDOW)
        .read_to_end(&mut start)
        .ok()?;
    let mut end = Vec::new();
    if length > TITLE_WINDOW {
        file.seek(SeekFrom::Start(length.saturating_sub(TITLE_WINDOW)))
            .ok()?;
        file.read_to_end(&mut end).ok()?;
    }
    let mut named = None;
    let mut first = None;
    let mut last = None;
    for line in start
        .split(|b| *b == b'\n')
        .chain(end.split(|b| *b == b'\n'))
    {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
        match row.get("type").and_then(Value::as_str) {
            Some("custom-title") => named = text("customTitle").or(named),
            Some("ai-title") => named = named.or_else(|| text("aiTitle")),
            Some("last-prompt") => last = text("lastPrompt").or(last),
            Some("user") if first.is_none() => first = typed_text(&row),
            _ => {}
        }
    }
    let title = named.or(first).or(last)?;
    let line = title.lines().find(|l| !l.trim().is_empty())?.trim();
    Some(match line.char_indices().nth(MAX_TITLE) {
        Some((cut, _)) => format!("{}...", &line[..cut]),
        None => line.to_owned(),
    })
}

/// What the person typed in a row, if they typed it.
fn typed_text(row: &Value) -> Option<String> {
    let flag = |key: &str| row.get(key).and_then(Value::as_bool).unwrap_or(false);
    if flag("isMeta") || flag("isSidechain") || flag("isCompactSummary") {
        return None;
    }
    let content = row.pointer("/message/content")?;
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .filter(|t| !t.trim_start().starts_with("<system-reminder>"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let trimmed = text.trim();
    // Rows the program writes in the person's name.
    let generated = ["<local-command", "<command-", "<task-notification>"]
        .iter()
        .any(|tag| trimmed.starts_with(tag));
    (!trimmed.is_empty() && !generated).then(|| trimmed.to_owned())
}

/// Everything said and done in a session, oldest first.
pub fn load_session(path: &Path) -> anyhow::Result<Vec<HistoryEntry>> {
    let file = File::open(path).with_context(|| format!("couldn't open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut entries = Vec::new();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        if let Ok(row) = serde_json::from_slice::<Value>(&line) {
            read_row(&row, &mut entries);
        }
        line.clear();
    }
    Ok(entries)
}

fn read_row(row: &Value, entries: &mut Vec<HistoryEntry>) {
    if row.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let kind = row.get("type").and_then(Value::as_str);
    if !matches!(kind, Some("user" | "assistant")) {
        return;
    }
    if kind == Some("user")
        && let Some(text) = typed_text(row)
    {
        entries.push(HistoryEntry::User(text));
    }
    entries.extend(
        blocks(row)
            .iter()
            .filter_map(|block| message_event(kind, block))
            .map(HistoryEntry::Boss),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};

    fn write(folder: &Path, name: &str, rows: &[&str]) -> PathBuf {
        fs::create_dir_all(folder).unwrap();
        let path = folder.join(name);
        fs::write(&path, rows.join("\n")).unwrap();
        path
    }

    #[test]
    fn folder_name_matches_claude_code() {
        let name = sessions_folder(Path::new("/c"), Path::new("/no/such dir/a.b_c"));
        assert_eq!(name, Path::new("/c/projects/-no-such-dir-a-b-c"));
    }

    #[test]
    fn reads_a_session_back_and_skips_what_nobody_typed() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "s.jsonl",
            &[
                r#"{"type":"queue-operation"}"#,
                r#"{"type":"user","isMeta":true,"message":{"content":"meta"}}"#,
                r#"{"type":"user","message":{"content":"<command-name>/clear</command-name>"}}"#,
                r#"{"type":"user","message":{"content":[{"type":"text","text":"<system-reminder>x"},{"type":"text","text":"hello"}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":""},{"type":"text","text":"hi"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"a.txt"}]}}"#,
                r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"subagent"}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"ty"#,
            ],
        );
        let entries = load_session(&path).unwrap();
        assert_eq!(entries.len(), 4, "{entries:?}");
        assert_eq!(entries[0], HistoryEntry::User("hello".into()));
        assert_eq!(entries[1], HistoryEntry::Boss(Event::Text("hi".into())));
        assert!(
            matches!(&entries[3], HistoryEntry::Boss(Event::ToolResult { text, .. }) if text == "a.txt")
        );
    }

    #[test]
    fn lists_newest_first_with_titles() {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let folder = sessions_folder(config.path(), project.path());
        let old = write(
            &folder,
            "old.jsonl",
            &[r#"{"type":"user","message":{"content":"first thing\nmore"}}"#],
        );
        write(
            &folder,
            "new.jsonl",
            &[
                r#"{"type":"user","message":{"content":"question"}}"#,
                r#"{"type":"custom-title","customTitle":"Named"}"#,
            ],
        );
        write(&folder, "empty.jsonl", &[r#"{"type":"queue-operation"}"#]);
        write(&folder, "notes.txt", &["x"]);
        File::options()
            .write(true)
            .open(old)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let found: Vec<_> = list_sessions(config.path(), project.path())
            .into_iter()
            .map(|s| (s.id, s.title))
            .collect();
        assert_eq!(
            found,
            [
                ("new".to_owned(), "Named".to_owned()),
                ("old".to_owned(), "first thing".to_owned())
            ]
        );
        assert!(list_sessions(config.path(), Path::new("/no/such")).is_empty());
    }
}
