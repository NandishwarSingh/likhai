//! The background process behind a chat.

use std::{
    collections::HashMap,
    ffi::OsString,
    fmt,
    io::{BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt as _,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde_json::Value;

use crate::protocol::{self, Answer, Event, Image, Permission, ToolCall};

/// How much of the end of stderr is kept to explain a crash.
const STDERR_TAIL: usize = 4096;
/// How long a closed chat gets to save its session before it is killed.
const GOODBYE: Duration = Duration::from_secs(3);
/// How long to go on reading after the process has gone. Something it started
/// may hold its output open for ever.
const LAST_WORDS: Duration = Duration::from_millis(300);

/// Is told about every tool while it waits, from background threads. A tool
/// only starts once [`Tools::before`] returns, so that one can look at the
/// files as they were.
pub trait Tools: Send + Sync {
    fn before(&self, call: &ToolCall);
    /// The user let a tool go on that had to ask.
    fn allowed(&self, id: &str);
    /// The user said no, so it never ran.
    fn denied(&self, id: &str);
    /// It's done, whether it worked or not.
    fn after(&self, call: &ToolCall);
}

impl fmt::Debug for dyn Tools {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Tools")
    }
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The Claude Code program.
    pub program: PathBuf,
    /// The project folder.
    pub folder: PathBuf,
    /// agentNet's MCP config, so the chat has its tools.
    pub mcp_config: Option<PathBuf>,
    /// Added to the system prompt: agentNet's instructions for the boss.
    pub instructions: Option<String>,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    /// Session to carry on with.
    pub resume: Option<String>,
    pub tools: Option<Arc<dyn Tools>>,
    pub env: Vec<(String, String)>,
    pub extra_args: Vec<String>,
}

impl Options {
    fn arguments(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompts",
            "host",
            "--permission-prompt-tool",
            "stdio",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let mut pair = |flag: &str, value: OsString| {
            args.push(flag.into());
            args.push(value);
        };
        if let Some(config) = &self.mcp_config {
            pair("--mcp-config", config.into());
        }
        if let Some(text) = &self.instructions {
            pair("--append-system-prompt", text.into());
        }
        if !self.allowed_tools.is_empty() {
            pair("--allowedTools", self.allowed_tools.join(",").into());
        }
        if let Some(model) = &self.model {
            pair("--model", model.into());
        }
        if let Some(session) = &self.resume {
            pair("--resume", session.into());
        }
        args.extend(self.extra_args.iter().map(OsString::from));
        args
    }
}

type Waiting = Arc<Mutex<HashMap<String, Pending>>>;

enum Pending {
    Permission(Permission),
    Question(Value),
}

/// What the threads around the process tell the one that reports events.
enum Heard {
    Line(Vec<u8>),
    Exited,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What goes to the process, in this order.
enum Outgoing {
    Message(Value),
    /// The answer to a permission, once [`Tools`] knows.
    Allow(String, Value),
    Deny(String, Value),
}

/// A running chat. Dropping it ends the process without blocking.
pub struct Chat {
    writer: mpsc::Sender<Outgoing>,
    waiting: Waiting,
    child: Arc<Mutex<Child>>,
    interrupts: AtomicU64,
    /// The events thread's own way to answer, taken away at the end.
    answers: Arc<Mutex<Option<mpsc::Sender<Outgoing>>>>,
}

impl Chat {
    /// Starts the process. `on_event` is called on a background thread, in
    /// order, and [`Event::Stopped`] is always the last one.
    pub fn start(
        options: &Options,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> anyhow::Result<Self> {
        let mut child = Command::new(&options.program)
            .args(options.arguments())
            .current_dir(&options.folder)
            // Set when likhai itself was started from inside a Claude Code session.
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_ENTRYPOINT")
            .envs(options.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own group, so that what it started can be ended with it.
            .process_group(0)
            .spawn()
            .with_context(|| format!("couldn't start {}", options.program.display()))?;
        let mut stdin = child.stdin.take().context("the chat has no input")?;
        let stdout = child.stdout.take().context("the chat has no output")?;
        let mut stderr = child
            .stderr
            .take()
            .context("the chat has no error output")?;
        let child = Arc::new(Mutex::new(child));
        let waiting: Waiting = Arc::default();

        // Writes happen on their own thread: a full pipe must never hold up the window.
        let (writer, outgoing) = mpsc::channel::<Outgoing>();
        let tools = options.tools.clone();
        thread::Builder::new()
            .name("chat-write".into())
            .spawn(move || {
                for message in outgoing {
                    let message = match (message, &tools) {
                        (Outgoing::Allow(id, answer), Some(tools)) => {
                            tools.allowed(&id);
                            answer
                        }
                        (Outgoing::Deny(id, answer), Some(tools)) => {
                            tools.denied(&id);
                            answer
                        }
                        (
                            Outgoing::Message(message)
                            | Outgoing::Allow(_, message)
                            | Outgoing::Deny(_, message),
                            _,
                        ) => message,
                    };
                    let mut line = message.to_string();
                    line.push('\n');
                    if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
                        return;
                    }
                }
            })?;
        let tail: Arc<Mutex<Vec<u8>>> = Arc::default();
        let tail_writer = tail.clone();
        let tail_reader = thread::Builder::new()
            .name("chat-stderr".into())
            .spawn(move || {
                let mut chunk = [0; 4096];
                while let Ok(n @ 1..) = stderr.read(&mut chunk) {
                    let mut tail = lock(&tail_writer);
                    tail.extend_from_slice(&chunk[..n]);
                    let extra = tail.len().saturating_sub(STDERR_TAIL);
                    tail.drain(..extra);
                }
            })?;

        let (heard, hearing) = mpsc::channel();
        let exited = heard.clone();
        let pid = Pid::from_child(&lock(&child));
        thread::Builder::new()
            .name("chat-wait".into())
            .spawn(move || {
                // Leaves the process to be collected later, so its number can't
                // be given to another one while we may still signal it.
                let _ = waitid(
                    WaitId::Pid(pid),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
                );
                let _ = exited.send(Heard::Exited);
            })?;
        thread::Builder::new()
            .name("chat-read".into())
            .spawn(move || {
                let mut lines = BufReader::new(stdout);
                let mut line = Vec::new();
                while let Ok(1..) = lines.read_until(b'\n', &mut line) {
                    if heard.send(Heard::Line(std::mem::take(&mut line))).is_err() {
                        return;
                    }
                }
            })?;
        let event_waiting = waiting.clone();
        let event_child = child.clone();
        let tools = options.tools.clone();
        let hooks = tools.is_some();
        // Not a full sender, which would keep the process's input open.
        let answers = Arc::new(Mutex::new(Some(writer.clone())));
        let event_answers = answers.clone();
        thread::Builder::new()
            .name("chat-events".into())
            .spawn(move || {
                let mut gone = false;
                loop {
                    let next = if gone {
                        hearing.recv_timeout(LAST_WORDS).ok()
                    } else {
                        hearing.recv().ok()
                    };
                    match next {
                        Some(Heard::Line(line)) => {
                            let line = String::from_utf8_lossy(&line);
                            if let (Some(tools), Some(hook)) = (&tools, protocol::parse_hook(&line))
                            {
                                if hook.ended {
                                    tools.after(&hook.call);
                                } else {
                                    tools.before(&hook.call);
                                }
                                let answer = protocol::hook_response(&hook);
                                if let Some(writer) = &*lock(&event_answers) {
                                    let _ = writer.send(Outgoing::Message(answer));
                                }
                                continue;
                            }
                            for event in protocol::parse(&line) {
                                remember(&event_waiting, &event);
                                on_event(event);
                            }
                        }
                        Some(Heard::Exited) => gone = true,
                        None => break,
                    }
                }
                let deadline = Instant::now() + LAST_WORDS;
                while !tail_reader.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                let code = lock(&event_child).wait().ok().and_then(|s| s.code());
                let stderr = String::from_utf8_lossy(&lock(&tail)).trim().to_owned();
                on_event(Event::Stopped { code, stderr });
            })?;
        let chat = Self {
            writer,
            waiting,
            child,
            interrupts: AtomicU64::new(0),
            answers,
        };
        chat.write(protocol::initialize(hooks));
        Ok(chat)
    }

    fn write(&self, message: Value) {
        // Fails only when the process is gone, and Stopped has said so already.
        let _ = self.writer.send(Outgoing::Message(message));
    }

    pub fn send(&self, text: &str, images: &[Image]) {
        self.write(protocol::user_message(text, images));
    }

    /// Answers a permission request. False when it was already answered or withdrawn.
    pub fn answer_permission(&self, request: &str, answer: &Answer) -> bool {
        let mut waiting = lock(&self.waiting);
        let Some(Pending::Permission(permission)) = waiting.get(request) else {
            return false;
        };
        let id = permission.tool_use.clone();
        let response = protocol::permission_response(permission, answer);
        let _ = self.writer.send(match answer {
            Answer::Deny(_) => Outgoing::Deny(id, response),
            Answer::Allow | Answer::AllowAlways => Outgoing::Allow(id, response),
        });
        waiting.remove(request);
        true
    }

    /// Answers a question, or closes it when `answers` is `None`.
    pub fn answer_question(&self, request: &str, answers: Option<&[(String, String)]>) -> bool {
        let mut waiting = lock(&self.waiting);
        let Some(Pending::Question(input)) = waiting.get(request) else {
            return false;
        };
        self.write(match answers {
            Some(answers) => protocol::question_response(request, input, answers),
            None => protocol::question_dismissed(request),
        });
        waiting.remove(request);
        true
    }

    /// Stops the current turn. The chat stays open.
    pub fn interrupt(&self) {
        let number = self.interrupts.fetch_add(1, Ordering::Relaxed);
        self.write(protocol::interrupt(number));
    }

    pub fn process_id(&self) -> u32 {
        lock(&self.child).id()
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        // Closing its input makes the boss save the session and leave.
        let (closed, _) = mpsc::channel();
        self.writer = closed;
        lock(&self.answers).take();
        let child = self.child.clone();
        let goodbye = move || {
            let deadline = Instant::now() + GOODBYE;
            while Instant::now() < deadline {
                if !matches!(lock(&child).try_wait(), Ok(None)) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            kill_group(&child);
        };
        if thread::Builder::new().spawn(goodbye).is_err() {
            kill_group(&self.child);
        }
    }
}

fn remember(waiting: &Waiting, event: &Event) {
    match event {
        Event::Permission(p) => {
            lock(waiting).insert(p.request.clone(), Pending::Permission(p.clone()));
        }
        Event::Question { request, input, .. } => {
            lock(waiting).insert(request.clone(), Pending::Question(input.clone()));
        }
        Event::RequestCancelled(request) => {
            lock(waiting).remove(request);
        }
        _ => {}
    }
}

/// Ends the process and what it started. Holding the lock keeps it from being
/// collected in between, so the number still belongs to it.
fn kill_group(child: &Mutex<Child>) {
    let mut child = lock(child);
    if matches!(child.try_wait(), Ok(None)) {
        let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
    }
}
