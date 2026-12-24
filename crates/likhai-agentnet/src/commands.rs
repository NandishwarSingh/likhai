//! Runs the `agentNet` program, which makes every change for us.

use std::{
    env,
    io::Read,
    os::unix::{fs::PermissionsExt as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};

use crate::{
    log::clean,
    state::{WorkerKind, send_signal},
};

const TIMEOUT: Duration = Duration::from_secs(30);
/// How much output is kept while a command runs.
const MAX_OUTPUT: usize = 64 * 1024;
/// How many of the last output lines an error holds.
const ERROR_LINES: usize = 10;
const SIGKILL: i32 = 9;

/// Runs agentNet's commands.
///
/// Every command blocks until the program is done, for up to 30 seconds, so
/// call them on a background thread and never on the one that draws. Each
/// gives back what the program printed.
#[derive(Debug, Clone)]
pub struct Commands {
    program: PathBuf,
    timeout: Duration,
}

impl Commands {
    /// `program` is normally what [`find_program`] found.
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            timeout: TIMEOUT,
        }
    }

    /// Cancels a task. Blocks.
    pub fn cancel_task(&self, id: i64) -> Result<String> {
        self.run(&["cancel", &task_id(id)?])
    }

    /// Answers the question a task is waiting on. Blocks.
    pub fn answer_task(&self, id: i64, text: &str) -> Result<String> {
        ensure!(!text.trim().is_empty(), "the answer is empty");
        self.run(&["answer", &task_id(id)?, &never_an_option(text)])
    }

    /// Queues a task for one worker. `test` may be empty. Blocks.
    pub fn new_task(&self, text: &str, repo: &Path, worker: &str, test: &str) -> Result<String> {
        ensure!(!text.trim().is_empty(), "the task is empty");
        check_name(worker)?;
        let repo = repo.to_str();
        let repo = repo.context("the path of the project isn't valid text")?;
        let text = never_an_option(text);
        let mut args = vec!["task", &text, "--repo", repo, "--worker", worker];
        if !test.trim().is_empty() {
            args.extend(["--test", test]);
        }
        self.run(&args)
    }

    /// Adds a worker, which still has to be logged in. Blocks.
    pub fn add_worker(&self, name: &str, kind: WorkerKind) -> Result<String> {
        check_name(name)?;
        let kind = match &kind {
            WorkerKind::CommandCode => "command-code",
            WorkerKind::Claude => "claude",
            WorkerKind::Other(kind) => kind,
        };
        self.run(&["add", name, "--kind", kind, "--no-login"])
    }

    /// Removes a worker. Blocks, and doesn't ask first.
    pub fn remove_worker(&self, name: &str) -> Result<String> {
        check_name(name)?;
        self.run(&["rm", name])
    }

    /// Gives a worker no new tasks, or lets it go on. It finishes the one it
    /// has. Blocks.
    pub fn hold_worker(&self, name: &str, hold: bool) -> Result<String> {
        check_name(name)?;
        self.run(&[if hold { "pause" } else { "resume" }, name])
    }

    /// Starts agentNet's service without its own boss. Blocks.
    pub fn start_service(&self) -> Result<String> {
        self.run(&["up", "--no-boss"])
    }

    /// The program and arguments that log a worker in. This only gives the
    /// command, because a login needs a terminal to run in.
    pub fn login_command(&self, name: &str) -> Result<Vec<String>> {
        check_name(name)?;
        let program = self.program.to_str();
        let program = program.context("the path of agentNet isn't valid text")?;
        Ok([program, "login", name].map(str::to_owned).to_vec())
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        // The answer to a task can be long or private, so errors leave it out.
        let name = format!("agentNet {}", args[0]);
        let mut child = Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own group, so a timeout also stops what the program started.
            .process_group(0)
            .spawn()
            .with_context(|| format!("couldn't run {}", self.program.display()))?;

        let output = Arc::new(Mutex::new(Vec::new()));
        let (done, all_read) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            collect(stdout, output.clone(), done.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            collect(stderr, output.clone(), done);
        }
        let status = wait(&mut child, self.timeout)?;
        // The readers are done once both pipes close, which is normally now. A
        // service that was started may hold on to them, so don't insist.
        for _ in 0..2 {
            if all_read.recv_timeout(Duration::from_millis(300)).is_err() {
                break;
            }
        }
        let output = output.lock().unwrap_or_else(PoisonError::into_inner);
        let output = clean(&String::from_utf8_lossy(&output));
        match status {
            Some(status) if status.success() => Ok(output.trim().to_owned()),
            Some(status) => bail!("{name} failed ({status}){}", last_lines(&output)),
            None => bail!(
                "{name} took longer than {} seconds and was stopped{}",
                self.timeout.as_secs_f32(),
                last_lines(&output)
            ),
        }
    }
}

