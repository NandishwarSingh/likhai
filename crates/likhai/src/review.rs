//! Ties the chats to the recorder that knows what they changed.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use likhai_chat::{ToolCall, Tools};
use likhai_review::hunks::Hunk;
use likhai_review::{FileChange, Kind, Patch, PatchFile, PatchKind, Reach, Recorder, Touched};
use serde_json::Value;

use crate::diff::{File, Line, LineKind, Piece};

/// Lines shown around a piece.
const AROUND: usize = 3;

/// Tells the recorder what a chat's tools do, while they wait.
pub struct Watch {
    pub recorder: Arc<Recorder>,
    pub chat: u64,
    /// Which reply is being written.
    pub message: Arc<AtomicU64>,
    pub tell: async_channel::Sender<Vec<Touched>>,
}

impl Tools for Watch {
    fn before(&self, call: &ToolCall) {
        let message = self.message.load(Ordering::Relaxed);
        self.recorder
            .before(self.chat, message, &call.id, reach(call));
    }

    fn allowed(&self, id: &str) {
        self.recorder.allowed(id);
    }

    fn denied(&self, id: &str) {
        self.recorder.denied(id);
    }

    fn after(&self, call: &ToolCall) {
        // One that goes on in the background is looked at when the reply ends.
        if call.input.get("run_in_background") == Some(&Value::Bool(true)) {
            return;
        }
        let touched = self.recorder.after(&call.id);
        if !touched.is_empty() {
            // Fails once the chat is closed.
            _ = self.tell.send_blocking(touched);
        }
    }
}

/// What a tool can change. One that isn't known could change anything.
fn reach(call: &ToolCall) -> Reach {
    let file = |name: &str| match call.input.get(name).and_then(Value::as_str) {
        Some(path) => Reach::File(path.into()),
        None => Reach::Nothing,
    };
    match call.name.as_str() {
        "Edit" | "MultiEdit" | "Write" => file("file_path"),
        "NotebookEdit" => file("notebook_path"),
        // An agent's own tools are told about one by one.
        "Agent"
        | "Task"
        | "AskUserQuestion"
        | "BashOutput"
        | "EnterPlanMode"
        | "ExitPlanMode"
        | "Glob"
        | "Grep"
        | "KillShell"
        | "LS"
        | "ListMcpResourcesTool"
        | "Read"
        | "ReadMcpResourceTool"
        | "Skill"
        | "TaskCreate"
        | "TaskGet"
        | "TaskList"
        | "TaskOutput"
        | "TaskStop"
        | "TaskUpdate"
        | "TodoWrite"
        | "ToolSearch"
        | "WebFetch"
        | "WebSearch" => Reach::Nothing,
        // Its workers have a copy of the project of their own.
        name if name.starts_with("mcp__agentNet__") => Reach::Nothing,
        _ => Reach::Anything,
    }
}

/// Changes the way the window draws them, with paths from the project folder.
pub fn files(changes: &[FileChange], root: &Path) -> Vec<File> {
    let short = |path: &Path| path.strip_prefix(root).unwrap_or(path).to_owned();
    let file = |change: &FileChange| {
        let (from, what) = match &change.kind {
            Kind::Added => (None, "new"),
            Kind::Deleted => (None, "deleted"),
            Kind::Modified if change.binary => (None, "not text"),
            Kind::Modified => (None, ""),
            Kind::Renamed { from } => (Some(short(from)), ""),
        };
        File {
            path: short(&change.path),
            from,
            what,
            added: change.hunks.iter().map(|hunk| hunk.new_lines.len()).sum(),
            removed: change.hunks.iter().map(|hunk| hunk.old_lines.len()).sum(),
            pieces: pieces(&change.hunks),
            can_undo: true,
        }
    };
    changes.iter().map(file).collect()
}

/// What an agent sent back. It's put in the project whole or not at all.
pub fn sent_back(patch: Patch) -> Vec<File> {
    patch.files.into_iter().map(sent_file).collect()
}

fn sent_file(file: PatchFile) -> File {
    let what = match file.kind {
        PatchKind::New => "new",
        PatchKind::Deleted => "deleted",
        PatchKind::Copied => "a copy",
        PatchKind::ModeOnly => "only its permissions",
        PatchKind::Changed | PatchKind::Renamed if file.binary => "not text",
        PatchKind::Changed | PatchKind::Renamed => "",
    };
    let pieces = file.hunks.into_iter().map(|hunk| {
        let mut lines = Vec::with_capacity(hunk.lines.len());
        for line in hunk.lines {
            let kind = match line.kind {
                likhai_review::LineKind::Same => LineKind::Same,
                likhai_review::LineKind::Added => LineKind::Added,
                likhai_review::LineKind::Removed => LineKind::Removed,
            };
            lines.push(Line::new(kind, trim(&line.text), line.old, line.new));
            // Without it, two lines that look the same would seem changed.
            if line.no_newline {
                lines.push(Line::new(kind, "(no line break at the end)", None, None));
            }
        }
        Piece { id: None, lines }
    });
    File {
        pieces: pieces.collect(),
        path: file.path,
        from: file.from,
        what,
        added: file.added,
        removed: file.removed,
        can_undo: false,
    }
}

