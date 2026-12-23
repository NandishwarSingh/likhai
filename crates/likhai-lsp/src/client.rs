//! One running language server.
//!
//! Each client has a few threads, and none of them polls, so an idle server costs nothing:
//! a writer, a reader, one that drains stderr, one that waits for the process to end, and
//! one that watches the clock for timeouts and for a shutdown that takes too long.

use std::collections::HashMap;
use std::fmt;
use std::io::{BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use lsp_types::notification::{self, Notification};
use lsp_types::request::{self, Request};
use lsp_types::{
    ApplyWorkspaceEditResponse, ClientCapabilities, ClientInfo, CompletionClientCapabilities,
    CompletionItemCapability, CompletionItemCapabilityResolveSupport, CompletionItemTag,
    CompletionListCapability, DiagnosticTag, GeneralClientCapabilities, GotoCapability,
    HoverClientCapabilities, InitializeParams, InitializeResult, InsertTextMode,
    InsertTextModeSupport, LogMessageParams, MarkupKind, MessageType, NumberOrString,
    ParameterInformationSettings, PositionEncodingKind, ProgressParams, ProgressParamsValue,
    PublishDiagnosticsClientCapabilities, PublishDiagnosticsParams, ResourceOperationKind,
    ServerCapabilities, ShowMessageParams, SignatureHelpClientCapabilities,
    SignatureInformationSettings, TagSupport, TextDocumentClientCapabilities,
    TextDocumentSyncClientCapabilities, WindowClientCapabilities, WorkDoneProgress,
    WorkspaceClientCapabilities, WorkspaceEditClientCapabilities, WorkspaceFolder,
};
use serde_json::{Value, json};

use crate::edits::Encoding;
use crate::transport::{Message, ResponseError, TransportError, read_message, write_message};
use crate::uri::path_to_uri;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// jdtls can take several seconds before it answers its first message.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a server gets to end by itself before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);
/// How long to wait for the last output of a server that has ended.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
/// Far enough away to mean never, and still within what an `Instant` can hold.
const LONGEST_WAIT: Duration = Duration::from_secs(365 * 24 * 60 * 60);
const STDERR_TAIL: usize = 4 * 1024;

const METHOD_NOT_FOUND: i64 = -32601;

/// How to start a language server.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Added to likhai's own environment.
    pub env: Vec<(String, String)>,
    pub initialization_options: Option<Value>,
    /// What the server gets when it asks for its settings, with their sections nested:
    /// `python.pythonPath` is a field in `python`.
    pub settings: Value,
}

#[derive(Debug, Clone, PartialEq)]
// Only Ready is large, and it comes once for each server.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    /// The server has answered initialize.
    Ready(ServerCapabilities),
    Diagnostics(PublishDiagnosticsParams),
    Progress {
        title: String,
        message: Option<String>,
        percentage: Option<u32>,
        done: bool,
    },
    /// Something to show or log. What a server only wants in its log has the level `Log`.
    Message {
        level: Level,
        text: String,
    },
    /// The process has ended, whether it was asked to or not. Always the last event.
    Stopped {
        /// `None` when a signal ended it.
        code: Option<i32>,
        /// At most the last 4 KB the server wrote to stderr.
        stderr_tail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Error,
    Warning,
    Info,
    Log,
}

/// Names a request, so that it can be cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(i32);

/// Why a request has no result. Get it out of the `anyhow::Error` with `downcast_ref`.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestError {
    /// The server answered with an error.
    Server {
        code: i64,
        message: String,
    },
    TimedOut,
    Cancelled,
    Stopped,
    /// The request couldn't be sent, for example because it is too big.
    NotSent(String),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Server { code, message } => write!(f, "{message} (error {code})"),
            Self::TimedOut => f.write_str("the server took too long to answer"),
            Self::Cancelled => f.write_str("the request was cancelled"),
            Self::Stopped => f.write_str("the server stopped"),
            Self::NotSent(reason) => write!(f, "the request wasn't sent: {reason}"),
        }
    }
}

