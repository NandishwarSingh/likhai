//! A window with only a terminal pane in it:
//! `cargo run -p likhai --example terminal_pane -- [program] [arguments]`.

use std::ffi::OsString;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use likhai::terminal::{self, Terminal, TerminalEvent};
use likhai::theme;

struct Only(Entity<Terminal>);

impl Render for Only {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}

fn main() {
    let command: Vec<OsString> = std::env::args_os().skip(1).collect();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            theme::install(ThemeMode::Dark, cx);
            terminal::bind(cx);
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            let folder = std::env::current_dir().unwrap_or_default();
            gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                let command = (!command.is_empty()).then_some(command);
                let pane = Terminal::start(command, folder, vec![], window, cx)
                    .expect("the terminal starts");
                window.focus(&pane.focus_handle(cx), cx);
                cx.new(|cx| {
                    cx.subscribe(&pane, |_, _, event, cx| match event {
                        TerminalEvent::Ended(_) => cx.quit(),
                        event => eprintln!("{event:?}"),
                    })
                    .detach();
                    cx.observe_global::<Theme>(|_, cx| cx.notify()).detach();
                    Only(pane)
                })
            })
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
