//! What was said and done, one row for each: messages, commands, edits.
//!
//! A chat and an agent's log both end up here. Everything in it was written by
//! a model or a program, so it's only ever shown: images don't load, and links
//! open when they're clicked and not before.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::{TextView, TextViewMotion, TextViewState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_agentnet::{Change, Entry, EntryKind, ToolOutput, ToolStatus};

use crate::emojis::Sieve;

/// Lines longer than this are hard to read.
const WIDTH: Pixels = px(780.);
pub const FADE: Duration = Duration::from_millis(120);

/// Markdown, taken apart only once it's on screen: a long chat would take
/// seconds to open otherwise.
#[derive(Default)]
pub struct Markdown {
    /// As it was written. What's shown is without emojis.
    source: String,
    sieve: Sieve,
    view: Option<Entity<TextViewState>>,
}

impl Markdown {
    fn new(source: String) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    fn add(&mut self, more: &str, cx: &mut App) {
        self.source.push_str(more);
        if let Some(view) = &self.view {
            let more = self.sieve.sift(more);
            view.update(cx, |view, cx| view.push_str(&more, cx));
        }
    }

    fn set(&mut self, source: String, cx: &mut App) {
        if self.source == source {
            return;
        }
        if let Some(view) = &self.view {
            self.sieve = Sieve::default();
            let text = self.sieve.sift(&source);
            view.update(cx, |view, cx| view.set_text(&text, cx));
        }
        self.source = source;
    }

    fn view(&mut self, cx: &mut App) -> &Entity<TextViewState> {
        self.view.get_or_insert_with(|| {
            self.sieve = Sieve::default();
            let text = self.sieve.sift(&self.source);
            cx.new(|cx| {
                TextViewState::markdown(&text, cx)
                    .motion(TextViewMotion::default().with_stream_fade(FADE))
            })
        })
    }
}

pub struct Tool {
    pub name: SharedString,
    pub summary: SharedString,
    pub detail: SharedString,
    pub status: ToolStatus,
    pub output: ToolOutput,
    /// The file it's about, when it's one.
    pub file: Option<PathBuf>,
}

/// How much a reply changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Count {
    pub files: usize,
    pub added: usize,
    pub removed: usize,
}

pub enum Row {
    /// What the person wrote, and the names of what they sent along.
    Sent {
        text: SharedString,
        attached: Vec<SharedString>,
    },
    Text(Markdown),
    Thinking(Markdown),
    Tool(Tool),
    /// The files that one reply changed.
    Changes {
        reply: u64,
        count: Count,
    },
    /// Something likhai says about the conversation.
    Note {
        text: SharedString,
        bad: bool,
    },
}

pub enum TranscriptEvent {
    OpenFile {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
    /// What a reply changed, to look through.
    ShowChanges(u64),
}

pub struct Transcript {
    root: PathBuf,
    rows: Vec<Row>,
    /// The ones that show everything.
    open: Vec<bool>,
    /// Rows by what the other side calls them, to change them later.
    tools: HashMap<String, usize>,
    entries: HashMap<u64, usize>,
    /// The last row is still being written.
    streaming: bool,
    scroller: Entity<MessageScrollerState>,
}

impl EventEmitter<TranscriptEvent> for Transcript {}

/// Text that others wrote.
pub fn markdown(
    view: &Entity<TextViewState>,
    on_link: impl Fn(&str, &mut App) + Send + Sync + 'static,
) -> TextView {
    guarded(TextView::new(view), on_link)
}

/// Makes a view safe for text that others wrote. It loads no pictures, because
/// an address could carry off what it was told, and a click on a link asks
/// `on_link` first. The kit's own popup for hovers can't be told this, but
/// likhai gives GPUI no HTTP client, so nothing there loads either.
pub fn guarded(
    view: TextView,
    on_link: impl Fn(&str, &mut App) + Send + Sync + 'static,
) -> TextView {
    view.image_source(|_| ImageSource::Resource(Resource::Embedded("".into())))
        .on_link_click(move |url, _, _, cx| on_link(url, cx))
        .code_block_actions(|block, _, _| {
            Clipboard::new("copy").tooltip("Copy").value(block.code())
        })
}

/// Opens web pages, and nothing else that an address could start.
pub fn open_web(url: &str, cx: &mut App) {
    if url.starts_with("https://") || url.starts_with("http://") {
        cx.open_url(url);
    }
}

impl Transcript {
    pub fn new(root: &Path, cx: &mut Context<Self>) -> Self {
        Self {
            root: root.to_owned(),
            rows: Vec::new(),
            open: Vec::new(),
            tools: HashMap::new(),
            entries: HashMap::new(),
            streaming: false,
            scroller: cx.new(|cx| MessageScrollerState::new(0, cx)),
        }
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.rows.clear();
        self.open.clear();
        self.tools.clear();
        self.entries.clear();
        self.streaming = false;
        self.scroller.update(cx, |list, cx| list.reset(0, cx));
        cx.notify();
    }

