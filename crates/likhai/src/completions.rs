//! The list of completions at the cursor.

use std::collections::HashSet;
use std::ops::Range;

use gpui_kit::component::input::Rope;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::*;
use likhai_lsp::completion::{Found, Item, List, matching};
use likhai_lsp::edits::Encoding;
use likhai_lsp::show;
use lsp_types::CompletionItemKind;

use crate::transcript::{guarded, open_web};

const ROW: Pixels = px(23.);
const ROWS: usize = 10;
/// How far a page key goes.
pub const PAGE: isize = 9;
/// More than anyone looks through. Another letter finds the rest.
const MOST: usize = 200;
const SMALLEST: f32 = 200.;
const LARGEST: f32 = 460.;
const KIND: f32 = 38.;
/// How far into a row its name starts: the border, the space at the edge, what
/// kind of thing it is, and a gap.
pub const NAME: f32 = 1. + 8. + KIND + 8.;

/// Tells which text and place a list was made for.
#[derive(Clone)]
pub struct Asked {
    pub text: Rope,
    pub cursor: usize,
    /// Where the word at the cursor begins.
    pub word: usize,
    pub encoding: Encoding,
    /// The person asked for the list, or typed something like a dot.
    pub wanted: bool,
}

pub struct Menu {
    pub list: List,
    pub asked: Asked,
    /// Where what they replace starts. That can be before the word.
    pub start: usize,
    /// How many letters were typed since `start`.
    typed: usize,
    found: Vec<Found>,
    selected: usize,
    /// The arrow keys were used, so Enter takes the item.
    pub moved: bool,
    /// Items the server has told all about.
    known: HashSet<usize>,
    scroll: UniformListScrollHandle,
}

impl Menu {
    /// Nothing when no item fits what's typed.
    pub fn new(list: List, asked: Asked, start: usize, typed: &str) -> Option<Self> {
        let mut menu = Self {
            list,
            asked,
            start,
            typed: 0,
            found: Vec::new(),
            selected: 0,
            moved: false,
            known: HashSet::new(),
            scroll: UniformListScrollHandle::new(),
        };
        menu.narrow(typed).then_some(menu)
    }

    /// Keeps what fits the typed text. Gives false when that is nothing, or
    /// when it's all there already.
    pub fn narrow(&mut self, typed: &str) -> bool {
        let before = self.moved.then(|| self.index()).flatten();
        self.typed = typed.chars().count();
        self.found = matching(&self.list.items, typed, MOST);
        let same = before.and_then(|index| self.found.iter().position(|it| it.index == index));
        self.moved = same.is_some();
        self.selected = same.unwrap_or(0);
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        match &self.found[..] {
            [] => false,
            [only] if !self.asked.wanted => {
                let item = &self.list.items[only.index];
                let inserts = item.insert_text.as_ref().unwrap_or(&item.label);
                item.label != typed || inserts != typed
            }
            _ => true,
        }
    }

    pub fn step(&mut self, rows: isize) {
        let last = self.found.len().saturating_sub(1);
        self.selected = match rows {
            // One step past an end goes around, a page stops there.
            -1 if self.selected == 0 => last,
            1 if self.selected == last => 0,
            _ => self.selected.saturating_add_signed(rows).min(last),
        };
        self.moved = true;
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
    }

    pub fn select(&mut self, row: usize) {
        self.selected = row.min(self.found.len().saturating_sub(1));
    }

    /// Which item of the list is chosen.
    pub fn index(&self) -> Option<usize> {
        self.found.get(self.selected).map(|found| found.index)
    }

    pub fn item(&self) -> Option<&Item> {
        self.index().and_then(|index| self.list.items.get(index))
    }

    pub fn is_known(&self) -> bool {
        self.index().is_none_or(|index| self.known.contains(&index))
    }

    /// The server's full answer about an item.
    pub fn learn(&mut self, index: usize, full: Item) {
        if let Some(item) = self.list.items.get_mut(index) {
            item.documentation = full.documentation.or(item.documentation.take());
            item.detail = full.detail.or(item.detail.take());
            item.additional_text_edits = full
                .additional_text_edits
                .or(item.additional_text_edits.take());
            self.known.insert(index);
        }
    }

