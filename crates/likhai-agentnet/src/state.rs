//! Reads agentNet's database. Nothing here ever writes to it.

use std::{
    cell::Cell,
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, Row, types::ValueRef};

/// How many tasks a snapshot holds, besides older unfinished ones.
const RECENT_TASKS: i64 = 200;

/// Whether there is an agentNet to read from.
#[derive(Debug)]
pub enum State {
    /// The database doesn't exist, so agentNet was never set up here.
    NotInstalled,
    Installed(Reader),
}

/// One connection to the database, kept open between looks.
#[derive(Debug)]
pub struct Reader {
    db: Connection,
    seen_version: Cell<i64>,
}

/// What a list of workers and tasks needs, all from the same moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub service_running: bool,
    pub workers: Vec<Worker>,
    /// Newest first.
    pub tasks: Vec<Task>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worker {
    pub name: String,
    pub kind: WorkerKind,
    pub state: WorkerState,
    pub model: String,
    pub effort: String,
    /// The task it is running now.
    pub current_task: Option<i64>,
    /// The owner paused it, so it gets no new tasks. `None` when this agentNet
    /// can't pause a worker yet.
    pub held: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerKind {
    CommandCode,
    Claude,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerState {
    Ready,
    NeedsLogin,
    /// `until` is in unix milliseconds, or `None` when agentNet doesn't know.
    Paused {
        until: Option<i64>,
    },
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Queued,
    Running,
    Done,
    Failed,
    NeedsInput,
    Cancelled,
    Other(String),
}

/// What the test command said about a task's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// It hasn't run, or there is none.
    None,
    Passed,
    Failed,
}

/// A task without its long texts, which [`Reader::task`] gives.
///
/// Times are unix milliseconds, and `None` when not set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub repo: String,
    /// The start of the instructions, up to 200 characters.
    pub title: String,
    pub state: TaskState,
    pub check: Check,
    /// The worker that has it, or `None` while it waits for one.
    pub worker: Option<String>,
    /// The worker it was meant for, if one was asked for.
    pub want_worker: Option<String>,
    pub model: String,
    pub effort: String,
    pub attempts: i64,
    pub created_at: Option<i64>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// It won't start before this time.
    pub not_before: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDetails {
    pub task: Task,
    pub base: String,
    pub instructions: String,
    pub test_cmd: String,
    pub result: String,
    pub verify: String,
    pub answer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEvent {
    pub id: i64,
    pub at: Option<i64>,
    pub kind: String,
    pub task_id: Option<i64>,
    pub worker: Option<String>,
    pub detail: String,
}

const TASK_COLUMNS: &str = "id, repo, substr(instructions, 1, 200) AS title, state, worker, \
     want_worker, model, effort, attempts, created_at, started_at, finished_at, not_before, \
     substr(verify, 1, 6) AS check_said";

impl Reader {
    /// Opens the database at `path`, normally `$HOME/.agentnet/agentnet.db`.
    pub fn open(path: &Path) -> Result<State> {
        let context = || format!("couldn't open agentNet's database at {}", path.display());
        if !path.try_exists().with_context(context)? {
            return Ok(State::NotInstalled);
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = Connection::open_with_flags(path, flags).with_context(context)?;
        db.busy_timeout(Duration::from_millis(200))?;
        let version = data_version(&db).with_context(context)?;
        Ok(State::Installed(Reader {
            db,
            seen_version: Cell::new(version),
        }))
    }

    /// Whether anything was written since the last call, or since opening.
    ///
    /// Cheap enough to call twice a second. A service that crashes writes
    /// nothing, so ask [`Reader::service_running`] for that.
    pub fn changed(&self) -> Result<bool> {
        let version = data_version(&self.db)?;
        Ok(self.seen_version.replace(version) != version)
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        // One transaction, so a task can't move on between the two lists.
        let _transaction = self.db.unchecked_transaction()?;
        let tasks = self.tasks()?;
        let mut current = HashMap::new();
        for task in &tasks {
            if task.state == TaskState::Running
                && let Some(worker) = &task.worker
            {
                // Tasks are newest first, so the newest one is kept.
                current.entry(worker.as_str()).or_insert(task.id);
            }
        }
        let mut workers = self.workers()?;
        for worker in &mut workers {
            worker.current_task = current.get(worker.name.as_str()).copied();
        }
        Ok(Snapshot {
            service_running: self.service_running()?,
            workers,
            tasks,
        })
    }

    /// Whether the process that agentNet's service registered is alive.
    pub fn service_running(&self) -> Result<bool> {
        let pid = self
            .db
            .query_row("SELECT pid FROM service WHERE id = 1", [], |row| {
                number(row, "pid")
            })
            .optional()?;
        Ok(pid.is_some_and(is_alive))
    }

    /// Events newer than `id`, oldest first.
    pub fn events_after(&self, id: i64) -> Result<Vec<AgentEvent>> {
        let mut query = self.db.prepare_cached(
            "SELECT id, at, kind, task_id, worker, detail FROM events WHERE id > ?1 ORDER BY id",
        )?;
        let events = query.query_map([id], |row| {
            Ok(AgentEvent {
                id: number(row, "id")?,
                at: set_number(row, "at")?,
                kind: text(row, "kind")?,
                task_id: set_number(row, "task_id")?,
                worker: set_text(row, "worker")?,
                detail: text(row, "detail")?,
            })
        })?;
        Ok(events.collect::<rusqlite::Result<_>>()?)
    }

    /// One task with its full texts, or `None` if there is no such task.
    pub fn task(&self, id: i64) -> Result<Option<TaskDetails>> {
        let mut query = self.db.prepare_cached(&format!(
            "SELECT {TASK_COLUMNS}, base, instructions, test_cmd, result, verify, answer
             FROM tasks WHERE id = ?1"
        ))?;
        let details = query.query_row([id], |row| {
            Ok(TaskDetails {
                task: read_task(row)?,
                base: text(row, "base")?,
                instructions: text(row, "instructions")?,
                test_cmd: text(row, "test_cmd")?,
                result: text(row, "result")?,
                verify: text(row, "verify")?,
                answer: text(row, "answer")?,
            })
        });
        Ok(details.optional()?)
    }

    fn workers(&self) -> Result<Vec<Worker>> {
        let can_hold = self
            .db
            .prepare_cached("SELECT 1 FROM pragma_table_info('workers') WHERE name = 'held'")?
            .exists([])?;
        let held = if can_hold { "held" } else { "NULL AS held" };
        let mut query = self.db.prepare_cached(&format!(
            "SELECT name, kind, state, paused_until, model, effort, {held}
             FROM workers ORDER BY name"
        ))?;
        let workers = query.query_map([], |row| {
            Ok(Worker {
                name: text(row, "name")?,
                kind: match text(row, "kind")?.as_str() {
                    "command-code" => WorkerKind::CommandCode,
                    "claude" => WorkerKind::Claude,
                    other => WorkerKind::Other(other.to_owned()),
                },
                state: match text(row, "state")?.as_str() {
                    "ready" => WorkerState::Ready,
                    "needs-login" => WorkerState::NeedsLogin,
                    "paused" => WorkerState::Paused {
                        until: set_number(row, "paused_until")?,
                    },
                    other => WorkerState::Other(other.to_owned()),
                },
                model: text(row, "model")?,
                effort: text(row, "effort")?,
                current_task: None,
                held: row.get("held")?,
            })
        })?;
        Ok(workers.collect::<rusqlite::Result<_>>()?)
    }

    fn tasks(&self) -> Result<Vec<Task>> {
        // A state this version doesn't know counts as unfinished, so it shows.
        let mut query = self.db.prepare_cached(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks
             WHERE id IN (SELECT id FROM tasks ORDER BY id DESC LIMIT ?1)
                OR state NOT IN ('done', 'failed', 'cancelled')
             ORDER BY id DESC"
        ))?;
        let tasks = query.query_map([RECENT_TASKS], read_task)?;
        Ok(tasks.collect::<rusqlite::Result<_>>()?)
    }
}

/// Where agentNet keeps the files of one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFiles {
    folder: PathBuf,
}

impl TaskFiles {
    /// `agentnet_folder` is the folder the database is in.
    pub fn new(agentnet_folder: &Path, task_id: i64) -> Self {
        Self {
            folder: agentnet_folder.join("tasks").join(task_id.to_string()),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The live log, for [`LogReader`](crate::LogReader).
    pub fn events(&self) -> PathBuf {
        self.folder.join("events.ndjson")
    }

    pub fn changes(&self) -> PathBuf {
        self.folder.join("changes.diff")
    }

    pub fn partial(&self) -> PathBuf {
        self.folder.join("partial.diff")
    }

    pub fn verify(&self) -> PathBuf {
        self.folder.join("verify.log")
    }
}

/// A number that SQLite changes when another connection commits.
fn data_version(db: &Connection) -> rusqlite::Result<i64> {
    db.prepare_cached("PRAGMA data_version")?
        .query_row([], |row| row.get(0))
}

fn read_task(row: &Row) -> rusqlite::Result<Task> {
    Ok(Task {
        id: number(row, "id")?,
        repo: text(row, "repo")?,
        title: text(row, "title")?,
        state: match text(row, "state")?.as_str() {
            "queued" => TaskState::Queued,
            "running" => TaskState::Running,
            "done" => TaskState::Done,
            "failed" => TaskState::Failed,
            "needs-input" => TaskState::NeedsInput,
            "cancelled" => TaskState::Cancelled,
            other => TaskState::Other(other.to_owned()),
        },
        check: match text(row, "check_said")?.as_str() {
            "passed" => Check::Passed,
            "failed" => Check::Failed,
            _ => Check::None,
        },
        worker: set_text(row, "worker")?,
        want_worker: set_text(row, "want_worker")?,
        model: text(row, "model")?,
        effort: text(row, "effort")?,
        attempts: number(row, "attempts")?,
        created_at: set_number(row, "created_at")?,
        started_at: set_number(row, "started_at")?,
        finished_at: set_number(row, "finished_at")?,
        not_before: set_number(row, "not_before")?,
    })
}

// agentNet owns the tables, so an empty or oddly typed column becomes an empty
// value here instead of hiding the whole list behind an error.

fn text(row: &Row, column: &str) -> rusqlite::Result<String> {
    Ok(match row.get_ref(column)? {
        ValueRef::Null => String::new(),
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => number.to_string(),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
    })
}

fn set_text(row: &Row, column: &str) -> rusqlite::Result<Option<String>> {
    Ok(Some(text(row, column)?).filter(|text| !text.is_empty()))
}

fn number(row: &Row, column: &str) -> rusqlite::Result<i64> {
    Ok(match row.get_ref(column)? {
        ValueRef::Integer(number) => number,
        ValueRef::Real(number) => number as i64,
        _ => 0,
    })
}

fn set_number(row: &Row, column: &str) -> rusqlite::Result<Option<i64>> {
    Ok(Some(number(row, column)?).filter(|number| *number != 0))
}

unsafe extern "C" {
    fn kill(pid: i32, signal: i32) -> i32;
}

/// Signals a process, or a whole process group when `pid` is negative.
pub(crate) fn send_signal(pid: i32, signal: i32) -> io::Result<()> {
    // SAFETY: kill takes two plain integers and touches no memory of ours.
    match unsafe { kill(pid, signal) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn is_alive(pid: i64) -> bool {
    // Zero and below would ask about whole process groups.
    let Some(pid) = i32::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    match send_signal(pid, 0) {
        Ok(()) => true,
        // EPERM: it exists, but belongs to another user.
        Err(error) => error.kind() == io::ErrorKind::PermissionDenied,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// A database the way the service has it: still open for writing.
    fn service() -> (tempfile::TempDir, Connection, Reader) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("agentnet.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(TABLES).unwrap();
        let State::Installed(reader) = Reader::open(&path).unwrap() else {
            panic!("the database exists");
        };
        (folder, db, reader)
    }

    #[test]
    fn a_missing_database_is_not_an_error() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("agentnet.db");
        assert!(matches!(Reader::open(&path).unwrap(), State::NotInstalled));
        assert!(!path.exists());
    }

    #[test]
    fn changed_is_true_once_after_each_write() {
        let (_folder, db, reader) = service();
        assert!(!reader.changed().unwrap());
        for id in 1..=2 {
            db.execute("INSERT INTO tasks(id, state) VALUES (?1, 'queued')", [id])
                .unwrap();
            assert!(reader.changed().unwrap());
            assert!(!reader.changed().unwrap());
            assert_eq!(reader.snapshot().unwrap().tasks[0].id, id);
            assert!(!reader.changed().unwrap());
        }
    }

    #[test]
    fn an_unfinished_write_neither_blocks_nor_shows() {
        let (_folder, db, reader) = service();
        db.execute_batch("BEGIN IMMEDIATE; INSERT INTO tasks(id, state) VALUES (1, 'queued');")
            .unwrap();
        assert!(!reader.changed().unwrap());
        assert!(reader.snapshot().unwrap().tasks.is_empty());
        db.execute_batch("COMMIT").unwrap();
        assert!(reader.changed().unwrap());
        assert_eq!(reader.snapshot().unwrap().tasks.len(), 1);
    }

    #[test]
    fn the_reader_cannot_write() {
        let (_folder, _db, reader) = service();
        assert!(reader.db.execute("DELETE FROM tasks", []).is_err());
    }

    #[test]
    fn a_pause_shows_once_agentnet_knows_of_pauses() {
        let (_folder, db, reader) = service();
        db.execute_batch(
            "INSERT INTO workers(name, state, kind) VALUES
                ('a', 'ready', 'claude'), ('b', 'ready', 'claude');",
        )
        .unwrap();
        let held = || {
            let workers = reader.snapshot().unwrap().workers;
            workers.iter().map(|w| w.held).collect::<Vec<_>>()
        };
        assert_eq!(held(), [None, None]);
        // agentNet was updated while this was open.
        db.execute_batch(
            "ALTER TABLE workers ADD COLUMN held INTEGER NOT NULL DEFAULT 0;
             UPDATE workers SET held = 1 WHERE name = 'b';",
        )
        .unwrap();
        assert_eq!(held(), [Some(false), Some(true)]);
    }

    #[test]
    fn workers_have_their_state_and_running_task() {
        let (_folder, db, reader) = service();
        db.execute_batch(
            "INSERT INTO workers(name, state, paused_until, kind, model) VALUES
                ('a', 'ready', 0, 'claude', 'opus'),
                ('b', 'paused', 0, 'command-code', NULL),
                ('c', 'paused', 1700, 'command-code', NULL),
                ('d', 'needs-login', 0, 'claude', NULL),
                ('e', 'on-holiday', 0, 'robot', NULL);
             INSERT INTO tasks(id, state, worker) VALUES
                (1, 'done', 'a'), (2, 'running', 'a'), (3, 'needs-input', 'b'), (4, 'lost', 'c');",
        )
        .unwrap();
        let snapshot = reader.snapshot().unwrap();
        let states: Vec<_> = snapshot.workers.iter().map(|w| w.state.clone()).collect();
        assert_eq!(
            states,
            [
                WorkerState::Ready,
                WorkerState::Paused { until: None },
                WorkerState::Paused { until: Some(1700) },
                WorkerState::NeedsLogin,
                WorkerState::Other("on-holiday".into()),
            ]
        );
        assert_eq!(snapshot.workers[0].kind, WorkerKind::Claude);
        assert_eq!(snapshot.workers[1].kind, WorkerKind::CommandCode);
        assert_eq!(snapshot.workers[4].kind, WorkerKind::Other("robot".into()));
        let current: Vec<_> = snapshot.workers.iter().map(|w| w.current_task).collect();
        assert_eq!(current, [Some(2), None, None, None, None]);
        assert_eq!(snapshot.tasks[0].state, TaskState::Other("lost".into()));
        assert_eq!(snapshot.tasks[1].state, TaskState::NeedsInput);
    }

    #[test]
    fn old_tasks_stay_only_while_unfinished() {
        let (_folder, db, reader) = service();
        db.execute_batch(
            "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n WHERE id < 300)
             INSERT INTO tasks(id, state) SELECT id, 'done' FROM n;
             UPDATE tasks SET state = 'queued' WHERE id = 5;",
        )
        .unwrap();
        let tasks = reader.snapshot().unwrap().tasks;
        assert_eq!(tasks.len(), 201);
        assert_eq!(tasks[0].id, 300);
        assert_eq!(tasks[200].id, 5);
    }

    #[test]
    fn a_task_comes_with_its_full_texts() {
        let (_folder, db, reader) = service();
        let long = "word ".repeat(1000);
        db.execute(
            "INSERT INTO tasks(id, instructions, result, verify, state, created_at, started_at)
             VALUES (7, ?1, 'it works', 'ok', 'done', 1000, 0)",
            [&long],
        )
        .unwrap();
        let details = reader.task(7).unwrap().unwrap();
        assert_eq!(details.instructions, long);
        assert_eq!(details.task.title.len(), 200);
        assert_eq!(details.result, "it works");
        assert_eq!(details.verify, "ok");
        assert_eq!(details.task.created_at, Some(1000));
        assert_eq!(details.task.started_at, None);
        assert_eq!(reader.task(8).unwrap(), None);
    }

    #[test]
    fn events_come_after_the_given_one() {
        let (_folder, db, reader) = service();
        db.execute_batch(
            "INSERT INTO events(id, at, kind, task_id, worker, detail) VALUES
                (1, 10, 'queued', 4, NULL, ''), (2, 20, 'started', 4, 'a', 'x');",
        )
        .unwrap();
        let events = reader.events_after(1).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "started");
        assert_eq!(events[0].task_id, Some(4));
        assert_eq!(events[0].worker.as_deref(), Some("a"));
        assert!(reader.events_after(2).unwrap().is_empty());
    }

    #[test]
    fn the_service_runs_while_its_process_lives() {
        let (_folder, db, reader) = service();
        assert!(!reader.service_running().unwrap());
        db.execute(
            "INSERT INTO service(id, pid) VALUES (1, ?1)",
            [std::process::id()],
        )
        .unwrap();
        assert!(reader.snapshot().unwrap().service_running);

        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        for dead in [i64::from(child.id()), 0, -1, i64::MAX] {
            db.execute("UPDATE service SET pid = ?1", [dead]).unwrap();
            assert!(!reader.service_running().unwrap());
        }
        // Process 1 belongs to root, so signalling it gives EPERM.
        assert!(is_alive(1));
    }

    #[test]
    fn task_files_are_in_the_task_folder() {
        let files = TaskFiles::new(Path::new("/h/.agentnet"), 12);
        let folder = Path::new("/h/.agentnet/tasks/12");
        assert_eq!(files.folder(), folder);
        assert_eq!(files.events(), folder.join("events.ndjson"));
        assert_eq!(files.changes(), folder.join("changes.diff"));
        assert_eq!(files.partial(), folder.join("partial.diff"));
        assert_eq!(files.verify(), folder.join("verify.log"));
    }
}