    fn push(&mut self, row: Row, cx: &mut Context<Self>) -> usize {
        self.streaming = false;
        self.rows.push(row);
        self.open.push(false);
        self.scroller.update(cx, |list, cx| list.append(1, cx));
        cx.notify();
        self.rows.len() - 1
    }

    /// Shows the end again after a row there changed, and measures the row.
    fn changed(&self, index: usize, cx: &mut Context<Self>) {
        self.scroller.update(cx, |list, cx| {
            list.remeasure_items(index..index + 1, cx);
        });
        cx.notify();
    }

    pub fn sent(
        &mut self,
        text: impl Into<SharedString>,
        attached: Vec<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        self.push(Row::Sent { text, attached }, cx);
        self.show_end(cx);
    }

    pub fn show_end(&self, cx: &mut Context<Self>) {
        self.scroller.update(cx, |list, cx| list.scroll_to_end(cx));
    }

    pub fn note(&mut self, text: impl Into<SharedString>, bad: bool, cx: &mut Context<Self>) {
        let text = text.into();
        self.push(Row::Note { text, bad }, cx);
    }

    /// How much a reply changed, said once and again after some of it was
    /// undone.
    pub fn changes(&mut self, reply: u64, count: Count, cx: &mut Context<Self>) {
        let is_it = |row: &Row| matches!(row, Row::Changes { reply: there, .. } if *there == reply);
        if let Some(index) = self.rows.iter().rposition(is_it) {
            self.rows[index] = Row::Changes { reply, count };
            cx.notify();
        } else if count.files > 0 {
            self.push(Row::Changes { reply, count }, cx);
        }
    }

    /// More of the text that is being written.
    pub fn stream(&mut self, more: &str, cx: &mut Context<Self>) {
        if self.streaming
            && let Some(Row::Text(text)) = self.rows.last_mut()
        {
            text.add(more, cx);
            cx.notify();
            return;
        }
        // An empty row would jump around before its first word is there.
        if !more.trim().is_empty() {
            self.push(Row::Text(Markdown::new(more.trim_start().to_owned())), cx);
            self.streaming = true;
        }
    }

    /// A whole piece of text. Takes the place of what was streamed of it.
    pub fn say(&mut self, text: String, cx: &mut Context<Self>) {
        if self.streaming
            && let Some(Row::Text(streamed)) = self.rows.last_mut()
        {
            streamed.set(text, cx);
            self.streaming = false;
            cx.notify();
        } else if !text.trim().is_empty() {
            self.push(Row::Text(Markdown::new(text)), cx);
        }
    }

    pub fn think(&mut self, text: String, cx: &mut Context<Self>) {
        if text.trim().is_empty() {
            return;
        }
        if let Some(Row::Thinking(thinking)) = self.rows.last_mut() {
            thinking.add(&text, cx);
            cx.notify();
        } else {
            self.push(Row::Thinking(Markdown::new(text)), cx);
        }
    }

    pub fn tool(&mut self, id: String, tool: Tool, cx: &mut Context<Self>) {
        let index = self.push(Row::Tool(tool), cx);
        self.tools.insert(id, index);
    }

    pub fn tool_ended(
        &mut self,
        id: &str,
        failed: bool,
        output: ToolOutput,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tools.get(id).copied() else {
            return;
        };
        if let Some(Row::Tool(tool)) = self.rows.get_mut(index) {
            tool.status = if failed {
                ToolStatus::Failed
            } else {
                ToolStatus::Done
            };
            tool.output = output;
            self.changed(index, cx);
        }
    }

