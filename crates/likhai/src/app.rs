//! The windows of the app, what the `likhai` command asks of them, and
//! quitting without losing anything.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ThemeMode, TitleBar, WindowExt as _};
use gpui_kit::*;
use likhai_cli::{Reply, Request, Target, Waiting};

use crate::boss::Programs;
use crate::code_pane::Place;
use crate::keymap::{CloseWindow, NewWindow, OpenFolder, Quit};
use crate::state::{Project, Settings};
use crate::workspace::{self, Folder, Workspace};
use crate::{
    answer_view, changes_view, chat, composer, files, keymap, menus, model_picker, picker, syntax,
    task_view, tasks_view, terminal, theme,
};

/// How long the app stays when nobody asks it for a window. The command that
/// started it may have been stopped.
const LONELY: Duration = Duration::from_secs(20);
const MAX_RECENT: usize = 20;

#[derive(Clone)]
struct Open {
    root: PathBuf,
    window: AnyWindowHandle,
    workspace: WeakEntity<Workspace>,
}

struct Windows {
    state: PathBuf,
    programs: Programs,
    open: Vec<Open>,
    /// Goes on closing windows until one of them says no.
    quitting: bool,
}

impl Global for Windows {}

/// Sets up everything that isn't a window.
pub fn init(state: PathBuf, programs: Programs, cx: &mut App) {
    gpui_kit::init(cx);
    let mode = if Settings::load(&state).light {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    theme::install(mode, cx);
    syntax::install(cx);
    keymap::bind(cx);
    files::bind(cx);
    picker::bind(cx);
    terminal::bind(cx);
    composer::bind(cx);
    chat::bind(cx);
    tasks_view::bind(cx);
    task_view::bind(cx);
    changes_view::bind(cx);
    answer_view::bind(cx);
    model_picker::bind(cx);
    menus::install(cx);
    let old = state.clone();
    cx.background_executor()
        .spawn(async move { workspace::clear_copies(&old) })
        .detach();
    cx.set_global(Windows {
        state,
        programs,
        open: Vec::new(),
        quitting: false,
    });
    cx.on_action(|_: &Quit, cx| quit(cx));
    cx.on_action(|_: &NewWindow, cx| ask_for_folder(cx));
    cx.on_action(|_: &OpenFolder, cx| ask_for_folder(cx));
    cx.on_action(|_: &CloseWindow, cx| close_front(cx));
    cx.on_app_quit(|cx| {
        let open = cx.global::<Windows>().open.clone();
        let ending: Vec<_> = open
            .iter()
            .filter_map(|open| {
                open.workspace
                    .update(cx, |workspace, cx| workspace.let_go(cx))
                    .ok()
            })
            .collect();
        async move {
            for ended in ending {
                ended.await;
            }
        }
    })
    .detach();
    cx.on_window_closed(|cx, closed| {
        let windows = cx.global_mut::<Windows>();
        windows
            .open
            .retain(|open| open.window.window_id() != closed);
        if windows.open.is_empty() {
            cx.quit();
        } else if windows.quitting {
            quit(cx);
        }
    })
    .detach();
}

/// Ends the app when no window has opened a while after it started.
pub fn quit_when_lonely(cx: &App) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(LONELY).await;
        cx.update(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        });
    })
    .detach();
}

/// Files and folders to open, from the terminal or from the app's own start.
pub struct Asked {
    pub paths: Vec<Target>,
    /// Who is told how it went. Without one, the log is.
    pub reply: Option<Reply>,
}

impl Asked {
    pub fn new(request: Request, reply: Reply) -> Self {
        Self {
            paths: request.paths,
            reply: Some(reply),
        }
    }
}

