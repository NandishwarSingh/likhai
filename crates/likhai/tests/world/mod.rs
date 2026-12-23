//! A project in a window, with small programs that stand in for Claude Code
//! and agentNet.

// Each test file uses its own part of this.
#![allow(dead_code, unreachable_pub)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::{Root, ThemeMode};
use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
use likhai::boss::{LanguageServers, ModelServers, Programs};
use likhai::chat::{Chat, Mark};
use likhai::transcript::{Row, Transcript};
use likhai::workspace::{Folder, Workspace};
use rusqlite::Connection;
use serde_json::json;
use tempfile::{TempDir, tempdir};

/// Answers every message with what it got, and asks before it does more when
/// it's told to.
pub const BOSS: &str = r#"#!/bin/sh
# One question of a # command, not a chat.
case "$*" in *--no-session-persistence*)
  cat > "$CLAUDE_LOG.question"
  cat "$CLAUDE_LOG.answer"
  exit ;;
esac
echo "$@" >> "$CLAUDE_LOG"
say() { echo '{"type":"assistant","message":{"content":[{"type":"text","text":"'"$1"'"}]}}'; }
finish() { echo '{"type":"result","is_error":false,"result":"","usage":{}}'; }
# Runs a command the way a tool does, with word of it before and after.
tool() {
  hook='"tool_name":"'"$1"'","tool_input":{"file_path":"'"$2"'"},"tool_use_id":"t1"'
  echo '{"type":"control_request","request_id":"h1","request":{"subtype":"hook_callback","callback_id":"before","input":{'"$hook"'}}}'
  read -r go
  eval "$3"
  echo '{"type":"control_request","request_id":"h2","request":{"subtype":"hook_callback","callback_id":"after","input":{'"$hook"'}}}'
  read -r go
}
read -r init
while read -r line; do
  printf '%s\n' "$line" >> "$CLAUDE_LOG"
  case "$line" in
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","session_id":"s-1","model":"m"}'
      case "$line" in
        *permission*)
          echo '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm x"},"permission_suggestions":[{"type":"addRules"}]}}' ;;
        *question*)
          echo '{"type":"control_request","request_id":"q1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which?","header":"h","multiSelect":false,"options":[{"label":"red","description":"d"},{"label":"blue","description":"d"}]}]}}}' ;;
        *edit*)
          case "$line" in *late*) while [ ! -e "$CLAUDE_LOG.go" ]; do sleep 0.02; done ;; esac
          tool Edit "$PWD/a.rs" "printf 'one\\n2\\nthree\\n' > a.rs"
          say edited; finish ;;
        *command*)
          tool Bash "" "echo new > b.txt; printf 'one\\n2\\nthree\\nfour\\n' > a.rs"
          say ran; finish ;;
        *forever*) say working ;;
        *queue*)
          echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"mcp__agentNet__task_create","input":{"instructions":"x"}}]}}'
          echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"queued task 41 for w: /x at 123"}]}}'
          finish ;;
        *crash*) echo 'out of luck' >&2; exit 7 ;;
        *) say hello; finish ;;
      esac ;;
    *'"subtype":"interrupt"'*) finish ;;
    *'"behavior":"allow"'*updatedPermissions*) say always; finish ;;
    *'"behavior":"allow"'*'"Which?":"blue"'*) say 'got blue'; finish ;;
    *'"behavior":"allow"'*'"Which?":"my own"'*) say 'got own'; finish ;;
    *'"behavior":"allow"'*) say allowed; finish ;;
    *'"behavior":"deny"'*) say denied; finish ;;
  esac
done
"#;

/// Writes down what it's asked, and fails when a file named `broken` is there.
const AGENTNET: &str = r#"#!/bin/sh
echo "$@" >> "$LOG"
if [ -e "$BROKEN" ]; then echo 'it is broken' >&2; exit 1; fi
echo "did $1"
"#;

const TABLES: &str = "
    PRAGMA journal_mode = WAL;
    CREATE TABLE workers(name TEXT, sandbox TEXT, adopted INTEGER, model TEXT, effort TEXT,
        state TEXT, paused_until INTEGER, created_at INTEGER, updated_at INTEGER,
        port_lo INTEGER, kind TEXT);
    CREATE TABLE tasks(id INTEGER PRIMARY KEY, repo TEXT, base TEXT, instructions TEXT,
        test_cmd TEXT, want_worker TEXT, worker TEXT, state TEXT, session TEXT, result TEXT,
        diff_path TEXT, verify TEXT, created_at INTEGER, started_at INTEGER,
        finished_at INTEGER, model TEXT, effort TEXT, attempts INTEGER, not_before INTEGER,
        answer TEXT, made_for TEXT);
    CREATE TABLE events(id INTEGER PRIMARY KEY, at INTEGER, kind TEXT, task_id INTEGER,
        worker TEXT, detail TEXT);
    CREATE TABLE service(id INTEGER PRIMARY KEY CHECK (id = 1), pid INTEGER,
        started_at INTEGER, proc_start TEXT);";

pub struct World {
    pub project: TempDir,
    pub state: TempDir,
    pub home: TempDir,
}

impl World {
    pub fn new() -> Self {
        let world = Self {
            project: tempdir().unwrap(),
            state: tempdir().unwrap(),
            home: tempdir().unwrap(),
        };
        fs::write(world.project.path().join("a.rs"), "one\ntwo\nthree\n").unwrap();
        world.program("claude", &BOSS.replace("$CLAUDE_LOG", &world.at("log")));
        world
    }

    fn at(&self, name: &str) -> String {
        self.home.path().join(name).to_str().unwrap().to_owned()
    }

