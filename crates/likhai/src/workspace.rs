//! One window for one project: the lists on the left, the chat in the middle,
//! code beside it and terminals at the bottom.

mod commands;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _, TitleBar, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_cli::Waiting;
use likhai_files::Recovery;
use likhai_files::find::Index;
use likhai_files::tree::Tree;
use likhai_files::watch::{self, Watcher};
use likhai_lsp::Language;
use likhai_lsp::show::Severity;
use likhai_review::{Recorder, Touched};

use crate::agent_view::{AgentView, AgentViewEvent};
use crate::agentnet::{AgentNet, News, news};
use crate::agents::{Agents, AgentsEvent, Shown as Side, tell_failure};
use crate::answer_view::AnswerView;
use crate::app;
use crate::boss::Programs;
use crate::changes_view::{ChangesEvent, ChangesView};
use crate::chat::{Chat, Setting};
use crate::chats::{Chats, ChatsEvent, heading};
use crate::code_pane::{CodeEvent, CodePane, Place};
use crate::copies::Copies;
use crate::files::{self, Files, FilesEvent};
use crate::keymap::{
    self, Back, CloseTab, FindNext, FindPrevious, GoBack, GoToLine, Narrower, New, NextProblem,
    NextTab, OpenByName, PreviousProblem, PreviousTab, Save, SaveAs, SearchProject, SendToChat,
    Shorter, ShowKeys, ShowPosition, ShowProblems, SwitchPane, Taller, ToggleAgents, ToggleChanges,
    ToggleChat, ToggleFiles, ToggleTerminal, Wider,
};
use crate::message::{Attached, Code};
use crate::model_picker::ModelPicker;
use crate::models::{Models, ModelsEvent};
use crate::picker::{Mode, Picker, PickerEvent};
use crate::servers::{self, Missing, Servers, ServersEvent, Status};
use crate::state::{self, Project, Settings};
use crate::task_view::{TaskView, TaskViewEvent};
use crate::tasks_view::{ShowTask, TasksView};
use crate::terminals::{Terminals, TerminalsEvent};
use crate::theme;

const SAVE_STATE_AFTER: Duration = Duration::from_millis(500);
const NOTE_STAYS: Duration = Duration::from_secs(5);
/// News about tasks no chat has claimed. A task can be done before the chat
/// that queued it has heard its number.
const MAX_UNCLAIMED: usize = 50;
/// How far a key moves a divider.
const RESIZE_STEP: f32 = 40.;

/// Where the keyboard is, for the hints at the bottom.
#[derive(Clone, Copy, PartialEq, Eq)]
enum At {
    Chat,
    Code,
    Terminal,
    Files,
    Agents,
    Changes,
    Answer,
    Elsewhere,
}

/// What has the place of the chat for now.
enum Middle {
    Chat,
    Agent(Entity<AgentView>),
    Tasks(Entity<TasksView>),
    Task(Entity<TaskView>),
    Answer(Entity<AnswerView>),
}

pub struct Workspace {
    root: PathBuf,
    /// Where what comes back next time is kept.
    state: PathBuf,
    name: SharedString,
    net: Entity<AgentNet>,
    unclaimed: Vec<(i64, String)>,
    chats: Entity<Chats>,
    agents: Entity<Agents>,
    middle: Middle,
    middle_events: Option<Subscription>,
    /// What was typed to an agent or about a task, and not sent.
    drafts: Vec<(Side, String)>,
    middle_handle: FocusHandle,
    /// Where the keyboard goes back to when the picker closes.
    before_picker: Option<FocusHandle>,
    /// The task that was looked at last.
    last_task: Option<i64>,
    files: Entity<Files>,
    code: Entity<CodePane>,
    servers: Entity<Servers>,
    /// Who answers the # commands.
    models: Entity<Models>,
    model_picker: Option<(Entity<ModelPicker>, Subscription)>,
    /// Whether the chat was folded when an answer took its place.
    folded_before_answer: bool,
    /// What the chats changed, for all of them.
    recorder: Arc<Recorder>,
    /// The changes of a chat, in the place of the code while `reviewing`.
    review: Option<(Entity<ChangesView>, Subscription)>,
    reviewing: bool,
    /// Whether the code shows what the chat changes. Ends when the person
    /// looks at the code by themselves.
    following: bool,
    terminals: Entity<Terminals>,
    index: Arc<Mutex<Index>>,
    /// Whether the index knows the names of the files.
    scanned: bool,
    /// Closes when the files from last time are open.
    restored: async_channel::Receiver<()>,
    picker: Option<(Entity<Picker>, Subscription)>,
    /// The last search through the project, to have it again.
    searched: SharedString,
    keys_shown: bool,
    /// Something to say at the bottom for a few seconds.
    note: Option<SharedString>,
    note_ends: Option<Task<()>>,
    /// The layout and the rest of what comes back next time.
    project: Project,
    /// What of it is on disk.
    written: Project,
    panes: Panes,
    saving_state: Option<Task<()>>,
    focus: FocusHandle,
    _watcher: Option<Watcher>,
    _subscriptions: Vec<Subscription>,
}

/// Which panes are on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shown {
    side: bool,
    chat: bool,
    code: bool,
    terminals: bool,
}

/// The dividers. The sizes themselves live in the layout: whenever a pane
/// folds or opens these start over from there, because the kit forgets the
/// size of a pane that isn't on screen.
struct Panes {
    shown: Shown,
    columns: Entity<ResizableState>,
    side: Entity<ResizableState>,
    middle: Entity<ResizableState>,
    rows: Entity<ResizableState>,
}