/// Opens what is asked for, one after the other, so that two files of a
/// project that isn't open yet don't get two windows.
pub fn serve(asked: async_channel::Receiver<Asked>, cx: &App) {
    cx.spawn(async move |cx| {
        while let Ok(Asked { paths, reply }) = asked.recv().await {
            let opened = open(paths, cx).await;
            let (files, waiting) = match (opened, reply) {
                (Ok(files), reply) => (files, reply.map(Reply::opened)),
                (Err(error), Some(reply)) => {
                    reply.refused(format!("{error:#}"));
                    continue;
                }
                (Err(error), None) => {
                    eprintln!("likhai: {error:#}");
                    continue;
                }
            };
            for (open, target) in files {
                show(&open, target, waiting.clone(), cx);
            }
        }
    })
    .detach();
}

/// Finds or opens the window for each path. What's left are the files to show
/// in them.
async fn open(paths: Vec<Target>, cx: &mut AsyncApp) -> Result<Vec<(Open, Target)>> {
    let mut files = Vec::new();
    for mut target in paths {
        if target.path.is_dir() {
            window_for(&target.path, cx).await?;
            continue;
        }
        // A new file has no real path yet, but its folder has.
        if let (Some(folder), Some(name)) = (target.path.parent(), target.path.file_name())
            && let Ok(folder) = folder.canonicalize()
        {
            target.path = folder.join(name);
        }
        let folder = cx.update(|cx| home_of(&target.path, cx));
        files.push((window_for(&folder, cx).await?, target));
    }
    Ok(files)
}

/// Which project a file belongs to: the one that is open around it, or the
/// repository it's in. A loose file goes to the window in front.
fn home_of(file: &Path, cx: &App) -> PathBuf {
    let windows = cx.global::<Windows>();
    let around = windows
        .open
        .iter()
        .filter(|open| file.starts_with(&open.root))
        .max_by_key(|open| open.root.components().count());
    if let Some(open) = around {
        return open.root.clone();
    }
    let folder = file.parent().unwrap_or(Path::new("/"));
    let repository = folder
        .ancestors()
        .find(|folder| folder.join(".git").exists());
    if let Some(repository) = repository {
        return repository.to_owned();
    }
    front(cx).map_or_else(|| folder.to_owned(), |open| open.root.clone())
}

fn front(cx: &App) -> Option<&Open> {
    let windows = cx.global::<Windows>();
    let front = cx.active_window().map(|window| window.window_id());
    let is_front = |open: &&Open| Some(open.window.window_id()) == front;
    let front = windows.open.iter().find(is_front);
    front.or(windows.open.last())
}

/// Brings the window of a folder to the front, or opens one.
async fn window_for(folder: &Path, cx: &mut AsyncApp) -> Result<Open> {
    let root = folder.canonicalize();
    let root = root.with_context(|| format!("can't open {}", folder.display()))?;
    let there = cx.update(|cx| {
        cx.activate(true);
        let open = &cx.global::<Windows>().open;
        open.iter().find(|open| open.root == root).cloned()
    });
    if let Some(open) = there {
        let raised = open
            .window
            .update(cx, |_, window, _| window.activate_window());
        if raised.is_ok() {
            return Ok(open);
        }
    }
    let to_read = root.clone();
    let folder = cx
        .background_executor()
        .spawn(async move { Folder::open(&to_read) })
        .await?;
    let opening = cx.update(|cx| {
        let windows = cx.global::<Windows>();
        let (state, programs) = (windows.state.clone(), windows.programs.clone());
        remember(&root, &state);
        let options = window_options(&Project::load(&state, &root), cx);
        gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                let this = cx.entity().downgrade();
                window.on_window_should_close(cx, move |window, cx| {
                    this.update(cx, |this: &mut Workspace, cx| this.may_close(window, cx))
                        .unwrap_or(true)
                });
                Workspace::new(folder, &state, programs, window, cx)
            })
        })
    });
    let (window, workspace) = opening.await?;
    let open = Open {
        root,
        window,
        workspace: workspace.downgrade(),
    };
    cx.update(|cx| cx.global_mut::<Windows>().open.push(open.clone()));
    Ok(open)
}