    pub fn labels(&self) -> Vec<&str> {
        let items = self.found.iter().map(|it| &self.list.items[it.index]);
        items.map(|item| item.label.as_str()).collect()
    }

    pub fn typed(&self) -> usize {
        self.typed
    }

    /// Wide enough for the longest row, within reason.
    fn width(&self, letter: Pixels) -> Pixels {
        let longest = self.found.iter().map(|found| {
            let item = &self.list.items[found.index];
            let texts = [Some(item.label.as_str()), after(item), right(item)];
            let texts = texts.into_iter().flatten();
            texts.map(|text| text.chars().count() + 2).sum::<usize>()
        });
        let letters = longest.max().unwrap_or(0) as f32;
        (letter * letters + px(NAME)).clamp(px(SMALLEST), px(LARGEST))
    }

    pub fn draw<V: 'static>(
        &self,
        letter: Pixels,
        pick: impl Fn(&mut V, usize, &mut Window, &mut Context<V>) + Clone + 'static,
        menu: impl Fn(&V) -> Option<&Menu> + 'static,
        cx: &mut Context<V>,
    ) -> AnyElement {
        let theme = cx.theme();
        let rows = self.found.len();
        div()
            .id("completions")
            .debug_selector(|| "completions".into())
            .occlude()
            .w(self.width(letter))
            .h(ROW * rows.min(ROWS) as f32 + px(8.))
            .py_1()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .shadow_md()
            .child(
                uniform_list(
                    "items",
                    rows,
                    cx.processor(move |view, range: Range<usize>, _, cx| {
                        let draw = |row| {
                            let pick = pick.clone();
                            menu(view).map(|menu| {
                                menu.draw_row(row, cx).on_click(cx.listener(
                                    move |view, _, window, cx| pick(view, row, window, cx),
                                ))
                            })
                        };
                        range.filter_map(draw).collect()
                    }),
                )
                .size_full()
                .track_scroll(&self.scroll),
            )
            .vertical_scrollbar(&self.scroll)
            .into_any_element()
    }

    fn draw_row(&self, row: usize, cx: &App) -> Stateful<Div> {
        let theme = cx.theme();
        let found = &self.found[row];
        let item = &self.list.items[found.index];
        let matched = HighlightStyle {
            color: Some(theme.link),
            ..HighlightStyle::default()
        };
        let marked = found.positions.iter().filter_map(|&at| {
            let letter = item.label.get(at..)?.chars().next()?;
            Some((at..at + letter.len_utf8(), matched))
        });
        let label = StyledText::new(item.label.clone()).with_highlights(marked);
        let old = item.deprecated == Some(true)
            || item.tags.iter().flatten().any(|tag| {
                // The only tag there is.
                *tag == lsp_types::CompletionItemTag::DEPRECATED
            });
        let hover = theme.list_hover;
        let line = h_flex()
            .id(("completion", row))
            .w_full()
            .h(ROW)
            .px_2()
            .gap_2()
            .font_family(theme.mono_font_family.clone())
            .text_size(px(12.))
            .child(
                div()
                    .w(px(KIND))
                    .whitespace_nowrap()
                    .flex_none()
                    .text_size(px(10.))
                    .text_color(theme.muted_foreground)
                    .child(item.kind.map_or("", kind)),
            );
        let line = if row == self.selected {
            line.bg(theme.list_active)
        } else {
            line.hover(move |style| style.bg(hover))
        };
        let label = div()
            .flex_none()
            .max_w_full()
            .whitespace_nowrap()
            .child(label);
        line.child(if old { label.line_through() } else { label })
            .children(after(item).map(|text| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(text.to_owned())
            }))
            .child(div().flex_1())
            .children(right(item).map(|text| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(text.to_owned())
            }))
    }

    /// What the server says about the chosen item.
    pub fn draw_about(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let item = self.item()?;
        let text = item.documentation.as_ref().map(show::documentation);
        let text = text.filter(|text| !text.trim().is_empty())?;
        let theme = cx.theme();
        Some(
            v_flex()
                .id(("about", self.index()?))
                .debug_selector(|| "about".into())
                .occlude()
                .w(px(340.))
                .max_h(ROW * ROWS as f32 + px(8.))
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .text_sm()
                .bg(theme.popover)
                .border_1()
                .border_color(theme.border)
                .rounded(theme.radius)
                .shadow_md()
                .child(guarded(TextView::markdown("documentation", text), open_web)),
        )
    }
}