impl Panes {
    fn new(shown: Shown, cx: &mut App) -> Self {
        Self {
            shown,
            columns: cx.new(|_| ResizableState::default()),
            side: cx.new(|_| ResizableState::default()),
            middle: cx.new(|_| ResizableState::default()),
            rows: cx.new(|_| ResizableState::default()),
        }
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// A project's folder, read enough to know that a window for it makes sense.
pub struct Folder {
    tree: Tree,
    index: Index,
}

impl Folder {
    pub fn open(root: &Path) -> Result<Self> {
        let tree = Tree::open(root)?;
        let index = Index::empty(tree.root())?;
        Ok(Self { tree, index })
    }
}

/// Whether a folder holds the whole home folder. That isn't a project, so
/// nothing reads all of it without being asked.
fn is_wide(root: &Path) -> bool {
    env::home_dir().is_some_and(|home| home.starts_with(root))
}

impl Workspace {
    pub fn new(
        folder: Folder,
        state: &Path,
        programs: Programs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Folder { tree, index } = folder;
        let root = tree.root().to_owned();
        let project = Project::load(state, &root);
        let last_event = project.last_event;
        let net = cx.new(|cx| AgentNet::new(&programs, last_event, cx));
        let agents = cx.new(|cx| Agents::new(net.clone(), cx));
        let recorder = Arc::new(Recorder::new(
            root.clone(),
            copies(state).join(next_copy()),
            is_wide(&root),
        ));
        let servers = cx.new(|cx| Servers::new(root.clone(), &programs, cx));
        let models = cx.new(|_| Models::new(state, &programs));
        let setting = Rc::new(Setting {
            root: root.clone(),
            state: state.to_owned(),
            programs,
            recorder: recorder.clone(),
        });
        let (saved, active) = (&project.chats, project.active_chat);
        let chats = cx.new(|cx| Chats::new(setting, saved, active, window, cx));
        let files = cx.new(|cx| Files::new(tree, project.open_folders.clone(), cx));
        let copies = Copies::new(Recovery::new(state, &root), cx);
        let code = cx.new(|cx| CodePane::new(root.clone(), servers.clone(), copies, cx));
        let terminals = cx.new(|cx| Terminals::new(root.clone(), cx));
        let index = Arc::new(Mutex::new(index));

        let (changed, changes) = async_channel::unbounded();
        let wide = is_wide(&root);
        let watcher = (!wide).then(|| {
            watch::watch(&root, move |paths| {
                // Fails once the window is gone.
                let _ = changed.send_blocking(paths);
            })
            .context("changes made outside likhai won't show")
        });
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(paths) = changes.recv().await {
                let told = this.update_in(cx, |this, window, cx| this.changed(paths, window, cx));
                if told.is_err() {
                    break;
                }
            }
        })
        .detach();

        let subscriptions = vec![
            cx.subscribe_in(&net, window, Self::on_news),
            cx.subscribe_in(&chats, window, Self::on_chats),
            cx.subscribe_in(&agents, window, Self::on_agents),
            cx.subscribe_in(&files, window, Self::on_files),
            cx.subscribe_in(&code, window, Self::on_code),
            cx.subscribe_in(&servers, window, Self::on_servers),
            cx.observe(&servers, |_, _, cx| cx.notify()),
            cx.subscribe(&models, |this, _, event, cx| {
                let ModelsEvent::Say(text) = event;
                this.say(text.clone(), cx);
            }),
            cx.subscribe_in(&terminals, window, Self::on_terminals),
            cx.observe(&code, |_, _, cx| cx.notify()),
            cx.observe(&files, |this, _, cx| this.remember(cx)),
            cx.observe_window_bounds(window, |this, _, cx| this.remember(cx)),
            cx.observe_window_activation(window, Self::tell_chats),
        ];
        let name = root.file_name().unwrap_or(root.as_os_str());
        let mut workspace = Self {
            name: name.to_string_lossy().into_owned().into(),
            root,
            state: state.to_owned(),
            net,
            unclaimed: Vec::new(),
            chats,
            agents,
            middle: Middle::Chat,
            middle_events: None,
            drafts: Vec::new(),
            middle_handle: cx.focus_handle(),
            before_picker: None,
            last_task: None,
            files,
            code,
            servers,
            models,
            model_picker: None,
            folded_before_answer: false,
            recorder,
            review: None,
            reviewing: false,
            following: true,
            terminals,
            index,
            scanned: false,
            restored: async_channel::bounded(1).1,
            picker: None,
            searched: SharedString::default(),
            keys_shown: false,
            note: None,
            note_ends: None,
            written: project.clone(),
            project,
            panes: Panes::new(
                Shown {
                    side: true,
                    chat: true,
                    code: false,
                    terminals: false,
                },
                cx,
            ),
            saving_state: None,
            focus: cx.focus_handle(),
            _watcher: None,
            _subscriptions: subscriptions,
        };
        match watcher {
            Some(Ok(watcher)) => workspace._watcher = Some(watcher),
            Some(Err(error)) => {
                window.push_notification(Notification::warning(format!("{error:#}.")), cx);
            }
            None => {}
        }
        window.set_window_title(&workspace.name);
        if !wide {
            workspace.scan(cx);
        }
        workspace.restore(window, cx);
        workspace
    }

