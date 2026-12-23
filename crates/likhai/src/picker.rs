//! The box at the top: opens a file by name, goes to a line, or searches the
//! whole project.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use likhai_files::find::Index;
use likhai_files::search::{self, Query};
use likhai_lsp::show::{Problem, Severity};

const ROW: Pixels = px(26.);
const MOST_FILES: usize = 100;
/// More than anyone reads, and quick to show.
const MOST_HITS: usize = 2_000;
/// Waits for a pause in the typing before it searches every file.
const PAUSE: Duration = Duration::from_millis(80);

actions!(picker, [Close, NextResult, PreviousResult]);

pub fn bind(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("escape", Close, Some("Picker > Input")),
        KeyBinding::new("ctrl-g", NextResult, Some("Picker > Input")),
        KeyBinding::new("ctrl-d", PreviousResult, Some("Picker > Input")),
    ]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A file by name. `name:120` also goes to that line.
    File,
    Line,
    Project,
    /// The errors and warnings of the language servers.
    Problems,
}

pub enum PickerEvent {
    /// A path in the project, or none for the file in front.
    Go {
        path: Option<PathBuf>,
        line: Option<u32>,
        column: Option<u32>,
    },
    Closed,
}

#[derive(Debug, Clone)]
pub struct Found {
    path: PathBuf,
    title: SharedString,
    /// Letters of the title that matched, in bytes.
    bold: Vec<Range<usize>>,
    detail: SharedString,
    line: Option<u32>,
    column: Option<u32>,
    /// How bad it is, for a problem.
    severity: Option<Severity>,
}

pub struct Picker {
    mode: Mode,
    index: Arc<Mutex<Index>>,
    root: PathBuf,
    input: Entity<InputState>,
    /// Everything to choose from, when that isn't looked for.
    problems: Vec<Found>,
    results: Vec<Found>,
    selected: usize,
    /// What the line under the results says.
    note: SharedString,
    case: bool,
    word: bool,
    regex: bool,
    scroll: UniformListScrollHandle,
    cancel: Arc<AtomicBool>,
    work: Option<Task<()>>,
    _events: Subscription,
}

impl EventEmitter<PickerEvent> for Picker {}