impl std::error::Error for RequestError {}

/// A running language server. Dropping it stops the server in the background.
pub struct Client {
    inner: Arc<Inner>,
}

impl Client {
    /// Starts the server in `root` and returns without waiting for it to answer.
    ///
    /// `on_event` runs on the client's own threads, so it should hand the event on and return.
    pub fn start(
        spec: ServerSpec,
        root: PathBuf,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let initialize = initialize_params(&spec, &root)?;
        let mut child = Command::new(&spec.command)
            .args(&spec.args)
            .envs(spec.env.iter().map(|(name, value)| (name, value)))
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own group, so that helpers it starts can be killed along with it.
            .process_group(0)
            .spawn()
            .with_context(|| format!("starting {} ({})", spec.name, spec.command))?;
        let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            return Err(anyhow!("{} has no pipes", spec.name));
        };

        let (outgoing, queue) = mpsc::channel();
        let inner = Arc::new(Inner {
            name: spec.name,
            root,
            settings: spec.settings,
            pid: child.id() as i32,
            next_id: AtomicI32::new(1),
            outgoing,
            state: Mutex::new(State {
                phase: Phase::Running,
                exited: false,
                timeout: REQUEST_TIMEOUT,
                encoding: Encoding::default(),
                abilities: None,
                pending: HashMap::new(),
            }),
            changed: Condvar::new(),
            on_event: Box::new(on_event),
        });

        // Dropped by the reader and the stderr thread once they have seen everything.
        let (open, drained) = mpsc::channel::<()>();
        let tail = Arc::new(Mutex::new(Vec::new()));
        let threads = [
            spawn("lsp-wait", {
                let (inner, tail) = (inner.clone(), tail.clone());
                move || wait_for_exit(&inner, child, &drained, &tail)
            }),
            spawn("lsp-write", {
                let inner = inner.clone();
                move || write_loop(&inner, stdin, &queue)
            }),
            spawn("lsp-read", {
                let (inner, open) = (inner.clone(), open.clone());
                move || {
                    read_loop(&inner, stdout);
                    drop(open);
                    // Without its output the server is of no use, even if it is still there.
                    inner.kill_unless_exited_by(Instant::now() + STOP_TIMEOUT);
                }
            }),
            spawn("lsp-stderr", move || {
                drain(stderr, &tail);
                drop(open);
            }),
            spawn("lsp-clock", {
                let inner = inner.clone();
                move || watch_clock(&inner)
            }),
        ];
        let client = Self { inner };
        if let Some(error) = threads.into_iter().find_map(Result::err) {
            client.inner.kill();
            return Err(error).context("starting a thread for the language server");
        }

