//! Fit one view of a shared terminal without changing the grid its program draws into.

use ratatui::layout::Position;
use std::ops::Range;

/// Each run copies consecutive columns of one physical row. A wrapped line can
/// take cells from several rows, and a compact footer can skip application padding.
struct Run {
    row: usize,
    cols: Range<u16>,
}

struct ViewRow {
    runs: Vec<Run>,
    width: u16,
    wrapped: bool,
    padding: bool,
    cursor: Option<u16>,
}

impl ViewRow {
    fn new() -> Self {
        Self {
            runs: Vec::new(),
            width: 0,
            wrapped: false,
            padding: true,
            cursor: None,
        }
    }

    fn append(&mut self, row: usize, cols: Range<u16>) {
        if cols.is_empty() {
            return;
        }
        self.width += cols.end - cols.start;
        if let Some(last) = self.runs.last_mut()
            && last.row == row
            && last.cols.end == cols.start
        {
            last.cols.end = cols.end;
        } else {
            self.runs.push(Run { row, cols });
        }
    }

    fn source(&self, mut column: u16) -> Option<(usize, u16)> {
        for run in &self.runs {
            let width = run.cols.end - run.cols.start;
            if column < width {
                return Some((run.row, run.cols.start + column));
            }
            column -= width;
        }
        None
    }
}

pub(crate) struct FittedView {
    /// An independent screen, including styles, OSC 8 links, wide cells and soft wraps.
    pub screen: vt100::Screen,
    rows: Vec<ViewRow>,
    source_size: (u16, u16),
    history: usize,
    requested_offset: Option<usize>,
    /// Scrollbar units are rows at this viewer's width. While live, earlier unvisited
    /// history contributes one unit per physical row until it is opened.
    pub offset: usize,
    pub max_offset: usize,
    pub native_offset: usize,
}

impl FittedView {
    pub fn new(
        screen: &vt100::Screen,
        height: u16,
        width: u16,
        offset: Option<usize>,
    ) -> Option<Self> {
        let (source_height, source_width) = screen.size();
        if width == 0 || height == 0 || (source_width <= width && source_height <= height) {
            return None;
        }
        let history = screen.history_rows();
        // The common case never walks historic cells during a live repaint. Only an
        // explicit scroll needs to wrap the older rows as well.
        let include_history = offset.is_some_and(|n| n > 0) || screen.scrollback() > 0;
        let (y, x) = screen.cursor_position();
        let cursor =
            (!screen.hide_cursor()).then_some((history + usize::from(y), x.min(source_width - 1)));
        let mut layout = Layout::new(width, cursor);
        if include_history {
            layout.extend(0, screen.all_rows());
        } else {
            layout.extend(history, screen.visible_rows());
        }
        if layout.line.width > 0 {
            layout.finish(false);
        }
        let mut rows = layout.rows;
        let live = rows.partition_point(|row| row.runs.first().is_some_and(|r| r.row < history));
        // Give up elastic vertical space before putting actual output above the viewport.
        let excess = rows.len().saturating_sub(live + usize::from(height));
        if excess > 0 {
            let blank = rows[live..]
                .iter()
                .filter(|row| row.padding && row.cursor.is_none())
                .count();
            let keep = blank.saturating_sub(excess);
            let mut fraction = blank / 2;
            rows.retain(|row| {
                if !row.padding
                    || row.cursor.is_some()
                    || row.runs.first().is_some_and(|r| r.row < history)
                {
                    return true;
                }
                fraction += keep;
                if fraction < blank {
                    return false;
                }
                fraction -= blank;
                true
            });
        }
        let bottom = rows.len().saturating_sub(usize::from(height));
        let top = match offset {
            Some(offset) => bottom.saturating_sub(offset),
            None if screen.scrollback() > 0 => {
                let first = history - screen.scrollback();
                rows.partition_point(|row| row.runs.last().is_some_and(|run| run.row < first))
                    .min(bottom)
            }
            None => rows
                .iter()
                .position(|row| row.cursor.is_some())
                .map_or(bottom, |cursor| bottom.min(cursor)),
        };
        let rows: Vec<_> = rows
            .into_iter()
            .skip(top)
            .take(usize::from(height))
            .collect();
        let native_offset = rows
            .first()
            .and_then(|r| r.runs.first())
            .map_or(0, |run| history.saturating_sub(run.row));
        let cursor = (offset.unwrap_or(0) == 0 && screen.scrollback() == 0)
            .then(|| {
                rows.iter()
                    .zip(0..)
                    .find_map(|(row, y)| row.cursor.map(|x| (y, x)))
            })
            .flatten();
        let displayed = screen.project(
            height,
            width,
            cursor,
            |y, x| rows.get(usize::from(y))?.source(x),
            |y| rows.get(usize::from(y)).is_some_and(|row| row.wrapped),
        );
        Some(Self {
            screen: displayed,
            rows,
            source_size: screen.size(),
            history,
            requested_offset: offset,
            offset: bottom - top,
            max_offset: bottom + if include_history { 0 } else { history },
            native_offset,
        })
    }

