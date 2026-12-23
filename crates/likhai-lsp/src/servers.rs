//! Knows the language servers and keeps the right ones running for the open files.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use lsp_types::notification::{
    DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
};
use lsp_types::{
    DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, TextDocumentContentChangeEvent, TextDocumentIdentifier,
    TextDocumentItem, Uri, VersionedTextDocumentIdentifier,
};
use serde_json::{Value, json};

use crate::client::{Client, Event, ServerSpec, deadline};
use crate::uri::path_to_uri;

const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    /// JavaScript and both kinds of JSX too: one server does them all.
    TypeScript,
    Html,
    /// SCSS and Less too.
    Css,
    Rust,
    Python,
    Java,
}

impl Language {
    pub fn from_path(path: &Path) -> Option<Self> {
        known(path).map(|(language, _)| language)
    }
}

/// The name LSP has for the language of a file, `plaintext` if no server here covers it.
pub fn language_id(path: &Path) -> &'static str {
    known(path).map_or("plaintext", |(_, id)| id)
}

fn known(path: &Path) -> Option<(Language, &'static str)> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "ts" | "mts" | "cts" => (Language::TypeScript, "typescript"),
        "tsx" => (Language::TypeScript, "typescriptreact"),
        "js" | "mjs" | "cjs" => (Language::TypeScript, "javascript"),
        "jsx" => (Language::TypeScript, "javascriptreact"),
        "html" | "htm" => (Language::Html, "html"),
        "css" => (Language::Css, "css"),
        "scss" => (Language::Css, "scss"),
        "less" => (Language::Css, "less"),
        "rs" => (Language::Rust, "rust"),
        "py" | "pyi" => (Language::Python, "python"),
        "java" => (Language::Java, "java"),
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq)]
// There is only ever one, and it is taken apart right away.
#[allow(clippy::large_enum_variant)]
pub enum ServerChoice {
    Found(ServerSpec),
    Missing {
        /// The server likhai would like best.
        program: &'static str,
        /// One command that installs it.
        install: &'static str,
    },
}

/// Picks the server for a language. `search` finds a program, like [`search_path`] does.
pub fn find_server(language: Language, search: &dyn Fn(&str) -> Option<PathBuf>) -> ServerChoice {
    type Candidate = (&'static str, &'static [&'static str]);
    let (first, second, install): (Candidate, Option<Candidate>, &'static str) = match language {
        // From version 7 on, typescript no longer has the tsserver this server needs.
        Language::TypeScript => (
            ("typescript-language-server", &["--stdio"]),
            None,
            "npm install -g typescript-language-server typescript@6",
        ),
        Language::Html => (
            ("vscode-html-language-server", &["--stdio"]),
            None,
            "npm install -g vscode-langservers-extracted",
        ),
        Language::Css => (
            ("vscode-css-language-server", &["--stdio"]),
            None,
            "npm install -g vscode-langservers-extracted",
        ),
        Language::Rust => (("rust-analyzer", &[]), None, "brew install rust-analyzer"),
        Language::Python => (
            ("basedpyright-langserver", &["--stdio"]),
            Some(("pyright-langserver", &["--stdio"])),
            "npm install -g basedpyright",
        ),
        // Otherwise it leaves its own project files in the folder of every project.
        Language::Java => (
            (
                "jdtls",
                &["--jvm-arg=-Djava.import.generatesMetadataFilesAtProjectRoot=false"],
            ),
            None,
            "brew install jdtls",
        ),
    };
    for (program, args) in [Some(first), second].into_iter().flatten() {
        if let Some(path) = search(program) {
            return ServerChoice::Found(ServerSpec {
                name: program.into(),
                command: path.to_str().unwrap_or(program).into(),
                args: args.iter().map(|&arg| arg.into()).collect(),
                env: Vec::new(),
                initialization_options: None,
                settings: Value::Null,
            });
        }
    }
    ServerChoice::Missing {
        program: first.0,
        install,
    }
}

/// What a server should know about the project it runs in.
fn settings(language: Language, root: &Path) -> Value {
    if language != Language::Python {
        return Value::Null;
    }
    let mut settings = json!({
        // Its own default marks nearly every line of a project without type hints.
        "basedpyright": { "analysis": { "typeCheckingMode": "standard" } },
    });
    if let Some(python) = project_python(root) {
        settings["python"] = json!({ "pythonPath": python });
    }
    settings
}

/// The Python of the project's own virtual environment, or of the one that is active.
fn project_python(root: &Path) -> Option<PathBuf> {
    let active = std::env::var_os("VIRTUAL_ENV").map(PathBuf::from);
    let own = [".venv", "venv", "env"].map(|name| root.join(name));
    own.into_iter()
        .chain(active)
        // Without this file it is just a folder with that name.
        .filter(|folder| folder.join("pyvenv.cfg").is_file())
        .map(|folder| folder.join("bin/python"))
        .find(|python| python.is_file())
}

/// Finds a program in the folders of PATH.
pub fn search_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|folder| folder.join(program))
        .find(|path| {
            path.metadata()
                .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
        })
}