    /// Opens a file for the `likhai` command. The terminal waits until the
    /// file is closed, or goes on right away when it can't be opened.
    pub fn open_from_terminal(
        &mut self,
        path: PathBuf,
        place: Place,
        waiting: Option<Waiting>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let restored = self.restored.clone();
        cx.spawn_in(window, async move |this, cx| {
            // The files from last time come first, so this one ends up in
            // front of them.
            _ = restored.recv().await;
            let opening = this.update_in(cx, |this, window, cx| {
                this.open(path.clone(), place, window, cx)
            });
            let Ok(true) = async { anyhow::Ok(opening?.await) }.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                let document = this.code.read(cx).find(&path, cx).cloned();
                if let (Some(document), Some(waiting)) = (document, waiting) {
                    document.update(cx, |document, _| document.keep_waiting(waiting));
                }
                window.focus(&this.code.focus_handle(cx), cx);
            })
            .ok();
        })
        .detach();
    }

    /// The terminals that wait for a file can go on, because the app ends.
    /// What isn't saved is kept for the next start, which the answer waits
    /// for.
    pub fn let_go(&self, cx: &mut App) -> impl Future<Output = ()> + use<> {
        let documents: Vec<_> = self.code.read(cx).documents().cloned().collect();
        let copying: Vec<_> = documents
            .into_iter()
            .filter_map(|document| {
                document.update(cx, |document, cx| {
                    document.let_go();
                    document.copy_now(cx)
                })
            })
            .collect();
        async move {
            for copied in copying {
                _ = copied.recv().await;
            }
        }
    }

    pub fn code(&self) -> &Entity<CodePane> {
        &self.code
    }

    pub fn servers(&self) -> &Entity<Servers> {
        &self.servers
    }

    pub fn chats(&self) -> &Entity<Chats> {
        &self.chats
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Reads the names of all files, which takes a moment in a large project.
    fn scan(&mut self, cx: &mut Context<Self>) {
        self.scanned = true;
        let index = self.index.clone();
        let work = cx.background_executor().spawn(async move {
            lock(&index).scan();
        });
        cx.spawn(async move |this, cx| {
            work.await;
            this.update(cx, |this, cx| this.refresh_picker(cx)).ok();
        })
        .detach();
    }

    fn refresh_picker(&self, cx: &mut Context<Self>) {
        if let Some((picker, _)) = &self.picker {
            picker.update(cx, |picker, cx| picker.refresh(cx));
        }
    }

    /// Opens the files from last time.
    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.project.files.clone();
        let active = self.project.active;
        let code = self.code.clone();
        let copies = code.read(cx).copies().clone();
        let (restoring, restored) = async_channel::bounded::<()>(1);
        self.restored = restored;
        window.focus(&self.focus, cx);
        cx.spawn_in(window, async move |this, cx| {
            let _restoring = restoring;
            for file in files {
                if !file.path.is_file() {
                    continue;
                }
                let place = Place {
                    line: Some(file.line),
                    column: Some(file.column),
                };
                let opening = code.update_in(cx, |code, window, cx| {
                    code.open(file.path, place, window, cx)
                });
                if let Ok(opening) = opening {
                    opening.await;
                }
            }
            code.update_in(cx, |code, window, cx| code.switch(active, window, cx))
                .ok();
            let left = cx
                .background_executor()
                .spawn(async move { copies.leftovers() });
            let mut names = Vec::new();
            for leftover in left.await {
                let back =
                    code.update_in(cx, |code, window, cx| code.recover(leftover, window, cx));
                if let Ok(back) = back {
                    names.extend(back.await);
                }
            }
            this.update_in(cx, |this, window, cx| {
                if !names.is_empty() {
                    let text = format!(
                        "likhai ended before this was saved, so here it is again: {}.",
                        names.join(", ")
                    );
                    window.push_notification(Notification::info(text).autohide(false), cx);
                }
                if this.project.layout.terminals_open {
                    this.terminals.update(cx, |terminals, cx| {
                        terminals.start(None, window, cx);
                    });
                }
                if let Some((picker, _)) = &this.picker {
                    // Opened while the files were still loading.
                    window.focus(&picker.focus_handle(cx), cx);
                } else if this.focus.is_focused(window) {
                    this.focus_main(window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn open(
        &mut self,
        path: PathBuf,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        // A path through a link and the real one are the same file.
        let path = path.canonicalize().unwrap_or(path);
        self.reviewing = false;
        self.code
            .update(cx, |code, cx| code.open(path, place, window, cx))
    }

    fn changed(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.files.update(cx, |files, cx| files.changed(&paths, cx));
        self.code
            .update(cx, |code, cx| code.changed_on_disk(&paths, window, cx));
        self.refresh_review(cx);
        if let Some(task) = self.task_view().cloned() {
            task.update(cx, |task, cx| task.look(cx));
        }
        let index = self.index.clone();
        cx.background_executor()
            .spawn(async move { lock(&index).update(&paths) })
            .detach();
    }

    fn on_files(
        &mut self,
        _: &Entity<Files>,
        event: &FilesEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            FilesEvent::Open(path) => {
                self.open(path.clone(), Place::default(), window, cx)
                    .detach();
            }
            FilesEvent::Moved(from, to) => {
                self.code
                    .update(cx, |code, cx| code.moved(from, to, window, cx));
            }
        }
    }

    fn on_code(
        &mut self,
        code: &Entity<CodePane>,
        event: &CodeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            CodeEvent::Switched => {
                let path = code
                    .read(cx)
                    .active()
                    .and_then(|document| document.read(cx).path().map(Path::to_owned));
                if let Some(path) = path {
                    self.files.update(cx, |files, cx| files.reveal(&path, cx));
                }
                // The editor that had the keyboard is gone.
                if code.read(cx).is_empty()
                    && self.picker.is_none()
                    && self.at(window, cx) == At::Elsewhere
                {
                    self.focus_main(window, cx);
                }
                self.tell_chats(window, cx);
            }
            CodeEvent::Saved(path) => {
                // So that a command which runs at the moment isn't said to
                // have done it.
                let (recorder, path) = (self.recorder.clone(), path.clone());
                cx.background_executor()
                    .spawn(async move { recorder.saved(&path) })
                    .detach();
            }
            CodeEvent::Say(text) => return self.say(text.clone(), cx),
            CodeEvent::Run(document, run) => return self.run(document, run, window, cx),
            CodeEvent::Changed | CodeEvent::Opened(_) | CodeEvent::Closed(_) => {}
        }
        self.note = None;
        self.remember(cx);
        cx.notify();
    }

    fn on_servers(
        &mut self,
        servers: &Entity<Servers>,
        event: &ServersEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ServersEvent::Problems(_) => {
                if let Some((picker, _)) = &self.picker
                    && picker.read(cx).mode() == Mode::Problems
                {
                    let rows = Picker::problems(&self.root, servers.read(cx).all());
                    picker.update(cx, |picker, cx| picker.set_problems(rows, cx));
                }
            }
            ServersEvent::Missing(language, missing) => {
                let mut told = true;
                // Once and never again, on any day and in any project. The
                // bottom line still says it.
                _ = Settings::update(&self.state, |settings| {
                    told = !settings.told_missing.insert(missing.program.to_owned());
                });
                if !told {
                    self.show_missing(*language, *missing, window, cx);
                }
            }
            ServersEvent::Failed(text) => {
                window.push_notification(Notification::warning(text.clone()), cx);
            }
        }
    }

    /// Says how to get completion and errors for a language.
    fn show_missing(
        &self,
        language: Language,
        missing: Missing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        struct Missed;
        let workspace = cx.entity().downgrade();
        let name = servers::name(language);
        let message = format!(
            "{name} has no completion and no errors yet, because {} isn't installed.",
            missing.program
        );
        let note = Notification::new()
            .id1::<Missed>(missing.program)
            .autohide(false)
            .title(format!("Install the {name} server"))
            .content(move |_, _, cx| {
                let workspace = workspace.clone();
                v_flex()
                    .gap_2()
                    .text_sm()
                    .child(message.clone())
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .bg(cx.theme().secondary)
                            .rounded(cx.theme().radius)
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .child(missing.install),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("copy")
                                    .small()
                                    .label("Copy the command")
                                    .on_click(move |_, _, cx| {
                                        let text = missing.install.to_owned();
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }),
                            )
                            .child(
                                Button::new("run")
                                    .small()
                                    .ghost()
                                    .label("Run it in a terminal")
                                    .on_click(cx.listener(move |note, _, window, cx| {
                                        _ = workspace.update(cx, |this, cx| {
                                            this.install(missing, window, cx);
                                        });
                                        note.dismiss(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            });
        window.push_notification(note, cx);
    }

    fn install(&mut self, missing: Missing, window: &mut Window, cx: &mut Context<Self>) {
        let command = missing.install.split(' ').map(Into::into).collect();
        self.run_in_terminal(command, window, cx);
        self.servers
            .update(cx, |servers, cx| servers.expect(missing, cx));
    }

    fn show_problems(&mut self, _: &ShowProblems, window: &mut Window, cx: &mut Context<Self>) {
        self.show_picker(Mode::Problems, window, cx);
    }

    fn step_problem(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(document) = self.code.read(cx).active().cloned() {
            document.update(cx, |document, cx| {
                document.step_problem(forward, window, cx);
            });
        }
    }

    fn on_chats(
        &mut self,
        _: &Entity<Chats>,
        event: &ChatsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ChatsEvent::Switched => {
                self.show_chat(window, cx);
                let chat = self.chat(cx).downgrade();
                let same = |view: &Entity<ChangesView>| *view.read(cx).chat() == chat;
                if self.review.as_ref().is_some_and(|(view, _)| !same(view)) {
                    self.review = None;
                    self.reviewing = false;
                }
            }
            ChatsEvent::Sent => self.following = true,
            ChatsEvent::Touched(chat, places) => self.touched(chat, places, window, cx),
            ChatsEvent::ShowChanges(reply) => self.show_changes(Some(*reply), window, cx),
            ChatsEvent::Changed | ChatsEvent::NeedsYou(_) => {}
            ChatsEvent::Starting => {
                let starting = self.net.update(cx, AgentNet::start_service);
                tell_failure(starting, window, cx);
            }
            ChatsEvent::Queued(task) => {
                let waiting = std::mem::take(&mut self.unclaimed);
                for (id, text) in waiting {
                    if id == *task {
                        self.tell_owner(id, text, false, window, cx);
                    } else {
                        self.unclaimed.push((id, text));
                    }
                }
            }
            ChatsEvent::Resume(session) => {
                let session = session.clone();
                self.chats
                    .update(cx, |chats, cx| chats.resume(session, window, cx));
            }
            ChatsEvent::OpenFile { path, line, column } => {
                let place = Place {
                    line: *line,
                    column: *column,
                };
                self.open(path.clone(), place, window, cx).detach();
            }
            ChatsEvent::Run(command) => self.run_in_terminal(command.clone(), window, cx),
        }
        self.remember(cx);
        cx.notify();
    }

    /// The chat changed files: the code follows it, to the first place.
    fn touched(
        &mut self,
        chat: &Entity<Chat>,
        places: &[Touched],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_review(cx);
        if self.at(window, cx) == At::Code {
            self.stop_following(cx);
        }
        let in_front = matches!(self.middle, Middle::Chat) && self.chat(cx) == *chat;
        if !self.following || self.reviewing || !in_front {
            return;
        }
        let Some((path, line)) = places
            .iter()
            .find_map(|place| Some((place.path.clone(), place.line?)))
        else {
            return;
        };
        let line = u32::try_from(line).unwrap_or(1);
        self.code
            .update(cx, |code, cx| code.follow(path, line, window, cx));
    }

    fn stop_following(&mut self, cx: &mut Context<Self>) {
        self.following = false;
        self.code.update(cx, CodePane::keep);
    }

    fn refresh_review(&self, cx: &mut Context<Self>) {
        if let Some((view, _)) = self.review.as_ref().filter(|_| self.reviewing) {
            view.update(cx, ChangesView::refresh);
        }
    }

    /// Puts what a reply of the chat in front changed where the code is, or
    /// what all of them did.
    fn show_changes(&mut self, reply: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        match &self.review {
            Some((view, _)) => view.update(cx, |view, cx| view.look_at(reply, cx)),
            None => {
                let (chat, root) = (self.chat(cx), self.root.clone());
                let (code, files) = (self.code.clone(), self.files.clone());
                let view = cx.new(|cx| ChangesView::new(&chat, reply, root, code, files, cx));
                let events =
                    cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
                        ChangesEvent::Open { path, line } => {
                            let place = Place {
                                line: line.and_then(|line| u32::try_from(line).ok()),
                                column: None,
                            };
                            this.open(path.clone(), place, window, cx).detach();
                        }
                        ChangesEvent::Close => this.close_changes(window, cx),
                    });
                self.review = Some((view, events));
            }
        }
        self.reviewing = true;
        if let Some((view, _)) = &self.review {
            window.focus(&view.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn close_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reviewing = false;
        window.focus(&self.middle_focus(cx), cx);
        cx.notify();
    }

    fn toggle_changes(&mut self, _: &ToggleChanges, window: &mut Window, cx: &mut Context<Self>) {
        if self.reviewing {
            self.close_changes(window, cx);
        } else {
            self.show_changes(None, window, cx);
        }
    }

    pub fn changes_view(&self) -> Option<&Entity<ChangesView>> {
        let shown = self.review.as_ref().filter(|_| self.reviewing);
        shown.map(|(view, _)| view)
    }

    /// Whether there's something beside the chat.
    fn code_shown(&self, cx: &App) -> bool {
        self.reviewing || !self.code.read(cx).is_empty()
    }

    fn on_news(
        &mut self,
        _: &Entity<AgentNet>,
        News { event, late }: &News,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let (Some(task), Some(text)) = (event.task_id, news(event)) {
            self.tell_owner(task, text, *late, window, cx);
        }
        self.remember(cx);
    }

    /// Only the chat that queued a task hears about it.
    fn tell_owner(
        &mut self,
        task: i64,
        text: String,
        late: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.chats.read(cx).owner_of(task, cx) {
            Some(chat) => chat.update(cx, |chat, cx| chat.tell(&text, late, window, cx)),
            None => {
                self.unclaimed.push((task, text));
                if self.unclaimed.len() > MAX_UNCLAIMED {
                    self.unclaimed.remove(0);
                }
            }
        }
    }

    fn on_agents(
        &mut self,
        _: &Entity<Agents>,
        event: &AgentsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AgentsEvent::Show(what) => self.show(what.clone(), window, cx),
            AgentsEvent::Run(command) => self.run_in_terminal(command.clone(), window, cx),
        }
    }

    fn run_in_terminal(
        &mut self,
        command: Vec<std::ffi::OsString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.project.layout.terminals_open = true;
        self.terminals.update(cx, |terminals, cx| {
            terminals.start(Some(command), window, cx);
        });
        self.remember(cx);
        cx.notify();
    }

    /// Puts an agent, the tasks or one of them where the chat is.
    pub fn show(&mut self, what: Side, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_draft(cx);
        let kept = self.drafts.iter().position(|(kept, _)| *kept == what);
        let draft = kept.map(|index| self.drafts.swap_remove(index).1);
        let draft = draft.unwrap_or_default();
        let (net, root) = (self.net.clone(), self.root.clone());
        let handle;
        match &what {
            Side::Agent(worker) => {
                let worker = worker.clone();
                let view = cx.new(|cx| AgentView::new(net, root, worker, &draft, window, cx));
                handle = view.focus_handle(cx);
                let events =
                    cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
                        AgentViewEvent::ShowTask(id) => this.show(Side::Task(*id), window, cx),
                        AgentViewEvent::OpenFile { path, line, column } => {
                            let place = Place {
                                line: *line,
                                column: *column,
                            };
                            this.open(path.clone(), place, window, cx).detach();
                        }
                    });
                self.middle = Middle::Agent(view);
                self.middle_events = Some(events);
            }
            Side::Tasks => {
                let view = cx.new(|cx| TasksView::new(net, self.last_task, cx));
                handle = view.focus_handle(cx);
                let events = cx.subscribe_in(&view, window, |this, _, event, window, cx| {
                    let ShowTask(id) = event;
                    this.show(Side::Task(*id), window, cx);
                });
                self.middle = Middle::Tasks(view);
                self.middle_events = Some(events);
            }
            Side::Task(id) => {
                let id = *id;
                self.last_task = Some(id);
                let view = cx.new(|cx| TaskView::new(net, root, id, &draft, window, cx));
                handle = view.focus_handle(cx);
                let events =
                    cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
                        TaskViewEvent::ShowAgent(worker) => {
                            this.show(Side::Agent(worker.clone()), window, cx);
                        }
                        TaskViewEvent::Open { path, line } => {
                            let place = Place {
                                line: line.and_then(|line| u32::try_from(line).ok()),
                                column: None,
                            };
                            this.open(path.clone(), place, window, cx).detach();
                        }
                        TaskViewEvent::Say(text) => this.say(text.clone(), cx),
                    });
                self.middle = Middle::Task(view);
                self.middle_events = Some(events);
            }
        }
        self.agents.update(cx, |agents, cx| {
            agents.shown = Some(what);
            cx.notify();
        });
        self.project.layout.chat_folded = false;
        window.focus(&handle, cx);
        self.tell_chats(window, cx);
        cx.notify();
    }

    fn keep_draft(&mut self, cx: &App) {
        let (what, composer) = match &self.middle {
            Middle::Agent(view) => {
                let view = view.read(cx);
                (Side::Agent(view.worker().to_owned()), view.composer())
            }
            Middle::Task(view) => (Side::Task(view.read(cx).id()), view.read(cx).composer()),
            Middle::Chat | Middle::Tasks(_) | Middle::Answer(_) => return,
        };
        let text = composer.read(cx).text(cx);
        if !text.trim().is_empty() {
            self.drafts.push((what, text.to_string()));
        }
    }

    pub fn agent_view(&self) -> Option<&Entity<AgentView>> {
        match &self.middle {
            Middle::Agent(view) => Some(view),
            _ => None,
        }
    }

    pub fn task_view(&self) -> Option<&Entity<TaskView>> {
        match &self.middle {
            Middle::Task(view) => Some(view),
            _ => None,
        }
    }

    pub fn agentnet(&self) -> &Entity<AgentNet> {
        &self.net
    }

    fn toggle_agents(&mut self, _: &ToggleAgents, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.middle, Middle::Chat) {
            self.show(Side::Tasks, window, cx);
        } else if self.at(window, cx) == At::Agents {
            self.show_chat(window, cx);
        } else {
            self.project.layout.chat_folded = false;
            window.focus(&self.middle_focus(cx), cx);
            cx.notify();
        }
    }

    fn back(&mut self, _: &Back, window: &mut Window, cx: &mut Context<Self>) {
        match self.middle {
            Middle::Task(_) => self.show(Side::Tasks, window, cx),
            _ => self.show_chat(window, cx),
        }
    }

    /// Goes through the tasks and every agent, in the order they're listed.
    fn step_agents(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let workers = self.net.read(cx).workers();
        let mut all = vec![Side::Tasks];
        all.extend(
            workers
                .iter()
                .map(|worker| Side::Agent(worker.name.clone())),
        );
        let now = match &self.middle {
            Middle::Agent(view) => Side::Agent(view.read(cx).worker().to_owned()),
            _ => Side::Tasks,
        };
        let now = all.iter().position(|side| *side == now).unwrap_or_default();
        let step = if forward { 1 } else { all.len() - 1 };
        let next = all.swap_remove((now + step) % all.len());
        self.show(next, window, cx);
    }

    fn middle_focus(&self, cx: &App) -> FocusHandle {
        match &self.middle {
            Middle::Chat => self.chat(cx).focus_handle(cx),
            Middle::Agent(view) => view.focus_handle(cx),
            Middle::Tasks(view) => view.focus_handle(cx),
            Middle::Task(view) => view.focus_handle(cx),
            Middle::Answer(view) => view.focus_handle(cx),
        }
    }

    fn draw_middle(&self, cx: &App) -> AnyElement {
        match &self.middle {
            Middle::Chat => self.chat(cx).into_any_element(),
            Middle::Agent(view) => self.in_middle(view.clone()),
            Middle::Tasks(view) => self.in_middle(view.clone()),
            Middle::Task(view) => self.in_middle(view.clone()),
            Middle::Answer(view) => self.in_middle(view.clone()),
        }
    }

    fn in_middle(&self, view: impl IntoElement) -> AnyElement {
        let handle = &self.middle_handle;
        div()
            .size_full()
            .track_focus(handle)
            .child(view)
            .into_any_element()
    }

    /// A finished chat only counts as seen while it's on screen.
    fn tell_chats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_chat = matches!(self.middle, Middle::Chat);
        let in_front = is_chat && window.is_window_active() && self.chat_shown(cx);
        self.chats.update(cx, |chats, cx| {
            chats.shown = is_chat;
            chats.set_in_front(in_front, cx);
        });
    }

    /// Without open files the chat has the whole middle, folded or not.
    fn chat_shown(&self, cx: &App) -> bool {
        !self.project.layout.chat_folded || !self.code_shown(cx)
    }

    fn show_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_draft(cx);
        self.middle = Middle::Chat;
        self.middle_events = None;
        self.agents.update(cx, |agents, cx| {
            agents.shown = None;
            cx.notify();
        });
        self.project.layout.chat_folded = false;
        window.focus(&self.chat(cx).focus_handle(cx), cx);
        self.tell_chats(window, cx);
        self.remember(cx);
        cx.notify();
    }

    fn chat(&self, cx: &App) -> Entity<Chat> {
        self.chats.read(cx).active().clone()
    }

    fn toggle_chat(&mut self, _: &ToggleChat, window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_shown(cx) && self.code_shown(cx) {
            self.project.layout.chat_folded = true;
            if self.at(window, cx) == At::Chat {
                self.focus_main(window, cx);
            }
            self.tell_chats(window, cx);
            self.remember(cx);
            cx.notify();
        } else {
            self.show_chat(window, cx);
        }
    }

    /// The selected code, or the whole file when nothing is selected.
    fn send_to_chat(&mut self, _: &SendToChat, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(document) = self.code.read(cx).active() {
            let document = document.read(cx);
            let path = document.path().map(Path::to_owned);
            let attached = match (document.selected_lines(cx), path) {
                (None, Some(path)) => Some(Attached::File(path)),
                (None, None) => None,
                (Some((text, first, last)), path) => Some(Attached::Code(Code {
                    path,
                    name: document.name().to_string(),
                    first,
                    last,
                    text,
                })),
            };
            if let Some(attached) = attached {
                let composer = self.chat(cx).read(cx).composer().clone();
                composer.update(cx, |composer, cx| composer.attach(attached, cx));
            }
        }
        self.show_chat(window, cx);
    }

    /// Moves the divider next to the pane the keyboard is in.
    fn resize(&mut self, wider: f32, taller: f32, window: &Window, cx: &mut Context<Self>) {
        let at = self.at(window, cx);
        let layout = &mut self.project.layout;
        match at {
            At::Files => layout.side = (layout.side + wider * RESIZE_STEP).clamp(160., 560.),
            At::Code | At::Changes => layout.code = (layout.code + wider * RESIZE_STEP).max(280.),
            At::Chat | At::Agents | At::Answer | At::Elsewhere => {
                layout.code = (layout.code - wider * RESIZE_STEP).max(280.);
            }
            At::Terminal => {}
        }
        // The terminals are the only pane below another one.
        let taller = if at == At::Terminal { taller } else { -taller };
        layout.terminals = (layout.terminals + taller * RESIZE_STEP).max(80.);
        self.panes = Panes::new(self.panes.shown, cx);
        self.remember(cx);
        cx.notify();
    }

    fn on_terminals(
        &mut self,
        _: &Entity<Terminals>,
        event: &TerminalsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalsEvent::Empty | TerminalsEvent::Fold => self.fold_terminals(window, cx),
            TerminalsEvent::Open { path, line, column } => {
                let place = Place {
                    line: *line,
                    column: *column,
                };
                self.open(path.clone(), place, window, cx).detach();
            }
        }
    }

    fn fold_terminals(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.project.layout.terminals_open = false;
        self.focus_main(window, cx);
        self.remember(cx);
        cx.notify();
    }

    /// The code when something is open, otherwise the chat.
    fn focus_main(&self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = if let Some(changes) = self.changes_view() {
            changes.focus_handle(cx)
        } else if self.code.read(cx).is_empty() {
            self.middle_focus(cx)
        } else {
            self.code.focus_handle(cx)
        };
        window.focus(&handle, cx);
    }

    fn at(&self, window: &Window, cx: &App) -> At {
        let inside = |handle: FocusHandle| handle.contains_focused(window, cx);
        if inside(self.terminals.focus_handle(cx)) {
            At::Terminal
        } else if self
            .changes_view()
            .is_some_and(|view| inside(view.focus_handle(cx)))
        {
            At::Changes
        } else if inside(self.code.focus_handle(cx)) {
            At::Code
        } else if inside(self.files.focus_handle(cx)) {
            At::Files
        } else if matches!(self.middle, Middle::Chat) && inside(self.chat(cx).focus_handle(cx)) {
            At::Chat
        } else if inside(self.middle_handle.clone()) {
            match self.middle {
                Middle::Answer(_) => At::Answer,
                _ => At::Agents,
            }
        } else {
            At::Elsewhere
        }
    }

    fn toggle_terminal(&mut self, _: &ToggleTerminal, window: &mut Window, cx: &mut Context<Self>) {
        // From elsewhere it first brings the keyboard there.
        if self.project.layout.terminals_open && self.at(window, cx) == At::Terminal {
            self.fold_terminals(window, cx);
            return;
        }
        self.project.layout.terminals_open = true;
        self.terminals.update(cx, |terminals, cx| {
            if terminals.is_empty() {
                terminals.start(None, window, cx);
            }
        });
        window.focus(&self.terminals.focus_handle(cx), cx);
        self.remember(cx);
        cx.notify();
    }

    fn toggle_files(&mut self, _: &ToggleFiles, window: &mut Window, cx: &mut Context<Self>) {
        let folded = self.project.layout.side_folded;
        if !folded && self.at(window, cx) != At::Files {
            window.focus(&self.files.focus_handle(cx), cx);
        } else {
            self.project.layout.side_folded = !folded;
            if folded {
                window.focus(&self.files.focus_handle(cx), cx);
            } else {
                self.focus_main(window, cx);
            }
        }
        self.remember(cx);
        cx.notify();
    }

    fn new_here(&mut self, _: &New, window: &mut Window, cx: &mut Context<Self>) {
        match self.at(window, cx) {
            At::Terminal => self
                .terminals
                .update(cx, |terminals, cx| terminals.start(None, window, cx)),
            At::Files => self
                .files
                .update(cx, |files, cx| files.new_file(&files::NewFile, window, cx)),
            At::Chat | At::Agents | At::Answer => {
                self.chats.update(cx, |chats, cx| chats.start(window, cx));
            }
            At::Code | At::Changes | At::Elsewhere => {
                self.reviewing = false;
                self.code.update(cx, |code, cx| code.new_file(window, cx));
            }
        }
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.at(window, cx) {
            At::Terminal => self
                .terminals
                .update(cx, |terminals, cx| terminals.close_active(window, cx)),
            At::Chat => self
                .chats
                .update(cx, |chats, cx| chats.close_active(window, cx)),
            At::Agents => self.show_chat(window, cx),
            At::Changes => self.close_changes(window, cx),
            At::Answer => self.close_answer(window, cx),
            _ => self
                .code
                .update(cx, |code, cx| code.close_active(window, cx)),
        }
    }

    fn next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.at(window, cx) {
            At::Terminal => self
                .terminals
                .update(cx, |terminals, cx| terminals.next(window, cx)),
            At::Chat => self.chats.update(cx, |chats, cx| chats.next(window, cx)),
            At::Agents => self.step_agents(true, window, cx),
            _ => self.code.update(cx, |code, cx| code.next(window, cx)),
        }
    }

    fn previous_tab(&mut self, _: &PreviousTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.at(window, cx) {
            At::Terminal => self
                .terminals
                .update(cx, |terminals, cx| terminals.previous(window, cx)),
            At::Chat => self
                .chats
                .update(cx, |chats, cx| chats.previous(window, cx)),
            At::Agents => self.step_agents(false, window, cx),
            _ => self.code.update(cx, |code, cx| code.previous(window, cx)),
        }
    }

    fn switch_pane(&mut self, _: &SwitchPane, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.at(window, cx), At::Code | At::Changes) {
            self.project.layout.chat_folded = false;
            window.focus(&self.middle_focus(cx), cx);
            self.tell_chats(window, cx);
            self.remember(cx);
        } else {
            self.focus_main(window, cx);
        }
        cx.notify();
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        self.code
            .update(cx, |code, cx| code.save(window, cx))
            .detach();
    }

    fn save_as(&mut self, _: &SaveAs, window: &mut Window, cx: &mut Context<Self>) {
        self.code.update(cx, |code, cx| code.save_as(window, cx));
    }

    fn find_next(&mut self, _: &FindNext, _: &mut Window, cx: &mut Context<Self>) {
        self.with_editor(cx, |editor, cx| _ = editor.next_search_match(cx));
    }

    fn find_previous(&mut self, _: &FindPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.with_editor(cx, |editor, cx| _ = editor.previous_search_match(cx));
    }

    fn with_editor(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(
            &mut gpui_kit::component::input::EditorState,
            &mut Context<gpui_kit::component::input::EditorState>,
        ),
    ) {
        if let Some(document) = self.code.read(cx).active() {
            let editor = document.read(cx).editor().clone();
            editor.update(cx, f);
        }
    }

    fn show_position(&mut self, _: &ShowPosition, _: &mut Window, cx: &mut Context<Self>) {
        let Some(document) = self.code.read(cx).active() else {
            return;
        };
        let (line, column, _) = document.read(cx).place(cx);
        let editor = document.read(cx).editor().read(cx);
        let text = editor.text();
        let lines = gpui_kit::component::input::RopeExt::lines_len(text);
        let share = u64::from(line) * 100 / u64::try_from(lines.max(1)).unwrap_or(1);
        self.say(
            format!(
                "line {line} of {lines} ({share}%), column {column}, byte {} of {}",
                editor.cursor(),
                text.len()
            ),
            cx,
        );
    }

    /// Shows something at the bottom for a few seconds.
    /// What it says at the bottom at the moment.
    pub fn note(&self) -> Option<&SharedString> {
        self.note.as_ref()
    }

    fn say(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.note = Some(text.into());
        self.note_ends = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTE_STAYS).await;
            this.update(cx, |this, cx| {
                this.note = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn show_picker(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        // The same key again closes it.
        let same = self
            .picker
            .as_ref()
            .is_some_and(|(picker, _)| picker.read(cx).mode() == mode);
        if same {
            self.close_picker(window, cx);
            return;
        }
        let text = match mode {
            Mode::Project => self.selected_text(cx).unwrap_or(self.searched.clone()),
            Mode::File | Mode::Line | Mode::Problems => SharedString::default(),
        };
        if self.picker.is_none() && self.model_picker.is_none() {
            self.before_picker = window.focused(cx);
        }
        self.model_picker = None;
        if !self.scanned && matches!(mode, Mode::File | Mode::Project) {
            self.scan(cx);
        }
        let index = self.index.clone();
        let root = self.root.clone();
        let picker = cx.new(|cx| Picker::new(mode, index, root, &text, window, cx));
        let events = cx.subscribe_in(&picker, window, |this, picker, event, window, cx| {
            if picker.read(cx).mode() == Mode::Project {
                this.searched = picker.read(cx).text(cx);
            }
            this.close_picker(window, cx);
            let PickerEvent::Go { path, line, column } = event else {
                return;
            };
            let place = Place {
                line: *line,
                column: *column,
            };
            match path {
                Some(path) => this.open(path.clone(), place, window, cx).detach(),
                None => {
                    if let Some(document) = this.code.read(cx).active().cloned() {
                        let (line, column) = (line.unwrap_or(1), column.unwrap_or(1));
                        document.update(cx, |document, cx| {
                            document.go_to(line, column, window, cx);
                        });
                    }
                }
            }
        });
        if mode == Mode::Problems {
            let rows = Picker::problems(&self.root, self.servers.read(cx).all());
            picker.update(cx, |picker, cx| picker.set_problems(rows, cx));
        }
        self.picker = Some((picker, events));
        cx.notify();
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        match self.before_picker.take() {
            Some(handle) => window.focus(&handle, cx),
            None => self.focus_main(window, cx),
        }
        cx.notify();
    }

    /// What's selected in the code, when it's a piece of one line.
    fn selected_text(&self, cx: &App) -> Option<SharedString> {
        let document = self.code.read(cx).active()?;
        let text = document.read(cx).editor().read(cx).selected_value();
        (!text.is_empty() && !text.contains('\n')).then_some(text)
    }

    fn open_by_name(&mut self, _: &OpenByName, window: &mut Window, cx: &mut Context<Self>) {
        self.show_picker(Mode::File, window, cx);
    }

    fn go_to_line(&mut self, _: &GoToLine, window: &mut Window, cx: &mut Context<Self>) {
        self.show_picker(Mode::Line, window, cx);
    }

    fn search_project(&mut self, _: &SearchProject, window: &mut Window, cx: &mut Context<Self>) {
        self.show_picker(Mode::Project, window, cx);
    }

    fn show_keys(&mut self, _: &ShowKeys, _: &mut Window, cx: &mut Context<Self>) {
        self.keys_shown = !self.keys_shown;
        cx.notify();
    }

    /// Writes down what to bring back next time, a moment after the last
    /// change.
    fn remember(&mut self, cx: &mut Context<Self>) {
        self.saving_state = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_STATE_AFTER).await;
            this.update(cx, |this, cx| {
                let project = this.current(cx);
                if project == this.written {
                    return;
                }
                this.written = project.clone();
                let folder = this.state.clone();
                cx.background_executor()
                    .spawn(async move { project.save(&folder) })
                    .detach_and_log_err(cx);
            })
            .ok();
        }));
    }

    fn current(&self, cx: &App) -> Project {
        let code = self.code.read(cx);
        let files = code.documents().filter_map(|document| {
            let document = document.read(cx);
            let (line, column, _) = document.place(cx);
            Some(state::File {
                path: document.path()?.to_owned(),
                line,
                column,
            })
        });
        let chats = self.chats.read(cx);
        Project {
            chats: chats.saved(cx),
            active_chat: chats.active_index(),
            last_event: self.net.read(cx).last_event(),
            files: files.collect(),
            active: code.active_index(),
            open_folders: self
                .files
                .read(cx)
                .open_folders()
                .map(Path::to_owned)
                .collect(),
            ..self.project.clone()
        }
    }

    /// Saves the state right away, for when the window closes.
    pub fn save_state(&mut self, window: &Window, cx: &App) {
        let bounds = window.bounds();
        self.project = self.current(cx);
        self.project.window = Some(state::Frame {
            x: bounds.origin.x.into(),
            y: bounds.origin.y.into(),
            width: bounds.size.width.into(),
            height: bounds.size.height.into(),
        });
        // Nobody is left to tell when this fails.
        let _ = self.project.save(&self.state);
    }

    /// Whether the window can close now. When something would be lost it asks
    /// first, and closes by itself after the answer.
    pub fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.save_state(window, cx);
        let unsaved: Vec<SharedString> = self
            .code
            .read(cx)
            .documents()
            .map(|document| document.read(cx))
            .filter(|document| document.has_changes())
            .map(crate::document::Document::name)
            .collect();
        let running = self.terminals.read(cx).running(cx);
        let working = self.chats.read(cx).working(cx);
        if unsaved.is_empty() {
            // Before the app can end, or an old copy comes back later.
            self.code.read(cx).copies().forget_all();
        }
        if unsaved.is_empty() && running.is_empty() && working.is_empty() {
            return true;
        }
        let mut lines = Vec::new();
        if !unsaved.is_empty() {
            lines.push(format!("Not saved: {}.", unsaved.join(", ")));
        }
        if !running.is_empty() {
            lines.push(format!("Still running: {}.", running.join(", ")));
        }
        if !working.is_empty() {
            lines.push(format!("Chats still working: {}.", working.join(", ")));
        }
        let can_save = !unsaved.is_empty();
        let this = cx.entity().downgrade();
        let copies = self.code.read(cx).copies().clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let this = this.clone();
            let copies = copies.clone();
            dialog
                .title("Close the window?")
                .w(px(440.))
                .child(v_flex().gap_1().children(lines.clone()))
                .on_ok(|_, _, _| false)
                .on_cancel(|_, _, cx| {
                    app::stay(cx);
                    true
                })
                .footer(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .child(
                            Button::new("close anyway")
                                .ghost()
                                .label(if can_save {
                                    "Close without saving"
                                } else {
                                    "Close"
                                })
                                .debug_selector(|| "close-anyway".into())
                                .on_click(move |_, window, _| {
                                    copies.forget_all();
                                    window.remove_window();
                                }),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| {
                                    app::stay(cx);
                                    window.close_dialog(cx);
                                }),
                        )
                        .when(can_save, |footer| {
                            footer.child(
                                Button::new("save all")
                                    .primary()
                                    .label("Save all and close")
                                    .on_click(move |_, window, cx| {
                                        window.close_dialog(cx);
                                        _ = this.update(cx, |this, cx| {
                                            this.save_all_and_close(window, cx);
                                        });
                                    }),
                            )
                        }),
                )
        });
        false
    }

    fn save_all_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saving = self.code.update(cx, |code, cx| code.save_all(window, cx));
        let copies = self.code.read(cx).copies().clone();
        cx.spawn_in(window, async move |_, cx| {
            let saved = saving.await;
            cx.update(|window, cx| {
                if saved {
                    copies.forget_all();
                    window.remove_window();
                } else {
                    app::stay(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn draw_title(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let layout = &self.project.layout;
        let button = |id: &'static str, icon: IconName, hint: &'static str| {
            Button::new(id).ghost().small().icon(icon).tooltip(hint)
        };
        let dark = cx.theme().is_dark();
        TitleBar::new()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.name.clone()),
            )
            .child(
                h_flex()
                    .pr_2()
                    .gap_0p5()
                    .child(
                        button(
                            "files",
                            if layout.side_folded {
                                IconName::PanelLeftOpen
                            } else {
                                IconName::PanelLeftClose
                            },
                            "Files (Ctrl+L)",
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            let layout = &mut this.project.layout;
                            layout.side_folded = !layout.side_folded;
                            this.remember(cx);
                            cx.notify();
                        })),
                    )
                    .child(
                        button(
                            "chat",
                            if layout.chat_folded {
                                IconName::PanelRightOpen
                            } else {
                                IconName::PanelRightClose
                            },
                            "Chat (Cmd+Alt+B)",
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_chat(&ToggleChat, window, cx);
                        })),
                    )
                    .child(
                        button(
                            "terminal",
                            if layout.terminals_open {
                                IconName::PanelBottom
                            } else {
                                IconName::PanelBottomOpen
                            },
                            "Terminal (Ctrl+T)",
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.project.layout.terminals_open {
                                this.fold_terminals(window, cx);
                            } else {
                                this.toggle_terminal(&ToggleTerminal, window, cx);
                            }
                        })),
                    )
                    .child(
                        button(
                            "theme",
                            if dark { IconName::Sun } else { IconName::Moon },
                            if dark { "Light" } else { "Dark" },
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            theme::switch(window, cx);
                            let light = !cx.theme().is_dark();
                            let saved = Settings::update(&this.state, |all| all.light = light);
                            if let Err(error) = saved {
                                this.say(format!("the theme isn't saved: {error}"), cx);
                            }
                        })),
                    ),
            )
    }

    fn draw_status(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let muted = cx.theme().muted_foreground;
        let hints = keymap::short_hints(match self.at(window, cx) {
            At::Chat => keymap::Place::Chat,
            At::Code => keymap::Place::Code,
            At::Terminal => keymap::Place::Terminal,
            At::Files => keymap::Place::Files,
            At::Agents => keymap::Place::Agents,
            At::Changes => keymap::Place::Changes,
            At::Answer => match self.answer() {
                Some(answer) if answer.read(cx).change().is_some() => keymap::Place::Proposal,
                _ => keymap::Place::Answer,
            },
            At::Elsewhere => keymap::Place::Everywhere,
        });
        let code = self.code.read(cx);
        let document = code.active().filter(|_| !self.reviewing);
        let document = document.map(|document| document.read(cx));
        let servers = self.servers.read(cx);
        let status = document.and_then(|document| servers.status(document.path()?));
        // What is wrong where the cursor is goes before the keys.
        let wrong = document
            .filter(|_| self.at(window, cx) == At::Code)
            .and_then(|document| document.helper()?.read(cx).problem_here(cx))
            .map(|problem| {
                let line = problem.message.lines().next().unwrap_or_default();
                (problem.severity, line.to_owned())
            });
        let place = document.map(|document| {
            let place = document.place(cx);
            (place, document.is_marking(), document.language())
        });
        let count = servers.count();
        let count = Self::draw_count(count, cx);
        let status = status.map(|status| Self::draw_server(status, cx));
        let theme = cx.theme();
        h_flex()
            .h(px(26.))
            .flex_none()
            .px_3()
            .gap_4()
            .border_t_1()
            .border_color(theme.status_bar_border)
            .bg(theme.status_bar)
            .text_xs()
            .text_color(muted)
            .child(h_flex().flex_1().min_w_0().overflow_hidden().gap_4().map(
                |line| match &self.note {
                    Some(note) => line.text_color(theme.foreground).child(note.clone()),
                    None => match wrong {
                        Some((severity, text)) => {
                            let error = severity == Severity::Error;
                            let color = if error { theme.danger } else { theme.warning };
                            line.gap_2()
                                .text_color(theme.foreground)
                                .child(div().size(px(6.)).flex_none().rounded_full().bg(color))
                                .child(div().truncate().child(text))
                        }
                        None => line.children(hints.iter().map(|(key, label)| {
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .child(div().text_color(theme.foreground).child(*key))
                                .child(*label)
                        })),
                    },
                },
            ))
            .children(count)
            .children(status)
            .children(place.map(|((line, column, selected), marking, language)| {
                h_flex()
                    .flex_none()
                    .gap_4()
                    .when(marking, |line| line.child("Mark set"))
                    .when(selected > 0, |line| {
                        line.child(format!("{selected} selected"))
                    })
                    .child(
                        div()
                            .id("position")
                            .cursor_pointer()
                            .child(format!("Ln {line}, Col {column}"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_line(&GoToLine, window, cx);
                            })),
                    )
                    .child(language)
            }))
    }

    /// How many errors and warnings there are. A click lists them.
    fn draw_count(
        (errors, warnings): (usize, usize),
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let theme = cx.theme();
        let count = |number: usize, color: Hsla| {
            (number > 0).then(|| {
                h_flex()
                    .gap_1()
                    .child(div().size(px(6.)).rounded_full().bg(color))
                    .child(number.to_string())
            })
        };
        let counts = [count(errors, theme.danger), count(warnings, theme.warning)];
        (errors + warnings > 0).then(|| {
            h_flex()
                .id("problems")
                .flex_none()
                .gap_2()
                .cursor_pointer()
                .children(counts.into_iter().flatten())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.show_problems(&ShowProblems, window, cx);
                }))
        })
    }

    /// What the language server of the file in front is doing.
    fn draw_server(status: Status, cx: &mut Context<Self>) -> AnyElement {
        let line = div().id("server").flex_none();
        match status {
            Status::Working(text) => line.child(text).into_any_element(),
            Status::Failed(text) => line
                .max_w(px(300.))
                .truncate()
                .child(text)
                .into_any_element(),
            Status::Missing(language, missing) => line
                .cursor_pointer()
                .child(format!("No {} server", servers::name(language)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_missing(language, missing, window, cx);
                }))
                .into_any_element(),
        }
    }

    fn draw_keys(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let group = |title: &'static str, place: keymap::Place| {
            let hints = keymap::HINTS.iter().filter(move |hint| hint.place == place);
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().pb_1().font_weight(FontWeight::SEMIBOLD).child(title))
                .children(hints.map(|hint| {
                    h_flex()
                        .gap_3()
                        .items_start()
                        .child(div().w(px(140.)).flex_none().child(hint.key))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(theme.muted_foreground)
                                .child(hint.label),
                        )
                }))
        };
        v_flex()
            .occlude()
            .w(px(860.))
            .p_5()
            .text_sm()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius_lg)
            .shadow_md()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.keys_shown = false;
                cx.notify();
            }))
            .child(
                h_flex()
                    .items_start()
                    .gap_6()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_5()
                            .child(group("Everywhere", keymap::Place::Everywhere))
                            .child(group("In the chat", keymap::Place::Chat))
                            .child(group("In the changes", keymap::Place::Changes)),
                    )
                    .child(group("In the code", keymap::Place::Code)),
            )
    }

    /// Something in the middle of the window, over everything.
    fn overlay(top: Pixels, element: impl IntoElement) -> impl IntoElement {
        div()
            .absolute()
            .top(top)
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(element)
    }

    /// Reads the sizes after a divider was dragged.
    fn resized(&mut self, cx: &mut Context<Self>) {
        let size = |state: &Entity<ResizableState>, index: usize| {
            let sizes = state.read(cx).sizes();
            sizes.get(index).map(|size| f32::from(*size))
        };
        let Shown {
            side,
            chat,
            code,
            terminals,
        } = self.panes.shown;
        let chats = size(&self.panes.side, 0).filter(|_| side);
        let agents = size(&self.panes.side, 2).filter(|_| side);
        let side = size(&self.panes.columns, 0).filter(|_| side);
        let code = size(&self.panes.middle, 1).filter(|_| chat && code);
        let terminals = size(&self.panes.rows, 1).filter(|_| terminals);
        let layout = &mut self.project.layout;
        layout.side = side.unwrap_or(layout.side);
        layout.chats = chats.unwrap_or(layout.chats);
        layout.agents = agents.unwrap_or(layout.agents);
        layout.code = code.unwrap_or(layout.code);
        layout.terminals = terminals.unwrap_or(layout.terminals);
        self.remember(cx);
    }

    fn draw_panes(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let layout = self.project.layout.clone();
        let shown = Shown {
            side: !layout.side_folded,
            chat: self.chat_shown(cx),
            code: self.code_shown(cx),
            terminals: layout.terminals_open,
        };
        if shown != self.panes.shown {
            self.panes = Panes::new(shown, cx);
        }
        let this = cx.entity().downgrade();
        let resized = move |_: &Entity<ResizableState>, _: &mut Window, cx: &mut App| {
            _ = this.update(cx, Self::resized);
        };
        let any = |least: f32| px(least)..Pixels::MAX;
        let middle = h_resizable("middle")
            .with_state(&self.panes.middle)
            .on_resize(resized.clone())
            .when(shown.chat, |group| {
                group.child(
                    resizable_panel()
                        .size_range(any(320.))
                        .child(self.draw_middle(cx)),
                )
            })
            .when(shown.code, |group| {
                let code =
                    resizable_panel()
                        .size_range(any(280.))
                        .child(match self.changes_view() {
                            Some(changes) => changes.clone().into_any_element(),
                            None => div()
                                .size_full()
                                .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                                    this.stop_following(cx);
                                }))
                                .child(self.code.clone())
                                .into_any_element(),
                        });
                // Alone it takes all there is.
                group.child(if shown.chat {
                    code.size(px(layout.code)).fixed()
                } else {
                    code
                })
            });
        let side = v_resizable("side")
            .with_state(&self.panes.side)
            .on_resize(resized.clone())
            .child(
                resizable_panel()
                    .size(px(layout.chats))
                    .size_range(any(56.))
                    .fixed()
                    .child(self.chats.clone()),
            )
            .child(
                resizable_panel().size_range(any(80.)).child(
                    v_flex()
                        .size_full()
                        .child(
                            heading("Files", cx).child(
                                Button::new("new file")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .tooltip("New file")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        window.focus(&this.files.focus_handle(cx), cx);
                                        this.files.update(cx, |files, cx| {
                                            files.new_file(&files::NewFile, window, cx);
                                        });
                                    })),
                            ),
                        )
                        .child(div().flex_1().min_h_0().child(self.files.clone())),
                ),
            )
            .child(
                resizable_panel()
                    .size(px(layout.agents))
                    .size_range(any(56.))
                    .fixed()
                    .child(self.agents.clone()),
            );
        let rows = v_resizable("rows")
            .with_state(&self.panes.rows)
            .on_resize(resized.clone())
            .child(resizable_panel().size_range(any(160.)).child(middle))
            .when(shown.terminals, |group| {
                group.child(
                    resizable_panel()
                        .size(px(layout.terminals))
                        .size_range(any(80.))
                        .fixed()
                        .child(self.terminals.clone()),
                )
            });
        h_resizable("columns")
            .with_state(&self.panes.columns)
            .on_resize(resized)
            .when(shown.side, |group| {
                group.child(
                    resizable_panel()
                        .size(px(layout.side))
                        .size_range(px(160.)..px(560.))
                        .fixed()
                        .child(v_flex().size_full().bg(cx.theme().sidebar).child(side)),
                )
            })
            .child(resizable_panel().child(rows))
    }
}