/// Looks for a program in PATH and then in the usual folders, because an app
/// started from the Dock has a short PATH.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let home = env::var_os("HOME").into_iter();
    let home =
        home.flat_map(|home| [".local/bin", ".cargo/bin"].map(|bin| Path::new(&home).join(bin)));
    let usual = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
    find_in(env::split_paths(&path).chain(home).chain(usual), name)
}

fn find_in(folders: impl IntoIterator<Item = PathBuf>, name: &str) -> Option<PathBuf> {
    folders
        .into_iter()
        // A relative folder would depend on the project that is open.
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(name))
        .find(|file| {
            file.metadata()
                .is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
        })
}

fn check_name(name: &str) -> Result<()> {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
    ensure!(
        (1..=40).contains(&name.len()) && name.bytes().all(allowed) && !name.starts_with('-'),
        "a worker's name is 1 to 40 letters, digits, dashes or underscores, \
         and doesn't start with a dash"
    );
    Ok(())
}

/// A leading space keeps text from being read as an option, and means nothing
/// to the worker.
fn never_an_option(text: &str) -> String {
    let space = if text.starts_with('-') { " " } else { "" };
    format!("{space}{text}")
}

fn task_id(id: i64) -> Result<String> {
    // A negative number would be read as an option.
    ensure!(id > 0, "there is no task {id}");
    Ok(id.to_string())
}

/// Waits for the program, or kills it and gives `None` when time is up.
fn wait(child: &mut Child, timeout: Duration) -> Result<Option<ExitStatus>> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= timeout {
            // It isn't reaped yet, so the id can't belong to anyone else.
            let group = i32::try_from(child.id()).map(|id| send_signal(-id, SIGKILL));
            if !matches!(group, Ok(Ok(()))) {
                child.kill()?;
            }
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Keeps the end of what comes out of a pipe, on a thread of its own so the
/// program never waits for us to read.
fn collect(
    mut pipe: impl Read + Send + 'static,
    output: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Sender<()>,
) {
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = pipe.read(&mut buffer) {
            let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
            output.extend_from_slice(&buffer[..count]);
            let extra = output.len().saturating_sub(MAX_OUTPUT);
            output.drain(..extra);
        }
        // Nobody may be waiting any more, and that's fine.
        _ = done.send(());
    });
}

