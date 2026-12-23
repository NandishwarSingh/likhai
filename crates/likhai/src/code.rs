//! The code editor, set up the way the app uses it.

use gpui_kit::component::input::{EditorState, TabSize};
use gpui_kit::{Context, SharedString, Window};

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