        client.inner.initialize(initialize);
        Ok(client)
    }

    /// Sends a request. `done` is called exactly once, whatever happens.
    ///
    /// It runs on one of the client's threads, except that [`cancel`](Self::cancel) and a
    /// server that has already stopped call it before returning. It shouldn't take long.
    pub fn request<R: Request>(
        &self,
        params: R::Params,
        done: impl FnOnce(anyhow::Result<R::Result>) + Send + 'static,
    ) -> RequestId {
        let timeout = self.inner.lock().timeout;
        let id = self.inner.request(
            R::METHOD,
            move || serde_json::to_value(params),
            timeout,
            Urgency::AfterInitialize,
            move |answer| {
                done(answer.map_err(Into::into).and_then(|value| {
                    serde_json::from_value(value)
                        .with_context(|| format!("reading the answer to {}", R::METHOD))
                }));
            },
        );
        RequestId(id)
    }

    /// Tells the server to forget a request, and calls its `done` with
    /// [`RequestError::Cancelled`]. Does nothing if the request is already finished.
    pub fn cancel(&self, id: RequestId) {
        if let Some(pending) = self.inner.take(id.0) {
            self.inner.send_cancel(id.0);
            pending.finish(Err(RequestError::Cancelled));
        }
    }

    pub fn notify<N: Notification>(&self, params: N::Params) {
        self.inner.notify(N::METHOD, Urgency::AfterInitialize, || {
            serde_json::to_value(params)
        });
    }

    /// What the columns of every position are counted in, in both directions. Only right once
    /// the server is [ready](Event::Ready), so don't ask before there is an answer to read.
    pub fn encoding(&self) -> Encoding {
        self.inner.lock().encoding
    }

    /// What the server can do. `None` until it is [ready](Event::Ready).
    pub fn abilities(&self) -> Option<Arc<ServerCapabilities>> {
        self.inner.lock().abilities.clone()
    }

    /// How long later requests may take. It is 10 seconds to begin with.
    pub fn set_request_timeout(&self, timeout: Duration) {
        self.inner.lock().timeout = timeout;
    }

    /// Asks the server to stop, and kills it if it hasn't after a second. Returns at once.
    pub fn shutdown(&self) {
        let mut state = self.inner.lock();
        if state.phase == Phase::Running {
            state.phase = Phase::Stopping;
            self.inner.changed.notify_all();
        }
    }

    /// Blocks until the server has ended, for when likhai itself is about to quit.
    /// Returns false if it is still there after `timeout`.
    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        self.inner
            .wait_until(deadline(timeout), |state| state.phase == Phase::Stopped)
            .phase
            == Phase::Stopped
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Inner {
    name: String,
    root: PathBuf,
    settings: Value,
    /// Also the id of its process group.
    pid: i32,
    next_id: AtomicI32,
    outgoing: Sender<Outgoing>,
    state: Mutex<State>,
    /// Signalled on every change to `state` that a thread may be waiting for.
    changed: Condvar,
    on_event: Box<dyn Fn(Event) + Send + Sync>,
}

struct State {
    phase: Phase,
    /// The process is gone and its id no longer belongs to it.
    exited: bool,
    timeout: Duration,
    encoding: Encoding,
    abilities: Option<Arc<ServerCapabilities>>,
    pending: HashMap<i32, Pending>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    Stopping,
    /// Nothing will be answered any more.
    Stopped,
}

type Answer = Result<Value, RequestError>;

struct Pending {
    deadline: Instant,
    done: Box<dyn FnOnce(Answer) + Send>,
}

