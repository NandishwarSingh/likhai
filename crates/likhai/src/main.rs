use std::env;
use std::path::PathBuf;

use gpui_kit::component::{ThemeMode, TitleBar};
use gpui_kit::*;
use likhai::boss::Programs;
use likhai::code_pane::Place;
use likhai::state::{self, Project, Settings};
use likhai::workspace::Workspace;
use likhai::{
    chat, composer, files, keymap, picker, syntax, task_view, tasks_view, terminal, theme,
};

fn main() {
    let folder = env::args_os().nth(1).map_or_else(
        || env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        PathBuf::from,
    );
    let (folder, file) = if folder.is_file() {
        let around = folder.parent().map(PathBuf::from).unwrap_or_default();
        (around, Some(folder))
    } else {
        (folder, None)
    };
    gpui_kit::application()
        .with_assets(likhai::assets::Icons)
        .run(move |cx| {
            gpui_kit::init(cx);
            let light = Settings::load(&state::folder()).light;
            let mode = if light {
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
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            open_window(folder, file, cx);
            cx.activate(true);
        });
}

fn open_window(folder: PathBuf, file: Option<PathBuf>, cx: &mut App) {
    let root = folder.canonicalize().unwrap_or(folder);
    let frame = Project::load(&state::folder(), &root).window;
    let bounds = frame.map(|frame| {
        WindowBounds::Windowed(Bounds::new(
            point(px(frame.x), px(frame.y)),
            size(px(frame.width), px(frame.height)),
        ))
    });
    let bounds = bounds.unwrap_or_else(|| {
        WindowBounds::Windowed(Bounds::centered(None, size(px(1440.), px(900.)), cx))
    });
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(720.), px(480.))),
        ..TitleBar::window_options()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| {
            let mut workspace =
                match Workspace::new(&root, &state::folder(), Programs::find(), window, cx) {
                    Ok(workspace) => workspace,
                    Err(error) => {
                        eprintln!("likhai: {error:#}");
                        std::process::exit(1);
                    }
                };
            if let Some(file) = file {
                workspace.open(file, Place::default(), window, cx).detach();
            }
            let this = cx.entity().downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                this.update(cx, |this, cx| this.may_close(window, cx))
                    .unwrap_or(true)
            });
            workspace
        })
    })
    .detach_and_log_err(cx);
}