fn last_lines(output: &str) -> String {
    let lines = output.lines().filter(|line| !line.trim().is_empty());
    let mut last: Vec<&str> = lines.rev().take(ERROR_LINES).collect();
    last.reverse();
    if last.is_empty() {
        return String::new();
    }
    format!(":\n{}", last.join("\n"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// A stand-in for agentNet that runs `script` in its own folder.
    fn fake(script: &str) -> (tempfile::TempDir, Commands) {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("agentNet");
        let script = format!("#!/bin/sh\ncd \"$(dirname \"$0\")\"\n{script}\n");
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        (folder, Commands::new(program))
    }

    #[test]
    fn arguments_arrive_as_they_are() {
        let (folder, commands) = fake("printf '[%s]' \"$@\" > args; cat; echo fine");
        let args = || fs::read_to_string(folder.path().join("args")).unwrap();

        assert_eq!(commands.cancel_task(12).unwrap(), "fine");
        assert_eq!(args(), "[cancel][12]");
        commands
            .answer_task(3, "use $HOME; `ls` \"a\"\n'b'")
            .unwrap();
        assert_eq!(args(), "[answer][3][use $HOME; `ls` \"a\"\n'b']");
        commands.answer_task(3, "--force").unwrap();
        assert_eq!(args(), "[answer][3][ --force]");
        commands.add_worker("claude-2", WorkerKind::Claude).unwrap();
        assert_eq!(args(), "[add][claude-2][--kind][claude][--no-login]");
        let repo = Path::new("/work/a b");
        commands.new_task("- fix it", repo, "cc-b", "").unwrap();
        assert_eq!(
            args(),
            "[task][ - fix it][--repo][/work/a b][--worker][cc-b]"
        );
        commands.new_task("fix", repo, "cc-b", "make test").unwrap();
        assert!(args().ends_with("[--worker][cc-b][--test][make test]"));
        commands.remove_worker("claude-2").unwrap();
        assert_eq!(args(), "[rm][claude-2]");
        commands.hold_worker("claude-2", true).unwrap();
        assert_eq!(args(), "[pause][claude-2]");
        commands.hold_worker("claude-2", false).unwrap();
        assert_eq!(args(), "[resume][claude-2]");
        commands.start_service().unwrap();
        assert_eq!(args(), "[up][--no-boss]");
    }

    #[test]
    fn bad_input_never_reaches_the_program() {
        let (folder, commands) = fake("touch ran");
        let long = "a".repeat(41);
        for name in ["", "-rf", "a b", "a/b", "é", "a\n", long.as_str()] {
            assert!(commands.add_worker(name, WorkerKind::Claude).is_err());
            assert!(commands.remove_worker(name).is_err());
            assert!(commands.hold_worker(name, true).is_err());
            assert!(commands.login_command(name).is_err());
        }
        assert!(commands.cancel_task(-1).is_err());
        assert!(commands.answer_task(1, " \n").is_err());
        assert!(commands.new_task(" ", Path::new("/x"), "a", "").is_err());
        assert!(!folder.path().join("ran").exists());
        assert!(check_name(&"a".repeat(40)).is_ok());
    }

    #[test]
    fn an_error_holds_the_last_lines() {
        let (_folder, commands) =
            fake("i=0; while [ $i -lt 30 ]; do i=$((i+1)); echo \"line $i\"; done; exit 3");
        let error = commands.cancel_task(1).unwrap_err().to_string();
        assert!(error.contains("agentNet cancel failed"), "{error}");
        assert!(error.contains("line 21\n"), "{error}");
        assert!(error.ends_with("line 30"), "{error}");
        assert!(!error.contains("line 20\n"), "{error}");
    }

    #[test]
    fn a_hanging_program_is_killed_with_its_children() {
        let (folder, mut commands) = fake("echo waiting >&2; sleep 60 & echo $! > pid; wait");
        commands.timeout = Duration::from_secs(3);
        let start = Instant::now();
        let error = commands.start_service().unwrap_err().to_string();
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(error.contains("was stopped:\nwaiting"), "{error}");

        let pid = fs::read_to_string(folder.path().join("pid")).unwrap();
        let pid = pid.trim().parse().unwrap();
        // The system may need a moment to clear up a process without a parent.
        let gone = (0..500).any(|_| {
            thread::sleep(Duration::from_millis(10));
            send_signal(pid, 0).is_err()
        });
        assert!(gone);
    }

    #[test]
    fn a_service_left_running_does_not_hold_us_up() {
        let (_folder, commands) = fake("sleep 5 & echo started");
        let start = Instant::now();
        assert_eq!(commands.start_service().unwrap(), "started");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn a_missing_program_is_an_error() {
        let commands = Commands::new(PathBuf::from("/nowhere/agentNet"));
        let error = commands.start_service().unwrap_err().to_string();
        assert!(error.contains("/nowhere/agentNet"));
    }

    #[test]
    fn the_login_is_only_described() {
        let commands = Commands::new(PathBuf::from("/bin/agentNet"));
        let command = commands.login_command("claude-1").unwrap();
        assert_eq!(command, ["/bin/agentNet", "login", "claude-1"]);
    }

    #[test]
    fn only_a_program_that_can_run_is_found() {
        let (good, commands) = fake("");
        let bad = tempfile::tempdir().unwrap();
        fs::write(bad.path().join("agentNet"), "").unwrap();
        let folders = [bad.path(), good.path()].map(Path::to_path_buf);
        assert_eq!(find_in(folders, "agentNet"), Some(commands.program));
        assert_eq!(find_in([bad.path().to_path_buf()], "agentNet"), None);
    }
}
