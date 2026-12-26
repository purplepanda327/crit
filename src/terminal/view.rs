//! Fit one view of a shared terminal without changing the grid its program draws into.

use ratatui::layout::{Position, Rect};
use std::ops::Range;

mod grid;
mod panels;
mod transcript;

pub(super) fn recognizable_codex(screen: &vt100::Screen) -> bool {
    transcript::recognizable(screen)
}

/// Each run copies consecutive columns of one physical row. A wrapped line can
/// take cells from several rows, and a compact footer can skip application padding.
#[derive(Clone)]
struct Run {
    row: usize,
    cols: Range<u16>,
}

#[derive(Clone)]
struct ViewRow {
    runs: Vec<Run>,
    /// Adjacent regions of a two-dimensional UI keep their own wrapping and padding.
    parts: Vec<(Range<u16>, ViewRow)>,
    width: u16,
    wrapped: bool,
    padding: bool,
    synthetic: bool,
    cursor: Option<u16>,
    /// A full-width application background also covers unused cells after rewrapping.
    fill: Option<(usize, u16)>,
    /// Extra display cells in an application's horizontal rule or right-aligned control.
    stretches: Vec<(Range<u16>, (usize, u16))>,
    /// The hanging indent and padding are display cells. Copied wrapped text
    /// uses the original word separator across that break.
    text_start: u16,
    text_end: Option<(u16, bool)>,
}

