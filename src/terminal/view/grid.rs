//! A dialog, sidebar or picker is one coordinate system. Columns of padding can
//! contract only where every row permits it. When real cells still overflow,
//! keep their relative positions and let the viewer pan across the remaining grid.

use super::{CellMap, FittedView, Layout, blank, horizontal_rule};
use vt100::{Cell, Row, Screen};

fn vertical(cell: &Cell) -> bool {
    matches!(cell.contents(), "│" | "┃" | "║" | "▏" | "▎" | "▕")
}

fn horizontal_fill(cell: &Cell) -> bool {
    blank(cell) || horizontal_rule(cell) || matches!(cell.contents(), "▀" | "▄")
}

fn choice(row: &Row) -> Option<usize> {
    let cells = row.as_slice();
    let x = cells.iter().position(|c| !blank(c) && !vertical(c))?;
    (matches!(cells[x].contents(), "❯" | "›" | ">" | "●" | "▶")
        && cells.get(x + 1).is_some_and(blank))
    .then_some(x)
}

pub(super) fn is_grid(screen: &Screen) -> bool {
    let alternate = screen.alternate_screen();
    let mut previous: Option<&Row> = None;
    for row in screen.all_rows().skip(screen.history_rows()) {
        let cells = row.as_slice();
        // Apps also draw boxes on the primary screen (Gemini's trust prompt,
        // for example). A repeated divider or two corners identify a panel.
        if cells
            .iter()
            .any(|c| matches!(c.contents(), "╭" | "┌" | "┏" | "╔"))
            && cells
                .iter()
                .any(|c| matches!(c.contents(), "╮" | "┐" | "┓" | "╗"))
        {
            return true;
        }
        if screen.hide_cursor()
            && choice(row).is_some_and(|x| matches!(cells[x].contents(), "❯" | "▶" | "●"))
        {
            return true;
        }
        if !row.wrapped() {
            let mut spaces = 0;
            for (x, cell) in cells.iter().enumerate() {
                if vertical(cell) && previous.is_some_and(|r| vertical(&r.as_slice()[x])) {
                    return true;
                }
                if alternate {
                    if blank(cell) {
                        spaces += 1;
                    } else {
                        if spaces >= 3 || cell.inverse() || cell.bgcolor() != vt100::Color::Default
                        {
                            return true;
                        }
                        spaces = 0;
                    }
                }
            }
        }
        previous = Some(row);
    }
    false
}

#[derive(Clone, Copy)]
struct Track {
    source: usize,
    repeated: bool,
}

/// Resize only the marked tracks. Share a change among gaps in proportion to
/// their size, so a centered control stays centered and a sidebar stays aligned.
fn fit_axis(elastic: &[bool], size: usize) -> Vec<Track> {
    let count = elastic.iter().filter(|&&free| free).count();
    let mut tracks = Vec::with_capacity(elastic.len().max(size));
    let shrink = elastic.len().saturating_sub(size).min(count);
    let grow = size.saturating_sub(elastic.len());
    let mut fraction = count / 2;
    let mut first = 0;
    for run in elastic.chunk_by(|a, b| a == b) {
        let copies = if run[0] && grow > 0 {
            fraction += grow * run.len();
            let copies = fraction / count;
            fraction %= count;
            copies
        } else {
            0
        };
        for i in 0..run.len() {
            let track = Track {
                source: first + i,
                repeated: false,
            };
            if run[0] && shrink > 0 {
                fraction += shrink;
                if fraction >= count {
                    fraction -= count;
                    continue;
                }
            }
            tracks.push(track);
            if copies > 0 && i == run.len() / 2 {
                tracks.extend(std::iter::repeat_n(
                    Track {
                        repeated: true,
                        ..track
                    },
                    copies,
                ));
            }
        }
        first += run.len();
    }
    tracks
}

pub(super) struct GridView {
    rows: Vec<GridRow>,
    cols: Vec<Vec<Track>>,
    pub(super) left: usize,
    pub(super) max_left: usize,
}

struct GridRow {
    track: Track,
    band: usize,
    /// A wide character cut by either edge has neither a glyph nor a mouse target.
    visible: std::ops::Range<usize>,
    wrapped: bool,
}

impl GridView {
    fn cell(&self, x: u16, y: u16, pointer: bool) -> Option<(usize, u16)> {
        let row = self.rows.get(usize::from(y))?;
        let x = usize::from(x);
        if !row.visible.contains(&x) {
            return None;
        }
        let col = self.cols[row.band][x];
        if pointer && (row.track.repeated || col.repeated) {
            return None;
        }
        Some((row.track.source, col.source as u16))
    }

    pub(super) fn source(&self, x: u16, y: u16) -> Option<(usize, u16)> {
        self.cell(x, y, true)
    }
}

/// A completely blank row can separate stacked panels. A row crossing a sidebar
/// edge, a colored dialog or a border still belongs to that rectangle.
fn separator(row: &Row) -> bool {
    let cells = row.as_slice();
    cells
        .iter()
        .all(|c| blank(c) && c.bgcolor() == cells[0].bgcolor())
}

