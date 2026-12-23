//! What the window draws: a copy of the screen that no thread changes.

use std::ops::Range;
use std::sync::Arc;

use libghostty_vt::Terminal;
use libghostty_vt::error::Result;
use libghostty_vt::render::{CellIterator, CursorVisualStyle, Dirty, RenderState, RowIterator};
use libghostty_vt::screen::{CellWide, Screen};
use libghostty_vt::style::{RgbColor, Underline};

use crate::links::{self, Link};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl From<RgbColor> for Rgb {
    fn from(c: RgbColor) -> Self {
        Self(c.r, c.g, c.b)
    }
}

impl From<Rgb> for RgbColor {
    fn from(c: Rgb) -> Self {
        Self {
            r: c.0,
            g: c.1,
            b: c.2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "that's what a style is")]
pub struct Style {
    pub color: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

/// Text that is drawn in one go. A wide or combined character is always a run
/// of its own, so that every other character is one column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub column: u16,
    pub columns: u16,
    pub text: String,
    pub style: Style,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    pub runs: Vec<Run>,
    /// Backgrounds that differ from the terminal's own.
    pub fills: Vec<(Range<u16>, Rgb)>,
    pub selected: Option<Range<u16>>,
    /// The line goes on in the next one because it was too long.
    pub wrapped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Hollow,
    Bar,
    Underline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub column: u16,
    pub row: u16,
    pub shape: CursorShape,
    pub blinks: bool,
}

/// All rows there are, which of them is at the top, and how many are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Scroll {
    pub total: usize,
    pub offset: usize,
    pub shown: usize,
}

impl Scroll {
    pub fn at_bottom(self) -> bool {
        self.offset + self.shown >= self.total
    }
}

#[derive(Debug, Clone, Default)]
pub struct Frame {
    pub columns: u16,
    pub rows: u16,
    /// A line that didn't change is the same `Arc` as in the frame before, so
    /// what was prepared for drawing it can be kept.
    pub lines: Vec<Arc<Line>>,
    pub cursor: Option<Cursor>,
    pub background: Rgb,
    pub foreground: Rgb,
    pub cursor_color: Option<Rgb>,
    pub scroll: Scroll,
    /// The program wants the mouse itself. Shift takes it back.
    pub takes_mouse: bool,
    /// A full-screen program such as vim is running.
    pub full_screen: bool,
}

/// A row, and the columns taken up in it.
pub type Place = (u16, Range<u16>);

impl Frame {
    pub fn text(&self) -> String {
        let mut text = String::new();
        for line in &self.lines {
            text.extend(cells(line, self.columns));
            text.truncate(text.trim_end_matches(' ').len());
            text.push('\n');
        }
        text
    }

    /// The link under a cell, with the rows and columns it covers.
    pub fn link_at(&self, column: u16, row: u16) -> Option<(Vec<Place>, Link)> {
        let row = usize::from(row);
        self.lines.get(row)?;
        // A long address goes on over several rows.
        let mut first = row;
        while first > 0 && self.lines[first - 1].wrapped {
            first -= 1;
        }
        let mut chars = Vec::new();
        let mut last = first;
        loop {
            chars.extend(cells(&self.lines[last], self.columns));
            if !self.lines[last].wrapped || last + 1 >= self.lines.len() {
                break;
            }
            last += 1;
        }
        let width = usize::from(self.columns.max(1));
        let (range, link) = links::at(&chars, (row - first) * width + usize::from(column))?;
        let mut places = Vec::new();
        for r in first..=last {
            let begin = (r - first) * width;
            let start = range.start.max(begin);
            let end = range.end.min(begin + width);
            if start < end
                && let (Ok(r), Ok(start), Ok(end)) = (
                    u16::try_from(r),
                    u16::try_from(start - begin),
                    u16::try_from(end - begin),
                )
            {
                places.push((r, start..end));
            }
        }
        Some((places, link))
    }
}

/// One character for every column.
fn cells(line: &Line, columns: u16) -> Vec<char> {
    let mut cells = vec![' '; usize::from(columns)];
    for run in &line.runs {
        let start = usize::from(run.column);
        let alone = run.columns != u16::try_from(run.text.chars().count()).unwrap_or(0);
        for (i, c) in run
            .text
            .chars()
            .take(if alone { 1 } else { usize::MAX })
            .enumerate()
        {
            if let Some(cell) = cells.get_mut(start + i) {
                *cell = c;
            }
        }
    }
    cells
}

/// Turns the terminal's screen into frames.
pub(crate) struct Painter {
    state: RenderState<'static>,
    rows: RowIterator<'static>,
    cells: CellIterator<'static>,
    lines: Vec<Arc<Line>>,
}

impl Painter {
    pub fn new() -> Result<Self> {
        Ok(Self {
            state: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            lines: Vec::new(),
        })
    }

