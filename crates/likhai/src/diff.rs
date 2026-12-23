//! Draws changes to files, for what a chat did and for what an agent sent
//! back. Long ones are drawn in parts, so only what's on screen costs time.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::clean;

/// How many lines are one part.
const PART: usize = 40;
const NUMBER: Pixels = px(44.);
/// Longer lines are cut on screen: nobody reads a minified file here.
const MAX_LINE: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Same,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub kind: LineKind,
    pub text: SharedString,
    /// Numbers from 1, on the sides where it is.
    pub old: Option<usize>,
    pub new: Option<usize>,
}

impl Line {
    pub fn new(kind: LineKind, text: &str, old: Option<usize>, new: Option<usize>) -> Self {
        let mut end = text.len().min(MAX_LINE);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let cut = if end < text.len() { " …" } else { "" };
        // Tabs have no width of their own in a text that isn't in an editor.
        let text = clean(&text[..end]).replace('\t', "    ");
        Self {
            kind,
            text: format!("{text}{cut}").into(),
            old,
            new,
        }
    }
}

/// Lines that belong together, with a few around them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    /// What undoes it, when that's possible.
    pub id: Option<u64>,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub path: PathBuf,
    /// Where it was, when it moved.
    pub from: Option<PathBuf>,
    /// What happened to it, when it's more than a change.
    pub what: &'static str,
    pub added: usize,
    pub removed: usize,
    pub pieces: Vec<Piece>,
    pub can_undo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    File(usize),
    Lines {
        file: usize,
        piece: usize,
        lines: Range<usize>,
    },
}

/// What a click in the changes means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Open { path: PathBuf, line: Option<usize> },
    Fold(usize),
    UndoFile(PathBuf),
    UndoPiece(PathBuf, u64),
}

pub type OnAct = Rc<dyn Fn(Act, &mut Window, &mut App)>;

/// Files taken apart into parts for a list.
#[derive(Debug, Default)]
pub struct Diff {
    files: Vec<File>,
    folded: Vec<bool>,
    items: Vec<Item>,
}

impl Diff {
    pub fn new(files: Vec<File>) -> Self {
        let mut diff = Self {
            folded: vec![false; files.len()],
            files,
            items: Vec::new(),
        };
        diff.arrange();
        diff
    }

    fn arrange(&mut self) {
        self.items.clear();
        for (index, file) in self.files.iter().enumerate() {
            self.items.push(Item::File(index));
            if self.folded[index] {
                continue;
            }
            for (piece, lines) in file.pieces.iter().enumerate() {
                for start in (0..lines.lines.len()).step_by(PART) {
                    self.items.push(Item::Lines {
                        file: index,
                        piece,
                        lines: start..(start + PART).min(lines.lines.len()),
                    });
                }
            }
        }
    }

    pub fn fold(&mut self, file: usize) {
        if let Some(folded) = self.folded.get_mut(file) {
            *folded = !*folded;
            self.arrange();
        }
    }

    /// Keeps folded what was, after the changes were read again.
    pub fn replace(&mut self, files: Vec<File>) {
        let folded = files.iter().map(|file| {
            let before = self.files.iter().position(|old| old.path == file.path);
            before.is_some_and(|index| self.folded[index])
        });
        self.folded = folded.collect();
        self.files = files;
        self.arrange();
    }

    pub fn files(&self) -> &[File] {
        &self.files
    }

    /// How many parts there are to draw.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The part where a file starts.
    pub fn part_of(&self, path: &Path) -> Option<usize> {
        let is_it = |item: &Item| matches!(item, Item::File(i) if self.files[*i].path == path);
        self.items.iter().position(is_it)
    }

    /// The next file or piece that can be chosen.
    pub fn step(&self, from: usize, forward: bool) -> Option<usize> {
        let starts = |index: &usize| match &self.items[*index] {
            Item::File(_) => true,
            Item::Lines { lines, .. } => lines.start == 0,
        };
        if forward {
            (from + 1..self.items.len()).find(starts)
        } else {
            (0..from.min(self.items.len())).rev().find(starts)
        }
    }

    /// The file a part belongs to.
    pub fn file_at(&self, part: usize) -> Option<usize> {
        self.items.get(part).map(|item| match item {
            Item::File(file) | Item::Lines { file, .. } => *file,
        })
    }