    fn program(&self, name: &str, text: &str) {
        let program = self.home.path().join(name);
        fs::write(&program, text).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Sets agentNet up, and gives its database the way the service has it.
    pub fn agentnet(&self) -> Connection {
        let script = AGENTNET
            .replace("$LOG", &self.at("agentnet.log"))
            .replace("$BROKEN", &self.at("broken"));
        self.program("agentNet", &script);
        let database = Connection::open(self.home.path().join("agentnet.db")).unwrap();
        database.execute_batch(TABLES).unwrap();
        database
    }

    /// Installs a language server that is a script.
    pub fn language_server(&self, name: &str, script: &str) {
        fs::create_dir_all(self.home.path().join("servers")).unwrap();
        self.program(&format!("servers/{name}"), script);
    }

    /// The commands that agentNet was asked to run.
    pub fn asked(&self) -> Vec<String> {
        let log = fs::read_to_string(self.at("agentnet.log")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    /// Where a task's files are.
    pub fn task_folder(&self, id: i64) -> PathBuf {
        let folder = self.home.path().join("tasks").join(id.to_string());
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    pub fn root(&self) -> PathBuf {
        self.project.path().canonicalize().unwrap()
    }

    pub fn programs(&self) -> Programs {
        Programs {
            claude: Some(self.home.path().join("claude")),
            agentnet: Some(self.home.path().join("agentNet")).filter(|path| path.exists()),
            agentnet_home: self.home.path().to_owned(),
            claude_config: self.home.path().join("config"),
            language_servers: LanguageServers::In(self.home.path().join("servers")),
            models: ModelServers::Nowhere,
        }
    }

    /// Everything the stand-in was started with and told.
    pub fn log(&self) -> String {
        fs::read_to_string(self.home.path().join("log")).unwrap_or_default()
    }

    /// What Claude says to the next # command.
    pub fn answer(&self, pieces: &[&str]) {
        let mut lines = String::new();
        for piece in pieces {
            let delta = json!({ "type": "text_delta", "text": piece });
            let event = json!({ "type": "stream_event", "event": { "delta": delta } });
            lines += &format!("{event}\n");
        }
        let end = json!({ "type": "result", "subtype": "success", "is_error": false });
        fs::write(self.at("log.answer"), format!("{lines}{end}\n")).unwrap();
    }

    /// What Claude was asked by the last # command.
    pub fn question(&self) -> String {
        fs::read_to_string(self.at("log.question")).unwrap_or_default()
    }

    /// Lets a late edit happen now.
    pub fn go(&self) {
        fs::write(self.at("log.go"), "").unwrap();
    }

    pub fn window<'a>(
        &self,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext) {
        self.window_with(self.programs(), cx)
    }

    pub fn window_with<'a>(
        &self,
        programs: Programs,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext) {
        let (root, state) = (self.root(), self.state.path());
        let folder = Folder::open(&root).unwrap();
        let mut opened = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| Workspace::new(folder, state, programs, window, cx));
            opened = Some(workspace.clone());
            Root::new(workspace, window, cx)
        });
        cx.run_until_parked();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        (opened.unwrap(), cx)
    }
}

pub fn start(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        likhai::theme::install(ThemeMode::Dark, cx);
        likhai::syntax::install(cx);
        likhai::keymap::bind(cx);
        likhai::files::bind(cx);
        likhai::picker::bind(cx);
        likhai::terminal::bind(cx);
        likhai::composer::bind(cx);
        likhai::chat::bind(cx);
        likhai::tasks_view::bind(cx);
        likhai::task_view::bind(cx);
        likhai::changes_view::bind(cx);
        likhai::answer_view::bind(cx);
        likhai::model_picker::bind(cx);
    });
    cx.executor().allow_parking();
}

pub fn chat(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<Chat> {
    workspace.read_with(cx, |workspace, cx| {
        workspace.chats().read(cx).active().clone()
    })
}

/// The conversation, one line for each row.
pub fn rows(chat: &Entity<Chat>, cx: &mut VisualTestContext) -> Vec<String> {
    let transcript = chat.read_with(cx, |chat, _| chat.transcript().clone());
    lines(&transcript, cx)
}

pub fn lines(transcript: &Entity<Transcript>, cx: &mut VisualTestContext) -> Vec<String> {
    transcript.read_with(cx, |transcript, _| {
        let line = |row: &Row| match row {
            Row::Sent { text, attached } if attached.is_empty() => format!("> {text}"),
            Row::Sent { text, attached } => format!("> {text} {attached:?}"),
            Row::Text(text) => text.source().to_owned(),
            Row::Thinking(_) => "thinking".into(),
            Row::Tool(tool) => format!("tool {} {:?}", tool.name, tool.status),
            Row::Changes { count, .. } => {
                format!("{} files +{} -{}", count.files, count.added, count.removed)
            }
            Row::Note { text, .. } => format!("* {text}"),
        };
        transcript.rows().iter().map(line).collect()
    })
}

const PATIENCE: Duration = Duration::from_secs(10);

/// The script answers from a process of its own, so this waits for real.
pub fn wait(
    what: &str,
    cx: &mut VisualTestContext,
    mut done: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let end = Instant::now() + PATIENCE;
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < end, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn wait_for_row(chat: &Entity<Chat>, row: &str, cx: &mut VisualTestContext) {
    let mut there = Vec::new();
    let what = format!("the row {row}");
    let end = Instant::now() + PATIENCE;
    wait(&what, cx, |cx| {
        there = rows(chat, cx);
        if Instant::now() + Duration::from_millis(500) > end {
            println!("{there:#?}");
        }
        there.iter().any(|r| r == row) && !chat.read_with(cx, |c, _| c.is_working())
    });
}

pub fn mark(chat: &Entity<Chat>, cx: &mut VisualTestContext) -> Mark {
    chat.read_with(cx, |chat, _| chat.mark())
}