    pub fn matches(&self, height: u16, width: u16, offset: Option<usize>) -> bool {
        self.screen.size() == (height, width) && self.requested_offset == offset
    }

    /// Only real cells of the live PTY have application mouse coordinates.
    pub fn source(&self, x: u16, y: u16) -> Option<Position> {
        let (row, column) = self.rows.get(usize::from(y))?.source(x)?;
        let row = u16::try_from(row.checked_sub(self.history)?).ok()?;
        (row < self.source_size.0 && column < self.source_size.1)
            .then_some(Position::new(column, row))
    }
}

struct Layout {
    width: u16,
    cursor: Option<(usize, u16)>,
    rows: Vec<ViewRow>,
    line: ViewRow,
    continued: bool,
}

impl Layout {
    fn new(width: u16, cursor: Option<(usize, u16)>) -> Self {
        Self {
            width,
            cursor,
            rows: Vec::new(),
            line: ViewRow::new(),
            continued: false,
        }
    }

    fn finish(&mut self, wrapped: bool) {
        self.line.wrapped = wrapped;
        self.rows
            .push(std::mem::replace(&mut self.line, ViewRow::new()));
    }

    fn extend<'a>(&mut self, first: usize, rows: impl Iterator<Item = &'a vt100::Row>) {
        let mut previous = None;
        for (row, source) in (first..).zip(rows) {
            self.push(row, source, previous);
            previous = Some(source);
        }
    }

    fn push(&mut self, row: usize, source: &vt100::Row, previous: Option<&vt100::Row>) {
        let cells = source.as_slice();
        let cursor = self.cursor.filter(|&(y, _)| y == row).map(|(_, x)| x);
        let end = if source.wrapped() {
            cells.len()
        } else {
            let ink = cells.iter().rposition(|c| !blank(c)).map_or(0, |i| i + 1);
            ink.max(cursor.map_or(0, |x| usize::from(x) + 1))
        };
        let cuts = if !self.continued && !source.wrapped() && end > usize::from(self.width) {
            elastic_columns(cells, end, usize::from(self.width), cursor.map(usize::from))
        } else {
            Vec::new()
        };
        let mut cuts = cuts.into_iter().peekable();
        let mut x = 0;
        while x < end {
            if cuts.peek().is_some_and(|cut| cut.start == x) {
                x = cuts.next().unwrap().end;
                continue;
            }
            let cell = &cells[x];
            let span = if cell.is_wide() { 2 } else { 1 };
            if self.line.width > self.width - span.min(self.width) {
                self.finish(true);
            }
            if span <= self.width {
                if let Some(col) = cursor
                    && (x..x + usize::from(span)).contains(&usize::from(col))
                {
                    self.line.cursor = Some(self.line.width + (col - x as u16));
                }
                self.line.padding &=
                    blank(cell) || matches!(cell.contents(), "│" | "┃" | "║" | "|");
                self.line.append(row, x as u16..x as u16 + span);
            }
            x += usize::from(span);
        }
        if !source.wrapped() {
            // Carry the application's trailing background and blank click targets into the view.
            let padding = (cells.len() - end).min(usize::from(self.width - self.line.width));
            self.line.append(row, end as u16..(end + padding) as u16);
            // Keep an application-painted color bar. Identical adjacent blank
            // rows of the same panel can still share their vertical padding.
            if self.line.padding
                && cells.iter().any(|c| c.bgcolor() != vt100::Color::Default)
                && previous.is_none_or(|previous| previous.as_slice() != cells)
            {
                self.line.padding = false;
            }
            self.finish(false);
        }
        self.continued = source.wrapped();
    }
}

fn blank(cell: &vt100::Cell) -> bool {
    matches!(cell.contents(), "" | " ")
        && !cell.is_wide_continuation()
        && !cell.inverse()
        && !cell.underline()
        && cell.hyperlink().is_none()
}