    /// What it means to open a part, at the first line that's different.
    pub fn open_at(&self, part: usize) -> Option<Act> {
        let path = |file: &usize| self.files[*file].path.clone();
        Some(match self.items.get(part)? {
            Item::File(file) => Act::Open {
                path: path(file),
                line: None,
            },
            Item::Lines { file, piece, .. } => {
                let mut lines = self.files[*file].pieces[*piece].lines.iter();
                let first = lines.find(|line| line.kind != LineKind::Same);
                Act::Open {
                    path: path(file),
                    line: first.and_then(|line| line.new.or(line.old)),
                }
            }
        })
    }

    /// The first line that's different, in the new text where it's there.
    pub fn first_line(&self) -> Option<usize> {
        match self.open_at(1)? {
            Act::Open { line, .. } => line,
            _ => None,
        }
    }

    pub fn undo_at(&self, part: usize) -> Option<Act> {
        match self.items.get(part)? {
            Item::File(file) => {
                let file = &self.files[*file];
                file.can_undo.then(|| Act::UndoFile(file.path.clone()))
            }
            Item::Lines { file, piece, .. } => {
                let file = &self.files[*file];
                let id = file.pieces[*piece].id?;
                Some(Act::UndoPiece(file.path.clone(), id))
            }
        }
    }

    /// `17 files, +301 -12`.
    pub fn summary(&self) -> String {
        let count = self.files.len();
        let added: usize = self.files.iter().map(|file| file.added).sum();
        let removed: usize = self.files.iter().map(|file| file.removed).sum();
        let files = if count == 1 { "file" } else { "files" };
        format!("{count} {files}, +{added} -{removed}")
    }

    pub fn draw(&self, part: usize, chosen: bool, on_act: &OnAct, cx: &App) -> AnyElement {
        match self.items.get(part) {
            Some(Item::File(index)) => self.draw_file(*index, chosen, on_act, cx),
            Some(Item::Lines { file, piece, lines }) => {
                self.draw_lines(*file, *piece, lines.clone(), chosen, on_act, cx)
            }
            None => div().into_any_element(),
        }
    }