#[derive(Debug, Clone, PartialEq)]
// Large only because of Event::Ready.
#[allow(clippy::large_enum_variant)]
pub enum ManagerEvent {
    /// Something a server reported. After a `Stopped` it is restarted if files are still open.
    Server {
        language: Language,
        root: PathBuf,
        event: Event,
    },
    /// No server for this language is installed. Reported once for each language.
    Missing {
        language: Language,
        program: &'static str,
        install: &'static str,
    },
    /// The server can't be started or keeps crashing, and won't be tried again until all
    /// its files are closed.
    GaveUp {
        language: Language,
        root: PathBuf,
        reason: String,
    },
}

/// See [`Manager::condition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    /// It hasn't said yet what it can do. Requests wait until it has.
    Starting,
    Ready,
    /// None is installed.
    Missing,
    GaveUp,
}

/// Runs one server for each language and project root that has files open.
///
/// Nothing here waits for a server. Even finding and starting one happens on another thread.
pub struct Manager {
    shared: Arc<Shared>,
}

impl Manager {
    /// `roots` are the open projects. A file belongs to the innermost one it is in, and a file
    /// outside of them all, such as a library's source, to the first.
    ///
    /// `on_event` runs on other threads, so it should hand the event on and return.
    pub fn new(
        roots: Vec<PathBuf>,
        on_event: impl Fn(ManagerEvent) + Send + Sync + 'static,
    ) -> Self {
        Self::with_search(roots, search_path, on_event)
    }