    /// Whatever still runs has ended with the turn.
    pub fn settle(&mut self, cx: &mut Context<Self>) {
        self.streaming = false;
        for row in &mut self.rows {
            if let Row::Tool(tool) = row
                && tool.status == ToolStatus::Running
            {
                tool.status = ToolStatus::Failed;
            }
        }
        cx.notify();
    }

    /// Takes in what an agent's log says is new.
    pub fn apply(&mut self, changes: Vec<Change>, cx: &mut Context<Self>) {
        let mut added = 0;
        for change in changes {
            match change {
                Change::Added(Entry { id, kind }) => {
                    let Some(row) = self.row_for(kind) else {
                        continue;
                    };
                    self.entries.insert(id, self.rows.len());
                    self.rows.push(row);
                    self.open.push(false);
                    added += 1;
                }
                Change::Updated(Entry { id, kind }) => {
                    let Some(index) = self.entries.get(&id).copied() else {
                        continue;
                    };
                    match (&mut self.rows[index], kind) {
                        (Row::Text(old), EntryKind::Text(new))
                        | (Row::Thinking(old), EntryKind::Thinking(new)) => old.set(new, cx),
                        (_, kind) => {
                            if let Some(row) = self.row_for(kind) {
                                self.rows[index] = row;
                            }
                        }
                    }
                    if index + added < self.rows.len() {
                        self.changed(index, cx);
                    }
                }
            }
        }
        if added > 0 {
            self.scroller.update(cx, |list, cx| list.append(added, cx));
            cx.notify();
        }
    }

    fn row_for(&self, kind: EntryKind) -> Option<Row> {
        Some(match kind {
            EntryKind::Text(text) => Row::Text(Markdown::new(text)),
            EntryKind::Thinking(text) => Row::Thinking(Markdown::new(text)),
            EntryKind::Tool {
                name,
                summary,
                detail,
                status,
                output,
            } => Row::Tool(Tool {
                name: tool_name(&name),
                // Its paths are inside the agent's own copy of the project.
                file: None,
                summary: summary.into(),
                detail: detail.into(),
                status,
                output,
            }),
            EntryKind::Note(text) => Row::Note {
                text: text.into(),
                bad: false,
            },
            EntryKind::Finished { ok: true, text } if text.is_empty() => Row::Note {
                text: "Finished".into(),
                bad: false,
            },
            EntryKind::Finished { ok: true, text } => Row::Text(Markdown::new(text)),
            EntryKind::Finished { ok: false, text } => Row::Note {
                text: format!("Stopped: {text}").into(),
                bad: true,
            },
            // Shown with the agent, where it's always in sight.
            EntryKind::Limit { .. } => return None,
        })
    }

    fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(open) = self.open.get_mut(index) {
            *open = !*open;
            self.changed(index, cx);
        }
    }

    /// A path as people write it, from the project's folder on.
    fn short(&self, text: &SharedString) -> SharedString {
        let root = self.root.to_string_lossy();
        match text.strip_prefix(root.as_ref()) {
            Some(rest) if rest.starts_with('/') => rest[1..].to_owned().into(),
            _ => text.clone(),
        }
    }

    fn follow(&self, url: &str, cx: &mut Context<Self>) {
        if url.starts_with("https://") || url.starts_with("http://") {
            open_web(url, cx);
            return;
        }
        let (path, line, column) = split_place(url.strip_prefix("file://").unwrap_or(url));
        let path = self.root.join(path);
        // Other kinds of links could start any program on this Mac.
        if path.is_file() {
            cx.emit(TranscriptEvent::OpenFile { path, line, column });
        }
    }

    fn draw_markdown(
        &self,
        view: &Entity<TextViewState>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        markdown(view, move |url, cx| {
            _ = this.update(cx, |this, cx| this.follow(url, cx));
        })
    }

