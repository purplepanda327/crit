//! Cursor-addressed screens can have several independent columns on the same physical row.
//! Find continuous panel edges on the whole screen, then lay out text inside each region.

use super::{CellMap, FittedView, Layout, ViewRow, blank};
use ratatui::layout::Rect;
use std::ops::Range;

mod cards;
mod centered;
mod opencode;
mod tabs;

struct Grid<'a> {
    screen: &'a vt100::Screen,
    rows: Vec<&'a [vt100::Cell]>,
    cursor: Option<(usize, u16)>,
}

struct Band {
    rows: Range<usize>,
    edges: Vec<usize>,
}

pub(super) fn fit(
    screen: &vt100::Screen,
    height: u16,
    width: u16,
    offset: Option<usize>,
) -> Option<FittedView> {
    let (h, w) = screen.size();
    let grid = Grid {
        screen,
        rows: screen.visible_rows().map(vt100::Row::as_slice).collect(),
        cursor: (!screen.hide_cursor()).then(|| {
            let (y, x) = screen.cursor_position();
            (usize::from(y), x.min(w - 1))
        }),
    };
    let cols = 0..usize::from(w);
    // A tab edge can line up exactly with the sidebar below it. Identify fixed
    // application chrome before looking for vertical seams in the content.
    let tabs = screen
        .alternate_screen()
        .then(|| tabs::TabBar::read(grid.rows[0]))
        .flatten();
    let pinned = usize::from(tabs.is_some());
    let tab_controls = tabs.as_ref().map(tabs::TabBar::controls_end);
    let full = pinned..usize::from(h);
    let band = grid.band(&full);
    if screen.alternate_screen()
        && tabs.is_none()
        && band.is_none()
        && let Some((rows, scroll)) = grid.centered(height, width, offset)
    {
        return Some(project(screen, width, rows, offset, scroll, None, 0..0));
    }
    if tabs.is_none()
        && band.is_none()
        && grid.composer(&full, &cols) == full.end
        && !full
            .clone()
            .any(|y| grid.table(y, &cols).is_some() || grid.card_body(y, &cols).is_some())
    {
        return None;
    }

    let band = band.unwrap_or_else(|| Band {
        rows: full.clone(),
        edges: vec![0, cols.end],
    });
    let mut header: Vec<_> = tabs
        .into_iter()
        .map(|tabs| tabs.fit(width, grid.cursor))
        .collect();
    header.extend(grid.flow(full.start..band.rows.start, cols.clone(), width));
    let mut footer = grid.flow(band.rows.end..full.end, cols, width);
    // A short split must still have at least one row for the application.
    let chrome = (usize::from(height) - 1).max(pinned);
    header.truncate(header.len().min(chrome.div_ceil(2)));
    let footer_start = footer.len().saturating_sub(chrome - header.len());
    footer.drain(..footer_start);
    let space = usize::from(height) - header.len() - footer.len();
    let sources: Vec<_> = band.edges.windows(2).map(|p| p[0]..p[1]).collect();
    let sizes: Vec<_> = sources.iter().map(Range::len).collect();
    let primary = sizes.iter().enumerate().max_by_key(|(_, n)| *n)?.0;
    let mut scroll = PanelScroll::default();
    let body = Rect::new(0, header.len() as u16, width, space as u16);
    let min_side_by_side: usize = sizes
        .iter()
        .enumerate()
        .map(|(i, &size)| size.min(if i == primary { 54 } else { 24 }))
        .sum();
    let side_by_side = sources.len() > 1 && usize::from(width) >= min_side_by_side;
    let split_rows = if side_by_side {
        body.y..body.bottom()
    } else {
        0..0
    };
    let mut body = if !side_by_side {
        // A phone-sized split reads stacked panels at full width. Put the active
        // region last so its input stays visible. The other panels are in scrollback.
        let active = grid
            .cursor
            .and_then(|(_, x)| sources.iter().position(|r| r.contains(&usize::from(x))))
            .unwrap_or(primary);
        let mut rows = Vec::new();
        for i in (0..sources.len()).filter(|&i| i != active) {
            let mut panel = grid.flow(band.rows.clone(), sources[i].clone(), width);
            panel.retain(|row| !row.padding);
            rows.extend(panel);
        }
        grid.main_panel(
            &band.rows,
            &sources[active],
            body,
            rows,
            offset,
            &mut scroll,
        )
    } else {
        let widths = panel_widths(&sizes, width);
        let mut rows: Vec<_> = (0..space).map(|_| ViewRow::new()).collect();
        let mut x = 0;
        for (i, (source, panel_width)) in sources.iter().zip(widths).enumerate() {
            let region = Rect::new(x, body.y, panel_width, body.height);
            let positioned = if i == primary {
                grid.main_panel(&band.rows, source, region, Vec::new(), offset, &mut scroll)
            } else {
                let panel = grid.flow(band.rows.clone(), source.clone(), panel_width);
                place(panel, space, None, false).0
            };
            for (row, part) in rows.iter_mut().zip(positioned) {
                row.add_part(panel_width, part);
            }
            x += panel_width;
        }
        rows
    };
    header.append(&mut body);
    header.append(&mut footer);
    Some(project(
        screen,
        width,
        header,
        offset,
        scroll,
        tab_controls,
        split_rows,
    ))
}

