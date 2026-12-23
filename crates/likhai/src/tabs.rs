//! What the tabs of files and of terminals have in common.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tab::Tab;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// A tab with a button to close it. A middle click closes it as well. A dot
/// in front says there's something unsaved or new in it.
pub fn tab(
    index: usize,
    name: SharedString,
    dot: bool,
    close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    middle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Tab {
    let color = cx.theme().link;
    Tab::new()
        .label(name)
        .prefix(h_flex().w(px(10.)).pl_1().when(dot, |space| {
            space.child(div().size(px(6.)).rounded_full().bg(color))
        }))
        .suffix(
            div().pr_1().child(
                Button::new(("close", index))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .accessibility_label("Close")
                    .on_click(move |event, window, cx| {
                        cx.stop_propagation();
                        close(event, window, cx);
                    }),
            ),
        )
        .on_aux_click(move |event, window, cx| {
            if event.is_middle_click() {
                middle(event, window, cx);
            }
        })
}

pub fn next(active: usize, count: usize) -> usize {
    if active + 1 < count { active + 1 } else { 0 }
}

pub fn previous(active: usize, count: usize) -> usize {
    match active {
        0 => count.saturating_sub(1),
        _ => active - 1,
    }
}

/// The tab in front once the one at `closed` is gone and `left` remain.
pub fn after_closing(active: usize, closed: usize, left: usize) -> usize {
    let active = if closed < active { active - 1 } else { active };
    active.min(left.saturating_sub(1))
}

/// Moves one tab and gives the new place of the active one.
pub fn reorder<T>(tabs: &mut Vec<T>, active: usize, from: usize, to: usize) -> usize {
    if from >= tabs.len() || to >= tabs.len() {
        return active;
    }
    let tab = tabs.remove(from);
    tabs.insert(to, tab);
    if active == from {
        to
    } else if from < active && active <= to {
        active - 1
    } else if to <= active && active < from {
        active + 1
    } else {
        active
    }
}

#[cfg(test)]
mod tests {
    use super::{after_closing, next, previous, reorder};

    #[test]
    fn the_same_tab_stays_in_front_when_others_move() {
        for active in 0..5 {
            for from in 0..5 {
                for to in 0..5 {
                    let mut tabs = vec![0, 1, 2, 3, 4];
                    let now = reorder(&mut tabs, active, from, to);
                    assert_eq!(tabs[now], active, "{active}: {from} to {to}");
                }
            }
        }
    }

    #[test]
    fn closing_shows_the_neighbour() {
        // Before the active one, the active one, the last one, the only one.
        assert_eq!(after_closing(2, 0, 3), 1);
        assert_eq!(after_closing(1, 1, 3), 1);
        assert_eq!(after_closing(3, 3, 3), 2);
        assert_eq!(after_closing(0, 0, 0), 0);
    }

    #[test]
    fn going_round() {
        assert_eq!(next(2, 3), 0);
        assert_eq!(previous(0, 3), 2);
        assert_eq!(previous(0, 0), 0);
    }
}
