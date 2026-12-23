//! The code editor, set up the way the app uses it.

use std::ops::Range;

use gpui_kit::component::input::{EditorState, Rope, RopeExt as _, TabSize};
use gpui_kit::{Context, SharedString, Window};

use crate::syntax;

/// Above this many bytes there is no folding: finding what can fold walks the
/// whole file on every key, which takes longer than a frame in a file of a few
/// megabytes.
pub const MAX_FOLDING_BYTES: usize = 512 * 1024;

/// An editor holding `text`. The text isn't a change, so there's nothing to
/// undo yet.
pub fn editor(
    text: impl Into<SharedString>,
    language: &'static str,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) -> EditorState {
    let text = text.into();
    let folding = text.len() <= MAX_FOLDING_BYTES;
    let tabs = indentation(&text, language);
    EditorState::new(window, cx)
        .language(language)
        .folding(folding)
        .tab_size(tabs)
        .soft_wrap(false)
        .default_value(text)
}

/// Enter in front of a line's first letter. The kit would push the line
/// further in; here an empty line appears above it and the line stays in its
/// column. Gives false for every other place, where the kit does it right.
pub fn enter_before_text(
    editor: &mut EditorState,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) -> bool {
    let selections = editor.selections();
    let [(range, _)] = &selections[..] else {
        return false;
    };
    if !range.is_empty() || !editor.is_editable() {
        return false;
    }
    let cursor = range.start;
    let text = editor.text();
    let row = text.offset_to_point(cursor).row;
    let start = text.line_start_offset(row);
    let blank = |c: char| c == ' ' || c == '\t';
    let after = text.char_at(cursor);
    if after.is_none_or(|c| c == '\n') || !text.slice(start..cursor).chars().all(blank) {
        return false;
    }
    editor.set_selected_range(start..start, cx);
    editor.insert("\n", window, cx);
    editor.set_selected_range(cursor + 1..cursor + 1, cx);
    true
}

/// Puts `text` in the editor as one step to undo. Only the stretch that
/// differs is touched, so the cursor, the scroll place and the colours stay.
pub fn put(
    editor: &mut EditorState,
    text: &str,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    let edit = syntax::difference(editor.text(), &Rope::from(text));
    let old = edit.start_byte..edit.old_end_byte;
    let new = edit.start_byte..edit.new_end_byte;
    if old.is_empty() && new.is_empty() {
        return;
    }
    let scroll = editor.scroll_offset();
    let selections = editor
        .selections()
        .into_iter()
        .map(|(range, reversed)| {
            let place = |at| moved(at, &old, new.end);
            (place(range.start)..place(range.end), reversed)
        })
        .collect();
    editor.set_selected_range(old.clone(), cx);
    editor.replace(text[new].to_owned(), window, cx);
    editor.set_selections(selections, cx);
    editor.set_scroll_offset(scroll, cx);
}

/// The range from the start of its first line to after the end of its last.
pub fn whole_lines(text: &Rope, range: Range<usize>) -> Range<usize> {
    let first = text.offset_to_point(range.start).row;
    let last = text.offset_to_point(range.end).row;
    let end = (text.line_end_offset(last) + 1).min(text.len());
    let start = text.line_start_offset(first);
    // The last line has no end of its own, so it takes the one before it.
    if end == text.line_end_offset(last) && start > 0 {
        start - 1..end
    } else {
        start..end
    }
}

/// Where a place in the text is after `old` became text that ends at `end`.
fn moved(at: usize, old: &Range<usize>, end: usize) -> usize {
    if at >= old.end {
        at - old.end + end
    } else {
        at.min(end)
    }
}

/// Tabs or spaces, and how many, as the file already does it.
pub fn indentation(text: &str, language: &str) -> TabSize {
    let mut tabs = 0_usize;
    let mut widths = [0_usize; 9];
    let mut previous = 0_usize;
    for line in text.lines().take(2_000) {
        if line.starts_with('\t') {
            tabs += 1;
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        let spaces = line.len() - line.trim_start_matches(' ').len();
        // How far a line goes in from the one above it is the size of a step.
        let step = spaces.saturating_sub(previous);
        if (2..=8).contains(&step) {
            widths[step] += 1;
        }
        previous = spaces;
    }
    let steps: usize = widths.iter().sum();
    let usual = match language {
        "go" | "make" => return tab(4, tabs >= steps),
        "typescript" | "tsx" | "javascript" | "json" | "html" | "css" | "yaml" | "markdown" => 2,
        _ => 4,
    };
    if tabs > steps {
        return tab(4, true);
    }
    // Only sizes people use: an odd step is an aligned argument list.
    let best = [4, 2, 8, 3]
        .into_iter()
        .filter(|w| widths[*w] > 0)
        .max_by_key(|w| widths[*w]);
    tab(best.unwrap_or(usual), false)
}

fn tab(tab_size: usize, hard_tabs: bool) -> TabSize {
    TabSize {
        tab_size,
        hard_tabs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, language: &str) -> (usize, bool) {
        let tabs = indentation(text, language);
        (tabs.tab_size, tabs.hard_tabs)
    }

    #[test]
    fn places_move_with_the_text_around_them() {
        // "abXYZcd" to "abQcd".
        let place = |at| moved(at, &(2..5), 3);
        assert_eq!([0, 2, 3, 4, 5, 7].map(place), [0, 2, 3, 3, 3, 5]);
    }

    #[test]
    fn a_line_is_cut_with_its_end() {
        let text = Rope::from("one\ntwo\nthree");
        assert_eq!(whole_lines(&text, 5..5), 4..8);
        assert_eq!(whole_lines(&text, 1..5), 0..8);
        assert_eq!(whole_lines(&text, 9..9), 7..13);
        assert_eq!(whole_lines(&Rope::from("only"), 2..2), 0..4);
    }

    #[test]
    fn follows_the_file() {
        assert_eq!(found("a:\n  b:\n    c\n", "python"), (2, false));
        assert_eq!(
            found("fn a() {\n    b(\n        c);\n}\n", "tsx"),
            (4, false)
        );
        assert_eq!(found("if x {\n\ty\n\t\tz\n}\n", "rust"), (4, true));
    }

    #[test]
    fn falls_back_to_what_the_language_uses() {
        assert_eq!(found("", "rust"), (4, false));
        assert_eq!(found("", "css"), (2, false));
        assert_eq!(found("", "go"), (4, true));
        assert_eq!(found("no indents\nhere\n", "typescript"), (2, false));
    }
}