fn columns(rows: &[&Row], width: u16, cursor: Option<usize>) -> Vec<Track> {
    let source = rows[0].as_slice().len();
    let mut free = vec![false; source];
    if source != usize::from(width) && source > 2 {
        free[1..source - 1].fill(true);
        if let Some(x) = cursor {
            free[x] = false;
        }
        for row in rows {
            for (i, triple) in row.as_slice().windows(3).enumerate() {
                if free[i + 1] {
                    free[i + 1] = horizontal_fill(&triple[1])
                        && triple[0] == triple[1]
                        && triple[1] == triple[2];
                }
            }
        }
    }
    fit_axis(&free, usize::from(width))
}

/// A full-width labeled divider has its own horizontal layout even if the rows
/// next to it are a fixed grid. Frame corners and table junctions stay on the grid.
fn divider_columns(row: &Row, width: u16, cursor: Option<usize>) -> Option<Vec<Track>> {
    let cells = row.as_slice();
    let start = cells.iter().position(|c| !blank(c))?;
    let rule = &cells[start];
    if row.wrapped() || !horizontal_rule(rule) {
        return None;
    }
    let end = cells
        .iter()
        .rposition(|c| !blank(c) && !matches!(c.contents(), "█" | "▌" | "▐"))?;
    if cells[end].contents() != rule.contents()
        || !cells[start..end]
            .iter()
            .any(|c| c.contents().chars().any(char::is_alphanumeric))
    {
        return None;
    }
    let mut layout = Layout::new(width, cursor.map(|x| (0, x as u16)));
    layout.push(0, row, None);
    let [line] = layout.rows.as_slice() else {
        return None;
    };
    (0..width)
        .map(|x| {
            let source = line.source(x);
            let (_, col) = source.or_else(|| line.cell(x))?;
            Some(Track {
                source: usize::from(col),
                repeated: source.is_none(),
            })
        })
        .collect()
}

fn locate(tracks: &[Track], source: usize) -> Option<usize> {
    tracks
        .iter()
        .position(|t| t.source == source && !t.repeated)
}

fn row_tracks(live: &[&Row], height: usize, cursor: Option<usize>) -> Vec<Track> {
    let mut free_rows = vec![false; live.len()];
    for (y, row) in live.iter().enumerate() {
        let cells = row.as_slice();
        if height != live.len() && cursor != Some(y) {
            // Keep isolated painted strips and changes in a panel's outline.
            free_rows[y] = cells
                .iter()
                .all(|c| blank(c) && c.bgcolor() == vt100::Color::Default)
                || (cells.iter().all(|c| blank(c) || vertical(c))
                    && (y
                        .checked_sub(1)
                        .is_some_and(|i| live[i].as_slice() == cells)
                        || live.get(y + 1).is_some_and(|next| next.as_slice() == cells)));
        }
    }
    fit_axis(&free_rows, height)
}

/// Keep the focused panel in view when it fits. In a taller panel, show
/// context on both sides of the selected row.
fn focused_top(rows: &[Track], separators: &[bool], y: Option<usize>, height: usize) -> usize {
    let Some((y, at)) = y.and_then(|y| Some((y, locate(rows, y)?))) else {
        return 0;
    };
    let before = separators[..y]
        .iter()
        .rposition(|&b| b)
        .map_or(0, |i| i + 1);
    let after = separators[y..]
        .iter()
        .position(|&b| b)
        .map_or(separators.len(), |i| y + i);
    let first = rows.partition_point(|r| r.source < before);
    let end = rows.partition_point(|r| r.source < after);
    if end - first <= height {
        first
    } else {
        at.saturating_sub(height / 2)
    }
}

fn column_maps(
    live: &[&Row],
    blank_rows: &[bool],
    cursor: Option<(usize, usize)>,
    width: u16,
) -> (Vec<usize>, Vec<Vec<Track>>) {
    let mut bands = vec![0; live.len()];
    let mut cols = vec![columns(live, width, cursor.map(|(_, x)| x))];
    // If all columns fit, keep one map even across separators. Otherwise a wide
    // transcript or a centered footer should not push a separate picker offscreen.
    if cols[0].len() > usize::from(width) && blank_rows.windows(2).any(|pair| pair[0] != pair[1]) {
        let mut first = 0;
        for run in blank_rows.chunk_by(|a, b| a == b) {
            let range = first..first + run.len();
            bands[range.clone()].fill(cols.len());
            let cx = cursor.filter(|(y, _)| range.contains(y)).map(|(_, x)| x);
            cols.push(columns(&live[range.clone()], width, cx));
            first = range.end;
        }
    }
    if usize::from(width) != live[0].as_slice().len() {
        for (y, row) in live.iter().enumerate() {
            if blank_rows[y] {
                continue;
            }
            let cx = cursor.filter(|&(r, _)| r == y).map(|(_, x)| x);
            if let Some(map) = divider_columns(row, width, cx) {
                bands[y] = cols.len();
                cols.push(map);
            }
        }
    }
    (bands, cols)
}