fn window_options(project: &Project, cx: &App) -> WindowOptions {
    let frame = project.window;
    let bounds = frame.map(|frame| {
        Bounds::new(
            point(px(frame.x), px(frame.y)),
            size(px(frame.width), px(frame.height)),
        )
    });
    let bounds = bounds.unwrap_or_else(|| Bounds::centered(None, size(px(1440.), px(900.)), cx));
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(720.), px(480.))),
        ..TitleBar::window_options()
    }
}

/// Puts the project on top of the list of recent ones.
fn remember(root: &Path, state: &Path) {
    // It's only a list to choose from, and not worth a message.
    _ = Settings::update(state, |settings| {
        settings.projects.retain(|project| project != root);
        settings.projects.insert(0, root.to_owned());
        settings.projects.truncate(MAX_RECENT);
    });
}

/// Shows a file, and keeps the terminal waiting for as long as it's open.
fn show(open: &Open, target: Target, waiting: Option<Waiting>, cx: &mut AsyncApp) {
    let place = Place {
        line: target.line,
        column: target.column,
    };
    let workspace = open.workspace.clone();
    let shown = open.window.update(cx, |_, window, cx| {
        window.activate_window();
        workspace.update(cx, |workspace, cx| {
            workspace.open_from_terminal(target.path, place, waiting, window, cx);
        })
    });
    // Then the window was closed in the meantime.
    drop(shown);
}

/// Closes every window and ends the app. The first window that would lose
/// something asks, and the rest waits for the answer.
fn quit(cx: &mut App) {
    cx.global_mut::<Windows>().quitting = true;
    let open = cx.global::<Windows>().open.clone();
    for open in open {
        let may_close = open.window.update(cx, |_, window, cx| {
            let may_close = open
                .workspace
                .update(cx, |workspace, cx| workspace.may_close(window, cx))
                .unwrap_or(true);
            if !may_close {
                window.activate_window();
            }
            may_close
        });
        if matches!(may_close, Ok(false)) {
            return;
        }
    }
    cx.quit();
}

/// Somebody chose to stay in a window that was asked to close.
pub fn stay(cx: &mut App) {
    if cx.has_global::<Windows>() {
        cx.global_mut::<Windows>().quitting = false;
    }
}

fn close_front(cx: &mut App) {
    let Some(open) = front(cx).cloned() else {
        return;
    };
    _ = open.window.update(cx, |_, window, cx| {
        let may_close = open
            .workspace
            .update(cx, |workspace, cx| workspace.may_close(window, cx));
        if may_close.unwrap_or(true) {
            window.remove_window();
        }
    });
}

/// Lets a folder be chosen, and opens it in a window of its own.
fn ask_for_folder(cx: &mut App) {
    let chosen = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Open".into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = chosen.await else {
            // Without a folder and without a window there's nothing to do.
            cx.update(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            });
            return;
        };
        for path in paths {
            if let Err(error) = window_for(&path, cx).await {
                cx.update(|cx| complain(&error, cx));
            }
        }
    })
    .detach();
}

fn complain(error: &anyhow::Error, cx: &mut App) {
    let text = format!("{error:#}.");
    eprintln!("likhai: {text}");
    if let Some(open) = front(cx).cloned() {
        _ = open.window.update(cx, |_, window, cx| {
            window.push_notification(Notification::error(text), cx);
        });
    }
}

/// What a start from the Finder or the Dock opens: the last project, or a
/// folder to choose.
pub fn open_last(cx: &mut App) {
    let state = cx.global::<Windows>().state.clone();
    let projects = Settings::load(&state).projects;
    let last = projects.into_iter().find(|project| project.is_dir());
    let Some(last) = last else {
        ask_for_folder(cx);
        return;
    };
    cx.spawn(async move |cx| {
        if let Err(error) = window_for(&last, cx).await {
            eprintln!("likhai: {error:#}");
            cx.update(ask_for_folder);
        }
    })
    .detach();
}