impl ViewRow {
    fn new() -> Self {
        Self {
            runs: Vec::new(),
            parts: Vec::new(),
            width: 0,
            wrapped: false,
            padding: true,
            synthetic: false,
            cursor: None,
            fill: None,
            stretches: Vec::new(),
            text_start: 0,
            text_end: None,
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

    fn source(&self, display: u16) -> Option<(usize, u16)> {
        let mut column = display;
        for (range, _) in &self.stretches {
            if display < range.start {
                break;
            }
            if display < range.end {
                return None;
            }
            column -= range.end - range.start;
        }
        for run in &self.runs {
            let width = run.cols.end - run.cols.start;
            if column < width {
                return Some((run.row, run.cols.start + column));
            }
            column -= width;
        }
        None
    }

    fn cell(&self, column: u16) -> Option<(usize, u16)> {
        if let Some((range, part)) = self.part(column) {
            return part.cell(column - range.start);
        }
        if let Some((_, cell)) = self
            .stretches
            .iter()
            .find(|(range, _)| range.contains(&column))
        {
            return Some(*cell);
        }
        self.source(column).or(self.fill)
    }

    fn first_source(&self) -> Option<usize> {
        self.source(self.text_start).map(|(row, _)| row)
    }

    fn part(&self, column: u16) -> Option<&(Range<u16>, ViewRow)> {
        self.parts.iter().find(|(range, _)| range.contains(&column))
    }

    fn target(&self, column: u16) -> Option<(usize, u16)> {
        if self.synthetic {
            return None;
        }
        if let Some((range, part)) = self.part(column) {
            return part.target(column - range.start);
        }
        if column < self.text_start {
            return None;
        }
        self.source(column)
    }

    /// Decorations beside a single text region do not interrupt its logical line.
    fn add_text_part(&mut self, width: u16, part: Self) {
        self.wrapped = part.wrapped;
        self.text_start = self.width + part.text_start;
        let (end, space) = part.text_end.unwrap_or((width, false));
        self.text_end = Some((self.width + end, space));
        self.add_part(width, part);
    }

    fn add_part(&mut self, width: u16, part: Self) {
        if let Some(cursor) = part.cursor {
            self.cursor = Some(self.width + cursor);
        }
        self.padding &= part.padding;
        let start = self.width;
        self.width += width;
        self.parts.push((start..self.width, part));
    }
}

pub(crate) struct FittedView {
    /// An independent screen, including styles, OSC 8 links, wide cells and soft wraps.
    pub screen: vt100::Screen,
    map: CellMap,
    source_size: (u16, u16),
    history: usize,
    requested_offset: Option<usize>,
    requested_column: Option<usize>,
    /// Scrollbar units are rows at this viewer's width. While live, earlier unvisited
    /// history contributes one unit per physical row until it is opened.
    pub offset: usize,
    pub max_offset: usize,
    pub native_offset: usize,
    /// The independently overflowing application content. Chrome keeps its own wheel events.
    scroll_body: Option<Rect>,
    /// End of the native header's clickable tabs and add button, when pinned.
    tab_controls: Option<u16>,
}

enum CellMap {
    Lines {
        rows: Vec<ViewRow>,
        /// These rows have independently flowing side-by-side panels.
        split_rows: Range<u16>,
    },
    Grid(grid::GridView),
}

/// A frozen buffer owns its fitted history window. Another snapshot can have the
/// same size and row count while every source coordinate refers to different text.
pub(super) struct ReadingScreen {
    screen: vt100::Screen,
    recognizable_codex: std::cell::OnceCell<bool>,
    fitted_layout: Option<((u16, u16), bool)>,
    window: Option<LineWindow>,
}

impl ReadingScreen {
    pub(super) fn new(source: &vt100::Screen) -> Self {
        Self {
            screen: source.clone(),
            recognizable_codex: std::cell::OnceCell::new(),
            fitted_layout: None,
            window: None,
        }
    }

    pub(super) fn screen(&self) -> &vt100::Screen {
        &self.screen
    }

    pub(super) fn recognizable_codex(&self) -> bool {
        *self
            .recognizable_codex
            .get_or_init(|| recognizable_codex(&self.screen))
    }

    pub(super) fn same_grid(&self, live: &vt100::Screen) -> bool {
        self.screen.size() == live.size()
            && self.screen.alternate_screen() == live.alternate_screen()
    }

    pub(super) fn matches_layout(&self, size: (u16, u16), codex: bool) -> bool {
        self.fitted_layout == Some((size, codex))
    }

    pub(super) fn fit(
        &mut self,
        size: (u16, u16),
        offset: usize,
        column: Option<usize>,
        codex: bool,
    ) -> Option<FittedView> {
        let retain = offset > 0
            && column.is_none()
            && !self.screen.alternate_screen()
            && self.screen.history_rows() > 0;
        if retain
            && self.matches_layout(size, codex)
            && let Some(window) = &self.window
            && let Some(view) = window.project(&self.screen, size, offset)
        {
            return Some(view);
        }
        self.fitted_layout = Some((size, codex));
        self.window = None;
        FittedView::fit(
            &self.screen,
            size,
            Some(offset),
            column,
            codex,
            retain.then_some(&mut self.window),
        )
    }
}

struct LineWindow {
    /// Indices in the complete rewrapped history, after footer and padding layout.
    first: usize,
    total: usize,
    rows: Box<[ViewRow]>,
}

impl LineWindow {
    fn project(
        &self,
        screen: &vt100::Screen,
        size: (u16, u16),
        offset: usize,
    ) -> Option<FittedView> {
        let height = usize::from(size.0);
        let bottom = self.total.saturating_sub(height);
        let top = bottom.saturating_sub(offset);
        let start = top.checked_sub(self.first)?;
        let end = (top + height).min(self.total) - self.first;
        let rows = self.rows.get(start..end)?;
        Some(FittedView::from_lines(
            screen,
            size,
            Some(offset),
            None,
            rows.to_vec(),
            bottom - top,
            bottom,
        ))
    }
}

impl FittedView {
    pub fn new(
        screen: &vt100::Screen,
        height: u16,
        width: u16,
        offset: Option<usize>,
        column: Option<usize>,
        codex: bool,
    ) -> Option<Self> {
        Self::fit(screen, (height, width), offset, column, codex, None)
    }

    fn fit(
        screen: &vt100::Screen,
        size: (u16, u16),
        offset: Option<usize>,
        column: Option<usize>,
        codex: bool,
        window: Option<&mut Option<LineWindow>>,
    ) -> Option<Self> {
        let (height, width) = size;
        let (source_height, source_width) = screen.size();
        if width == 0 || height == 0 || (source_width == width && source_height == height) {
            return None;
        }
        // A focused Codex prompt can share its screen with a boxed banner.
        // Other TUIs can contain independently wrapping panels, or a single
        // fixed-coordinate surface such as a picker.
        if !(codex && transcript::active_composer(screen)) {
            if let Some(dialog) = grid::painted_dialog(screen) {
                return Some(grid::fit(
                    screen,
                    height,
                    width,
                    offset,
                    column,
                    Some(dialog),
                ));
            }
            if (screen.alternate_screen() || screen.history_rows() == 0)
                && let Some(view) = panels::fit(screen, height, width, offset)
            {
                return Some(view);
            }
            if grid::is_grid(screen) {
                return Some(grid::fit(screen, height, width, offset, column, None));
            }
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
            layout.extend(0, screen.all_rows(), codex);
        } else {
            layout.extend(history, screen.visible_rows(), codex);
        }
        if layout.line.width > 0 {
            layout.finish(false);
        }
        let mut rows = layout.rows;
        let live = rows.partition_point(|row| row.first_source().is_some_and(|r| r < history));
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
                    || row.first_source().is_some_and(|r| r < history)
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
        // An application that places its prompt/footer at the bottom of its PTY
        // expects the same alignment on a taller viewer. Grow the existing gap above
        // those controls. Ordinary shell output with a cursor near the top stays put.
        let extra = usize::from(height).saturating_sub(rows.len() - live);
        if extra > 0
            && rows
                .last()
                .is_some_and(|row| !row.padding || row.cursor.is_some())
            && (codex || y.saturating_add(3) >= source_height)
        {
            let footer = rows
                .iter()
                .rposition(|row| row.cursor.is_some())
                .unwrap_or(rows.len() - 1);
            let gap = (live..footer)
                .rev()
                .find(|&i| rows[i].padding && rows[i].cursor.is_none());
            let at = gap.map_or(live, |i| i + 1);
            let mut filler = gap.map_or_else(ViewRow::new, |i| rows[i].clone());
            filler.synthetic = true;
            rows.splice(at..at, std::iter::repeat_n(filler, extra));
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
        let page = usize::from(height);
        if let (Some(window), Some(offset)) = (window, offset) {
            // Keep one page on either side for wheel and page steps. Move that
            // range into its own allocation so the full history is released.
            let first = top.saturating_sub(page);
            let total = rows.len();
            let end = (top + 2 * page).min(total);
            let window = window.insert(LineWindow {
                first,
                total,
                rows: rows.drain(first..end).collect(),
            });
            return window.project(screen, size, offset);
        }
        let rows = rows.into_iter().skip(top).take(page).collect();
        Some(Self::from_lines(
            screen,
            size,
            offset,
            column,
            rows,
            bottom - top,
            bottom + if include_history { 0 } else { history },
        ))
    }

    fn from_lines(
        screen: &vt100::Screen,
        size: (u16, u16),
        requested_offset: Option<usize>,
        column: Option<usize>,
        rows: Vec<ViewRow>,
        offset: usize,
        max_offset: usize,
    ) -> Self {
        let (height, width) = size;
        let history = screen.history_rows();
        let native_offset = rows
            .first()
            .and_then(ViewRow::first_source)
            .map_or(0, |row| history.saturating_sub(row));
        let cursor = (requested_offset.unwrap_or(0) == 0 && screen.scrollback() == 0)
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
            |y, x| {
                let row = rows.get(usize::from(y))?;
                row.cell(x)
            },
            |y| rows.get(usize::from(y)).is_some_and(|row| row.wrapped),
        );
        Self {
            screen: displayed,
            map: CellMap::Lines {
                rows,
                split_rows: 0..0,
            },
            source_size: screen.size(),
            history,
            requested_offset,
            requested_column: column,
            offset,
            max_offset,
            native_offset,
            scroll_body: screen
                .alternate_screen()
                .then_some(Rect::new(0, 0, width, height)),
            tab_controls: None,
        }
    }

    pub fn matches(
        &self,
        height: u16,
        width: u16,
        offset: Option<usize>,
        column: Option<usize>,
    ) -> bool {
        self.screen.size() == (height, width)
            && self.requested_offset == offset
            && self.requested_column == column
    }

    pub(super) fn columns(&self) -> Option<(usize, usize)> {
        match &self.map {
            CellMap::Grid(grid) => Some((grid.left, grid.max_left)),
            _ => None,
        }
    }

    pub(super) fn selection(&self, selection: &mut crate::selection::Selection) {
        let CellMap::Lines { rows, split_rows } = &self.map else {
            return;
        };
        let anchor = selection.anchor();
        let panel = if split_rows.contains(&anchor.y) {
            rows[usize::from(anchor.y)]
                .part(anchor.x)
                .map(|(range, _)| {
                    Rect::new(
                        range.start,
                        split_rows.start,
                        range.end - range.start,
                        split_rows.end - split_rows.start,
                    )
                })
        } else {
            None
        };
        selection.set_panel(panel);
        for (y, row) in rows.iter().enumerate() {
            let (left, width, text) = if let Some(panel) = panel
                && split_rows.contains(&(y as u16))
                && let Some((_, part)) = row.part(panel.x)
            {
                (panel.x, panel.width, part)
            } else {
                (0, self.screen.size().1, row)
            };
            let (end, space) = text.text_end.unwrap_or((width, false));
            selection.set_text_range(y, left + text.text_start, left + end, space, text.wrapped);
        }
    }

    /// Only real cells of the live PTY have application mouse coordinates.
    pub fn source(&self, x: u16, y: u16) -> Option<Position> {
        let (row, column) = match &self.map {
            CellMap::Lines { rows, .. } => rows.get(usize::from(y))?.target(x)?,
            CellMap::Grid(grid) => grid.source(x, y)?,
        };
        let row = u16::try_from(row.checked_sub(self.history)?).ok()?;
        (row < self.source_size.0 && column < self.source_size.1)
            .then_some(Position::new(column, row))
    }

    pub(super) fn scrolls_at(&self, x: u16, y: u16) -> bool {
        self.scroll_body
            .is_some_and(|area| area.contains(Position::new(x, y)))
    }

    pub(super) fn tab_at(&self, x: u16, y: u16) -> bool {
        y == 0
            && self.tab_controls.is_some_and(|end| {
                self.source(x, y)
                    .is_some_and(|pos| pos.y == 0 && pos.x < end)
            })
    }

    /// Wheel events belong to a region, including its unpainted padding. Clicks still
    /// require the exact source cell. Never cross a panel boundary looking for a target.
    pub(super) fn wheel_source(&self, x: u16, y: u16) -> Option<Position> {
        if let Some(pos) = self.source(x, y) {
            return Some(pos);
        }
        let CellMap::Lines { rows, .. } = &self.map else {
            return None;
        };
        let row = rows.get(usize::from(y))?;
        let (left, right) = row
            .part(x)
            .map_or((0, self.screen.size().1), |(r, _)| (r.start, r.end));
        let find = |row: &ViewRow| {
            (left..right)
                .filter_map(|col| row.target(col).map(|(r, c)| (x.abs_diff(col), r, c)))
                .min_by_key(|&(distance, _, _)| distance)
                .and_then(|(_, r, c)| {
                    Some(Position::new(
                        c,
                        u16::try_from(r.checked_sub(self.history)?).ok()?,
                    ))
                })
        };
        if let Some(pos) = find(row) {
            return Some(pos);
        }
        let area = self
            .scroll_body
            .filter(|area| area.contains(Position::new(x, y)))?;
        (area.y..area.bottom())
            .filter_map(|r| find(rows.get(usize::from(r))?).map(|pos| (y.abs_diff(r), pos)))
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, pos)| pos)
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

    fn extend<'a>(
        &mut self,
        first: usize,
        rows: impl Iterator<Item = &'a vt100::Row>,
        codex: bool,
    ) {
        let mut previous = None;
        let mut in_message = false;
        let mut compacted_list = None;
        let mut rows = (first..).zip(rows).peekable();
        while let Some((row, source)) = rows.next() {
            if let Some(indent) = compacted_list.take()
                && !source.wrapped()
                && self.cursor.is_none_or(|(y, _)| y != row)
                && source
                    .as_slice()
                    .iter()
                    .all(|c| blank(c) && c.bgcolor() == vt100::Color::Default)
                && rows
                    .peek()
                    .is_some_and(|(_, next)| transcript::list_sibling(next, indent))
            {
                // A host-wrapped item now fits on one line. Codex omits its
                // presentation spacer between adjacent items at the wider width.
                previous = Some(source);
                continue;
            }
            if codex && !self.continued && transcript::draw_disclosure(self, row, source) {
                previous = Some(source);
                in_message = false;
            } else if codex
                && !self.continued
                && let Some(diff) = transcript::Line::diff(row, source, self.width, self.cursor)
            {
                transcript::draw(self, &[diff]);
                previous = Some(source);
                in_message = false;
            } else if codex
                && !self.continued
                && let Some(line) =
                    transcript::Line::new(row, source, self.width, self.cursor, None)
                && (in_message || line.starts_message())
            {
                let mut paragraph = vec![line];
                while let Some(&(next_row, next_source)) = rows.peek()
                    && let Some(next) = transcript::Line::new(
                        next_row,
                        next_source,
                        self.width,
                        self.cursor,
                        paragraph.last(),
                    )
                    && paragraph.last().unwrap().continues(&next)
                {
                    rows.next();
                    paragraph.push(next);
                }
                let before = self.rows.len();
                transcript::draw(self, &paragraph);
                if self.rows.len() == before + 1 && paragraph.len() > 1 {
                    compacted_list = paragraph[0].list_indent;
                } else if self.rows.len() - before > 1
                    && let Some(indent) = paragraph[0].list_indent
                    && let Some(&(next_row, next)) = rows.peek()
                    && transcript::list_sibling(next, indent)
                {
                    // Codex separates a wrapped list item from its next sibling.
                    // Anchor the blank to the next row for scrollback, without a click target.
                    self.line.append(next_row, 1..2);
                    self.line.synthetic = true;
                    self.line.padding = false;
                    self.line.text_end = Some((0, false));
                    self.finish(false);
                }
                previous = Some(paragraph.last().unwrap().row);
                in_message = true;
            } else {
                self.push(row, source, previous);
                // A single blank row separates turns, tool calls and replies in a chat.
                // Repeated empty rows can still give space back to a shorter viewer.
                if !source.wrapped()
                    && source.as_slice().iter().all(blank)
                    && previous.is_some_and(|last| !last.as_slice().iter().all(blank))
                    && (codex
                        || rows
                            .peek()
                            .is_some_and(|(_, next)| !next.as_slice().iter().all(blank)))
                    && let Some(line) = self.rows.last_mut()
                {
                    line.padding = false;
                }
                previous = Some(source);
                // A blank can separate paragraphs in one answer. Code, tool
                // output, dividers and the composer end its prose layout.
                in_message = in_message && source.as_slice().iter().all(blank);
            }
        }
    }