    fn draw_tool(&self, index: usize, tool: &Tool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border, radius) = (theme.muted_foreground, theme.border, theme.radius);
        let mono = theme.mono_font_family.clone();
        let hover = theme.list_hover;
        let dot = match tool.status {
            ToolStatus::Running => theme.link,
            ToolStatus::Done => theme.muted_foreground.opacity(0.5),
            ToolStatus::Failed => theme.danger,
        };
        let open = self.open[index];
        let line = h_flex()
            .id(("tool", index))
            .group("tool")
            .h(px(24.))
            .px_1()
            .gap_2()
            .rounded(radius)
            .text_sm()
            .cursor_pointer()
            .hover(move |line| line.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(index, cx)))
            .child(div().size(px(6.)).flex_none().rounded_full().bg(dot))
            .child(div().flex_none().child(tool.name.clone()))
            .child({
                let summary = div()
                    .id("summary")
                    .min_w_0()
                    .truncate()
                    .font_family(mono.clone())
                    .text_xs()
                    .text_color(muted)
                    .child(self.short(&tool.summary));
                match tool.file.clone() {
                    Some(path) => summary.hover(|text| text.underline()).on_click(cx.listener(
                        move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(TranscriptEvent::OpenFile {
                                path: path.clone(),
                                line: None,
                                column: None,
                            });
                        },
                    )),
                    None => summary,
                }
            })
            .child(div().flex_1())
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .xsmall()
                .text_color(muted),
            );
        if !open {
            return line.into_any_element();
        }
        let block = |id: &'static str, text: SharedString| {
            div()
                .id(id)
                .max_h(px(320.))
                .overflow_y_scrollbar()
                .child(div().px_2().py_1p5().child(text))
        };
        let output: SharedString = match (&tool.output.text, tool.output.cut) {
            (text, true) => format!("[the start is left out]\n{text}").into(),
            (text, false) => text.trim_end().to_owned().into(),
        };
        let everything = format!("{}\n\n{output}", tool.detail);
        v_flex()
            .child(line)
            .child(
                v_flex()
                    .relative()
                    .mt_1()
                    .mb_2()
                    .ml(px(18.))
                    .border_1()
                    .border_color(border)
                    .rounded(radius)
                    .font_family(mono)
                    .text_xs()
                    .child(block("detail", tool.detail.clone()))
                    .when(!output.is_empty(), |all| {
                        all.child(
                            div()
                                .border_t_1()
                                .border_color(border)
                                .text_color(muted)
                                .child(block("output", output)),
                        )
                    })
                    .child(
                        div().absolute().top_1().right_1().child(
                            Clipboard::new(("copy tool", index))
                                .tooltip("Copy")
                                .value(everything),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn draw_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let view = match self.rows.get_mut(index) {
            Some(Row::Text(text)) => Some(text.view(cx).clone()),
            Some(Row::Thinking(text)) if self.open[index] => Some(text.view(cx).clone()),
            Some(_) => None,
            None => return div().into_any_element(),
        };
        let theme = cx.theme();
        let (muted, radius) = (theme.muted_foreground, theme.radius);
        let row = match &self.rows[index] {
            Row::Sent { text, attached } => v_flex()
                .px_3()
                .py_2()
                .gap_1p5()
                .rounded(radius)
                .bg(theme.secondary)
                .when(!text.is_empty(), |message| message.child(text.clone()))
                .when(!attached.is_empty(), |message| {
                    message.child(h_flex().flex_wrap().gap_1p5().children(attached.iter().map(
                        |name| {
                            div()
                                .px_1p5()
                                .rounded(radius)
                                .border_1()
                                .border_color(theme.border)
                                .text_xs()
                                .text_color(muted)
                                .child(name.clone())
                        },
                    )))
                })
                .into_any_element(),
            Row::Text(_) => div()
                .children(view.map(|view| self.draw_markdown(&view, cx)))
                .into_any_element(),
            Row::Thinking(_) => {
                let open = self.open[index];
                v_flex()
                    .text_color(muted)
                    .child(
                        div()
                            .id(("thinking", index))
                            .text_sm()
                            .cursor_pointer()
                            .hover(|line| line.underline())
                            .child(if open { "Hide thinking" } else { "Thinking" })
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle(index, cx))),
                    )
                    .children(
                        view.map(|view| {
                            div().pt_1().text_sm().child(self.draw_markdown(&view, cx))
                        }),
                    )
                    .into_any_element()
            }
            Row::Tool(tool) => self.draw_tool(index, tool, cx),
            Row::Changes { reply, count } => {
                let reply = *reply;
                let hover = theme.list_hover;
                let files = match count.files {
                    0 => "Every change is undone".to_owned(),
                    1 => "1 file changed".to_owned(),
                    files => format!("{files} files changed"),
                };
                h_flex()
                    .id(("changes", index))
                    .h(px(32.))
                    .px_3()
                    .gap_3()
                    .rounded(radius)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .cursor_pointer()
                    .hover(move |line| line.bg(hover))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(TranscriptEvent::ShowChanges(reply));
                    }))
                    .child(files)
                    .when(count.added > 0, |line| {
                        let added = format!("+{}", count.added);
                        line.child(div().text_color(theme.success).child(added))
                    })
                    .when(count.removed > 0, |line| {
                        let removed = format!("-{}", count.removed);
                        line.child(div().text_color(theme.danger).child(removed))
                    })
                    .child(div().flex_1())
                    .child(div().text_color(muted).child("Review"))
                    .into_any_element()
            }
            Row::Note { text, bad } => div()
                .text_sm()
                .text_color(if *bad { theme.danger } else { muted })
                .child(text.clone())
                .into_any_element(),
        };
        let tight = |row: Option<&Row>| matches!(row, Some(Row::Tool(_)));
        let above = index.checked_sub(1).and_then(|above| self.rows.get(above));
        let gap = match above {
            None => px(20.),
            Some(_) if tight(above) && tight(self.rows.get(index)) => px(1.),
            Some(_) => px(16.),
        };
        div()
            .w_full()
            .flex()
            .justify_center()
            .pt(gap)
            .px_5()
            .when(index + 1 == self.rows.len(), |row| row.pb_5())
            .child(
                div()
                    .w_full()
                    .max_w(WIDTH)
                    .min_w_0()
                    .text_size(px(14.))
                    .line_height(relative(1.6))
                    .child(row),
            )
            .into_any_element()
    }
}

