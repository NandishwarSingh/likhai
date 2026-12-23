//! One window for one project: the lists on the left, the chat in the middle,
//! code beside it and terminals at the bottom.

use std::path::{Path, PathBuf};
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
use likhai_files::find::Index;
use likhai_files::tree::Tree;
use likhai_files::watch::{self, Watcher};

use crate::code_pane::{CodeEvent, CodePane, Place};
use crate::files::{self, Files, FilesEvent};
use crate::keymap::{
    self, CloseTab, FindNext, FindPrevious, GoToLine, New, NextTab, OpenByName, PreviousTab, Save,
    SaveAs, SearchProject, ShowKeys, ShowPosition, SwitchPane, ToggleFiles, ToggleTerminal,
};
use crate::picker::{Mode, Picker, PickerEvent};
use crate::state::{self, Project};
use crate::terminals::{Terminals, TerminalsEvent};
use crate::theme;

const SAVE_STATE_AFTER: Duration = Duration::from_millis(500);
const NOTE_STAYS: Duration = Duration::from_secs(5);

/// Where the keyboard is, for the hints at the bottom.
#[derive(Clone, Copy, PartialEq, Eq)]
enum At {
    Code,
    Terminal,
    Files,
    Elsewhere,
}

pub struct Workspace {
    root: PathBuf,
    /// Where what comes back next time is kept.
    state: PathBuf,
    name: SharedString,
    files: Entity<Files>,
    code: Entity<CodePane>,
    terminals: Entity<Terminals>,
    index: Arc<Mutex<Index>>,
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
    code: bool,
    terminals: bool,
}

/// The dividers. The sizes themselves live in the layout: whenever a pane
/// folds or opens these start over from there, because the kit forgets the
/// size of a pane that isn't on screen.
struct Panes {
    shown: Shown,
    columns: Entity<ResizableState>,
    middle: Entity<ResizableState>,
    rows: Entity<ResizableState>,
}

