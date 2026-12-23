//! Asks before something that can't be taken back.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{WindowExt as _, h_flex};
use gpui_kit::*;

/// Opens a dialog with one button that does it. Enter does it too, and Esc or
/// a click outside doesn't.
pub fn confirm(
    title: impl Into<SharedString>,
    text: impl Into<SharedString>,
    button: &'static str,
    act: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let (title, text) = (title.into(), text.into());
    let act = Rc::new(act);
    window.open_dialog(cx, move |dialog, _, _| {
        let (on_enter, on_click) = (act.clone(), act.clone());
        dialog
            .title(title.clone())
            .w(px(420.))
            .child(text.clone())
            .on_ok(move |_, window, cx| {
                on_enter(window, cx);
                true
            })
            .footer(
                h_flex()
                    .w_full()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("do it").danger().label(button).on_click(
                        move |_, window, cx| {
                            window.close_dialog(cx);
                            on_click(window, cx);
                        },
                    )),
            )
    });
}
