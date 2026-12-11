//! Placement of the selected project's existing terminals. A tile never owns a process.
use crate::app::{ChatStrip, Project};
use crate::restore::SPLIT_RATIO_SCALE;
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Track sizes are in cells. A horizontal boundary uses its own row; a vertical
/// rail uses the existing pane margin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Columns,
    Rows,
}

impl Axis {
    pub fn coordinate(self, x: u16, y: u16) -> u16 {
        match self {
            Self::Columns => x,
            Self::Rows => y,
        }
    }
    fn minimum(self) -> u16 {
        match self {
            Self::Columns => 28,
            Self::Rows => 6,
        }
    }
    fn gap(self) -> u16 {
        u16::from(self == Self::Rows)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cut {
    pub axis: Axis,
    pub tracks: u16,
    /// One-based boundary index.
    pub edge: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GridSizes {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    columns: BTreeMap<u16, Vec<u16>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    rows: BTreeMap<u16, Vec<u16>>,
}

impl GridSizes {
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.rows.is_empty()
    }

    pub fn valid(&self) -> bool {
        self.columns
            .iter()
            .chain(&self.rows)
            .all(|(&tracks, cuts)| {
                tracks >= 3
                    && cuts.len() == usize::from(tracks - 1)
                    && cuts.last().is_some_and(|v| *v <= SPLIT_RATIO_SCALE)
                    && cuts.windows(2).all(|w| w[0] <= w[1])
            })
    }
}

fn scaled(length: u16, ratio: u16, round_up_half: bool) -> u16 {
    let scale = u32::from(SPLIT_RATIO_SCALE);
    let rounding = if round_up_half {
        scale / 2
    } else {
        (scale - 1) / 2
    };
    ((u32::from(length) * u32::from(ratio.min(SPLIT_RATIO_SCALE)) + rounding) / scale) as u16
}

fn to_ratio(value: u16, length: u16) -> u16 {
    ((u32::from(value) * u32::from(SPLIT_RATIO_SCALE) + u32::from(length) / 2)
        / u32::from(length.max(1))) as u16
}

impl Cut {
    pub fn pair(axis: Axis) -> Self {
        Self {
            axis,
            tracks: 2,
            edge: 1,
        }
    }
    fn available(self, span: u16) -> u16 {
        span.saturating_sub((self.tracks - 1) * self.axis.gap())
    }
    fn min_size(self, span: u16) -> u16 {
        self.axis.minimum().min(self.available(span) / self.tracks)
    }
    fn grid(self, sizes: &GridSizes) -> &BTreeMap<u16, Vec<u16>> {
        match self.axis {
            Axis::Columns => &sizes.columns,
            Axis::Rows => &sizes.rows,
        }
    }
    /// Offset of the divider, measured from the first pane including earlier gaps.
    pub fn position(self, span: u16, pair_ratio: u16, grid: &GridSizes) -> u16 {
        let available = self.available(span);
        let min = self.min_size(span);
        let edge = if self.tracks == 2 {
            scaled(available, pair_ratio, self.axis == Axis::Columns).clamp(min, available - min)
        } else if let Some(cuts) = self.grid(grid).get(&self.tracks) {
            let slack = available - min * self.tracks;
            min * self.edge + scaled(slack, cuts[usize::from(self.edge - 1)], true)
        } else {
            (u32::from(available) * u32::from(self.edge) / u32::from(self.tracks)) as u16
        };
        edge + (self.edge - 1) * self.axis.gap()
    }
    pub fn move_to(self, project: &mut Project, span: u16, offset: u16) {
        let old = match self.axis {
            Axis::Columns => project.split_ratio,
            Axis::Rows => project.height_ratio,
        };
        if offset == self.position(span, old, &project.grid_sizes) {
            return;
        }
        let available = self.available(span);
        let min = self.min_size(span);
        if self.tracks == 2 {
            let value = to_ratio(offset.clamp(min, available - min), available);
            match self.axis {
                Axis::Columns => project.split_ratio = value,
                Axis::Rows => project.height_ratio = value,
            }
        } else {
            // Store cumulative shares of space beyond the guaranteed minima. Adjacent
            // cuts bound the drag, so moving a boundary only changes its two neighbors.
            let slack = available - min * self.tracks;
            if slack == 0 {
                return;
            }
            let grid = match self.axis {
                Axis::Columns => &mut project.grid_sizes.columns,
                Axis::Rows => &mut project.grid_sizes.rows,
            };
            let cuts = grid.entry(self.tracks).or_insert_with(|| {
                (1..self.tracks)
                    .map(|i| {
                        to_ratio(
                            (u32::from(slack) * u32::from(i) / u32::from(self.tracks)) as u16,
                            slack,
                        )
                    })
                    .collect()
            });
            let i = usize::from(self.edge - 1);
            let lower = i.checked_sub(1).map_or(0, |j| cuts[j]);
            let upper = cuts.get(i + 1).copied().unwrap_or(SPLIT_RATIO_SCALE);
            let extra = offset
                .saturating_sub((self.edge - 1) * self.axis.gap() + min * self.edge)
                .min(slack);
            cuts[i] = to_ratio(extra, slack).clamp(lower, upper);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tile {
    pub workspace: usize,
    pub session: usize,
    pub area: Rect,
    pub secondary: bool,
}

pub fn sessions<'a>(
    project: &'a Project,
    strip: &'a ChatStrip,
) -> impl Iterator<Item = (usize, usize)> + Clone + 'a {
    project
        .workspaces
        .iter()
        .enumerate()
        .flat_map(move |(workspace, work)| {
            work.sessions
                .iter()
                .enumerate()
                .filter_map(move |(i, pane)| strip.shows_session(pane).then_some((workspace, i)))
        })
}

pub fn adjacent(
    project: &Project,
    strip: &ChatStrip,
    current: (usize, usize),
    forward: bool,
) -> Option<(usize, usize)> {
    let mut before = None;
    let mut terminals = sessions(project, strip);
    let first = terminals.next()?;
    let mut terminals = std::iter::once(first).chain(terminals);
    while let Some(target) = terminals.next() {
        if target == current {
            return if forward {
                terminals.next().or(Some(first))
            } else {
                before.or_else(|| terminals.last()).or(Some(first))
            };
        }
        before = Some(target);
    }
    Some(first)
}

/// The selected terminal is always visible, including on a narrow window or a later page.
pub fn visible(
    project: &Project,
    strip: &ChatStrip,
    focus: (usize, usize),
    area: Rect,
) -> Vec<Tile> {
    let focused = Tile {
        workspace: focus.0,
        session: focus.1,
        area,
        secondary: false,
    };
    let max_columns = usize::from((area.width / 30).max(1));
    if max_columns == 1 {
        return vec![focused];
    }
    let max_rows = usize::from((area.height / 8).max(1));
    let capacity = max_columns * max_rows;
    let mut page = Vec::new();
    let mut found = false;
    for (workspace, session) in sessions(project, strip) {
        page.push(Tile {
            workspace,
            session,
            ..focused
        });
        found |= (workspace, session) == focus;
        if page.len() == capacity {
            if found {
                break;
            }
            page.clear();
        }
    }
    if !found {
        return vec![focused];
    }
    let visible = page.len();
    let columns = visible.isqrt().max(1);
    let columns = (columns + usize::from(columns * columns < visible))
        .clamp(visible.div_ceil(max_rows), max_columns);
    for (i, tile) in page.iter_mut().enumerate() {
        tile.area = tile_area(
            area,
            i,
            visible,
            columns,
            max_rows >= 2,
            [project.split_ratio, project.height_ratio],
            &project.grid_sizes,
        );
    }
    page
}

fn tile_area(
    area: Rect,
    index: usize,
    count: usize,
    columns: usize,
    stack: bool,
    [width_ratio, height_ratio]: [u16; 2],
    grid: &GridSizes,
) -> Rect {
    let slice = |axis: Axis, at: usize, tracks: usize| {
        let start = axis.coordinate(area.x, area.y);
        let length = axis.coordinate(area.width, area.height);
        let ratio = match axis {
            Axis::Columns => width_ratio,
            Axis::Rows => height_ratio,
        };
        let edge = |i| {
            Cut {
                axis,
                tracks: tracks as u16,
                edge: i as u16,
            }
            .position(length, ratio, grid)
        };
        let a = if at == 0 { 0 } else { edge(at) + axis.gap() };
        let b = if at + 1 == tracks {
            length
        } else {
            edge(at + 1)
        };
        (start + a, b - a)
    };
    if columns == 2 && (count == 2 || (count == 3 && stack)) {
        let (x, width) = slice(Axis::Columns, usize::from(index == count - 1), 2);
        if index == count - 1 {
            return Rect::new(x, area.y, width, area.height);
        }
        let (y, height) = slice(Axis::Rows, index, count - 1);
        return Rect::new(x, y, width, height);
    }
    let row = index / columns;
    let row_columns = (count - row * columns).min(columns);
    let (x, width) = slice(Axis::Columns, index % columns, row_columns);
    let (y, height) = slice(Axis::Rows, row, count.div_ceil(columns));
    Rect::new(x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focused_page_counts_only_visible_sessions_across_workspaces() {
        let mut app = crate::app::strip_test_app();
        let directory = tempfile::tempdir().unwrap();
        let (tx, _rx) = std::sync::mpsc::sync_channel(16);
        for (id, workspace) in [0, 0, 1, 1].into_iter().enumerate() {
            let session = crate::terminal::Session::spawn(
                id as u64,
                "shell",
                None,
                directory.path(),
                &directory.path().join("unused.sock"),
                tx.clone(),
                8,
                40,
                Some(("/bin/cat".into(), Vec::new())),
                false,
                None,
            )
            .unwrap();
            app.project.workspaces[workspace].sessions.push(session);
        }
        app.project.workspaces[0].sessions[1].remote_host = Some(crate::terminal::RemoteHost {
            reconnect_error: None,
            listed_once: true,
            label: "offline".into(),
            device: "1".repeat(32).parse().unwrap(),
            job: "2".repeat(32).parse().unwrap(),
        });
        app.project.split_ratio = 6000;
        let page = |focus, area| visible(&app.project, &app.chat_strip, focus, area);
        let tile = |(workspace, session), area| Tile {
            workspace,
            session,
            area,
            secondary: false,
        };
        let area = Rect::new(3, 2, 80, 8);
        for focus in [(0, 0), (1, 0)] {
            assert_eq!(
                page(focus, area),
                [
                    tile((0, 0), Rect::new(3, 2, 48, 8)),
                    tile((1, 0), Rect::new(51, 2, 32, 8)),
                ]
            );
        }
        // Partial final page, filtered focus and missing focus each get the whole area.
        for focus in [(1, 1), (0, 1), (1, 2)] {
            assert_eq!(page(focus, area), [tile(focus, area)]);
        }
        let narrow = Rect::new(0, 1, 59, 32);
        assert_eq!(page((1, 0), narrow), [tile((1, 0), narrow)]);
    }

    #[test]
    fn three_terminals_stack_on_the_left_and_share_no_cells() {
        let area = Rect::new(0, 1, 101, 31);
        let tiles = (0..3)
            .map(|i| tile_area(area, i, 3, 2, true, [5000, 5000], &GridSizes::default()))
            .collect::<Vec<_>>();
        assert_eq!(
            tiles,
            [
                Rect::new(0, 1, 51, 15),
                Rect::new(0, 17, 51, 15),
                Rect::new(51, 1, 50, 31)
            ]
        );
    }
    #[test]
    fn incomplete_grid_rows_use_the_available_width() {
        let area = Rect::new(0, 1, 101, 31);
        let last = tile_area(area, 4, 5, 3, true, [5000, 5000], &GridSizes::default());
        assert_eq!(last, Rect::new(51, 17, 50, 15));
    }
}