impl Focusable for Picker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Picker {
    pub fn new(
        mode: Mode,
        index: Arc<Mutex<Index>>,
        root: PathBuf,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hint = match mode {
            Mode::File => "Open a file by name",
            Mode::Line => "Go to a line, or line:column",
            Mode::Project => "Search the project",
            Mode::Problems => "Errors and warnings",
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(hint)
                .default_value(text.to_owned())
        });
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let events = cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            InputEvent::Change => this.look(cx),
            InputEvent::PressEnter { .. } => this.go(this.selected, cx),
            _ => {}
        });
        let mut picker = Self {
            mode,
            index,
            root,
            input,
            problems: Vec::new(),
            results: Vec::new(),
            selected: 0,
            note: SharedString::default(),
            case: false,
            word: false,
            regex: false,
            scroll: UniformListScrollHandle::new(),
            cancel: Arc::default(),
            work: None,
            _events: events,
        };
        picker.look(cx);
        picker
    }

    /// What was typed, to have it again the next time.
    pub fn text(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// A row for every error and warning, the errors first.
    pub fn problems<'a>(
        root: &Path,
        problems: impl Iterator<Item = (&'a Path, &'a [Problem])>,
    ) -> Vec<Found> {
        let rows = problems.flat_map(|(path, problems)| {
            let shown = path.strip_prefix(root).unwrap_or(path).to_owned();
            let worth = |problem: &&Problem| {
                matches!(problem.severity, Severity::Error | Severity::Warning)
            };
            let problems = problems.iter().filter(worth);
            problems.map(move |problem| problem_row(&shown, problem))
        });
        let mut rows: Vec<_> = rows.collect();
        // Stable, so the files and lines stay in order.
        rows.sort_by_key(|row| row.severity);
        rows
    }

    /// What there is to choose from in the list of problems.
    pub fn set_problems(&mut self, problems: Vec<Found>, cx: &mut Context<Self>) {
        self.problems = problems;
        self.look(cx);
    }

    fn look_through_problems(&mut self, cx: &mut Context<Self>) {
        let words = self.text(cx).to_lowercase();
        let words: Vec<_> = words.split_whitespace().collect();
        let fits = |row: &&Found| {
            let text = format!("{} {}", row.title, row.detail).to_lowercase();
            words.iter().all(|word| text.contains(word))
        };
        let found: Vec<_> = self.problems.iter().filter(fits).cloned().collect();
        let errors = found
            .iter()
            .filter(|row| row.severity == Some(Severity::Error));
        let errors = errors.count();
        self.note = if self.problems.is_empty() {
            "Nothing is wrong, as far as the open files tell".into()
        } else {
            let warnings = found.len() - errors;
            let errors = plural(errors, "error", "errors");
            format!("{errors}, {}", plural(warnings, "warning", "warnings")).into()
        };
        self.show(found, cx);
    }

    /// The project's files are known now, or changed.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.mode == Mode::File {
            self.look(cx);
        }
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::default();
        match self.mode {
            Mode::File => self.look_for_files(cx),
            Mode::Line => {}
            Mode::Project => self.search(cx),
            Mode::Problems => self.look_through_problems(cx),
        }
    }

    fn look_for_files(&mut self, cx: &mut Context<Self>) {
        let (name, line, column) = with_place(&self.text(cx));
        let index = self.index.clone();
        let find = cx.background_executor().spawn(async move {
            let index = lock(&index);
            let found = index.query(&name, MOST_FILES).into_iter().map(|found| {
                let (title, detail, bold) = name_first(&found.path, &found.positions);
                Found {
                    path: found.path,
                    title: title.into(),
                    bold,
                    detail: detail.into(),
                    line,
                    column,
                    severity: None,
                }
            });
            (found.collect::<Vec<_>>(), index.len())
        });
        self.work = Some(cx.spawn(async move |this, cx| {
            let (found, all) = find.await;
            this.update(cx, |this, cx| {
                this.note = format!("{} files", counted(all)).into();
                this.show(found, cx);
            })
            .ok();
        }));
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let query = Query {
            text: self.text(cx).to_string(),
            regex: self.regex,
            case: self.case,
            whole_word: self.word,
            ..Query::default()
        };
        if query.text.is_empty() {
            self.note = SharedString::default();
            self.work = None;
            self.show(Vec::new(), cx);
            return;
        }
        let (root, cancel) = (self.root.clone(), self.cancel.clone());
        let executor = cx.background_executor().clone();
        self.work = Some(cx.spawn(async move |this, cx| {
            executor.timer(PAUSE).await;
            let (sender, results) = async_channel::unbounded();
            let work = executor.spawn(async move {
                search::search(&root, &query, cancel, |files| {
                    // Fails when a newer search has taken over.
                    let _ = sender.send_blocking(files);
                })
            });
            let mut found = Vec::new();
            let mut files = 0;
            let mut matches = 0;
            while let Ok(first) = results.recv().await {
                let mut batch = first;
                while let Ok(more) = results.try_recv() {
                    batch.extend(more);
                }
                files += batch.len();
                matches += batch.iter().map(|file| file.hits.len()).sum::<usize>();
                found.extend(batch.iter().flat_map(lines));
                let shown = found.len() <= MOST_HITS;
                let some = found.clone();
                let alive = this.update(cx, |this, cx| {
                    this.note = found_so_far(matches, files).into();
                    if shown {
                        this.show(some, cx);
                    }
                });
                if alive.is_err() {
                    return;
                }
                // Room to draw between batches.
                executor.timer(Duration::from_millis(16)).await;
            }
            let summary = work.await;
            this.update(cx, |this, cx| {
                this.note = match &summary {
                    Err(error) => format!("{error:#}").into(),
                    Ok(summary) if summary.hits == 0 => "Nothing found".into(),
                    Ok(summary) => {
                        let more = if summary.cut_off { " and more" } else { "" };
                        format!("{}{more}", found_so_far(summary.hits, files)).into()
                    }
                };
                // Files arrive in no order. Sorting at the end keeps rows from
                // jumping about while they come in.
                found.sort_by(|a: &Found, b| (&a.path, a.line).cmp(&(&b.path, b.line)));
                found.truncate(MOST_HITS);
                this.show(found, cx);
            })
            .ok();
        }));
    }

    fn show(&mut self, found: Vec<Found>, cx: &mut Context<Self>) {
        self.results = found;
        self.selected = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.results.len() {
            self.selected = index;
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn down(&mut self, cx: &mut Context<Self>) {
        self.select(self.selected + 1, cx);
    }

    fn up(&mut self, cx: &mut Context<Self>) {
        self.select(self.selected.saturating_sub(1), cx);
    }

    fn go(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.mode == Mode::Line {
            let (_, line, column) = with_place(&format!(":{}", self.text(cx)));
            if line.is_some() {
                cx.emit(PickerEvent::Go {
                    path: None,
                    line,
                    column,
                });
            }
        } else if let Some(found) = self.results.get(index) {
            cx.emit(PickerEvent::Go {
                path: Some(self.root.join(&found.path)),
                line: found.line,
                column: found.column,
            });
        }
    }

    fn draw_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let found = &self.results[index];
        let selected = index == self.selected;
        let bold = HighlightStyle {
            color: Some(theme.link),
            ..HighlightStyle::default()
        };
        let title = StyledText::new(found.title.clone())
            .with_highlights(found.bold.iter().map(|range| (range.clone(), bold)));
        let code = self.mode == Mode::Project;
        h_flex()
            .id(("found", index))
            .w_full()
            .h(ROW)
            .px_3()
            .gap_3()
            .text_sm()
            .when(selected, |row| row.bg(theme.list_active))
            .when(!selected, |row| {
                let hover = theme.list_hover;
                row.hover(move |style| style.bg(hover))
            })
            .children(found.severity.map(|severity| {
                let error = severity == Severity::Error;
                let color = if error { theme.danger } else { theme.warning };
                div().size(px(6.)).flex_none().rounded_full().bg(color)
            }))
            .child(
                div()
                    .truncate()
                    .when(self.mode == Mode::Problems, |title| title.flex_1())
                    .when(code, |title| {
                        title
                            .flex_1()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(12.))
                    })
                    .child(title),
            )
            .child(
                div()
                    .when(self.mode == Mode::File, Styled::flex_1)
                    .when(self.mode != Mode::File, |detail| {
                        detail.max_w(relative(0.4)).flex_none()
                    })
                    .truncate()
                    // The line number is at the end.
                    .when(self.mode != Mode::File, Styled::text_ellipsis_start)
                    .text_color(theme.muted_foreground)
                    .child(found.detail.clone()),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.go(index, cx)))
            .into_any_element()
    }

    fn switches(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let switch = |id: &'static str, label: &'static str, hint: &'static str, on: bool| {
            Button::new(id)
                .ghost()
                .xsmall()
                .label(label)
                .tooltip(hint)
                .selected(on)
        };
        h_flex()
            .gap_0p5()
            .child(
                switch("case", "Aa", "Capitals matter", self.case).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.case = !this.case;
                        this.look(cx);
                    },
                )),
            )
            .child(
                switch("word", "W", "Whole words", self.word).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.word = !this.word;
                        this.look(cx);
                    },
                )),
            )
            .child(
                switch("regex", ".*", "Regular expression", self.regex).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.regex = !this.regex;
                        this.look(cx);
                    },
                )),
            )
    }
}