    pub fn frame(&mut self, terminal: &Terminal<'static, '_>) -> Result<Frame> {
        let snapshot = self.state.update(terminal)?;
        let colors = snapshot.colors()?;
        let (columns, rows) = (snapshot.cols()?, snapshot.rows()?);
        let dirty = snapshot.dirty()?;
        let all = dirty == Dirty::Full || self.lines.len() != usize::from(rows);
        self.lines.resize_with(usize::from(rows), Arc::default);
        if all || dirty != Dirty::Clean {
            let (background, foreground) = (colors.background.into(), colors.foreground.into());
            let mut row_iter = self.rows.update(&snapshot)?;
            let mut y = 0;
            while let Some(row) = row_iter.next() {
                if (all || row.dirty()?)
                    && let Some(slot) = self.lines.get_mut(y)
                {
                    let mut line = Line {
                        wrapped: row.raw_row()?.is_wrapped()?,
                        selected: row.selection()?.map(|s| s.start_x..s.end_x + 1),
                        ..Line::default()
                    };
                    let mut cells = self.cells.update(row)?;
                    read_cells(&mut cells, &mut line, background, foreground)?;
                    // The same content can be written again, which is no
                    // reason to draw it anew.
                    if **slot != line {
                        *slot = Arc::new(line);
                    }
                    row.set_dirty(false)?;
                }
                y += 1;
            }
            snapshot.set_dirty(Dirty::Clean)?;
        }
        let place = snapshot.cursor_viewport()?;
        let shape = match snapshot.cursor_visual_style()? {
            CursorVisualStyle::Bar => CursorShape::Bar,
            CursorVisualStyle::Underline => CursorShape::Underline,
            CursorVisualStyle::BlockHollow => CursorShape::Hollow,
            _ => CursorShape::Block,
        };
        let (visible, blinks) = (snapshot.cursor_visible()?, snapshot.cursor_blinking()?);
        let scrollbar = terminal.scrollbar()?;
        let number = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        Ok(Frame {
            columns,
            rows,
            lines: self.lines.clone(),
            cursor: place.filter(|_| visible).map(|at| Cursor {
                column: at.x.saturating_sub(u16::from(at.at_wide_tail)),
                row: at.y,
                shape,
                blinks,
            }),
            background: colors.background.into(),
            foreground: colors.foreground.into(),
            cursor_color: colors.cursor.map(Into::into),
            scroll: Scroll {
                total: number(scrollbar.total),
                offset: number(scrollbar.offset),
                shown: number(scrollbar.len),
            },
            takes_mouse: terminal.is_mouse_tracking()?,
            full_screen: terminal.active_screen()? == Screen::Alternate,
        })
    }
}

fn read_cells(
    cells: &mut libghostty_vt::render::CellIteration<'_, '_>,
    line: &mut Line,
    background: Rgb,
    foreground: Rgb,
) -> Result<()> {
    let mut text = String::new();
    let mut column: u16 = 0;
    // The run that the next character may join.
    let mut open = false;
    while let Some(cell) = cells.next() {
        let at = column;
        column += 1;
        let raw = cell.raw_cell()?;
        let wide = raw.wide()?;
        if matches!(wide, CellWide::SpacerTail) {
            continue;
        }
        let columns = if wide == CellWide::Wide { 2 } else { 1 };
        let letters = cell.graphemes_len()?;
        let style = cell.style()?;
        let mut color = cell.fg_color()?.map_or(foreground, Rgb::from);
        let mut fill = cell.bg_color()?.map(Rgb::from);
        if style.inverse {
            let behind = fill.unwrap_or(background);
            fill = Some(color);
            color = behind;
        }
        if let Some(fill) = fill.filter(|fill| *fill != background) {
            match line.fills.last_mut() {
                Some((range, last)) if range.end == at && *last == fill => range.end += columns,
                _ => line.fills.push((at..at + columns, fill)),
            }
        }
        let underline = style.underline != Underline::None;
        if letters == 0 && !underline && !style.strikethrough || style.invisible {
            open = false;
            continue;
        }
        let style = Style {
            color,
            bold: style.bold,
            italic: style.italic,
            faint: style.faint,
            underline,
            strikethrough: style.strikethrough,
        };
        text.clear();
        if letters == 0 {
            text.push(' ');
        } else {
            cell.graphemes_utf8(&mut text)?;
        }
        let single = columns == 1 && letters <= 1;
        match line.runs.last_mut() {
            Some(run) if open && single && run.style == style => {
                run.text.push_str(&text);
                run.columns += 1;
            }
            _ => line.runs.push(Run {
                column: at,
                columns,
                text: text.clone(),
                style,
            }),
        }
        open = single;
    }
    Ok(())
}