    fn push(&mut self, row: usize, source: &vt100::Row, previous: Option<&vt100::Row>) {
        self.push_cells(
            row,
            source.as_slice(),
            source.wrapped(),
            previous.map(vt100::Row::as_slice),
        );
    }

    fn push_cells(
        &mut self,
        row: usize,
        cells: &[vt100::Cell],
        wrapped: bool,
        previous: Option<&[vt100::Cell]>,
    ) {
        let cursor = self.cursor.filter(|&(y, _)| y == row).map(|(_, x)| x);
        let end = if wrapped {
            cells.len()
        } else {
            let ink = cells.iter().rposition(|c| !blank(c)).map_or(0, |i| i + 1);
            let painted_edge = cells
                .windows(2)
                .rposition(|pair| pair[0].bgcolor() != pair[1].bgcolor())
                .map_or(0, |i| i + 2);
            ink.max(painted_edge)
                .max(cursor.map_or(0, |x| usize::from(x) + 1))
        };
        let at_right = cells.len() - end <= (cells.len() / 12).max(2);
        let width = usize::from(self.width);
        let source = if at_right { cells.len() } else { end };
        let cuts = if !self.continued && !wrapped && source > width {
            elastic_changes(cells, end, at_right, cursor, width, source)
        } else {
            Vec::new()
        };
        let mut cuts = cuts.into_iter().peekable();
        let mut x = 0;
        while x < end {
            if cuts.peek().is_some_and(|(at, _)| *at == x) {
                x += cuts.next().unwrap().1;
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
        if !wrapped {
            // Carry the application's trailing background and blank click targets into the view.
            let padding = (cells.len() - end).min(usize::from(self.width - self.line.width));
            self.line.append(row, end as u16..(end + padding) as u16);
            self.line.fill = background(row, cells);
            if !self.continued && cells.len() < width && at_right {
                let mut added = 0;
                for (source, count) in elastic_changes(cells, end, true, cursor, width, cells.len())
                {
                    let x = source as u16;
                    let start = x + added;
                    let count = count as u16;
                    self.line.stretches.push((start..start + count, (row, x)));
                    if let Some(caret) = &mut self.line.cursor
                        && *caret >= start
                    {
                        *caret += count;
                    }
                    added += count;
                }
                self.line.width += added;
            }
            // Keep an application-painted color bar. Identical adjacent blank
            // rows of the same panel can still share their vertical padding.
            if self.line.padding
                && cells.iter().any(|c| c.bgcolor() != vt100::Color::Default)
                && previous != Some(cells)
            {
                self.line.padding = false;
            }
            self.finish(false);
        }
        self.continued = wrapped;
    }
}

fn background(row: usize, cells: &[vt100::Cell]) -> Option<(usize, u16)> {
    let last = cells.last()?;
    (blank(last) && last.bgcolor() != vt100::Color::Default)
        .then_some((row, (cells.len() - 1) as u16))
}

fn blank(cell: &vt100::Cell) -> bool {
    matches!(cell.contents(), "" | " ")
        && !cell.is_wide_continuation()
        && !cell.inverse()
        && !cell.underline()
        && cell.hyperlink().is_none()
}

fn horizontal_rule(cell: &vt100::Cell) -> bool {
    matches!(
        cell.contents(),
        "─" | "━" | "═" | "╌" | "╍" | "┄" | "┅" | "┈" | "┉"
    )
}

/// Share a width change across the painted rules and gaps on this row. Two equal
/// arms (including a host's odd rounding cell) keep a divider label centered.
fn elastic_changes(
    cells: &[vt100::Cell],
    end: usize,
    at_right: bool,
    cursor: Option<u16>,
    width: usize,
    source: usize,
) -> Vec<(usize, usize)> {
    let runs = elastic_runs(cells, end, at_right, cursor.map(usize::from));
    let total: usize = runs.iter().map(Range::len).sum();
    if total == 0 {
        return Vec::new();
    }
    let target = (total + width).saturating_sub(source);
    let balanced = matches!(runs.as_slice(), [a, b] if a.len().abs_diff(b.len()) <= 1
        && !blank(&cells[a.start]) && cells[a.start].contents() == cells[b.start].contents());
    let weight = if balanced { 2 } else { total };
    let mut remainder = if balanced {
        usize::from(runs[0].len() >= runs[1].len())
    } else {
        weight / 2
    };
    runs.into_iter()
        .filter_map(|run| {
            remainder += target * if balanced { 1 } else { run.len() };
            let fitted = remainder / weight;
            remainder %= weight;
            let count = fitted.abs_diff(run.len());
            (count > 0).then_some((run.start, count))
        })
        .collect()
}

fn elastic_runs(
    cells: &[vt100::Cell],
    end: usize,
    at_right: bool,
    cursor: Option<usize>,
) -> Vec<Range<usize>> {
    let mut elastic = Vec::new();
    let mut i = 0;
    while i < end {
        let start = i;
        let cell = &cells[i];
        let space = blank(cell);
        let rule = horizontal_rule(cell) || matches!(cell.contents(), "▀" | "▄" | "█" | "▁" | "▔");
        i += 1;
        if !space && !rule {
            continue;
        }
        while i < end
            && if space {
                blank(&cells[i]) && cells[i].bgcolor() == cell.bgcolor()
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
    elastic.retain(|run| !run.is_empty());
    elastic
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::Selection;
    use ratatui::layout::Rect;

    #[test]
    fn labeled_rules_keep_their_center_style_and_hit_targets_at_each_width() {
        use unicode_width::UnicodeWidthStr;
        let native = 121;
        let label = " 界 Context compacted ";
        let arms = usize::from(native) - label.width() - 4;
        let start = (2 + arms / 2) as u16;
        for alternate in [false, true] {
            let mut parser = vt100::Parser::new(8, native, 0);
            if alternate {
                parser.process(b"\x1b[?1049h");
            }
            parser.process(
                format!(
                    "\x1b[?25l\x1b[2;1H{}\x1b[3;3H\x1b[36m{}\x1b[1;45m{label}\x1b[22;49m{}\x1b[0m",
                    "x".repeat(native.into()),
                    "─".repeat(arms / 2),
                    "─".repeat(arms.div_ceil(2))
                )
                .as_bytes(),
            );
            for width in [94, 120, 183, 282] {
                let fit = FittedView::new(parser.screen(), 8, width, None, None, false).unwrap();
                let (y, line) = fit
                    .screen
                    .rows(0, width)
                    .enumerate()
                    .find(|(_, row)| row.contains(label))
                    .expect("visible label");
                let (left, right) = line.split_once(label).unwrap();
                let left_arm = left.chars().filter(|&c| c == '─').count();
                let right_arm = right.chars().filter(|&c| c == '─').count();
                assert!(
                    left_arm.abs_diff(right_arm) <= 1,
                    "{width}, alternate {alternate}: {line}"
                );
                assert_eq!(left_arm + right_arm + label.width() + 4, usize::from(width));
                let x = left.width() as u16 + 1;
                let y = y as u16;
                assert!(fit.screen.cell(y, x).unwrap().bold());
                assert!(fit.screen.cell(y, x + 1).unwrap().is_wide_continuation());
                assert_eq!(fit.source(x, y), Some(Position::new(start + 1, 2)));
                for arm in [2..(x - 1), (x - 1 + label.width() as u16)..width - 2] {
                    let extra = arm.filter(|&col| fit.source(col, y).is_none()).count();
                    assert_eq!(extra > 0, width > native, "synthetic rule at width {width}");
                }
            }
        }
    }

    #[test]
    fn a_scroll_thumb_keeps_the_transcript_visible_above_a_full_width_composer() {
        let mut parser = vt100::Parser::new(44, 210, 0);
        parser.process(b"\x1b[?1049h\x1b[3;4HThe first message\x1b[5;4HThe reply");
        for y in 2..39 {
            parser.process(format!("\x1b[{y};208H█").as_bytes());
        }
        for (y, line) in (39..).zip(["", "a live draft", "", "Build"]) {
            parser.process(format!("\x1b[{y};3H┃\x1b[48;5;237m  {line:<201}  \x1b[0m").as_bytes());
        }
        parser.process(b"\x1b[44;2HStatus\x1b[40;18H");
        for width in [210, 116, 70] {
            let view = FittedView::new(parser.screen(), 17, width, None, None, false).unwrap();
            let rows: Vec<_> = view.screen.rows(0, width).collect();
            for message in ["The first message", "The reply", "a live draft"] {
                assert!(
                    rows.iter().any(|r| r.contains(message)),
                    "width {width}: {rows:?}"
                );
            }
            assert!(rows.last().unwrap().contains("Status"));
            assert!(rows.iter().any(|r| r.contains('█')));
            let (y, x) = view.screen.cursor_position();
            assert_eq!(view.source(x, y), Some(Position::new(17, 39)));
        }
    }

    #[test]
    fn a_fitted_chat_keeps_the_latest_reply_next_to_its_draft() {
        let mut parser = vt100::Parser::new(44, 110, 0);
        parser.process(b"\x1b[?1049h\x1b[48;5;233m\x1b[2J\x1b[2;5HAn earlier message\x1b[9;5HThe latest reply\x1b[0m");
        for (y, text) in (39..).zip(["", "a draft", "", "Build · Model"]) {
            parser.process(
                format!("\x1b[{y};3H\x1b[48;5;233m┃\x1b[48;5;237m  {text:<103}\x1b[0m").as_bytes(),
            );
        }
        parser.process(b"\x1b[44;2HStatus\x1b[40;13H");

        for (height, width) in [(44, 202), (30, 202), (52, 110), (18, 74)] {
            let view = FittedView::new(parser.screen(), height, width, None, None, false).unwrap();
            let lines: Vec<_> = view.screen.rows(0, width).collect();
            let reply = lines
                .iter()
                .position(|r| r.contains("The latest reply"))
                .unwrap();
            let composer = lines.iter().position(|r| r.starts_with("  ┃")).unwrap();
            let (y, x) = view.screen.cursor_position();
            assert!(
                (1..=3).contains(&(composer - reply)),
                "size {height}x{width}"
            );
            assert_eq!(view.source(x, y), Some(Position::new(12, 39)));
            assert!(lines[usize::from(y)].contains("a draft"));
            assert!(lines.last().unwrap().contains("Status"));
            assert_eq!(view.max_offset, 0);
        }
    }

    #[test]
    fn a_centered_composer_keeps_its_natural_width_and_reflows_below_it() {
        let mut parser = vt100::Parser::new(40, 140, 0);
        parser.process(b"\x1b[?1049h\x1b[13;61HLOGO  LOGO\x1b[38;133H1.0");
        let draft = "A draft stays readable across the native pane and the narrow split";
        for (y, text) in (17..).zip(["", draft, "", "Build"]) {
            parser.process(format!("\x1b[{y};34H┃\x1b[48;5;237m  {text:<68}  \x1b[0m").as_bytes());
        }
        let host_x = 36 + draft.len() as u16;
        parser.process(format!("\x1b[18;{}H", host_x + 1).as_bytes());
        for width in [184, 116, 90, 54] {
            let view = FittedView::new(parser.screen(), 26, width, None, None, false).unwrap();
            let lines: Vec<_> = view.screen.rows(0, width).collect();
            let first = lines.iter().position(|row| row.contains("┃")).unwrap();
            let rail = lines[first].chars().position(|c| c == '┃').unwrap() as u16;
            let end = (rail + 1..width)
                .find(|&x| {
                    view.screen.cell(first as u16, x).unwrap().bgcolor() != vt100::Color::Idx(237)
                })
                .unwrap();
            assert!(rail.abs_diff(width - end) <= 1, "width {width}");
            assert_eq!(end - rail, (width - 2).min(73));
            let mut words = Vec::new();
            for row in &lines[first..] {
                let Some((_, text)) = row.split_once('┃') else {
                    break;
                };
                if text.trim() != "Build" {
                    words.extend(text.split_whitespace());
                }
            }
            assert_eq!(words.join(" "), draft);
            let (y, x) = view.screen.cursor_position();
            assert!(!view.screen.hide_cursor());
            assert_eq!(view.source(x, y), Some(Position::new(host_x, 17)));
            if width > 75 {
                assert!(lines.iter().any(|row| row.trim() == "LOGO  LOGO"));
                assert!(lines.iter().any(|row| row.contains(draft)));
            }
        }
    }

    #[test]
    fn a_live_composer_reflows_its_draft_background_and_cursor_together() {
        let mut parser = vt100::Parser::new(24, 138, 0);
        parser.process(b"\x1b[?1049h");
        for y in 1..=24 {
            parser.process(format!("\x1b[{y};97H\x1b[44m\x1b[K\x1b[0m").as_bytes());
        }
        let first =
            "A shaded message keeps its background while the words follow the width of the current";
        let second = "pane while you type";
        let draft = format!("{first} {second}");
        for (y, line) in (18..).zip(["", first, second, "", "Build · Model"]) {
            // The compositor paints the rail on the outer background and starts
            // the input surface in the next cell.
            parser.process(format!("\x1b[{y};3H\x1b[35m┃\x1b[0;45m  {line:<89}\x1b[0m").as_bytes());
        }
        for (cy, cx) in [
            (19, 5 + second.len() + 2),
            (19, 7),
            (19, 9),
            (18, 5),
            (18, 6),
        ] {
            parser.process(format!("\x1b[{};{}H", cy + 1, cx + 1).as_bytes());
            for width in [179, 138, 112, 80, 62, 30] {
                let fit = FittedView::new(parser.screen(), 36, width, None, None, false).unwrap();
                let mut visible = Vec::new();
                for (y, line) in fit.screen.rows(0, width).enumerate() {
                    let Some(text) = line.strip_prefix("  ┃") else {
                        continue;
                    };
                    let y = y as u16;
                    let color = |x| fit.screen.cell(y, x).unwrap().bgcolor();
                    let edge = (0..width)
                        .find(|&x| color(x) == vt100::Color::Idx(4))
                        .unwrap_or(width);
                    for x in 0..edge {
                        let expected = if (3..edge - 2).contains(&x) {
                            vt100::Color::Idx(5)
                        } else {
                            vt100::Color::Default
                        };
                        assert_eq!(color(x), expected, "width {width}, ({x},{y})");
                    }
                    let text = text.trim();
                    if !text.is_empty() && text != "Build · Model" {
                        visible.push(text.to_owned());
                    }
                    if let Some(i) = line.find("pane") {
                        assert_eq!(
                            fit.source(line[..i].chars().count() as u16, y),
                            Some(Position::new(5, 19))
                        );
                    }
                }
                assert_eq!(visible.join(" "), draft);
                assert!(!fit.screen.hide_cursor());
                let (y, x) = fit.screen.cursor_position();
                assert_eq!(fit.source(x, y), Some(Position::new(cx as u16, cy)));
                if width == 179 {
                    assert_eq!(visible, [draft.as_str()]);
                    assert_eq!(
                        usize::from(x),
                        cx + if cy == 19 { first.len() + 1 } else { 0 }
                    );
                }
            }
        }
    }

    #[test]
    fn shaded_messages_keep_their_edges_and_rewrap_inside_the_panel() {
        let first =
            "A shaded message keeps its background while the words follow the width of the current";
        let screen = |sidebar| {
            let mut parser = vt100::Parser::new(20, if sidebar { 138 } else { 96 }, 0);
            parser.process(b"\x1b[?1049h\x1b[?25l");
            if sidebar {
                for y in 1..=20 {
                    parser.process(format!("\x1b[{y};97H\x1b[44m\x1b[K\x1b[0m").as_bytes());
                }
            }
            for (y, text) in (6..).zip(["", first, "pane.", "A separate paragraph.", ""]) {
                parser.process(format!("\x1b[{y};3H\x1b[45m┃  {text:<89}\x1b[0m").as_bytes());
            }
            parser.process(
                b"\x1b[8;6H\x1b[45;1m\x1b]8;;https://example.org\x07pane.\x1b]8;;\x07\x1b[0m",
            );
            parser
        };
        for (sidebar, width) in [
            (true, 179),
            (true, 138),
            (true, 112),
            (true, 80),
            (true, 62),
            (false, 179),
            (false, 40),
        ] {
            let parser = screen(sidebar);
            let fit = FittedView::new(parser.screen(), 28, width, None, None, false).unwrap();
            let mut lines = Vec::new();
            let mut start = None;
            let mut end = None;
            for (y, line) in fit.screen.rows(0, width).enumerate() {
                if !line.starts_with("  ┃") {
                    continue;
                }
                let y = y as u16;
                let color = |x| fit.screen.cell(y, x).unwrap().bgcolor();
                let edge = (0..width)
                    .find(|&x| color(x) == vt100::Color::Idx(4))
                    .unwrap_or(width);
                for x in 0..edge {
                    let expected = if (2..edge - 2).contains(&x) {
                        vt100::Color::Idx(5)
                    } else {
                        vt100::Color::Default
                    };
                    assert_eq!(color(x), expected, "width {width}, cell ({x}, {y})");
                }
                let text = line.trim_start_matches("  ┃").trim();
                if !text.is_empty() {
                    lines.push(text.to_string());
                }
                if let Some(x) = line.find("A shaded") {
                    start = Some((line[..x].chars().count() as u16, y));
                }
                if let Some(x) = line.find("pane.") {
                    let x = line[..x].chars().count() as u16;
                    end = Some((x + 4, y));
                    assert_eq!(fit.source(x, y), Some(Position::new(5, 7)));
                    let cell = fit.screen.cell(y, x).unwrap();
                    assert!(cell.bold());
                    assert_eq!(cell.hyperlink(), Some("https://example.org"));
                }
            }
            assert_eq!(
                lines.join(" "),
                format!("{first} pane. A separate paragraph.")
            );
            assert_eq!(lines.last().unwrap(), "A separate paragraph.");
            if width != parser.screen().size().1 {
                let (x, y) = start.unwrap();
                let mut selection =
                    Selection::new(1, Rect::new(0, 0, width, 28), &fit.screen, x, y);
                fit.selection(&mut selection);
                let (x, y) = end.unwrap();
                selection.update(x, y);
                assert_eq!(selection.text(), format!("{first} pane."));
            }
            if width == 179 {
                assert_eq!(lines[0], format!("{first} pane."));
            }
        }
    }

    #[test]
    fn table_columns_wrap_together_beside_a_fixed_sidebar_on_small_and_large_viewers() {
        let mut parser = vt100::Parser::new(12, 96, 0);
        parser.process(b"\x1b[?1049h");
        for y in 1..=12 {
            parser.process(format!("\x1b[{y};73H\x1b[44m\x1b[K\x1b[0m").as_bytes());
        }
        let description = "A long description stays inside its table cell";
        let rule = |a, b, c| format!("  {a}{}{b}{}{c}", "─".repeat(46), "─".repeat(16));
        for (y, row) in [
            rule('┌', '┬', '┐'),
            format!("  │{description:<46}│{:<16}│", "ready"),
            rule('└', '┴', '┘'),
        ]
        .iter()
        .enumerate()
        {
            parser.process(format!("\x1b[{};1H{row}", y + 1).as_bytes());
        }
        parser.process(b"\x1b[1;75H\x1b[44mContext\x1b[0m\x1b[12;1Hinput> ");
        for width in [80, 140] {
            let fit = FittedView::new(parser.screen(), 16, width, None, None, false).unwrap();
            let sidebar = width - 24;
            let lines: Vec<_> = fit.screen.rows(0, sidebar).collect();
            let top = lines.iter().position(|r| r.contains('┌')).unwrap();
            let bottom = lines.iter().position(|r| r.contains('└')).unwrap();
            let edges = |s: &str, glyphs: &str| {
                s.chars()
                    .enumerate()
                    .filter_map(|(x, c)| glyphs.contains(c).then_some(x))
                    .collect::<Vec<_>>()
            };
            let walls = edges(&lines[top], "┌┬┐");
            assert_eq!(walls.len(), 3);
            assert_eq!(walls, edges(&lines[bottom], "└┴┘"));
            let mut words = Vec::new();
            for line in &lines[top + 1..bottom] {
                assert_eq!(edges(line, "│"), walls);
                words.extend(line.split('│').nth(1).unwrap().split_whitespace());
            }
            assert_eq!(words.join(" "), description);
            let (y, _) = fit
                .screen
                .rows(sidebar, 24)
                .enumerate()
                .find(|(_, r)| r.contains("Context"))
                .unwrap();
            assert_eq!(
                fit.source(sidebar + 2, y as u16),
                Some(Position::new(74, 0))
            );
            assert_eq!(
                fit.screen.cell(y as u16, width - 1).unwrap().bgcolor(),
                vt100::Color::Idx(4)
            );
        }
    }

    #[test]
    fn tables_reclaim_empty_margins_and_keep_editable_fields_when_they_stack() {
        for annotated in [false, true] {
            let mut parser = vt100::Parser::new(16, 110, 0);
            parser.process(b"\x1b[?1049h");
            for (y, row) in [
                format!("  ┌{}┬{}┐", "─".repeat(21), "─".repeat(10)),
                format!("  │{:<21}│{:<10}│", " field value", " done"),
                format!("  │{:<21}│{:<10}│", " flags", ""),
                format!("  └{}┴{}┘", "─".repeat(21), "─".repeat(10)),
            ]
            .iter()
            .enumerate()
            {
                parser.process(format!("\x1b[{};1H{row}", y + 1).as_bytes());
            }
            if annotated {
                parser.process(b"\x1b[2;48HNOTE");
            }
            // The last two caret positions are in trailing spaces and an empty field.
            for (native_y, native_x) in [(1, 6), (1, 18), (2, 28)] {
                parser.process(format!("\x1b[{};{}H", native_y + 1, native_x + 1).as_bytes());
                for width in [100, 80, 23, 7] {
                    let fit =
                        FittedView::new(parser.screen(), 16, width, None, None, false).unwrap();
                    assert!(
                        !fit.screen.hide_cursor(),
                        "width {width}, caret ({native_x},{native_y})"
                    );
                    let (y, x) = fit.screen.cursor_position();
                    assert_eq!(fit.source(x, y), Some(Position::new(native_x, native_y)));
                    let lines: Vec<_> = fit.screen.rows(0, width).collect();
                    if width >= 80 {
                        assert_eq!(
                            lines[..4],
                            parser.screen().rows(0, width).take(4).collect::<Vec<_>>()
                        );
                    } else if width == 7 {
                        assert!(lines.iter().all(|row| !row.contains('┌')));
                    } else if !annotated {
                        assert!(lines.iter().any(|row| row.contains('┌')));
                    }
                    if annotated {
                        let (row, line) = lines
                            .iter()
                            .enumerate()
                            .find(|(_, line)| line.contains("NOTE"))
                            .unwrap();
                        let column = line[..line.find("NOTE").unwrap()].chars().count();
                        assert_eq!(
                            fit.source(column as u16, row as u16),
                            Some(Position::new(47, 1))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn wrapped_panel_selection_copies_complete_words_and_plain_urls() {
        let sentence = "please copy these words from the linked terminal";
        let url =
            "https://example.org/docs/reading-this-linked-terminal/across-two-different-viewports";
        for side in [false, true] {
            let source_width = if side { 142 } else { 110 };
            let width = if side { 78 } else { 25 };
            let body = Rect::new(0, 0, width, 20);
            let mut parser = vt100::Parser::new(14, source_width, 0);
            parser.process(b"\x1b[?1049h\x1b[?25l\x1b[44m   Chat   \x1b[0m +");
            parser.process(format!("\x1b[4;3H{sentence}\x1b[6;3HVisit {url}").as_bytes());
            if side {
                for y in 2..=14 {
                    parser.process(
                        format!("\x1b[{y};111H\x1b[44m\x1b[K sidebar-item\x1b[0m").as_bytes(),
                    );
                }
            }
            let fit =
                FittedView::new(parser.screen(), body.height, width, None, None, false).unwrap();
            let lines: Vec<_> = fit.screen.rows(0, width).collect();
            let find = |word: &str| {
                lines
                    .iter()
                    .enumerate()
                    .find_map(|(y, line)| {
                        let x = line.find(word)?;
                        Some((line[..x].chars().count() as u16, y as u16))
                    })
                    .unwrap()
            };
            let select = |x, y| {
                let mut selection = Selection::new(1, body, &fit.screen, x, y);
                fit.selection(&mut selection);
                selection
            };
            let (x, y) = find("please");
            let (end, last) = find("terminal");
            let mut selection = select(x, y);
            selection.update(end + 7, last);
            assert_eq!(selection.text(), sentence);
            let (x, y) = find("https");
            let (end, last) = find("ports");
            assert!(last > y);
            let mut selection = select(end + 4, last);
            assert_eq!(selection.link().as_deref(), Some(url));
            selection.update(x, y);
            assert_eq!(selection.text(), url);
            if side {
                for (_, highlight) in selection.rows() {
                    assert!(highlight.end <= width - 24);
                }
                let (sidebar, y) = find("sidebar-item");
                let mut across = select(x, y);
                across.update(sidebar + 6, y);
                assert!(across.text().ends_with("sidebar"));
            }
        }
    }

    #[test]
    fn side_by_side_panels_reveal_the_focused_cursor_without_shifting_an_unfocused_sidebar() {
        let mut parser = vt100::Parser::new(36, 120, 0);
        parser.process(b"\x1b[?1049h");
        for y in 1..=36 {
            parser.process(
                format!(
                    "\x1b[{y};1Htranscript #{y}\x1b[{y};87H\x1b[44m\x1b[K sidebar item {y}\x1b[0m"
                )
                .as_bytes(),
            );
        }
        for (native_y, native_x, first_item) in [(31, 90, 19), (4, 90, 1), (31, 4, 1)] {
            parser.process(format!("\x1b[{};{}H", native_y + 1, native_x + 1).as_bytes());
            let fit = FittedView::new(parser.screen(), 14, 88, None, None, false).unwrap();
            assert!(!fit.screen.hide_cursor());
            let (y, x) = fit.screen.cursor_position();
            assert_eq!(fit.source(x, y), Some(Position::new(native_x, native_y)));
            assert!(
                fit.screen
                    .rows(0, 88)
                    .next()
                    .unwrap()
                    .ends_with(&format!("sidebar item {first_item}"))
            );
        }
    }

    #[test]
    fn soft_wrapped_unicode_reflows_with_its_styles_links_and_copy_text() {
        let mut parser = vt100::Parser::new(4, 11, 0);
        let text = "abc界e\u{301}fghijklmno";
        parser.process(
            format!("\x1b[1m\x1b]8;;https://example.org\x07{text}\x1b]8;;\x07").as_bytes(),
        );
        assert!(parser.screen().row_wrapped(0));
        let body = Rect::new(0, 0, 4, 9);
        let fit =
            FittedView::new(parser.screen(), body.height, body.width, None, None, false).unwrap();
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
        let fit = FittedView::new(parser.screen(), 3, 14, None, None, false).unwrap();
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
    fn a_picker_keeps_its_frame_and_focus_below_a_wider_section_on_either_buffer() {
        for alternate in [false, true] {
            let mut parser = vt100::Parser::new(11, 46, 0);
            if alternate {
                parser.process(b"\x1b[?1049h");
            }
            parser.process(b"\x1b[?25l0123456789012345678901234567890123456789012345\r\nsecond line\r\nthird line");
            parser.process(format!("\x1b[5;6H╭{}╮\x1b[6;6H│ ❯ First\x1b[6;40H│\x1b[7;6H│   Second\x1b[7;40H│\x1b[8;6H╰{}╯\x1b[11;5HEsc closes picker", "─".repeat(33), "─".repeat(33)).as_bytes());
            let view = FittedView::new(parser.screen(), 5, 22, None, None, false).unwrap();
            let lines: Vec<_> = view.screen.rows(0, 22).collect();
            let first = lines.iter().position(|s| s.contains("❯ First")).unwrap();
            assert!(lines[first + 1].contains("Second"));
            let edges: Vec<_> = (first - 1..=first + 2)
                .map(|y| {
                    (0..22)
                        .rev()
                        .find(|&x| {
                            matches!(
                                view.screen.cell(y as u16, x).unwrap().contents(),
                                "╮" | "│" | "╯"
                            )
                        })
                        .unwrap()
                })
                .collect();
            assert_eq!(edges, vec![edges[0]; 4]);
            assert_eq!(
                view.source(edges[0], first as u16),
                Some(Position::new(39, 5))
            );
        }
    }

    #[test]
    fn a_painted_model_picker_keeps_its_header_choices_and_footer_aligned() {
        use unicode_width::UnicodeWidthStr;

        let mut parser = vt100::Parser::new(44, 210, 0);
        parser.process(b"\x1b[?1049h\x1b[48;5;233m\x1b[2J\x1b[0m");
        for y in 1..=44 {
            parser.process(format!("\x1b[{y};209H\x1b[48;5;234m█\x1b[0m").as_bytes());
        }
        for y in 8..=34 {
            let (color, text) = match y {
                9 => (
                    235,
                    "    Search models                                    esc",
                ),
                12 => (237, "┃   Selected Model"),
                13 => (235, "    Other Model"),
                33 => (
                    236,
                    "    connect integration ctrl+a           favorite ctrl+f",
                ),
                32 | 34 => (236, ""),
                _ => (235, ""),
            };
            let padding = 60 - UnicodeWidthStr::width(text);
            parser.process(
                format!(
                    "\x1b[{y};76H\x1b[48;5;{color}m{text}{}\x1b[0m",
                    " ".repeat(padding)
                )
                .as_bytes(),
            );
        }
        parser.process(b"\x1b[9;80H");

        for (height, width) in [(44, 170), (38, 88), (30, 66), (48, 230)] {
            let fit = FittedView::new(parser.screen(), height, width, None, None, false).unwrap();
            let (y, x) = fit.screen.cursor_position();
            assert_eq!(fit.source(x, y), Some(Position::new(79, 8)));
            let lines: Vec<_> = fit.screen.rows(0, width).collect();
            let col = usize::from(x);
            assert!(lines[usize::from(y)][col..].starts_with("Search models"));
            assert!(lines[usize::from(y) + 3].contains("Selected Model"));
            assert!(lines[usize::from(y) + 4][col..].starts_with("Other Model"));
            assert!(lines[usize::from(y) + 24][col..].starts_with("connect integration ctrl+a"));
            for (row, color) in [(y, 235), (y + 3, 237), (y + 24, 236)] {
                for edge in [x - 4, x + 55] {
                    assert_eq!(
                        fit.screen.cell(row, edge).unwrap().bgcolor(),
                        vt100::Color::Idx(color)
                    );
                }
            }
        }
        let narrow = FittedView::new(parser.screen(), 38, 38, None, Some(22), false).unwrap();
        assert!(narrow.screen.contents().contains("favorite ctrl+f"));
        assert_eq!(narrow.columns(), Some((22, 22)));
    }

    #[test]
    fn opencode_slash_choices_and_status_stay_on_single_rows() {
        let mut parser = vt100::Parser::new(44, 150, 0);
        parser.process(b"\x1b[?1049h");
        let items = [
            (24, "/models", "Switch model"),
            (25, "/variants", "Switch model variant"),
            (
                25,
                "/automation",
                "Create an automation, or list, pause, resume and delete this project's automations",
            ),
            (
                25,
                "/btw",
                "One-shot answer from the session's context without adding to the conversation",
            ),
        ];
        for (index, &(color, command, details)) in items.iter().enumerate() {
            let text = format!(" {command:<16}{details}");
            parser.process(
                format!(
                    "\x1b[{};3H┃\x1b[48;5;{color}m{text:<144}\x1b[0m┃",
                    33 + index
                )
                .as_bytes(),
            );
        }
        for (y, text) in (37..=40).zip(["", "/mod", "", "Build"]) {
            parser.process(format!("\x1b[{y};3H┃\x1b[48;5;25m  {text:<143}\x1b[0m").as_bytes());
        }
        parser.process(
            format!(
                "\x1b[41;3H╹{}\x1b[42;3H{:<107}shift+tab agents  ctrl+p commands\x1b[38;10H",
                "▀".repeat(145),
                "/home/example/development/a-very-long-project-checkout:feature-branch",
            )
            .as_bytes(),
        );

        for width in [60, 74, 176] {
            let view = FittedView::new(parser.screen(), 32, width, None, None, false).unwrap();
            let lines: Vec<_> = view.screen.rows(0, width).collect();
            let first = lines
                .iter()
                .position(|line| line.contains("/models"))
                .unwrap();
            for (index, &(color, command, _)) in items.iter().enumerate() {
                let y = (first + index) as u16;
                assert!(lines[usize::from(y)].contains(command));
                assert_eq!(view.screen.cell(y, width - 3).unwrap().contents(), "┃");
                assert_eq!(
                    view.screen.cell(y, width - 4).unwrap().bgcolor(),
                    vt100::Color::Idx(color)
                );
                assert_eq!(
                    view.source(width - 3, y),
                    Some(Position::new(147, 32 + index as u16))
                );
            }
            let status = lines
                .iter()
                .find(|line| line.contains("feature-branch"))
                .unwrap();
            assert!(status.contains("ctrl+p commands"));
            let (y, x) = view.screen.cursor_position();
            assert_eq!(view.source(x, y), Some(Position::new(9, 37)));
            assert!(lines[usize::from(y)].contains("/mod"));
        }
    }

    #[test]
    fn wide_transcript_tables_keep_their_inset_and_wrap_ids_at_delimiters() {
        let mut parser = vt100::Parser::new(16, 110, 0);
        parser.process(b"\x1b[?1049h");
        let model = "us.example.first-model.longer-version-1";
        for (y, row) in [
            format!("     ┌{}┬{}┐", "─".repeat(42), "─".repeat(48)),
            format!("     │ {:<41}│ {model:<47}│", "Gateway model identifier"),
            format!("     └{}┴{}┘", "─".repeat(42), "─".repeat(48)),
        ]
        .iter()
        .enumerate()
        {
            parser.process(format!("\x1b[{};1H{row}", y + 1).as_bytes());
        }
        parser.process(b"\x1b[15;1Hinput> ");
        let view = FittedView::new(parser.screen(), 16, 52, None, None, false).unwrap();
        let lines: Vec<_> = view.screen.rows(0, 52).collect();
        assert!(lines.iter().any(|row| row.starts_with("     ┌")));
        let pieces: Vec<_> = lines
            .iter()
            .filter_map(|row| row.split('│').nth(2))
            .map(str::trim)
            .filter(|field| !field.is_empty())
            .collect();
        assert!(pieces.len() > 1);
        assert!(
            pieces[..pieces.len() - 1]
                .iter()
                .all(|part| part.ends_with(['.', '-']))
        );
        assert_eq!(pieces.concat(), model);
    }

    #[test]
    fn dense_grid_preserves_wide_glyph_boundaries_and_original_history_columns() {
        let mut parser = vt100::Parser::new(4, 16, 8);
        parser.process("history-01234567\r\n\r\n\r\n\r\n\x1b[H0123456789abcdef\x1b[2;1H│ 界abcdefg   │\x1b[3;1H│ right      │".as_bytes());
        let clipped = FittedView::new(parser.screen(), 4, 7, None, Some(3), false).unwrap();
        assert_eq!(clipped.screen.cell(1, 0).unwrap().contents(), "");
        assert_eq!(clipped.source(0, 1), None);
        assert_eq!(clipped.source(1, 1), Some(Position::new(4, 1)));
        let history =
            FittedView::new(parser.screen(), 4, 7, Some(usize::MAX), Some(8), false).unwrap();
        assert_eq!(history.screen.rows(0, 7).next().unwrap(), "0123456");
        assert_eq!(history.source(3, 0), None);
    }

    #[test]
    fn rewrapping_code_keeps_leading_indentation_and_normal_word_spaces() {
        let mut parser = vt100::Parser::new(4, 40, 0);
        let code = "        print('a   long sentence here')";
        parser.process(code.as_bytes());
        let fit = FittedView::new(parser.screen(), 5, 19, None, None, false).unwrap();
        assert_eq!(fit.screen.contents(), code);
    }

    #[test]
    fn shorter_chat_keeps_turn_separators_and_earlier_turns_scroll_into_view() {
        let mut parser = vt100::Parser::new(9, 60, 0);
        parser.process("• First reply\r\n\r\n• Edited main.rs\r\n\r\n• Second reply\r\n\r\n› Next question\r\n\r\nask> ".as_bytes());
        let source = parser.screen();
        for codex in [false, true] {
            let fit = FittedView::new(source, 5, 32, None, None, codex).unwrap();
            assert_eq!(
                fit.screen.contents(),
                "• Second reply\n\n› Next question\n\nask> "
            );
            assert_eq!(fit.screen.cursor_position(), (4, 5));
            let top = FittedView::new(source, 5, 32, Some(fit.max_offset), None, codex).unwrap();
            assert_eq!(
                top.screen.contents(),
                "• First reply\n\n• Edited main.rs\n\n• Second reply"
            );
        }
    }

    #[test]
    fn numbered_patch_rows_keep_one_gutter_their_color_and_the_original_copy_text() {
        let mut parser = vt100::Parser::new(4, 84, 0);
        let patch = "    58 +    return  wide界_value and more words here";
        parser.process(
            format!(
                "\x1b[42m\x1b[K{patch}\x1b[0m\r\n\x1b[41m\x1b[K    59 -next\x1b[0m\r\n\r\nask> "
            )
            .as_bytes(),
        );
        let body = Rect::new(0, 0, 24, 9);
        let fit =
            FittedView::new(parser.screen(), body.height, body.width, None, None, true).unwrap();
        let shown: Vec<_> = fit.screen.rows(0, body.width).collect();
        let first = shown.iter().position(|line| line.contains("58 +")).unwrap();
        let next = shown.iter().position(|line| line.contains("59 -")).unwrap();
        assert!(next > first + 1);
        for (i, line) in shown.iter().enumerate().take(next).skip(first + 1) {
            assert!(line.starts_with("        ") && !line.trim().is_empty());
            assert_eq!(fit.source(7, i as u16), None);
            assert_eq!(
                fit.screen.cell(i as u16, body.width - 1).unwrap().bgcolor(),
                vt100::Color::Idx(2)
            );
        }
        let last = next as u16 - 1;
        let mut selection = Selection::new(1, body, &fit.screen, 0, first as u16);
        fit.selection(&mut selection);
        selection.update(body.width - 1, last);
        assert_eq!(selection.text(), patch);
        let last_x =
            unicode_width::UnicodeWidthStr::width(shown[usize::from(last)].trim_end()) as u16 - 1;
        assert_eq!(
            fit.source(last_x, last),
            Some(Position::new(
                unicode_width::UnicodeWidthStr::width(patch) as u16 - 1,
                0
            ))
        );
    }

    #[test]
    fn a_larger_view_stretches_the_frame_and_keeps_new_cells_out_of_mouse_input() {
        let mut parser = vt100::Parser::new(5, 20, 0);
        parser.process(format!("\x1b[?1049h╭{}╮\x1b[2;1H│\x1b[2;20H│\x1b[3;1H│\x1b[3;20H│\x1b[4;1H│\x1b[4;20H│\x1b[5;1Hask>\x1b[5;16H[Tab]\x1b[5;6H", "─".repeat(18)).as_bytes());
        let fit = FittedView::new(parser.screen(), 9, 39, None, None, false).unwrap();
        let rows: Vec<_> = fit.screen.rows(0, 39).collect();
        assert_eq!(rows[0], format!("╭{}╮", "─".repeat(37)));
        for line in &rows[1..8] {
            assert_eq!(*line, format!("│{}│", " ".repeat(37)));
        }
        assert_eq!(fit.screen.cursor_position(), (8, 5));
        assert!(rows[8].ends_with("[Tab]"));
        assert_eq!(fit.source(38, 8), Some(Position::new(19, 4)));
        assert_eq!(fit.source(12, 8), None);
        assert_eq!(fit.source(38, 6), None);
    }

    #[test]
    fn a_codex_transcript_with_hard_wraps_uses_the_viewers_word_boundaries_and_background() {
        let mut parser = vt100::Parser::new(12, 52, 12);
        // Codex prints EL, a two-column prefix and CRLF on every application-wrapped row.
        // The host and two viewer widths have different word breaks for this message.
        parser.process(b"\x1b[48;5;238m\x1b[K\x1b[1;2m");
        parser.process("› ".as_bytes());
        parser.process(b"\x1b[22mThe river bends around the garden and the yellow\r\n\x1b[K  flowers grow beside the old bridge. The boats\r\n\x1b[K  float towards the village in the afternoon.\x1b[0m\r\n\r\n");
        parser.process(b"  A separate paragraph.\r\n    code    aligned\r\n  - another item\x1b[12;1Hask> \x1b[12;49H[OK]\x1b[12;6H");
        assert!(recognizable_codex(parser.screen()));
        for (width, expected) in [
            (
                37,
                vec![
                    "› The river bends around the garden",
                    "  and the yellow flowers grow beside",
                    "  the old bridge. The boats float",
                    "  towards the village in the",
                    "  afternoon.",
                ],
            ),
            (
                30,
                vec![
                    "› The river bends around the",
                    "  garden and the yellow",
                    "  flowers grow beside the old",
                    "  bridge. The boats float",
                    "  towards the village in the",
                    "  afternoon.",
                ],
            ),
        ] {
            let body = Rect::new(0, 0, width, 14);
            let fit =
                FittedView::new(parser.screen(), body.height, width, None, None, true).unwrap();
            let mut rows = fit.screen.rows(0, width);
            for (y, expected) in expected.iter().enumerate() {
                assert_eq!(rows.next().unwrap().trim_end(), *expected);
                assert_eq!(
                    fit.screen.cell(y as u16, width - 1).unwrap().bgcolor(),
                    vt100::Color::Idx(238)
                );
            }
            assert!(rows.any(|line| line.trim_end() == "  A separate paragraph."));
            assert!(rows.any(|line| line.trim_end() == "    code    aligned"));
            assert!(rows.any(|line| line.trim_end() == "  - another item"));
            let last = expected.len() as u16 - 1;
            let mut selection = Selection::new(1, body, &fit.screen, 0, 0);
            fit.selection(&mut selection);
            selection.update(width - 1, last);
            assert_eq!(
                selection.text(),
                "› The river bends around the garden and the yellow flowers grow beside the old bridge. The boats float towards the village in the afternoon."
            );
            assert_eq!(fit.source(2, last), Some(Position::new(35, 2)));
            assert_eq!(fit.source(0, last), None);
            let (y, x) = fit.screen.cursor_position();
            assert_eq!(x, 5);
            assert_eq!(fit.source(width - 1, y), Some(Position::new(51, 11)));
        }
    }

    #[test]
    fn a_codex_banner_keeps_chat_reflow_until_focus_moves_to_a_picker() {
        let mut parser = vt100::Parser::new(10, 46, 0);
        parser.process("\x1b[?1049h╭── Codex ──╮\r\n╰───────────╯\r\n• The project has several long descriptive\r\n  names here.\x1b[10;1H› ".as_bytes());
        let fit = |parser: &vt100::Parser| {
            FittedView::new(parser.screen(), 8, 25, None, None, true).unwrap()
        };
        let chat = fit(&parser);
        assert!(chat.columns().is_none());
        assert!(
            chat.screen
                .rows(0, 25)
                .any(|s| s.contains("descriptive names"))
        );
        parser.process("\x1b[?25l\x1b[4;7H❯ Select model".as_bytes());
        assert!(fit(&parser).columns().is_some());
    }

    #[test]
    fn codex_reflows_later_paragraphs_and_question_headings_inside_a_turn() {
        let mut parser = vt100::Parser::new(8, 90, 0);
        let paragraph =
            "The second paragraph stays together even when the original fits on one line.";
        let question = "Which projects should appear in the next report?";
        parser.process(
            format!("• First paragraph.\r\n\r\n  {paragraph}\r\n\r\n? {question}\r\n\x1b[8;1H› ")
                .as_bytes(),
        );
        let body = Rect::new(0, 0, 27, 13);
        let fit =
            FittedView::new(parser.screen(), body.height, body.width, None, None, true).unwrap();
        let rows: Vec<_> = fit.screen.rows(0, body.width).collect();
        let y = rows
            .iter()
            .position(|s| s.trim() == "The second paragraph")
            .unwrap();
        assert_eq!(rows[y + 1].trim_end(), "  stays together even when");
        assert_eq!(rows[y + 2].trim_end(), "  the original fits on one");
        assert_eq!(rows[y + 3].trim_end(), "  line.");
        assert!(
            rows.iter()
                .any(|s| s.trim_end() == "? Which projects should")
        );
        assert!(rows.iter().any(|s| s.trim_end() == "  appear in the next"));
        let mut selection = Selection::new(1, body, &fit.screen, 2, y as u16);
        fit.selection(&mut selection);
        selection.update(body.width - 1, y as u16 + 3);
        assert_eq!(selection.text(), paragraph);
        assert_eq!(fit.source(0, y as u16 + 1), None);
        assert_eq!(fit.source(2, y as u16 + 1), Some(Position::new(23, 2)));
    }

    #[test]
    fn codex_disclosure_controls_keep_one_clickable_row_at_the_viewer_width() {
        for marker in ["▸", "▾", "⌕"] {
            let mut parser = vt100::Parser::new(6, 80, 0);
            parser.process(format!("• A reply.\r\n\x1b[2m    {marker} 3 tool calls · search through the entire repository\x1b[0m\r\n  After the tools.\x1b[6;1H› ").as_bytes());
            let fit = FittedView::new(parser.screen(), 6, 25, None, None, true).unwrap();
            let rows: Vec<_> = fit.screen.rows(0, 25).collect();
            let y = rows.iter().position(|s| s.contains(marker)).unwrap();
            assert_eq!(
                rows[y].trim_end(),
                format!("    {marker} 3 tool calls · sear")
            );
            assert_eq!(rows[y + 1].trim(), "After the tools.");
            assert_eq!(fit.source(4, y as u16), Some(Position::new(4, 1)));
            assert!(fit.screen.cell(y as u16, 4).unwrap().dim());
            assert!(!fit.screen.visible_rows().nth(y).unwrap().wrapped());
        }
    }

    #[test]
    fn codex_list_items_keep_their_hanging_indent_and_spacing_in_both_directions() {
        for (marker, next) in [("•", "•"), ("9.", "10.")] {
            let prefix = format!("  {marker} ");
            let indent = " ".repeat(prefix.chars().count());
            let item = format!("{prefix}First item has several words to wrap.");
            let sibling = format!("  {next} Second item.");
            let mut host = vt100::Parser::new(10, 64, 0);
            host.process(format!("• Reply.\r\n{item}\r\n{sibling}\x1b[10;1H› ").as_bytes());
            let body = Rect::new(0, 0, 22, 10);
            let fit =
                FittedView::new(host.screen(), body.height, body.width, None, None, true).unwrap();
            let rows: Vec<_> = fit
                .screen
                .rows(0, body.width)
                .map(|s| s.trim_end().to_owned())
                .collect();
            let y = rows
                .iter()
                .position(|s| s == &format!("{prefix}First item has"))
                .unwrap();
            assert_eq!(
                &rows[y + 1..y + 5],
                [
                    format!("{indent}several words to"),
                    format!("{indent}wrap."),
                    String::new(),
                    sibling.clone()
                ]
            );
            let x = indent.len() as u16;
            assert_eq!(fit.source(1, y as u16 + 1), None);
            assert_eq!(fit.source(x, y as u16 + 1), Some(Position::new(x + 15, 1)));
            assert_eq!(fit.source(0, y as u16 + 3), None);
            let mut selection = Selection::new(1, body, &fit.screen, 2, y as u16);
            fit.selection(&mut selection);
            selection.update(body.width - 1, y as u16 + 2);
            assert_eq!(selection.text(), item.trim_start());

            for (gap, keeps_gap) in [("\r\n\r\n", false), ("\r\n\r\n\r\n", true)] {
                let mut host = vt100::Parser::new(10, body.width, 0);
                host.process(format!("• Reply.\r\n{prefix}First item has\r\n{indent}several words to\r\n{indent}wrap.{gap}{sibling}\x1b[10;1H› ").as_bytes());
                let fit = FittedView::new(host.screen(), 10, 64, None, None, true).unwrap();
                let rows: Vec<_> = fit
                    .screen
                    .rows(0, 64)
                    .map(|s| s.trim_end().to_owned())
                    .collect();
                let first = rows.iter().position(|s| *s == item).unwrap();
                let second = rows.iter().position(|s| *s == sibling).unwrap();
                assert_eq!(second > first + 1, keeps_gap);
            }
        }
    }

    #[test]
    fn unmarked_code_at_the_source_margin_keeps_its_explicit_newline() {
        let first = "  value = compute_result(index);";
        let second = "  return value;";
        let mut parser = vt100::Parser::new(6, first.len() as u16 + 1, 0);
        parser.process(format!("{first}\r\n{second}\x1b[6;1H").as_bytes());
        let fit = FittedView::new(parser.screen(), 7, 17, None, None, true).unwrap();
        assert!(
            fit.screen
                .contents()
                .contains(&format!("{first}\n{second}"))
        );
    }

    #[test]
    fn scrollback_cells_have_no_live_mouse_target() {
        let mut parser = vt100::Parser::new(3, 8, 8);
        parser.process(b"old row\r\nother\r\nactive\r\nlast");
        let fit = FittedView::new(parser.screen(), 2, 4, Some(usize::MAX), None, false).unwrap();
        assert!(fit.screen.contents().starts_with("old row"));
        assert_eq!(fit.source(0, 0), None);
    }

    #[test]
    fn frozen_history_windows_preserve_cells_wraps_selection_and_source_coordinates() {
        let mut parser = vt100::Parser::new(8, 54, 160);
        for i in 0..100 {
            parser.process(format!("• Entry {i:03} with \x1b[36mwide 界\x1b[0m words and \x1b]8;;https://example.org\x07a link\x1b]8;;\x07.\r\n").as_bytes());
        }
        let source = parser.screen();
        let mut held = ReadingScreen::new(source);
        let mut check = |height, width, offset, codex| {
            let expected =
                FittedView::new(source, height, width, Some(offset), None, codex).unwrap();
            let actual = held.fit((height, width), offset, None, codex).unwrap();
            let scroll = |v: &FittedView| (v.offset, v.max_offset, v.native_offset);
            assert_eq!(scroll(&actual), scroll(&expected));
            assert!(actual.matches(height, width, Some(offset), None));
            assert_eq!(actual.screen.hide_cursor(), expected.screen.hide_cursor());
            assert_eq!(
                actual.screen.cursor_position(),
                expected.screen.cursor_position()
            );
            for (a, b) in actual
                .screen
                .visible_rows()
                .zip(expected.screen.visible_rows())
            {
                assert_eq!(a.as_slice(), b.as_slice());
                assert_eq!(a.wrapped(), b.wrapped());
            }
            for y in 0..height {
                for x in 0..width {
                    assert_eq!(actual.source(x, y), expected.source(x, y));
                    assert_eq!(actual.wheel_source(x, y), expected.wheel_source(x, y));
                }
            }
            let copy = |v: &FittedView| {
                let mut selection =
                    Selection::new(1, Rect::new(0, 0, width, height), &v.screen, 1, 0);
                v.selection(&mut selection);
                selection.update(width - 1, height - 1);
                selection.text()
            };
            assert_eq!(copy(&actual), copy(&expected));
            held.window.as_ref().map(|window| {
                assert!(window.rows.len() <= 3 * usize::from(height));
                window.first
            })
        };
        let near = check(5, 19, 6, false).unwrap();
        assert_eq!(check(5, 19, 9, false), Some(near));
        let far = check(5, 19, 80, false).unwrap();
        assert_ne!(far, near);
        assert_eq!(check(5, 19, 76, false), Some(far));
        assert_eq!(check(5, 19, usize::MAX, false), Some(0));
        check(5, 19, 1, false);
        check(5, 13, 2, false);
        check(9, 13, 3, false);
        let transcript = check(9, 13, 7, true).unwrap();
        assert_eq!(check(9, 13, 13, true), Some(transcript));
        assert_eq!(check(9, 13, 0, true), None);
    }
}