/// Where the recorders keep their copies of files.
fn copies(state: &Path) -> PathBuf {
    state.join("copies")
}

/// A name for the copies of one window.
fn next_copy() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{next}", std::process::id())
}

/// Removes the copies of a likhai that ended without doing it.
pub fn clear_copies(state: &Path) {
    let Ok(folders) = fs::read_dir(copies(state)) else {
        return;
    };
    let ours = format!("{}-", std::process::id());
    for folder in folders.flatten() {
        if !folder.file_name().to_string_lossy().starts_with(&ours) {
            // One that stays is only a waste of space.
            _ = fs::remove_dir_all(folder.path());
        }
    }
}

/// Clicks here leave the keyboard where it is.
fn quiet(element: impl IntoElement) -> impl IntoElement {
    div()
        .flex_none()
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .child(element)
}

fn lock(index: &Mutex<Index>) -> std::sync::MutexGuard<'_, Index> {
    index.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panes = self.draw_panes(cx);
        div()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::toggle_terminal))
            .on_action(cx.listener(Self::toggle_files))
            .on_action(cx.listener(Self::new_here))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::previous_tab))
            .on_action(cx.listener(Self::switch_pane))
            .on_action(cx.listener(Self::toggle_chat))
            .on_action(cx.listener(Self::toggle_agents))
            .on_action(cx.listener(Self::toggle_changes))
            .on_action(cx.listener(Self::back))
            .on_action(cx.listener(Self::send_to_chat))
            .on_action(cx.listener(|this, _: &Narrower, window, cx| {
                this.resize(-1., 0., window, cx);
            }))
            .on_action(cx.listener(|this, _: &Wider, window, cx| {
                this.resize(1., 0., window, cx);
            }))
            .on_action(cx.listener(|this, _: &Shorter, window, cx| {
                this.resize(0., -1., window, cx);
            }))
            .on_action(cx.listener(|this, _: &Taller, window, cx| {
                this.resize(0., 1., window, cx);
            }))
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::save_as))
            .on_action(cx.listener(Self::find_next))
            .on_action(cx.listener(Self::find_previous))
            .on_action(cx.listener(Self::show_position))
            .on_action(cx.listener(Self::open_by_name))
            .on_action(cx.listener(Self::go_to_line))
            .on_action(cx.listener(Self::search_project))
            .on_action(cx.listener(Self::show_problems))
            .on_action(cx.listener(|this, _: &NextProblem, window, cx| {
                this.step_problem(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PreviousProblem, window, cx| {
                this.step_problem(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoBack, window, cx| {
                this.code.update(cx, |code, cx| code.go_back(window, cx));
            }))
            .on_action(cx.listener(Self::show_keys))
            .on_action(cx.listener(Self::explain_code))
            .on_action(cx.listener(Self::fix_code))
            .on_action(cx.listener(Self::choose_model))
            .child(quiet(self.draw_title(cx)))
            .child(div().flex_1().min_h_0().child(panes))
            .child(quiet(self.draw_status(window, cx)))
            .children(
                self.picker
                    .as_ref()
                    .map(|(picker, _)| Self::overlay(px(60.), picker.clone())),
            )
            .children(
                self.model_picker()
                    .map(|picker| Self::overlay(px(60.), picker.clone())),
            )
            .when(self.keys_shown, |window| {
                window.child(Self::overlay(px(80.), self.draw_keys(cx)))
            })
    }
}