fn problem_row(path: &Path, problem: &Problem) -> Found {
    let place = problem.range.start;
    let title = problem.message.lines().next().unwrap_or_default();
    let detail = format!("{}:{}", path.display(), place.line + 1);
    Found {
        path: path.to_owned(),
        title: title.to_owned().into(),
        bold: Vec::new(),
        detail: detail.into(),
        line: Some(place.line + 1),
        column: Some(place.character + 1),
        severity: Some(problem.severity),
    }
}

fn lock(index: &Mutex<Index>) -> std::sync::MutexGuard<'_, Index> {
    index.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One row for each line with matches in it.
fn lines(file: &search::FileHits) -> impl Iterator<Item = Found> {
    let same_line = |a: &search::Hit, b: &search::Hit| a.line == b.line && a.text == b.text;
    file.hits.chunk_by(same_line).map(|hits| {
        let first = &hits[0];
        let (cut, dots) = start_of_row(&first.text, first.in_text.start);
        let number = u32::try_from(first.line).unwrap_or(u32::MAX);
        let bold = hits.iter().map(|hit| {
            let shift = |at: usize| at - cut + dots.len();
            shift(hit.in_text.start)..shift(hit.in_text.end)
        });
        Found {
            title: format!("{dots}{}", &first.text[cut..]).into(),
            bold: bold.collect(),
            detail: format!("{}:{number}", file.path.display()).into(),
            path: file.path.clone(),
            line: Some(number),
            column: u32::try_from(first.utf16.start + 1).ok(),
            severity: None,
        }
    })
}

/// Where a row starts showing its line so the match is in sight, and what
/// goes in front of it.
fn start_of_row(line: &str, found: usize) -> (usize, &'static str) {
    const LETTERS_BEFORE: usize = 30;
    // A match can begin in the blank part when searching for spaces.
    let blank = (line.len() - line.trim_start().len()).min(found);
    let mut before = line[blank..found].char_indices().rev();
    match before.nth(LETTERS_BEFORE) {
        Some((at, _)) => (blank + at, "\u{2026}"),
        None => (blank, ""),
    }
}

/// Splits `name:120:7` into its parts.
fn with_place(text: &str) -> (String, Option<u32>, Option<u32>) {
    let text = text.trim();
    let mut parts = text.split(':');
    let name = parts.next().unwrap_or_default();
    let mut number = || parts.next().and_then(|part| part.trim().parse().ok());
    let line = number();
    (name.to_owned(), line, number())
}