pub(super) fn fit(
    screen: &Screen,
    height: u16,
    width: u16,
    offset: Option<usize>,
    column: Option<usize>,
) -> FittedView {
    let source_width = screen.size().1;
    let history = screen.history_rows();
    let live: Vec<_> = screen.all_rows().skip(history).collect();
    let (cy, cx) = screen.cursor_position();
    let cursor =
        (!screen.hide_cursor()).then_some((usize::from(cy), usize::from(cx.min(source_width - 1))));

    let rows = row_tracks(&live, usize::from(height), cursor.map(|(y, _)| y));
    // Pickers commonly paint the focused row themselves and hide the hardware cursor.
    let focus = cursor.or_else(|| {
        live.iter()
            .enumerate()
            .find_map(|(y, row)| choice(row).map(|x| (y, x)))
    });
    let width_usize = usize::from(width);
    let height_usize = usize::from(height);
    let blank_rows: Vec<_> = live.iter().map(|row| separator(row)).collect();
    let (bands, mut cols) = column_maps(&live, &blank_rows, cursor, width);
    let bottom = history + rows.len().saturating_sub(height_usize);
    let top = match offset {
        Some(n) => bottom.saturating_sub(n),
        None if screen.scrollback() > 0 => history - screen.scrollback(),
        None => history + focused_top(&rows, &blank_rows, focus.map(|(y, _)| y), height_usize),
    }
    .min(bottom);
    let visible_rows: Vec<_> = (top..history)
        .map(|source| Track {
            source,
            repeated: false,
        })
        .chain(
            rows.into_iter()
                .skip(top.saturating_sub(history))
                .map(|track| Track {
                    source: history + track.source,
                    ..track
                }),
        )
        .take(height_usize)
        .collect();
    // Older rows may come from a wider PTY. Columns that happen to be
    // empty on the live screen can contain text in those rows.
    let history_band = cols.len();
    if top < history {
        let saved_width = screen
            .all_rows()
            .skip(top)
            .take((history - top).min(height_usize))
            .map(|r| r.as_slice().len())
            .max()
            .unwrap_or(0);
        cols.push(
            (0..saved_width)
                .map(|source| Track {
                    source,
                    repeated: false,
                })
                .collect(),
        );
    }
    let visible_bands: Vec<_> = visible_rows
        .iter()
        .map(|r| {
            r.source
                .checked_sub(history)
                .map_or(history_band, |y| bands[y])
        })
        .collect();
    let max_left = visible_bands
        .iter()
        .map(|&b| cols[b].len())
        .max()
        .unwrap_or(0)
        .saturating_sub(width_usize);
    let left = column
        .or_else(|| {
            let (y, x) = focus?;
            let x = locate(&cols[bands[y]], x)?;
            Some(if x < width_usize {
                0
            } else {
                x.saturating_sub(width_usize / 2)
            })
        })
        .unwrap_or(0)
        .min(max_left);
    for map in &mut cols {
        let skip = left.min(map.len().saturating_sub(width_usize));
        map.drain(..skip);
        map.truncate(width_usize);
    }
    let drawn_cursor = cursor.and_then(|(cy, cx)| {
        if offset.unwrap_or(0) > 0 || screen.scrollback() > 0 {
            return None;
        }
        let y = locate(&visible_rows, history + cy)?;
        let x = locate(&cols[visible_bands[y]], cx)?;
        Some((y as u16, x as u16))
    });
    let rows = visible_rows
        .iter()
        .zip(visible_bands)
        .enumerate()
        .map(|(y, (&track, band))| {
            let row = screen.buffer_row(track.source).unwrap();
            let cells = row.as_slice();
            let map = &cols[band];
            let first = map.first().and_then(|c| cells.get(c.source));
            let last = map.last().and_then(|c| cells.get(c.source));
            let visible = usize::from(first.is_some_and(Cell::is_wide_continuation))
                ..map.len() - usize::from(last.is_some_and(Cell::is_wide));
            let wrapped = row.wrapped()
                && cells.len() == width_usize
                && map.first().is_some_and(|c| c.source == 0)
                && visible_rows
                    .get(y + 1)
                    .is_some_and(|next| !next.repeated && next.source == track.source + 1);
            GridRow {
                track,
                band,
                visible,
                wrapped,
            }
        })
        .collect();
    let grid = GridView {
        rows,
        cols,
        left,
        max_left,
    };
    let drawn_cursor = drawn_cursor.filter(|&(y, x)| grid.source(x, y).is_some());
    let displayed = screen.project(
        height,
        width,
        drawn_cursor,
        |y, x| grid.cell(x, y, false),
        |y| grid.rows.get(usize::from(y)).is_some_and(|r| r.wrapped),
    );
    FittedView {
        screen: displayed,
        map: CellMap::Grid(grid),
        source_size: screen.size(),
        history,
        requested_offset: offset,
        requested_column: column,
        offset: bottom - top,
        max_offset: bottom,
        native_offset: history.saturating_sub(top),
        scroll_body: None,
        tab_controls: None,
    }
}