impl Pending {
    /// The entry has left the map by now, which is what makes this happen only once.
    fn finish(self, answer: Answer) {
        guarded(|| (self.done)(answer));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Urgency {
    /// Held back until the server has answered initialize.
    AfterInitialize,
    /// Written straight away.
    Now,
}

enum Outgoing {
    Message(Urgency, Draft),
    /// The server has answered initialize, so what was held back can go.
    Open,
    /// Close the server's stdin.
    Close,
}

struct Draft {
    /// The request to fail if this can't be sent.
    id: Option<i32>,
    /// Runs on the writer thread, because turning a whole file into JSON takes a while.
    build: Box<dyn FnOnce() -> serde_json::Result<Message> + Send>,
}

impl Inner {
    /// Nothing can panic halfway through a change to the state, so a poisoned lock is fine.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_until(&self, end: Instant, ready: impl Fn(&State) -> bool) -> MutexGuard<'_, State> {
        let left = end.saturating_duration_since(Instant::now());
        self.changed
            .wait_timeout_while(self.lock(), left, |state| !ready(state))
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    fn emit(&self, event: Event) {
        guarded(|| (self.on_event)(event));
    }

    fn complain(&self, text: String) {
        self.emit(Event::Message {
            level: Level::Error,
            text,
        });
    }

    fn queue(&self, outgoing: Outgoing) {
        // This fails once the writer is gone. Requests are then failed when the process ends.
        let _ = self.outgoing.send(outgoing);
    }

    fn request(
        &self,
        method: &'static str,
        params: impl FnOnce() -> serde_json::Result<Value> + Send + 'static,
        timeout: Duration,
        urgency: Urgency,
        done: impl FnOnce(Answer) + Send + 'static,
    ) -> i32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let pending = Pending {
            deadline: deadline(timeout),
            done: Box::new(done),
        };
        let mut state = self.lock();
        let open = match urgency {
            Urgency::AfterInitialize => state.phase == Phase::Running,
            Urgency::Now => state.phase != Phase::Stopped,
        };
        if !open {
            drop(state);
            pending.finish(Err(RequestError::Stopped));
            return id;
        }
        state.pending.insert(id, pending);
        self.changed.notify_all();
        drop(state);
        let build = move || {
            Ok(Message::Request {
                id: id.into(),
                method: method.into(),
                params: params()?,
            })
        };
        self.queue(Outgoing::Message(
            urgency,
            Draft {
                id: Some(id),
                build: Box::new(build),
            },
        ));
        id
    }

    fn notify(
        &self,
        method: &'static str,
        urgency: Urgency,
        params: impl FnOnce() -> serde_json::Result<Value> + Send + 'static,
    ) {
        let build = move || {
            Ok(Message::Notification {
                method: method.into(),
                params: params()?,
            })
        };
        self.queue(Outgoing::Message(
            urgency,
            Draft {
                id: None,
                build: Box::new(build),
            },
        ));
    }

    fn send_cancel(&self, id: i32) {
        self.notify(
            notification::Cancel::METHOD,
            Urgency::AfterInitialize,
            move || Ok(json!({ "id": id })),
        );
    }

    fn take(&self, id: i32) -> Option<Pending> {
        self.lock().pending.remove(&id)
    }

    fn initialize(self: &Arc<Self>, params: InitializeParams) {
        let inner = self.clone();
        self.request(
            request::Initialize::METHOD,
            move || serde_json::to_value(params),
            INITIALIZE_TIMEOUT,
            Urgency::Now,
            move |answer| {
                let answer = answer.map_err(anyhow::Error::from).and_then(|value| {
                    Ok(serde_json::from_value::<InitializeResult>(value)?.capabilities)
                });
                match answer {
                    // It has been told to shut down in the meantime.
                    Ok(_) if inner.lock().phase != Phase::Running => {}
                    Ok(capabilities) => {
                        let mut state = inner.lock();
                        state.encoding = Encoding::picked_by(&capabilities);
                        state.abilities = Some(Arc::new(capabilities.clone()));
                        drop(state);
                        inner.notify(notification::Initialized::METHOD, Urgency::Now, || {
                            Ok(json!({}))
                        });
                        inner.queue(Outgoing::Open);
                        inner.emit(Event::Ready(capabilities));
                    }
                    // The Stopped event says enough about this one.
                    Err(error) if is_stopped(&error) => {}
                    Err(error) => {
                        inner.complain(format!("{} couldn't start: {error:#}", inner.name));
                        inner.kill();
                    }
                }
            },
        );
    }

    /// Kills the server and every process it started.
    fn kill(&self) {
        // Holding the lock keeps `exited` true to its word until the signal is sent.
        let state = self.lock();
        if !state.exited {
            kill_group(self.pid);
        }
    }

    fn kill_unless_exited_by(&self, end: Instant) {
        drop(self.wait_until(end, |state| state.exited));
        self.kill();
    }

    fn handle_request(&self, id: Value, method: &str, params: &Value) {
        let result = match method {
            request::WorkspaceConfiguration::METHOD => {
                let items = params["items"].as_array().into_iter().flatten();
                Ok(items.map(|item| section(&self.settings, item)).collect())
            }
            request::WorkDoneProgressCreate::METHOD
            | request::RegisterCapability::METHOD
            | request::UnregisterCapability::METHOD => Ok(Value::Null),
            request::WorkspaceFoldersRequest::METHOD => Ok(json!(workspace_folders(&self.root))),
            request::ApplyWorkspaceEdit::METHOD => Ok(json!(ApplyWorkspaceEditResponse {
                applied: false,
                failure_reason: Some("likhai doesn't apply edits from the server".into()),
                failed_change: None,
            })),
            _ => Err(ResponseError {
                code: METHOD_NOT_FOUND,
                message: format!("likhai doesn't support {method}"),
                data: None,
            }),
        };
        let build = move || Ok(Message::Response { id, result });
        self.queue(Outgoing::Message(
            Urgency::Now,
            Draft {
                id: None,
                build: Box::new(build),
            },
        ));
    }

    fn handle_response(&self, id: &Value, result: Result<Value, ResponseError>) {
        let pending = id
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(|id| self.take(id));
        match (pending, result) {
            (Some(pending), result) => {
                pending.finish(result.map_err(|error| RequestError::Server {
                    code: error.code,
                    message: error.message,
                }));
            }
            (None, Err(error)) if id.is_null() => {
                self.complain(format!("{}: {}", self.name, error.message));
            }
            // An answer to a request that was cancelled or timed out.
            (None, _) => {}
        }
    }

    fn handle_notification(
        &self,
        method: &str,
        params: Value,
        titles: &mut HashMap<NumberOrString, String>,
    ) {
        let event = match method {
            notification::PublishDiagnostics::METHOD => {
                serde_json::from_value(params).map(|params| Some(Event::Diagnostics(params)))
            }
            notification::Progress::METHOD => {
                // Progress of any other kind belongs to requests likhai doesn't make.
                Ok(serde_json::from_value(params)
                    .ok()
                    .and_then(|params| progress_event(params, titles)))
            }
            notification::ShowMessage::METHOD => {
                serde_json::from_value(params).map(|params: ShowMessageParams| {
                    Some(Event::Message {
                        level: level(params.typ),
                        text: params.message,
                    })
                })
            }
            notification::LogMessage::METHOD => {
                serde_json::from_value(params).map(|params: LogMessageParams| {
                    Some(Event::Message {
                        level: Level::Log,
                        text: params.message,
                    })
                })
            }
            _ => Ok(None),
        };
        match event {
            Ok(Some(event)) => self.emit(event),
            Ok(None) => {}
            Err(error) => self.emit(Event::Message {
                level: Level::Log,
                text: format!("{} sent a {method} that can't be read: {error}", self.name),
            }),
        }
    }
}

fn write_loop(inner: &Inner, mut stdin: impl Write, queue: &Receiver<Outgoing>) {
    // What waits for the answer to initialize. `None` once it has come.
    let mut held = Some(Vec::new());
    for outgoing in queue {
        let drafts = match (outgoing, &mut held) {
            (Outgoing::Close, _) => return,
            (Outgoing::Open, held) => held.take().unwrap_or_default(),
            (Outgoing::Message(Urgency::AfterInitialize, draft), Some(held)) => {
                held.push(draft);
                continue;
            }
            (Outgoing::Message(_, draft), _) => vec![draft],
        };
        for draft in drafts {
            if !write_draft(inner, &mut stdin, draft) {
                // The server has closed its end, so it is on its way out or of no use.
                inner.kill_unless_exited_by(Instant::now() + STOP_TIMEOUT);
                return;
            }
        }
    }
}

/// Returns false when the pipe is broken.
fn write_draft(inner: &Inner, stdin: &mut impl Write, draft: Draft) -> bool {
    let written = (draft.build)()
        .map_err(|error| TransportError::Body(error.to_string()))
        .and_then(|message| write_message(stdin, &message));
    match written {
        Ok(()) => true,
        Err(TransportError::Io(_)) => false,
        Err(error) => {
            match draft.id.and_then(|id| inner.take(id)) {
                Some(pending) => pending.finish(Err(RequestError::NotSent(error.to_string()))),
                None => inner.complain(format!("couldn't write to {}: {error}", inner.name)),
            }
            true
        }
    }
}

fn read_loop(inner: &Inner, stdout: impl Read) {
    let mut input = BufReader::new(stdout);
    let mut titles = HashMap::new();
    loop {
        match read_message(&mut input) {
            Ok(Some(Message::Request { id, method, params })) => {
                inner.handle_request(id, &method, &params);
            }
            Ok(Some(Message::Notification { method, params })) => {
                inner.handle_notification(&method, params, &mut titles);
            }
            Ok(Some(Message::Response { id, result })) => inner.handle_response(&id, result),
            Ok(None) | Err(TransportError::Io(_)) => return,
            Err(error) => {
                inner.complain(format!("{} sent something unreadable: {error}", inner.name));
                if !matches!(error, TransportError::Body(_)) {
                    // There is no telling where the next message starts.
                    inner.kill();
                    return;
                }
            }
        }
    }
}

/// Reads stderr to its end, so the server never blocks on it, and keeps the last part.
fn drain(mut stderr: impl Read, tail: &Mutex<Vec<u8>>) {
    let mut chunk = [0; 8 * 1024];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => return,
            Ok(count) => {
                let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                tail.extend_from_slice(&chunk[..count]);
                let extra = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..extra);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn tail_text(tail: &[u8]) -> String {
    // The cut may have gone through a character.
    let start = tail
        .iter()
        .take(3)
        .take_while(|&&byte| byte & 0xC0 == 0x80)
        .count();
    let text = String::from_utf8_lossy(&tail[start..]);
    // Every bad byte becomes a three byte mark, which can push it back over the limit.
    let cut = text.ceil_char_boundary(text.len().saturating_sub(STDERR_TAIL));
    text[cut..].to_string()
}

/// Waits for the process, then tells everyone who still expects something from it.
fn wait_for_exit(inner: &Inner, mut child: Child, drained: &Receiver<()>, tail: &Mutex<Vec<u8>>) {
    let code = child.wait().ok().and_then(|status| status.code());
    // Helpers left behind would live on, and keep the pipes open.
    kill_group(inner.pid);
    inner.lock().exited = true;
    inner.changed.notify_all();

    // It may have answered something right before it ended. Both threads end by
    // dropping their sender, so this returns early unless a pipe is still held open.
    let _ = drained.recv_timeout(DRAIN_TIMEOUT);

    let mut state = inner.lock();
    state.phase = Phase::Stopped;
    let pending = std::mem::take(&mut state.pending);
    drop(state);
    inner.changed.notify_all();
    inner.queue(Outgoing::Close);
    for pending in pending.into_values() {
        pending.finish(Err(RequestError::Stopped));
    }
    let stderr_tail = tail_text(&tail.lock().unwrap_or_else(PoisonError::into_inner));
    inner.emit(Event::Stopped { code, stderr_tail });
}

/// Fails requests that take too long, and sees a shutdown through to the end.
fn watch_clock(inner: &Inner) {
    let mut state = inner.lock();
    loop {
        match state.phase {
            Phase::Running => {}
            Phase::Stopping => {
                drop(state);
                return stop_server(inner);
            }
            Phase::Stopped => return,
        }
        let now = Instant::now();
        let late: Vec<i32> = state
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(&id, _)| id)
            .collect();
        if !late.is_empty() {
            drop(state);
            for id in late {
                if let Some(pending) = inner.take(id) {
                    inner.send_cancel(id);
                    pending.finish(Err(RequestError::TimedOut));
                }
            }
            state = inner.lock();
            continue;
        }
        state = match state.pending.values().map(|pending| pending.deadline).min() {
            Some(next) => {
                inner
                    .changed
                    .wait_timeout(state, next - now)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => inner
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner),
        };
    }
}

fn stop_server(inner: &Inner) {
    let end = Instant::now() + STOP_TIMEOUT;
    let (answered, answer) = mpsc::channel();
    inner.request(
        request::Shutdown::METHOD,
        || Ok(Value::Null),
        STOP_TIMEOUT,
        Urgency::Now,
        move |_| {
            let _ = answered.send(());
        },
    );
    // A server that doesn't answer still gets some time to act on exit.
    let _ = answer.recv_timeout(STOP_TIMEOUT / 2);
    inner.notify(notification::Exit::METHOD, Urgency::Now, || Ok(Value::Null));
    inner.queue(Outgoing::Close);
    inner.kill_unless_exited_by(end);
}

/// Unlike a plain sum, this can't overflow, whatever the caller asks for.
pub(crate) fn deadline(timeout: Duration) -> Instant {
    Instant::now() + timeout.min(LONGEST_WAIT)
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    thread::Builder::new()
        .name(name.into())
        .spawn(run)
        .map(|_| ())
}

/// Runs a callback, and keeps a panic in it from taking the thread down.
/// The panic hook has already reported it by then.
fn guarded(callback: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(callback));
}