/// The file's name and its folder, each with the letters that matched in it.
/// Only those in the name are marked, or it gets restless.
fn name_first(path: &Path, positions: &[usize]) -> (String, String, Vec<Range<usize>>) {
    let whole = path.to_string_lossy();
    let start = whole.rfind('/').map_or(0, |slash| slash + 1);
    let name = &whole[start..];
    let bold = positions
        .iter()
        .filter(|at| **at >= start)
        .filter_map(|at| {
            let at = at - start;
            let letter = name.get(at..)?.chars().next()?;
            Some(at..at + letter.len_utf8())
        })
        .collect();
    (
        name.to_owned(),
        whole[..start].trim_end_matches('/').to_owned(),
        bold,
    )
}

fn found_so_far(matches: usize, files: usize) -> String {
    let matches = plural(matches, "match", "matches");
    format!("{matches} in {}", plural(files, "file", "files"))
}

fn counted(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn plural(number: usize, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        counted(number),
        if number == 1 { one } else { many }
    )
}

impl Render for Picker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let rows = self.results.len();
        let height = ROW * rows.min(14) as f32;
        let (background, border, radius) = (theme.popover, theme.border, theme.radius_lg);
        let muted = theme.muted_foreground;
        v_flex()
            .key_context("Picker")
            .occlude()
            .w(px(if self.mode == Mode::Line { 320. } else { 680. }))
            .bg(background)
            .border_1()
            .border_color(border)
            .rounded(radius)
            .overflow_hidden()
            .shadow_md()
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.down(cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.up(cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &NextResult, _, cx| this.down(cx)))
            .on_action(cx.listener(|this, _: &PreviousResult, _, cx| this.up(cx)))
            .on_action(cx.listener(|_, _: &Close, _, cx| cx.emit(PickerEvent::Closed)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(PickerEvent::Closed)))
            .child(
                h_flex()
                    .px_1()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.input).appearance(false).bordered(false)),
                    )
                    .when(self.mode == Mode::Project, |line| {
                        line.child(self.switches(cx))
                    }),
            )
            .when(rows > 0, |panel| {
                panel.child(
                    div()
                        .h(height)
                        .border_t_1()
                        .border_color(border)
                        .child(
                            uniform_list(
                                "results",
                                rows,
                                cx.processor(|this, range: Range<usize>, _, cx| {
                                    range.map(|index| this.draw_row(index, cx)).collect()
                                }),
                            )
                            .size_full()
                            .track_scroll(&self.scroll),
                        )
                        .vertical_scrollbar(&self.scroll),
                )
            })
            .when(!self.note.is_empty(), |panel| {
                panel.child(
                    div()
                        .px_3()
                        .py_1()
                        .border_t_1()
                        .border_color(border)
                        .text_xs()
                        .text_color(muted)
                        .child(self.note.clone()),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{Path, counted, lines, name_first, search, with_place};

    #[test]
    fn a_name_can_carry_a_line() {
        assert_eq!(with_place("main"), ("main".into(), None, None));
        assert_eq!(with_place("main:12"), ("main".into(), Some(12), None));
        assert_eq!(
            with_place(" a.rs:12:7 "),
            ("a.rs".into(), Some(12), Some(7))
        );
        assert_eq!(with_place("a:"), ("a".into(), None, None));
    }

    #[test]
    fn matched_letters_are_marked_in_the_name() {
        let (name, folder, bold) = name_first(Path::new("src/é/main.rs"), &[0, 8, 11]);
        assert_eq!((name.as_str(), folder.as_str()), ("main.rs", "src/é"));
        assert_eq!(bold, [1..2, 4..5]);
        assert_eq!(name_first(Path::new("a"), &[0]).2.first(), Some(&(0..1)));
    }

    #[test]
    fn a_line_with_two_matches_is_one_row() {
        let far = "a ".repeat(40);
        let hit = |line, text: &str, start: usize| search::Hit {
            line,
            bytes: start..start + 3,
            utf16: start..start + 3,
            text: text.to_owned(),
            in_text: start..start + 3,
        };
        let long = format!("{far}é cat and a cat");
        let file = search::FileHits {
            path: "a.rs".into(),
            hits: vec![
                hit(1, "  cat, cat", 2),
                hit(1, "  cat, cat", 7),
                hit(9, &long, far.len() + 3),
                hit(9, &long, far.len() + 13),
            ],
        };
        let rows: Vec<_> = lines(&file).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(&*rows[0].title, "cat, cat");
        assert_eq!((rows[0].line, rows[0].column), (Some(1), Some(3)));
        assert!(rows[1].title.starts_with('\u{2026}'), "{}", rows[1].title);
        for row in &rows {
            let marked: Vec<_> = row.bold.iter().map(|at| &row.title[at.clone()]).collect();
            assert_eq!(marked, ["cat", "cat"]);
        }
    }

    #[test]
    fn long_numbers_are_grouped() {
        assert_eq!(
            [7, 999, 1_000, 1_234_567].map(counted),
            ["7", "999", "1,000", "1,234,567"]
        );
    }
}