    fn draw_file(&self, index: usize, chosen: bool, on_act: &OnAct, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let file = &self.files[index];
        let act = |act: Act| {
            let on_act = on_act.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| on_act(act.clone(), window, cx)
        };
        let path = clean(&file.path.to_string_lossy());
        let from = file.from.as_ref().map(|from| from.to_string_lossy());
        h_flex()
            .w_full()
            .h(px(32.))
            .px_2()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .bg(if chosen {
                theme.list_active
            } else {
                theme.secondary
            })
            .text_sm()
            .child(
                Button::new(("fold", index))
                    .ghost()
                    .xsmall()
                    .icon(if self.folded[index] {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .accessibility_label("Fold this file")
                    .on_click(act(Act::Fold(index))),
            )
            .child(
                div()
                    .id(("open file", index))
                    .min_w_0()
                    .truncate()
                    .cursor_pointer()
                    .hover(|name| name.underline())
                    .on_click(act(Act::Open {
                        path: file.path.clone(),
                        line: None,
                    }))
                    .child(path),
            )
            .children(from.map(|from| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(muted)
                    .child(format!("was {}", clean(&from)))
            }))
            .when(!file.what.is_empty(), |line| {
                line.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(muted)
                        .child(file.what),
                )
            })
            .child(div().flex_1())
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .text_xs()
                    .when(file.added > 0, |line| {
                        let added = format!("+{}", file.added);
                        line.child(div().text_color(theme.success).child(added))
                    })
                    .when(file.removed > 0, |line| {
                        let removed = format!("-{}", file.removed);
                        line.child(div().text_color(theme.danger).child(removed))
                    }),
            )
            .when(file.can_undo, |line| {
                line.child(
                    Button::new(("undo file", index))
                        .xsmall()
                        .label("Undo file")
                        .on_click(act(Act::UndoFile(file.path.clone()))),
                )
            })
            .into_any_element()
    }

    fn draw_lines(
        &self,
        file: usize,
        piece: usize,
        lines: Range<usize>,
        chosen: bool,
        on_act: &OnAct,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, hover) = (theme.muted_foreground, theme.list_hover);
        let path = &self.files[file].path;
        let whole = &self.files[file].pieces[piece];
        let undo = whole.id.filter(|_| lines.start == 0);
        let first = lines.start;
        let number = |number: Option<usize>| {
            let number = number.map(|number| number.to_string());
            div()
                .w(NUMBER)
                .flex_none()
                .pr_2()
                .text_right()
                .text_color(muted.opacity(0.7))
                .child(number.unwrap_or_default())
        };
        v_flex()
            .id(ElementId::Name(format!("{file} {piece} {first}").into()))
            .group("piece")
            .relative()
            .w_full()
            .when(first == 0 && piece > 0, |part| {
                part.border_t_1().border_color(theme.border)
            })
            .when(chosen, |part| part.bg(theme.list_active))
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .line_height(px(18.))
            .children(whole.lines[lines].iter().enumerate().map(|(at, line)| {
                let color = match line.kind {
                    LineKind::Same => None,
                    LineKind::Added => Some(theme.success.opacity(0.13)),
                    LineKind::Removed => Some(theme.danger.opacity(0.13)),
                };
                let on_act = on_act.clone();
                let act = Act::Open {
                    path: path.clone(),
                    line: line.new.or(line.old),
                };
                h_flex()
                    .id(at)
                    .items_start()
                    .cursor_pointer()
                    .hover(move |line| line.bg(hover))
                    .when_some(color, Styled::bg)
                    .on_click(move |_, window, cx| on_act(act.clone(), window, cx))
                    .child(number(line.old))
                    .child(number(line.new))
                    .child(
                        div()
                            .w(px(14.))
                            .flex_none()
                            .text_color(muted)
                            .child(match line.kind {
                                LineKind::Same => "",
                                LineKind::Added => "+",
                                LineKind::Removed => "-",
                            }),
                    )
                    .child(div().flex_1().min_w_0().pr_2().child(line.text.clone()))
            }))
            .when_some(undo, |part, id| {
                let on_act = on_act.clone();
                let path = path.clone();
                part.child(
                    div()
                        .absolute()
                        .top_1()
                        .right_2()
                        .when(!chosen, |button| {
                            button
                                .invisible()
                                .group_hover("piece", |button| button.visible())
                        })
                        .child(Button::new("undo piece").xsmall().label("Undo").on_click(
                            move |_, window, cx| {
                                cx.stop_propagation();
                                on_act(Act::UndoPiece(path.clone(), id), window, cx);
                            },
                        )),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Diff, File, Line, LineKind, Piece};

    fn file(path: &str, lines: usize) -> File {
        let line = |n| Line::new(LineKind::Added, "x", None, Some(n));
        File {
            path: path.into(),
            from: None,
            what: "",
            added: lines,
            removed: 0,
            pieces: vec![Piece {
                id: Some(1),
                lines: (1..=lines).map(line).collect(),
            }],
            can_undo: true,
        }
    }

    #[test]
    fn long_files_come_in_parts_and_fold() {
        let mut diff = Diff::new(vec![file("a", 95), file("b", 1)]);
        assert_eq!(diff.len(), 1 + 3 + 1 + 1);
        assert_eq!(diff.part_of(Path::new("b")), Some(4));
        assert_eq!(diff.summary(), "2 files, +96 -0");
        // The keyboard goes from piece to piece, not through every part.
        assert_eq!(diff.step(0, true), Some(1));
        assert_eq!(diff.step(1, true), Some(4));
        assert_eq!(diff.step(4, false), Some(1));
        assert_eq!(diff.step(5, true), None);
        assert_eq!(
            diff.undo_at(1),
            Some(super::Act::UndoPiece(PathBuf::from("a"), 1))
        );
        diff.fold(0);
        assert_eq!(diff.len(), 3);
        // It stays folded when another file comes before it.
        diff.replace(vec![file("0", 1), file("a", 90), file("b", 1)]);
        assert_eq!(diff.part_of(Path::new("b")), Some(3));
    }

    #[test]
    fn endless_lines_are_cut() {
        let line = Line::new(LineKind::Same, &"é\t".repeat(3000), Some(1), Some(1));
        assert!(line.text.len() < 6000 && line.text.ends_with('…'));
    }
}