/// What belongs right after the name, like the arguments.
fn after(item: &Item) -> Option<&str> {
    let details = item.label_details.as_ref()?;
    one_line(details.detail.as_deref()?)
}

/// The type of it, or where it comes from.
fn right(item: &Item) -> Option<&str> {
    let from = item.label_details.as_ref();
    let from = from.and_then(|details| details.description.as_deref());
    one_line(from.or(item.detail.as_deref())?)
}

fn one_line(text: &str) -> Option<&str> {
    text.lines().next().filter(|line| !line.trim().is_empty())
}

fn kind(kind: CompletionItemKind) -> &'static str {
    match kind {
        CompletionItemKind::METHOD | CompletionItemKind::FUNCTION => "fn",
        CompletionItemKind::CONSTRUCTOR => "new",
        CompletionItemKind::FIELD => "field",
        CompletionItemKind::VARIABLE => "var",
        CompletionItemKind::CLASS => "class",
        CompletionItemKind::INTERFACE => "iface",
        CompletionItemKind::MODULE => "mod",
        CompletionItemKind::PROPERTY => "prop",
        CompletionItemKind::UNIT => "unit",
        CompletionItemKind::VALUE => "value",
        CompletionItemKind::ENUM => "enum",
        CompletionItemKind::KEYWORD => "key",
        CompletionItemKind::SNIPPET => "snip",
        CompletionItemKind::COLOR => "color",
        CompletionItemKind::FILE => "file",
        CompletionItemKind::REFERENCE => "ref",
        CompletionItemKind::FOLDER => "dir",
        CompletionItemKind::ENUM_MEMBER => "member",
        CompletionItemKind::CONSTANT => "const",
        CompletionItemKind::STRUCT => "struct",
        CompletionItemKind::EVENT => "event",
        CompletionItemKind::OPERATOR => "op",
        CompletionItemKind::TYPE_PARAMETER => "type",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::{Asked, Encoding, Item, List, Menu, Rope};

    fn menu(labels: &[&str], typed: &str, wanted: bool) -> Option<Menu> {
        let items = labels.iter().map(|label| Item {
            label: (*label).to_owned(),
            ..Item::default()
        });
        let list = List {
            items: items.collect(),
            incomplete: false,
        };
        let asked = Asked {
            text: Rope::from(typed),
            cursor: typed.len(),
            word: 0,
            encoding: Encoding::Utf8,
            wanted,
        };
        Menu::new(list, asked, 0, typed)
    }

    #[test]
    fn a_word_that_is_complete_needs_no_list() {
        assert!(menu(&["print"], "pri", false).is_some());
        assert!(menu(&["print"], "print", false).is_none());
        assert!(menu(&["print", "println"], "print", false).is_some());
        assert!(menu(&["print"], "print", true).is_some());
        assert!(menu(&["print"], "x", true).is_none());
    }

    #[test]
    fn the_chosen_one_stays_while_it_still_fits() {
        let mut menu = menu(&["load", "lock", "loop"], "lo", false).unwrap();
        assert_eq!(menu.labels(), ["load", "lock", "loop"]);
        menu.step(-1);
        assert_eq!(menu.item().unwrap().label, "loop");
        menu.step(1);
        menu.step(1);
        assert_eq!(menu.item().unwrap().label, "lock");
        assert!(menu.narrow("loc"));
        assert_eq!(
            (menu.item().unwrap().label.as_str(), menu.moved),
            ("lock", true)
        );
        assert!(menu.narrow("lo"));
        assert!(menu.narrow("loa"));
        assert_eq!(
            (menu.item().unwrap().label.as_str(), menu.moved),
            ("load", false)
        );
        assert!(!menu.narrow("lox"));
    }
}