fn project(
    screen: &vt100::Screen,
    width: u16,
    rows: Vec<ViewRow>,
    offset: Option<usize>,
    scroll: PanelScroll,
    tab_controls: Option<u16>,
    split_rows: Range<u16>,
) -> FittedView {
    let cursor = (offset.unwrap_or(0) == 0)
        .then(|| {
            rows.iter()
                .zip(0..)
                .find_map(|(row, y)| row.cursor.map(|x| (y, x)))
        })
        .flatten();
    let displayed = screen.project(
        rows.len() as u16,
        width,
        cursor,
        |y, x| rows[usize::from(y)].cell(x),
        |y| rows[usize::from(y)].wrapped,
    );
    FittedView {
        screen: displayed,
        map: CellMap::Lines { rows, split_rows },
        source_size: screen.size(),
        history: 0,
        requested_offset: offset,
        requested_column: None,
        offset: scroll.offset,
        max_offset: scroll.max_offset,
        native_offset: 0,
        scroll_body: Some(scroll.area),
        tab_controls,
    }
}

impl Grid<'_> {
    /// A bottom input box has a continuous painted band around the cursor or a
    /// vertical border in its left gutter. Only that box and its status rows
    /// stay pinned. A cursor in an editor's document can scroll with the text.
    fn composer(&self, rows: &Range<usize>, cols: &Range<usize>) -> usize {
        let Some((y, x)) = self.cursor else {
            return rows.end;
        };
        let x = usize::from(x);
        if !rows.contains(&y) || !cols.contains(&x) || rows.end - y > rows.len().div_ceil(4).max(3)
        {
            return rows.end;
        }
        let cells = self.rows[y];
        let color = cells[x].bgcolor();
        let border = (cols.start..(cols.start + 5).min(x)).find(|&c| {
            matches!(cells[c].contents(), "┃" | "│" | "║")
                && ((y > rows.start && self.rows[y - 1][c].contents() == cells[c].contents())
                    || (y + 1 < rows.end && self.rows[y + 1][c].contents() == cells[c].contents()))
        });
        let boxed = |r: usize| {
            let cells = self.rows[r];
            border.is_some_and(|c| cells[c].contents() == self.rows[y][c].contents())
                || (cells[x].bgcolor() == color
                    && cells[cols.start].bgcolor() != color
                    && cells[cols.clone()]
                        .iter()
                        .filter(|c| c.bgcolor() == color)
                        .count()
                        >= cols.len() / 2)
        };
        if !boxed(y) {
            return rows.end;
        }
        (rows.start..y)
            .rev()
            .find(|&r| !boxed(r))
            .map_or(rows.start, |r| r + 1)
    }

    fn main_panel(
        &self,
        rows: &Range<usize>,
        cols: &Range<usize>,
        area: Rect,
        mut content: Vec<ViewRow>,
        offset: Option<usize>,
        scroll: &mut PanelScroll,
    ) -> Vec<ViewRow> {
        let input = self.composer(rows, cols);
        let mut footer = self.flow(input..rows.end, cols.clone(), area.width);
        let space = usize::from(area.height);
        if footer.len() >= space {
            // Even a very short split keeps the cursor inside the visible composer.
            let available = space.saturating_sub(1);
            let top = footer.len().saturating_sub(available).min(
                footer
                    .iter()
                    .position(|r| r.cursor.is_some())
                    .unwrap_or(usize::MAX),
            );
            footer = footer.into_iter().skip(top).take(available).collect();
        }
        content.extend(self.flow(rows.start..input, cols.clone(), area.width));
        let height = space - footer.len();
        if input < rows.end
            && let Some(last) = content.iter().rposition(|row| !row.padding)
        {
            // Keep at most one trailing padding row. Any room left after
            // reflow belongs above the oldest visible message.
            let mut filler = ViewRow::new();
            filler.fill = content
                .get(last + 1)
                .and_then(|row| row.cell(0))
                .filter(|&(y, x)| blank(&self.rows[y][usize::from(x)]));
            filler.synthetic = true;
            content.truncate(last + 2);
            let extra = height.saturating_sub(content.len());
            content.splice(..0, std::iter::repeat_n(filler, extra));
        }
        let (mut visible, from_bottom, maximum) = place(content, height, offset, true);
        scroll.area = Rect::new(area.x, area.y, area.width, height as u16);
        scroll.offset = from_bottom;
        scroll.max_offset = maximum;
        visible.append(&mut footer);
        visible
    }
    fn band(&self, rows: &Range<usize>) -> Option<Band> {
        let w = self.rows.first()?.len();
        let mut seams = Vec::new();
        for x in 4..w.saturating_sub(3) {
            let mut start = rows.start;
            let mut longest = start..start;
            for y in rows.clone() {
                let row = self.rows[y];
                let edge = row[x - 1].bgcolor() != row[x].bgcolor()
                    || matches!(row[x].contents(), "│" | "┃" | "║");
                if !edge {
                    start = y + 1;
                } else if y + 1 - start > longest.len() {
                    longest = start..y + 1;
                }
            }
            if longest.len() >= rows.len().div_ceil(2).max(4) {
                seams.push((x, longest));
            }
        }
        let (_, rows) = seams.iter().max_by_key(|(_, r)| r.len())?;
        let rows = rows.clone();
        let mut edges = vec![0];
        for (x, run) in seams {
            if run.start <= rows.start && run.end >= rows.end && x - edges.last()? >= 4 {
                edges.push(x);
            }
        }
        edges.push(w);
        Some(Band { rows, edges })
    }

    fn source_row(&self, y: usize, cols: Range<usize>) -> ViewRow {
        let mut row = ViewRow::new();
        row.wrapped = cols == (0..self.rows[y].len()) && self.screen.row_wrapped(y as u16);
        row.append(y, cols.start as u16..cols.end as u16);
        row.padding = self.rows[y][cols.clone()].iter().all(blank) || self.scrollbar_only(y, &cols);
        row.cursor = self
            .cursor
            .filter(|&(r, x)| r == y && cols.contains(&usize::from(x)))
            .map(|(_, x)| x - cols.start as u16);
        row
    }

    fn flow(&self, rows: Range<usize>, cols: Range<usize>, width: u16) -> Vec<ViewRow> {
        self.flow_region(rows, cols, width, false)
    }

    fn flow_region(
        &self,
        rows: Range<usize>,
        cols: Range<usize>,
        width: u16,
        inside_card: bool,
    ) -> Vec<ViewRow> {
        if cols.len() == usize::from(width) {
            return rows.map(|y| self.source_row(y, cols.clone())).collect();
        }
        let mut result = Vec::new();
        let mut y = rows.start;
        while y < rows.end {
            if !inside_card
                && let Some(row) = self
                    .command_row(y, &cols, width)
                    .or_else(|| self.composer_status(y, &cols, width))
            {
                result.push(row);
                y += 1;
            } else if !inside_card && let Some(body) = self.card_body(y, &cols) {
                let rail = body.start - 1;
                let end = (y + 1..rows.end)
                    .find(|&r| {
                        self.rows[r][rail] != self.rows[y][rail]
                            || self.rows[r][body.end - 1].bgcolor()
                                != self.rows[y][body.end - 1].bgcolor()
                            || self.card_body(r, &cols).as_ref() != Some(&body)
                    })
                    .unwrap_or(rows.end);
                self.flow_card(y..end, &cols, body, width, &mut result);
                y = end;
            } else if let Some(edges) = self.table(y, &cols) {
                let end = (y + 1..rows.end)
                    .find(|&r| !self.table_row(r, &edges))
                    .unwrap_or(rows.end);
                self.draw_table(y..end, &cols, &edges, width, &mut result);
                y = end;
            } else if let Some(text) = self.prose(y, &cols, inside_card, false) {
                let mut lines = vec![(y, text)];
                y += 1;
                while y < rows.end {
                    let Some(next) = self.prose(y, &cols, inside_card, true) else {
                        break;
                    };
                    let (_, previous) = lines.last().unwrap();
                    let first_word = self.rows[y][next.clone()]
                        .iter()
                        .take_while(|c| !blank(c))
                        .count();
                    let margin = if inside_card {
                        0
                    } else {
                        (next.start - cols.start).min(4) + 2
                    };
                    if next.start != previous.start || cols.end - previous.end > first_word + margin
                    {
                        break;
                    }
                    lines.push((y, next));
                    y += 1;
                }
                self.words(&lines, &cols, width, self.cursor, false, &mut result);
            } else {
                let cursor = self
                    .cursor
                    .filter(|(_, x)| cols.contains(&usize::from(*x)))
                    .map(|(r, x)| (r, x - cols.start as u16));
                let mut layout = Layout::new(width, cursor);
                layout.push_cells(
                    y,
                    &self.rows[y][cols.clone()],
                    false,
                    y.checked_sub(1).map(|r| &self.rows[r][cols.clone()]),
                );
                let scrollbar_only = self.scrollbar_only(y, &cols);
                for mut row in layout.rows {
                    row.padding |= scrollbar_only;
                    let shift = cols.start as u16;
                    for run in &mut row.runs {
                        run.cols = run.cols.start + shift..run.cols.end + shift;
                    }
                    if let Some((_, x)) = &mut row.fill {
                        *x += shift;
                    }
                    for (_, (_, x)) in &mut row.stretches {
                        *x += shift;
                    }
                    result.push(row);
                }
                y += 1;
            }
        }
        result
    }

    // A TUI can paint its scroll thumb on every otherwise empty transcript row.
    // Those rows still share vertical space. Keep the track on the rows we draw.
    fn scrollbar_only(&self, y: usize, cols: &Range<usize>) -> bool {
        fn thumb(cell: &vt100::Cell) -> bool {
            matches!(cell.contents(), "█" | "▐" | "▌")
        }
        let cells = &self.rows[y][cols.clone()];
        let Some(x) = (cells.len().saturating_sub(3)..cells.len()).find(|&x| thumb(&cells[x]))
        else {
            return false;
        };
        let track = cols.start + x;
        cells[..x].iter().all(blank)
            && cells[x + 1..].iter().all(blank)
            && (y
                .checked_sub(1)
                .is_some_and(|prev| thumb(&self.rows[prev][track]))
                || self.rows.get(y + 1).is_some_and(|next| thumb(&next[track])))
    }

    fn ink(&self, y: usize, cols: &Range<usize>) -> Option<Range<usize>> {
        let cells = &self.rows[y][cols.clone()];
        let first = cells.iter().position(|c| !blank(c))?;
        let last = cells.iter().rposition(|c| !blank(c)).unwrap();
        Some(cols.start + first..cols.start + last + 1)
    }

    fn prose(
        &self,
        y: usize,
        cols: &Range<usize>,
        inside_card: bool,
        continuation: bool,
    ) -> Option<Range<usize>> {
        let ink = self.ink(y, cols)?;
        let cells = &self.rows[y][ink.clone()];
        if self.cursor.is_some_and(|(r, c)| {
            r == y && cols.contains(&usize::from(c)) && (!inside_card || usize::from(c) < ink.start)
        }) || (!(inside_card && continuation) && !cells.iter().any(blank))
            || cells.windows(2).any(|p| blank(&p[0]) && blank(&p[1]))
            || cells.iter().any(|c| {
                c.contents()
                    .chars()
                    .any(|c| ('\u{2500}'..='\u{259f}').contains(&c))
            })
        {
            return None;
        }
        Some(ink)
    }

    fn words(
        &self,
        lines: &[(usize, Range<usize>)],
        cols: &Range<usize>,
        width: u16,
        cursor: Option<(usize, u16)>,
        break_identifiers: bool,
        out: &mut Vec<ViewRow>,
    ) {
        let Some((first_y, first)) = lines.first() else {
            return;
        };
        let left = cols.start;
        let indent = (first.start - left).min(usize::from(width.saturating_sub(2))) as u16;
        let make_row = |y: usize| {
            let mut row = ViewRow::new();
            row.padding = false;
            row.append(y, left as u16..left as u16 + indent);
            row.fill = blank(&self.rows[y][cols.end - 1]).then_some((y, (cols.end - 1) as u16));
            row
        };
        let mut row = make_row(*first_y);
        let mut separator = None;
        for (y, ink) in lines {
            let y = *y;
            let cells = self.rows[y];
            let caret = cursor
                .filter(|&(r, c)| r == y && cols.contains(&usize::from(c)))
                .map(|(_, c)| usize::from(c));
            let end = caret.map_or(ink.end, |c| ink.end.max(c + 1));
            let mut x = ink.start;
            while x < end {
                let space = blank(&cells[x]);
                // The insertion cell and all typed spaces leading up to it at
                // the end of a draft need real coordinates, even at a wrap.
                if space && caret != Some(x) && x < ink.end {
                    separator = Some((y, x));
                    x += 1;
                    continue;
                }
                let mut n = if space {
                    1
                } else {
                    cells[x..ink.end]
                        .iter()
                        .position(blank)
                        .unwrap_or(ink.end - x)
                };
                let room = usize::from(width - indent);
                if break_identifiers
                    && n > room
                    && let Some(at) =
                        (x..x + room).rfind(|&c| matches!(cells[c].contents(), "." | "-" | "/"))
                {
                    n = at + 1 - x;
                }
                if row.width > indent
                    && usize::from(row.width) + usize::from(separator.is_some()) + n
                        > usize::from(width)
                {
                    row.text_end = Some((row.width, separator.is_some()));
                    row.wrapped = true;
                    out.push(row);
                    row = make_row(y);
                    row.text_start = indent;
                } else if let Some((r, c)) = separator
                    && row.width > indent
                {
                    row.append(r, c as u16..c as u16 + 1);
                }
                separator = None;
                let end = x + n;
                while x < end {
                    let span = if cells[x].is_wide() { 2 } else { 1 };
                    if row.width + span > width && row.width > indent {
                        row.text_end = Some((row.width, false));
                        row.wrapped = true;
                        out.push(row);
                        row = make_row(y);
                        row.text_start = indent;
                    }
                    if row.width + span <= width {
                        if let Some(c) = caret.filter(|c| (x..x + usize::from(span)).contains(c)) {
                            row.cursor = Some(row.width + (c - x) as u16);
                        }
                        row.append(y, x as u16..x as u16 + span);
                    }
                    x += usize::from(span);
                }
            }
            // A space painted in the source gutter can represent a hard-wrapped word break.
            separator = if caret.is_some_and(|c| c >= ink.end) {
                None
            } else if ink.end < cols.end && blank(&cells[ink.end]) {
                Some((y, ink.end))
            } else {
                cells[cols.clone()]
                    .iter()
                    .position(blank)
                    .map(|i| (y, left + i))
            };
        }
        out.push(row);
    }

    fn table(&self, y: usize, cols: &Range<usize>) -> Option<Vec<usize>> {
        let cells = self.rows[y];
        let ink = self.ink(y, cols)?;
        if !matches!(
            cells[ink.start].contents(),
            "┌" | "╭" | "├" | "╔" | "╠" | "┏" | "┣"
        ) || !matches!(
            cells[ink.end - 1].contents(),
            "┐" | "╮" | "┤" | "╗" | "╣" | "┓" | "┫"
        ) {
            return None;
        }
        let mut edges = vec![ink.start];
        let interior = ink.start + 1..ink.end - 1;
        for (x, cell) in interior.clone().zip(&cells[interior]) {
            match cell.contents() {
                "─" | "━" | "═" => (),
                "┬" | "┼" | "╦" | "╬" | "┳" | "╋" => edges.push(x),
                _ => return None,
            }
        }
        edges.push(ink.end - 1);
        (edges.len() >= 3 && edges.windows(2).all(|p| p[1] > p[0] + 1)).then_some(edges)
    }

    fn table_row(&self, y: usize, edges: &[usize]) -> bool {
        edges.iter().all(|&x| {
            matches!(
                self.rows[y][x].contents(),
                "│" | "┃"
                    | "║"
                    | "├"
                    | "┼"
                    | "┤"
                    | "└"
                    | "╰"
                    | "┴"
                    | "┘"
                    | "╯"
                    | "╠"
                    | "╬"
                    | "╣"
                    | "╚"
                    | "╩"
                    | "╝"
                    | "┣"
                    | "╋"
                    | "┫"
                    | "┗"
                    | "┻"
                    | "┛"
            )
        })
    }

    /// Keep an insertion cell even when its field is empty or ends in typed spaces.
    fn table_text(
        &self,
        y: usize,
        field: &Range<usize>,
        width: u16,
        padding: usize,
        out: &mut Vec<ViewRow>,
    ) {
        let caret = self
            .cursor
            .filter(|&(r, c)| r == y && field.contains(&usize::from(c)))
            .map(|(_, c)| usize::from(c));
        let Some(mut ink) = self.ink(y, field).or_else(|| caret.map(|c| c..c)) else {
            return;
        };
        if let Some(caret) = caret {
            ink.start = ink.start.min(caret);
        }
        let left = ink.start.saturating_sub(padding).max(field.start);
        self.words(
            &[(y, ink)],
            &(left..field.end),
            width,
            self.cursor,
            true,
            out,
        );
    }

    fn draw_table(
        &self,
        rows: Range<usize>,
        cols: &Range<usize>,
        edges: &[usize],
        width: u16,
        out: &mut Vec<ViewRow>,
    ) {
        // First reclaim blank terminal margins. A small table in the corner of
        // a large PTY should keep its cells, borders and neighboring labels.
        let mut used = edges[0]..edges.last().unwrap() + 1;
        for y in rows.clone() {
            if let Some(ink) = self.ink(y, cols) {
                used.start = used.start.min(ink.start);
                used.end = used.end.max(ink.end);
            }
        }
        if let Some((y, x)) = self.cursor
            && rows.contains(&y)
            && cols.contains(&usize::from(x))
        {
            used.start = used.start.min(usize::from(x));
            used.end = used.end.max(usize::from(x) + 1);
        }
        let cols = if usize::from(width) < cols.len() {
            if used.len() <= usize::from(width) {
                let left = used.end.saturating_sub(usize::from(width)).max(cols.start);
                out.extend(rows.map(|y| self.source_row(y, left..left + usize::from(width))));
                return;
            }
            let minimum = edges.len() + 3 * (edges.len() - 1) + edges[0] - used.start + used.end
                - edges.last().unwrap()
                - 1;
            // Keep the transcript's inset when the columns still have room.
            used.start -= (used.start - cols.start)
                .min(usize::from(width) / 8)
                .min(usize::from(width).saturating_sub(minimum));
            &used
        } else {
            cols
        };
        let fields: Vec<_> = edges.windows(2).map(|p| p[0] + 1..p[1]).collect();
        let margin = edges[0] - cols.start;
        let right = cols.end - edges.last().unwrap() - 1;
        if usize::from(width) < edges.len() + fields.len() * 3 + margin + right {
            for y in rows {
                self.table_text(y, &(cols.start..edges[0]), width, 0, out);
                if matches!(self.rows[y][edges[0]].contents(), "│" | "┃" | "║") {
                    for field in &fields {
                        self.table_text(y, field, width, 0, out);
                    }
                }
                self.table_text(y, &(edges.last().unwrap() + 1..cols.end), width, 0, out);
            }
            return;
        }
        let room = width - (edges.len() + margin + right) as u16;
        let sizes: Vec<_> = fields
            .iter()
            .map(|f| {
                rows.clone()
                    .filter(|&y| matches!(self.rows[y][edges[0]].contents(), "│" | "┃" | "║"))
                    .filter_map(|y| self.ink(y, f))
                    .map(|r| r.len() + 2)
                    .max()
                    .unwrap_or(1)
                    .min(f.len())
            })
            .collect();
        let widths = panel_widths(&sizes, room);
        for y in rows {
            let cells = self.rows[y];
            let border = !matches!(cells[edges[0]].contents(), "│" | "┃" | "║");
            let mut columns = Vec::new();
            for (field, &w) in fields.iter().zip(&widths) {
                let mut lines = Vec::new();
                if border {
                    let mut rule = ViewRow::new();
                    let x = field.start as u16;
                    rule.append(y, x..x + 1);
                    rule.stretches.push((1..w, (y, x)));
                    lines.push(rule);
                } else {
                    self.table_text(y, field, w.saturating_sub(1).max(1), 1, &mut lines);
                }
                columns.push(lines.into_iter());
            }
            let height = columns
                .iter()
                .map(ExactSizeIterator::len)
                .max()
                .unwrap_or(0)
                .max(1);
            for _ in 0..height {
                let mut line = ViewRow::new();
                let mut gutter = ViewRow::new();
                gutter.append(y, cols.start as u16..(edges[0] + 1) as u16);
                line.add_part((margin + 1) as u16, gutter);
                for ((column, &w), &edge) in columns.iter_mut().zip(&widths).zip(&edges[1..]) {
                    let mut field = column.next().unwrap_or_else(ViewRow::new);
                    let pad = edge - 1;
                    if !border && blank(&cells[pad]) {
                        field.fill = Some((y, pad as u16));
                    }
                    line.add_part(w, field);
                    let mut wall = ViewRow::new();
                    wall.append(y, edge as u16..edge as u16 + 1);
                    line.add_part(1, wall);
                }
                let mut tail = ViewRow::new();
                tail.append(y, (edges.last().unwrap() + 1) as u16..cols.end as u16);
                line.add_part(right as u16, tail);
                line.padding = false;
                if let Some((r, c)) = self.cursor
                    && r == y
                {
                    line.cursor = (0..width).find(|&x| line.target(x) == Some((r, c)));
                }
                out.push(line);
            }
        }
    }
}