/// A change that hasn't been made, so there is nothing to undo.
pub fn proposal(path: &Path, hunks: &[Hunk]) -> File {
    let mut pieces = pieces(hunks);
    for piece in &mut pieces {
        piece.id = None;
    }
    File {
        path: path.to_owned(),
        from: None,
        what: "",
        added: hunks.iter().map(|hunk| hunk.new_lines.len()).sum(),
        removed: hunks.iter().map(|hunk| hunk.old_lines.len()).sum(),
        pieces,
        can_undo: false,
    }
}

fn pieces(hunks: &[Hunk]) -> Vec<Piece> {
    let mut pieces = Vec::with_capacity(hunks.len());
    // Where the lines end that are on screen already.
    let mut shown = 0;
    for (index, hunk) in hunks.iter().enumerate() {
        let (old, new) = (hunk.old_lines.clone(), hunk.new_lines.clone());
        let room = (new.start - shown).min(AROUND);
        let above = hunk.above().iter().take(room).enumerate();
        let mut lines: Vec<Line> = above
            .map(|(up, text)| {
                let numbers = (old.start - up, new.start - up);
                Line::new(LineKind::Same, trim(text), Some(numbers.0), Some(numbers.1))
            })
            .collect();
        lines.reverse();
        let removed = hunk.old_text.split_inclusive('\n').zip(old.start + 1..);
        lines
            .extend(removed.map(|(text, number)| {
                Line::new(LineKind::Removed, trim(text), Some(number), None)
            }));
        let added = hunk.new_text.split_inclusive('\n').zip(new.start + 1..);
        lines.extend(
            added.map(|(text, number)| Line::new(LineKind::Added, trim(text), None, Some(number))),
        );
        let next = hunks.get(index + 1);
        let room = next.map_or(AROUND, |next| (next.new_lines.start - new.end).min(AROUND));
        let below = hunk.below().iter().take(room).enumerate();
        lines.extend(below.map(|(down, text)| {
            let numbers = (old.end + down + 1, new.end + down + 1);
            Line::new(LineKind::Same, trim(text), Some(numbers.0), Some(numbers.1))
        }));
        shown = new.end + room;
        pieces.push(Piece {
            id: Some(hunk.id),
            lines,
        });
    }
    pieces
}

fn trim(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use likhai_chat::ToolCall;
    use likhai_review::Reach;
    use likhai_review::hunks::hunks;
    use serde_json::json;

    use super::{pieces, reach};

    #[test]
    fn what_tools_can_change() {
        let of = |name: &str| {
            reach(&ToolCall {
                id: "t".into(),
                name: name.into(),
                input: json!({"file_path": "/p/a.rs", "command": "ls"}),
            })
        };
        assert_eq!(of("Edit"), Reach::File(PathBuf::from("/p/a.rs")));
        assert_eq!(of("Read"), Reach::Nothing);
        assert_eq!(of("mcp__agentNet__task_create"), Reach::Nothing);
        assert_eq!(of("Bash"), Reach::Anything);
        assert_eq!(of("mcp__somebody__run"), Reach::Anything);
    }

    #[test]
    fn pieces_come_with_the_lines_around_them_once() {
        let old: String = (1..=20).map(|n| format!("{n}\n")).collect();
        // Two pieces four lines apart, and one at the very end.
        let new = old
            .replace("\n5\n", "\nfive\n")
            .replace("\n10\n", "\n")
            .replace("\n20\n", "\n20\nmore\n");
        let pieces = pieces(&hunks(&old, &new));
        let texts: Vec<Vec<String>> = pieces
            .iter()
            .map(|piece| {
                let line = |line: &super::Line| {
                    let number = |n: Option<usize>| n.map_or("-".into(), |n| n.to_string());
                    format!("{}/{} {}", number(line.old), number(line.new), line.text)
                };
                piece.lines.iter().map(line).collect()
            })
            .collect();
        let expected = [
            vec![
                "2/2 2", "3/3 3", "4/4 4", "5/- 5", "-/5 five", "6/6 6", "7/7 7", "8/8 8",
            ],
            vec!["9/9 9", "10/- 10", "11/10 11", "12/11 12", "13/12 13"],
            vec!["18/17 18", "19/18 19", "20/19 20", "-/20 more"],
        ];
        assert_eq!(texts, expected);
    }
}