impl Render for Transcript {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let mut none = StyleRefinement::default();
        none.padding.left = Some(px(0.).into());
        none.padding.right = Some(px(0.).into());
        none.padding.top = Some(px(0.).into());
        none.padding.bottom = Some(px(0.).into());
        MessageScroller::new("transcript", self.scroller.clone(), move |index, _, cx| {
            this.update(cx, |this, cx| this.draw_row(index, cx))
                .unwrap_or_else(|_| div().into_any_element())
        })
        .with_row_style(none.clone())
        .with_list_style(none)
        .size_full()
    }
}

/// Tools from outside have long names, `mcp__agentNet__task_create`.
pub fn tool_name(name: &str) -> SharedString {
    match name.strip_prefix("mcp__").and_then(|n| n.split_once("__")) {
        Some((server, tool)) => format!("{server}: {}", tool.replace('_', " ")).into(),
        None => name.to_owned().into(),
    }
}

/// Takes `:line` and `:line:column` off the end of a path. GitHub's `#L12`
/// means the same.
fn split_place(text: &str) -> (&str, Option<u32>, Option<u32>) {
    let number = |text: &str| text.parse().ok().filter(|number| *number > 0);
    if let Some((path, line)) = text.rsplit_once("#L") {
        return (path, number(line), None);
    }
    let Some((rest, last)) = text.rsplit_once(':') else {
        return (text, None, None);
    };
    let Some(last) = number(last) else {
        return (text, None, None);
    };
    match rest.rsplit_once(':') {
        Some((path, line)) if number(line).is_some() => (path, number(line), Some(last)),
        _ => (rest, Some(last), None),
    }
}

#[cfg(test)]
mod tests {
    use super::{split_place, tool_name};

    #[test]
    fn places_in_links() {
        for (link, expected) in [
            ("src/a.rs", ("src/a.rs", None, None)),
            ("src/a.rs:12", ("src/a.rs", Some(12), None)),
            ("src/a.rs:12:3", ("src/a.rs", Some(12), Some(3))),
            ("src/a.rs#L12", ("src/a.rs", Some(12), None)),
            ("a:b", ("a:b", None, None)),
            ("a:0", ("a:0", None, None)),
        ] {
            assert_eq!(split_place(link), expected, "{link}");
        }
    }

    #[test]
    fn names_of_tools() {
        assert_eq!(tool_name("Bash"), "Bash");
        assert_eq!(
            tool_name("mcp__agentNet__task_create"),
            "agentNet: task create"
        );
    }
}