/// Keep a compact sidebar or numeric column at its natural width when possible.
/// Comparable panes divide the remaining space in proportion to their source widths.
fn panel_widths(sizes: &[usize], width: u16) -> Vec<u16> {
    if sizes.iter().sum::<usize>() == usize::from(width) {
        return sizes.iter().map(|&size| size as u16).collect();
    }
    let mut widths = vec![1; sizes.len()];
    let mut remaining = usize::from(width);
    let mut weight: usize = sizes.iter().sum();
    let mut order: Vec<_> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| sizes[i]);
    for (at, &i) in order.iter().enumerate() {
        let count = order.len() - at;
        let n = if count == 1 {
            remaining
        } else if sizes[i] * 2 <= sizes[*order.last().unwrap()] {
            sizes[i].min(remaining / (count + 1)).max(1)
        } else {
            (remaining * sizes[i] / weight)
                .max(1)
                .min(remaining - count + 1)
        };
        widths[i] = n as u16;
        remaining -= n;
        weight -= sizes[i];
    }
    widths
}

#[derive(Default)]
struct PanelScroll {
    area: Rect,
    offset: usize,
    max_offset: usize,
}

fn place(
    mut rows: Vec<ViewRow>,
    height: usize,
    offset: Option<usize>,
    primary: bool,
) -> (Vec<ViewRow>, usize, usize) {
    // Collapse empty space inside the region before scrolling any content offscreen.
    // Preserve individual paragraph breaks while longer gaps still have room to shrink.
    let mut excess = rows.len().saturating_sub(height);
    let mut before_blank = false;
    rows.retain(|row| {
        let blank = row.padding && row.cursor.is_none();
        let discard = excess > 0 && blank && before_blank;
        before_blank = blank;
        if discard {
            excess -= 1;
        }
        !discard
    });
    if rows.len() < height {
        let cursor = rows.iter().position(|r| r.cursor.is_some());
        let above_footer = cursor.filter(|&i| i >= rows.len() / 2).and_then(|i| {
            (0..i)
                .rev()
                .find(|&j| rows[j].padding && rows[j].cursor.is_none())
        });
        let gap = above_footer.or_else(|| {
            (1..rows.len())
                .rev()
                .find(|&i| rows[i - 1].padding && rows[i].padding)
        });
        let at = gap.unwrap_or(rows.len());
        let mut filler = rows
            .get(at.saturating_sub(1))
            .filter(|r| r.padding)
            .cloned()
            .unwrap_or_else(ViewRow::new);
        filler.synthetic = true;
        rows.splice(at..at, std::iter::repeat_n(filler, height - rows.len()));
    }
    let bottom = rows.len().saturating_sub(height);
    let top = match offset {
        Some(amount) if primary || bottom > 0 => bottom.saturating_sub(amount),
        _ if primary => rows
            .iter()
            .position(|r| r.cursor.is_some())
            .map_or(bottom, |r| bottom.min(r)),
        // An unfocused sidebar stays at the top. Reveal its own input when it
        // has focus, moving only enough rows to bring the cursor into view.
        _ => rows
            .iter()
            .position(|row| row.cursor.is_some())
            .map_or(0, |row| (row + 1).saturating_sub(height)),
    };
    (
        rows.into_iter().skip(top).take(height).collect(),
        bottom - top,
        bottom,
    )
}