fn is_stopped(error: &anyhow::Error) -> bool {
    error.downcast_ref() == Some(&RequestError::Stopped)
}

// std can only kill the one process it started, not its group.
unsafe extern "C" {
    safe fn kill(pid: i32, signal: i32) -> i32;
}

fn kill_group(leader: i32) {
    const SIGKILL: i32 = 9;
    // Fails when nothing is left in the group, which is just as well.
    let _ = kill(-leader, SIGKILL);
}

fn level(kind: MessageType) -> Level {
    match kind {
        MessageType::ERROR => Level::Error,
        MessageType::WARNING => Level::Warning,
        MessageType::INFO => Level::Info,
        _ => Level::Log,
    }
}

/// Only the first step of a progress has the title, so it is kept until the last one.
fn progress_event(
    params: ProgressParams,
    titles: &mut HashMap<NumberOrString, String>,
) -> Option<Event> {
    let ProgressParamsValue::WorkDone(progress) = params.value;
    let (title, message, percentage, done) = match progress {
        WorkDoneProgress::Begin(begin) => {
            titles.insert(params.token, begin.title.clone());
            (begin.title, begin.message, begin.percentage, false)
        }
        WorkDoneProgress::Report(report) => (
            titles.get(&params.token)?.clone(),
            report.message,
            report.percentage,
            false,
        ),
        WorkDoneProgress::End(end) => (titles.remove(&params.token)?, end.message, None, true),
    };
    Some(Event::Progress {
        title,
        message,
        percentage,
        done,
    })
}