    /// Like [`new`](Self::new), but looks for the servers with `search`.
    pub fn with_search(
        roots: Vec<PathBuf>,
        search: impl Fn(&str) -> Option<PathBuf> + Send + Sync + 'static,
        on_event: impl Fn(ManagerEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                roots: roots.iter().map(|root| absolute(root)).collect(),
                search: Box::new(search),
                on_event: Box::new(on_event),
                state: Mutex::default(),
            }),
        }
    }

    /// Call this when a file is opened. If it is open already, this counts as a change.
    pub fn open(&self, path: &Path, text: String) {
        let path = absolute(path);
        let Some(language) = Language::from_path(&path) else {
            return;
        };
        let Ok(uri) = path_to_uri(&path) else {
            return;
        };
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        if state.files.contains_key(&path) {
            drop(guard);
            return self.change(&path, text);
        }
        let key = Key {
            language,
            root: self.shared.root_of(&path),
        };
        let file = File {
            key: key.clone(),
            uri,
            language_id: language_id(&path),
            version: 1,
            text,
        };
        match state.servers.get(&key).map(|server| &server.status) {
            Some(Status::Running(client)) => file.send_open(client),
            // It gets every open file once it has started.
            Some(Status::Starting | Status::GaveUp) => {}
            // It may have been installed since the last time.
            Some(Status::Missing) | None => self.launch(state, key),
        }
        state.files.insert(path, file);
    }

    fn launch(&self, state: &mut State, key: Key) {
        let run = state.next_run();
        state.servers.insert(key.clone(), Server::new(run));
        let shared = self.shared.clone();
        let started = thread::Builder::new().name("lsp-start".into()).spawn({
            let key = key.clone();
            move || shared.start(key, run)
        });
        if started.is_err() {
            // The next file that is opened tries again.
            state.servers.remove(&key);
        }
    }

    /// Looks again for the servers that weren't installed, for the files that are open.
    pub fn retry(&self) {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        let missing = state.servers.iter();
        let missing = missing.filter(|(_, server)| matches!(server.status, Status::Missing));
        let keys: Vec<_> = missing.map(|(key, _)| key.clone()).collect();
        for key in keys {
            self.launch(state, key);
        }
    }

    /// Call this on every edit, with the whole new text.
    pub fn change(&self, path: &Path, full_text: String) {
        let copy = full_text.clone();
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        let Some(file) = state.files.get_mut(&absolute(path)) else {
            return;
        };
        file.version += 1;
        file.text = copy;
        if let Some(client) = running(&state.servers, &file.key) {
            client.notify::<DidChangeTextDocument>(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: file.uri.clone(),
                    version: file.version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: full_text,
                }],
            });
        }
    }

    pub fn save(&self, path: &Path) {
        let state = self.shared.lock();
        let Some(file) = state.files.get(&absolute(path)) else {
            return;
        };
        if let Some(client) = running(&state.servers, &file.key) {
            client.notify::<DidSaveTextDocument>(DidSaveTextDocumentParams {
                text_document: file.identifier(),
                text: None,
            });
        }
    }

    /// Call this when a file is closed. The last one of a server also stops the server.
    pub fn close(&self, path: &Path) {
        let mut state = self.shared.lock();
        let Some(file) = state.files.remove(&absolute(path)) else {
            return;
        };
        let last = !state.files.values().any(|other| other.key == file.key);
        if let Some(client) = running(&state.servers, &file.key) {
            client.notify::<DidCloseTextDocument>(DidCloseTextDocumentParams {
                text_document: file.identifier(),
            });
            if last {
                client.shutdown();
            }
        }
        if last {
            state.servers.remove(&file.key);
        }
    }

    /// How the server of an open file is doing. `None` for a file that isn't open.
    pub fn condition(&self, path: &Path) -> Option<Condition> {
        let state = self.shared.lock();
        let file = state.files.get(&absolute(path))?;
        Some(match &state.servers.get(&file.key)?.status {
            Status::Running(client) if client.abilities().is_some() => Condition::Ready,
            Status::Running(_) | Status::Starting => Condition::Starting,
            Status::Missing => Condition::Missing,
            Status::GaveUp => Condition::GaveUp,
        })
    }

    /// The server of an open file, for sending it requests. `None` while it isn't running.
    pub fn client(&self, path: &Path) -> Option<Arc<Client>> {
        let state = self.shared.lock();
        let file = state.files.get(&absolute(path))?;
        running(&state.servers, &file.key).cloned()
    }

    /// Stops every server and blocks until they have ended, for at most `timeout`.
    ///
    /// Dropping the manager stops them too, but in the background, which is cut short if
    /// likhai quits right after. A server needs a little over a second at most.
    pub fn quit(self, timeout: Duration) {
        let end = deadline(timeout);
        for client in self.stop_all() {
            client.wait_stopped(end.saturating_duration_since(Instant::now()));
        }
    }

    fn stop_all(&self) -> Vec<Arc<Client>> {
        let mut state = self.shared.lock();
        state.files.clear();
        let mut clients = Vec::new();
        for (_, server) in state.servers.drain() {
            if let Status::Running(client) = server.status {
                client.shutdown();
                clients.push(client);
            }
        }
        clients
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

type Search = dyn Fn(&str) -> Option<PathBuf> + Send + Sync;

struct Shared {
    roots: Vec<PathBuf>,
    search: Box<Search>,
    on_event: Box<dyn Fn(ManagerEvent) + Send + Sync>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    files: HashMap<PathBuf, File>,
    servers: HashMap<Key, Server>,
    runs: u64,
    /// Languages already reported as missing a server.
    reported: HashSet<Language>,
}

impl State {
    fn next_run(&mut self) -> u64 {
        self.runs += 1;
        self.runs
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    language: Language,
    root: PathBuf,
}

struct Server {
    /// Tells this process apart from earlier ones, whose last events may still come in.
    run: u64,
    status: Status,
    restarts: Restarts,
}

impl Server {
    fn new(run: u64) -> Self {
        Self {
            run,
            status: Status::Starting,
            restarts: Restarts::default(),
        }
    }
}

enum Status {
    Starting,
    Running(Arc<Client>),
    Missing,
    GaveUp,
}

/// When the recent restarts were.
#[derive(Default)]
struct Restarts(Vec<Instant>);

impl Restarts {
    /// Counts one more restart, unless there have been too many lately.
    fn allow(&mut self, now: Instant) -> bool {
        self.0
            .retain(|&at| now.saturating_duration_since(at) < RESTART_WINDOW);
        let allowed = self.0.len() < MAX_RESTARTS;
        if allowed {
            self.0.push(now);
        }
        allowed
    }
}

struct File {
    key: Key,
    uri: Uri,
    language_id: &'static str,
    version: i32,
    /// Kept to open the file again after a crash.
    text: String,
}

impl File {
    fn identifier(&self) -> TextDocumentIdentifier {
        TextDocumentIdentifier {
            uri: self.uri.clone(),
        }
    }

    fn send_open(&self, client: &Client) {
        client.notify::<DidOpenTextDocument>(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: self.uri.clone(),
                language_id: self.language_id.into(),
                version: self.version,
                text: self.text.clone(),
            },
        });
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn root_of(&self, path: &Path) -> PathBuf {
        self.roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .or(self.roots.first())
            .cloned()
            .or_else(|| path.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    /// Finds and starts a server, then sends it the files that are open by then.
    /// Gives up quietly when `run` is no longer the server that is wanted.
    fn start(self: &Arc<Self>, key: Key, run: u64) {
        let spec = match find_server(key.language, &*self.search) {
            ServerChoice::Found(spec) => ServerSpec {
                settings: settings(key.language, &key.root),
                ..spec
            },
            ServerChoice::Missing { program, install } => {
                return self.report_missing(&key, run, program, install);
            }
        };
        let client = Client::start(spec, key.root.clone(), {
            // Not an Arc: the servers must stop when the manager is dropped.
            let shared = Arc::downgrade(self);
            let key = key.clone();
            move |event| {
                if let Some(shared) = shared.upgrade() {
                    shared.handle(&key, run, event);
                }
            }
        });
        let mut guard = self.lock();
        let state = &mut *guard;
        let Some(server) = state.servers.get_mut(&key).filter(|it| it.run == run) else {
            return;
        };
        match client {
            Ok(client) => {
                for file in state.files.values().filter(|file| file.key == key) {
                    file.send_open(&client);
                }
                server.status = Status::Running(Arc::new(client));
            }
            Err(error) => {
                server.status = Status::GaveUp;
                drop(guard);
                self.gave_up(key, format!("{error:#}"));
            }
        }
    }

    fn report_missing(&self, key: &Key, run: u64, program: &'static str, install: &'static str) {
        let mut state = self.lock();
        let Some(server) = state.servers.get_mut(key).filter(|it| it.run == run) else {
            return;
        };
        server.status = Status::Missing;
        let first = state.reported.insert(key.language);
        drop(state);
        if first {
            (self.on_event)(ManagerEvent::Missing {
                language: key.language,
                program,
                install,
            });
        }
    }

    fn gave_up(&self, key: Key, reason: String) {
        (self.on_event)(ManagerEvent::GaveUp {
            language: key.language,
            root: key.root,
            reason,
        });
    }

    /// Runs on a thread of the client the event is from.
    fn handle(self: &Arc<Self>, key: &Key, run: u64, event: Event) {
        let stopped = matches!(event, Event::Stopped { .. });
        let mut restart = None;
        let mut guard = self.lock();
        let state = &mut *guard;
        match state.servers.get_mut(key) {
            Some(server) if server.run != run => return,
            Some(server) if stopped => {
                if server.restarts.allow(Instant::now()) {
                    state.runs += 1;
                    server.run = state.runs;
                    server.status = Status::Starting;
                    restart = Some(server.run);
                } else {
                    server.status = Status::GaveUp;
                }
            }
            Some(_) => {}
            // Its last file was closed. Only the end of it is still of interest.
            None if stopped => {
                drop(guard);
                return self.forward(key, event);
            }
            None => return,
        }
        drop(guard);
        self.forward(key, event);
        if let Some(run) = restart {
            self.start(key.clone(), run);
        } else if stopped {
            let minutes = RESTART_WINDOW.as_secs() / 60;
            let reason =
                format!("crashed again after {MAX_RESTARTS} restarts in {minutes} minutes");
            self.gave_up(key.clone(), reason);
        }
    }

    fn forward(&self, key: &Key, event: Event) {
        (self.on_event)(ManagerEvent::Server {
            language: key.language,
            root: key.root.clone(),
            event,
        });
    }
}

fn running<'a>(servers: &'a HashMap<Key, Server>, key: &Key) -> Option<&'a Arc<Client>> {
    match &servers.get(key)?.status {
        Status::Running(client) => Some(client),
        _ => None,
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_language_of_a_file() {
        let cases = [
            ("a.ts", Some(Language::TypeScript), "typescript"),
            ("a.tsx", Some(Language::TypeScript), "typescriptreact"),
            ("a.js", Some(Language::TypeScript), "javascript"),
            ("a.jsx", Some(Language::TypeScript), "javascriptreact"),
            ("a.mjs", Some(Language::TypeScript), "javascript"),
            ("a.cjs", Some(Language::TypeScript), "javascript"),
            ("types.d.ts", Some(Language::TypeScript), "typescript"),
            ("index.html", Some(Language::Html), "html"),
            ("a.css", Some(Language::Css), "css"),
            ("a.scss", Some(Language::Css), "scss"),
            ("a.less", Some(Language::Css), "less"),
            ("src/main.rs", Some(Language::Rust), "rust"),
            ("a.py", Some(Language::Python), "python"),
            ("A.java", Some(Language::Java), "java"),
            ("SHOUTING.RS", Some(Language::Rust), "rust"),
            ("README.md", None, "plaintext"),
            ("Makefile", None, "plaintext"),
            (".rs", None, "plaintext"),
            ("rs", None, "plaintext"),
        ];
        for (path, language, id) in cases {
            assert_eq!(Language::from_path(Path::new(path)), language, "{path}");
            assert_eq!(language_id(Path::new(path)), id, "{path}");
        }
    }

    const ALL: [Language; 6] = [
        Language::TypeScript,
        Language::Html,
        Language::Css,
        Language::Rust,
        Language::Python,
        Language::Java,
    ];

    #[test]
    fn finds_the_server_of_each_language() {
        let expected = [
            ("typescript-language-server", vec!["--stdio"]),
            ("vscode-html-language-server", vec!["--stdio"]),
            ("vscode-css-language-server", vec!["--stdio"]),
            ("rust-analyzer", vec![]),
            ("basedpyright-langserver", vec!["--stdio"]),
            (
                "jdtls",
                vec!["--jvm-arg=-Djava.import.generatesMetadataFilesAtProjectRoot=false"],
            ),
        ];
        for (language, (program, args)) in ALL.into_iter().zip(expected) {
            let choice = find_server(language, &|name| Some(Path::new("/bin").join(name)));
            let ServerChoice::Found(spec) = choice else {
                panic!("nothing found for {language:?}");
            };
            assert_eq!(spec.name, program);
            assert_eq!(spec.command, format!("/bin/{program}"));
            assert_eq!(spec.args, args);
        }
    }

    #[test]
    fn falls_back_to_the_second_python_server() {
        let only_pyright =
            |name: &str| (name == "pyright-langserver").then(|| PathBuf::from("/bin/pyright"));
        let ServerChoice::Found(spec) = find_server(Language::Python, &only_pyright) else {
            panic!("pyright wasn't found");
        };
        assert_eq!(spec.name, "pyright-langserver");
        assert_eq!(spec.args, ["--stdio"]);
    }

    #[test]
    fn says_how_to_install_what_is_missing() {
        for language in ALL {
            let ServerChoice::Missing { program, install } = find_server(language, &|_| None)
            else {
                panic!("found a server for {language:?}");
            };
            assert!(!program.is_empty());
            assert!(
                install.starts_with("npm install -g ") || install.starts_with("brew install "),
                "{install}"
            );
            assert!(!install.contains(['&', ';', '|', '\n']), "{install}");
        }
    }

    #[test]
    fn searches_path_for_programs_only() {
        assert_eq!(search_path("sh"), Some(PathBuf::from("/bin/sh")));
        assert_eq!(search_path("no-such-program-anywhere"), None);
    }

    #[test]
    fn allows_three_restarts_in_five_minutes() {
        let mut restarts = Restarts::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert!(restarts.allow(at(0)));
        assert!(restarts.allow(at(100)));
        assert!(restarts.allow(at(200)));
        assert!(!restarts.allow(at(299)));
        // The first one is five minutes ago now.
        assert!(restarts.allow(at(300)));
        assert!(!restarts.allow(at(301)));
    }

    #[test]
    fn python_is_the_one_of_the_project() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let python = |settings: Value| settings["python"]["pythonPath"].clone();
        let make = |name: &str| {
            std::fs::create_dir_all(root.join(name).join("bin")).unwrap();
            std::fs::write(root.join(name).join("bin/python"), "").unwrap();
        };
        // A package that happens to have this name.
        make("env");
        assert_ne!(
            python(settings(Language::Python, root)),
            json!(root.join("env/bin/python"))
        );
        make("venv");
        std::fs::write(root.join("venv/pyvenv.cfg"), "").unwrap();
        assert_eq!(
            python(settings(Language::Python, root)),
            json!(root.join("venv/bin/python"))
        );
        assert_eq!(settings(Language::Rust, root), Value::Null);
    }

    #[test]
    fn a_file_belongs_to_the_innermost_root() {
        let manager = Manager::new(vec!["/a".into(), "/a/b".into(), "/c".into()], |_| {});
        let root = |path: &str| manager.shared.root_of(Path::new(path));
        assert_eq!(root("/a/x.rs"), Path::new("/a"));
        assert_eq!(root("/a/b/x.rs"), Path::new("/a/b"));
        assert_eq!(root("/c/d/x.rs"), Path::new("/c"));
        assert_eq!(root("/elsewhere/x.rs"), Path::new("/a"));
    }
}