/// The long runs an application uses to place a control against the right margin,
/// or to draw a horizontal border, can shrink. Ordinary text and soft-wrapped output
/// keep every column. A cursor in a run keeps its own cell.
fn elastic_columns(
    cells: &[vt100::Cell],
    end: usize,
    width: usize,
    cursor: Option<usize>,
) -> Vec<Range<usize>> {
    let mut elastic = Vec::new();
    let margin = cells.len() - end;
    let at_right = margin <= (cells.len() / 12).max(2);
    let mut excess = if at_right { cells.len() } else { end } - width;
    let mut i = 0;
    while i < end {
        let start = i;
        let cell = &cells[i];
        let space = blank(cell);
        let rule = matches!(
            cell.contents(),
            "─" | "━" | "═" | "╌" | "╍" | "┄" | "┅" | "┈" | "┉"
        );
        i += 1;
        if !space && !rule {
            continue;
        }
        while i < end
            && if space {
                blank(&cells[i])
            } else {
                cells[i] == *cell
            }
        {
            i += 1;
        }
        if (space
            && (!at_right
                || i - start < (cells.len() / 12).max(4)
                || (start == 0 && i < cells.len() / 2)))
            || i - start < 3
        {
            continue;
        }
        // Leave a separator at both ends, retaining a cursor inside the padding too.
        let range = start + 1..i - 1;
        if let Some(col) = cursor.filter(|col| range.contains(col)) {
            elastic.extend([range.start..col, col + 1..range.end]);
        } else {
            elastic.push(range);
        }
    }
    elastic.sort_unstable_by_key(|run| std::cmp::Reverse(run.len()));
    let mut cuts = Vec::new();
    for run in elastic {
        let n = run.len().min(excess);
        if n > 0 {
            cuts.push(run.start..run.start + n);
            excess -= n;
        }
    }
    cuts.sort_unstable_by_key(|cut| cut.start);
    cuts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::Selection;
    use ratatui::layout::Rect;

    #[test]
    fn soft_wrapped_unicode_reflows_with_its_styles_links_and_copy_text() {
        let mut parser = vt100::Parser::new(4, 11, 0);
        let text = "abc界e\u{301}fghijklmno";
        parser.process(
            format!("\x1b[1m\x1b]8;;https://example.org\x07{text}\x1b]8;;\x07").as_bytes(),
        );
        assert!(parser.screen().row_wrapped(0));
        let body = Rect::new(0, 0, 4, 9);
        let fit = FittedView::new(parser.screen(), body.height, body.width, None).unwrap();
        assert_eq!(fit.screen.contents(), text);
        let wide = fit.screen.cell(1, 0).unwrap();
        assert_eq!(wide.contents(), "界");
        assert!(wide.bold() && fit.screen.cell(1, 1).unwrap().is_wide_continuation());
        assert_eq!(wide.hyperlink(), Some("https://example.org"));
        assert_eq!(fit.source(0, 1), Some(Position::new(3, 0)));
        assert_eq!(fit.source(3, 0), None); // the wide glyph did not fit in this cell
        assert_eq!(fit.screen.cell(1, 2).unwrap().contents(), "e\u{301}");
        let mut selection = Selection::new(1, body, &fit.screen, 0, 0);
        let (last_y, last_x) = (0..body.height)
            .flat_map(|y| (0..body.width).map(move |x| (y, x)))
            .find(|&(y, x)| fit.screen.cell(y, x).unwrap().contents() == "o")
            .unwrap();
        selection.update(last_x, last_y);
        assert_eq!(selection.text(), text);
        assert_eq!(selection.link().as_deref(), Some("https://example.org"));
        assert_eq!(parser.screen().size(), (4, 11));
        assert_eq!(parser.screen().contents(), text);
    }

    #[test]
    fn a_fullscreen_box_its_color_bar_and_its_prompt_fit_between_both_edges() {
        let mut parser = vt100::Parser::new(10, 32, 0);
        parser.process(format!("\x1b[?1049h╭{}╮\x1b[6;1H\x1b[44m\x1b[2K\x1b[0m\x1b[10;1Hask>\x1b[10;28H[Tab]\x1b[10;6H", "─".repeat(30)).as_bytes());
        let fit = FittedView::new(parser.screen(), 3, 14, None).unwrap();
        assert!(fit.screen.alternate_screen());
        assert_eq!(
            fit.screen.rows(0, 14).next().unwrap(),
            format!("╭{}╮", "─".repeat(12))
        );
        assert_eq!(
            fit.screen.cell(1, 13).unwrap().bgcolor(),
            vt100::Color::Idx(4)
        );
        assert_eq!(fit.screen.rows(0, 14).last().unwrap(), "ask>     [Tab]");
        assert_eq!(fit.screen.cursor_position(), (2, 5));
        assert_eq!(fit.source(13, 2), Some(Position::new(31, 9)));
    }

    #[test]
    fn rewrapping_code_keeps_leading_indentation_and_normal_word_spaces() {
        let mut parser = vt100::Parser::new(4, 40, 0);
        let code = "        print('a   long sentence here')";
        parser.process(code.as_bytes());
        let fit = FittedView::new(parser.screen(), 5, 19, None).unwrap();
        assert_eq!(fit.screen.contents(), code);
    }

    #[test]
    fn scrollback_cells_have_no_live_mouse_target() {
        let mut parser = vt100::Parser::new(3, 8, 8);
        parser.process(b"old row\r\nother\r\nactive\r\nlast");
        let fit = FittedView::new(parser.screen(), 2, 4, Some(usize::MAX)).unwrap();
        assert!(fit.screen.contents().starts_with("old row"));
        assert_eq!(fit.source(0, 0), None);
    }
}