impl Panes {
    fn new(shown: Shown, cx: &mut App) -> Self {
        Self {
            shown,
            columns: cx.new(|_| ResizableState::default()),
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

impl Workspace {
    pub fn new(
        root: &Path,
        state: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Self> {
        let tree = Tree::open(root)?;
        let root = tree.root().to_owned();
        let project = Project::load(state, &root);
        let files = cx.new(|cx| Files::new(tree, project.open_folders.clone(), cx));
        let code = cx.new(|cx| CodePane::new(root.clone(), cx));
        let terminals = cx.new(|cx| Terminals::new(root.clone(), cx));
        let index = Arc::new(Mutex::new(Index::empty(&root)?));

        let (changed, changes) = async_channel::unbounded();
        let watcher = watch::watch(&root, move |paths| {
            // Fails once the window is gone.
            let _ = changed.send_blocking(paths);
        })
        .context("changes made outside likhai won't show");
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
            cx.subscribe_in(&files, window, Self::on_files),
            cx.subscribe_in(&code, window, Self::on_code),
            cx.subscribe_in(&terminals, window, Self::on_terminals),
            cx.observe(&code, |_, _, cx| cx.notify()),
            cx.observe(&files, |this, _, cx| this.remember(cx)),
            cx.observe_window_bounds(window, |this, _, cx| this.remember(cx)),
        ];
        let name = root.file_name().unwrap_or(root.as_os_str());
        let mut workspace = Self {
            name: name.to_string_lossy().into_owned().into(),
            root,
            state: state.to_owned(),
            files,
            code,
            terminals,
            index,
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
            Ok(watcher) => workspace._watcher = Some(watcher),
            Err(error) => {
                window.push_notification(Notification::warning(format!("{error:#}.")), cx);
            }
        }
        window.set_window_title(&workspace.name);
        workspace.scan(cx);
        workspace.restore(window, cx);
        Ok(workspace)
    }

    pub fn code(&self) -> &Entity<CodePane> {
        &self.code
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Reads the names of all files, which takes a moment in a large project.
    fn scan(&self, cx: &mut Context<Self>) {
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
        window.focus(&self.focus, cx);
        cx.spawn_in(window, async move |this, cx| {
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
            this.update_in(cx, |this, window, cx| {
                code.update(cx, |code, cx| code.switch(active, window, cx));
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
        self.code
            .update(cx, |code, cx| code.open(path, place, window, cx))
    }

    fn changed(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.files.update(cx, |files, cx| files.changed(&paths, cx));
        self.code
            .update(cx, |code, cx| code.changed_on_disk(&paths, window, cx));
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
                self.code.update(cx, |code, cx| code.moved(from, to, cx));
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
                    window.focus(&self.focus, cx);
                }
            }
            CodeEvent::Changed
            | CodeEvent::Opened(_)
            | CodeEvent::Saved(_)
            | CodeEvent::Closed(_) => {}
        }
        self.note = None;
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

    /// The code when something is open, otherwise the window itself.
    fn focus_main(&self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = if self.code.read(cx).is_empty() {
            self.focus.clone()
        } else {
            self.code.focus_handle(cx)
        };
        window.focus(&handle, cx);
    }

    fn at(&self, window: &Window, cx: &App) -> At {
        let inside = |handle: FocusHandle| handle.contains_focused(window, cx);
        if inside(self.terminals.focus_handle(cx)) {
            At::Terminal
        } else if inside(self.code.focus_handle(cx)) {
            At::Code
        } else if inside(self.files.focus_handle(cx)) {
            At::Files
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
            At::Code | At::Elsewhere => self.code.update(cx, |code, cx| code.new_file(window, cx)),
        }
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.at(window, cx) {
            At::Terminal => self
                .terminals
                .update(cx, |terminals, cx| terminals.close_active(window, cx)),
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
            _ => self.code.update(cx, |code, cx| code.next(window, cx)),
        }
    }

    fn previous_tab(&mut self, _: &PreviousTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.at(window, cx) {
            At::Terminal => self
                .terminals
                .update(cx, |terminals, cx| terminals.previous(window, cx)),
            _ => self.code.update(cx, |code, cx| code.previous(window, cx)),
        }
    }

    fn switch_pane(&mut self, _: &SwitchPane, window: &mut Window, cx: &mut Context<Self>) {
        if self.at(window, cx) == At::Code {
            window.focus(&self.focus, cx);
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
            Mode::File | Mode::Line => SharedString::default(),
        };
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
        self.picker = Some((picker, events));
        cx.notify();
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.focus_main(window, cx);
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
        Project {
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
        if unsaved.is_empty() && running.is_empty() {
            return true;
        }
        let mut lines = Vec::new();
        if !unsaved.is_empty() {
            lines.push(format!("Not saved: {}.", unsaved.join(", ")));
        }
        if !running.is_empty() {
            lines.push(format!("Still running: {}.", running.join(", ")));
        }
        let can_save = !unsaved.is_empty();
        let this = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let this = this.clone();
            dialog
                .title("Close the window?")
                .w(px(440.))
                .child(v_flex().gap_1().children(lines.clone()))
                .on_ok(|_, _, _| false)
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
                                .on_click(|_, window, _| window.remove_window()),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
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
        cx.spawn_in(window, async move |_, cx| {
            if saving.await {
                cx.update(|window, _| window.remove_window()).ok();
            }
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
                        .on_click(|_, window, cx| theme::switch(window, cx)),
                    ),
            )
    }

    fn draw_status(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let hints = keymap::short_hints(match self.at(window, cx) {
            At::Code => keymap::Place::Code,
            At::Terminal => keymap::Place::Terminal,
            At::Files => keymap::Place::Files,
            At::Elsewhere => keymap::Place::Everywhere,
        });
        let code = self.code.read(cx);
        let document = code.active().map(|document| document.read(cx));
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
                    None => line.children(hints.iter().map(|(key, label)| {
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(div().text_color(theme.foreground).child(*key))
                            .child(*label)
                    })),
                },
            ))
            .children(document.map(|document| {
                let (line, column, selected) = document.place(cx);
                h_flex()
                    .flex_none()
                    .gap_4()
                    .when(document.is_marking(), |line| line.child("Mark set"))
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
                    .child(document.language())
            }))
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
                    .child(group("Everywhere", keymap::Place::Everywhere))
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
            code,
            terminals,
        } = self.panes.shown;
        let side = size(&self.panes.columns, 0).filter(|_| side);
        let code = size(&self.panes.middle, 1).filter(|_| code);
        let terminals = size(&self.panes.rows, 1).filter(|_| terminals);
        let layout = &mut self.project.layout;
        layout.side = side.unwrap_or(layout.side);
        layout.code = code.unwrap_or(layout.code);
        layout.terminals = terminals.unwrap_or(layout.terminals);
        self.remember(cx);
    }

    fn draw_panes(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let layout = self.project.layout.clone();
        let shown = Shown {
            side: !layout.side_folded,
            code: !self.code.read(cx).is_empty(),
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
            .when(!shown.code, |group| {
                group.child(resizable_panel().child(div().size_full()))
            })
            .when(shown.code, |group| {
                group.child(
                    resizable_panel()
                        .size_range(any(280.))
                        .child(self.code.clone()),
                )
            });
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
                        .child(
                            v_flex()
                                .size_full()
                                .bg(cx.theme().sidebar)
                                .child(self.files.clone()),
                        ),
                )
            })
            .child(resizable_panel().child(rows))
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
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::save_as))
            .on_action(cx.listener(Self::find_next))
            .on_action(cx.listener(Self::find_previous))
            .on_action(cx.listener(Self::show_position))
            .on_action(cx.listener(Self::open_by_name))
            .on_action(cx.listener(Self::go_to_line))
            .on_action(cx.listener(Self::search_project))
            .on_action(cx.listener(Self::show_keys))
            .child(quiet(self.draw_title(cx)))
            .child(div().flex_1().min_h_0().child(panes))
            .child(quiet(self.draw_status(window, cx)))
            .children(
                self.picker
                    .as_ref()
                    .map(|(picker, _)| Self::overlay(px(60.), picker.clone())),
            )
            .when(self.keys_shown, |window| {
                window.child(Self::overlay(px(80.), self.draw_keys(cx)))
            })
    }
}