/// The part of the settings that an item of `workspace/configuration` asks for.
fn section(settings: &Value, item: &Value) -> Value {
    let name = item["section"].as_str().unwrap_or_default();
    let mut parts = name.split('.').filter(|part| !part.is_empty());
    let found = parts.try_fold(settings, |settings, part| settings.get(part));
    found.cloned().unwrap_or_default()
}

fn workspace_folders(root: &Path) -> Option<Vec<WorkspaceFolder>> {
    let name = root.file_name().unwrap_or(root.as_os_str());
    Some(vec![WorkspaceFolder {
        uri: path_to_uri(root).ok()?,
        name: name.to_string_lossy().into_owned(),
    }])
}

// Older servers only know root_uri, which newer versions of LSP call deprecated.
#[allow(deprecated)]
fn initialize_params(spec: &ServerSpec, root: &Path) -> anyhow::Result<InitializeParams> {
    Ok(InitializeParams {
        process_id: Some(std::process::id()),
        root_uri: Some(path_to_uri(root)?),
        initialization_options: spec.initialization_options.clone(),
        capabilities: capabilities(),
        workspace_folders: workspace_folders(root),
        client_info: Some(ClientInfo {
            name: "likhai".into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
        ..InitializeParams::default()
    })
}

fn capabilities() -> ClientCapabilities {
    let strings = |names: &[&str]| names.iter().map(|&name| name.into()).collect();
    let markup = || Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]);
    ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            apply_edit: Some(false),
            workspace_edit: Some(WorkspaceEditClientCapabilities {
                document_changes: Some(true),
                resource_operations: Some(vec![
                    ResourceOperationKind::Create,
                    ResourceOperationKind::Rename,
                    ResourceOperationKind::Delete,
                ]),
                ..Default::default()
            }),
            workspace_folders: Some(true),
            configuration: Some(true),
            ..Default::default()
        }),
        text_document: Some(TextDocumentClientCapabilities {
            synchronization: Some(TextDocumentSyncClientCapabilities {
                did_save: Some(true),
                ..Default::default()
            }),
            completion: Some(CompletionClientCapabilities {
                completion_item: Some(CompletionItemCapability {
                    snippet_support: Some(true),
                    insert_replace_support: Some(true),
                    label_details_support: Some(true),
                    commit_characters_support: Some(true),
                    preselect_support: Some(true),
                    deprecated_support: Some(true),
                    tag_support: Some(TagSupport {
                        value_set: vec![CompletionItemTag::DEPRECATED],
                    }),
                    insert_text_mode_support: Some(InsertTextModeSupport {
                        value_set: vec![InsertTextMode::AS_IS, InsertTextMode::ADJUST_INDENTATION],
                    }),
                    // Servers may leave these out of the list and send them for one item.
                    resolve_support: Some(CompletionItemCapabilityResolveSupport {
                        properties: strings(&["documentation", "detail", "additionalTextEdits"]),
                    }),
                    documentation_format: markup(),
                }),
                context_support: Some(true),
                insert_text_mode: Some(InsertTextMode::ADJUST_INDENTATION),
                completion_list: Some(CompletionListCapability {
                    item_defaults: Some(strings(&[
                        "commitCharacters",
                        "editRange",
                        "insertTextFormat",
                        "data",
                    ])),
                }),
                ..Default::default()
            }),
            hover: Some(HoverClientCapabilities {
                content_format: markup(),
                ..Default::default()
            }),
            signature_help: Some(SignatureHelpClientCapabilities {
                signature_information: Some(SignatureInformationSettings {
                    documentation_format: markup(),
                    parameter_information: Some(ParameterInformationSettings {
                        label_offset_support: Some(true),
                    }),
                    active_parameter_support: Some(true),
                }),
                ..Default::default()
            }),
            definition: Some(GotoCapability {
                link_support: Some(true),
                ..Default::default()
            }),
            publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
                related_information: Some(true),
                version_support: Some(true),
                code_description_support: Some(true),
                tag_support: Some(TagSupport {
                    value_set: vec![DiagnosticTag::UNNECESSARY, DiagnosticTag::DEPRECATED],
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        window: Some(WindowClientCapabilities {
            work_done_progress: Some(true),
            ..Default::default()
        }),
        general: Some(GeneralClientCapabilities {
            // The first is what the editor counts in, and the second what every server knows.
            position_encodings: Some(vec![
                PositionEncodingKind::UTF8,
                PositionEncodingKind::UTF16,
            ]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stderr_tail_is_never_over_its_limit() {
        let tail = Mutex::new(Vec::new());
        drain("é".repeat(5000).as_bytes(), &tail);
        let text = tail_text(&tail.lock().unwrap());
        assert_eq!(text.len(), STDERR_TAIL);
        assert!(text.chars().all(|c| c == 'é'));

        let text = tail_text(&[0xFF; STDERR_TAIL]);
        assert!(text.len() <= STDERR_TAIL);
        assert!(!text.is_empty());
    }

    #[test]
    fn a_tail_cut_inside_a_character_drops_its_rest() {
        assert_eq!(tail_text(&"é!".as_bytes()[1..]), "!");
        assert_eq!(tail_text(b""), "");
    }
}
