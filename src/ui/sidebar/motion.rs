//! What moves in the sidebar: the sidebar itself as it opens and closes, its rows as they come,
//! go and change places, the highlight, and the scroll position. Each settles within `GLIDE`,
//! and a change during a motion continues from what is on the screen.
use super::*;
use ratatui::buffer::{Cell, CellDiffOption};
use std::collections::{HashMap, hash_map::Entry as Slot};

pub(super) const GLIDE: Duration = Duration::from_millis(200);
const FRAME: Duration = Duration::from_millis(16);

/// A position in columns or lines, on its way to `to`.
#[derive(Clone, Copy, Default)]
struct Glide {
    from: f32,
    to: f32,
    started: Option<Duration>,
}

impl Glide {
    fn still(at: f32) -> Self {
        Self {
            from: at,
            to: at,
            started: None,
        }
    }

    fn at(self, now: Duration) -> f32 {
        self.started.map_or(self.to, |started| {
            self.from + (self.to - self.from) * ease_out(now.saturating_sub(started), GLIDE)
        })
    }

    /// Heads for `to` from wherever it is, or is there at once.
    fn aim(&mut self, to: f32, now: Duration, at_once: bool) {
        if at_once {
            *self = Self::still(to);
        } else if self.to != to {
            *self = Self {
                from: self.at(now),
                to,
                started: Some(now),
            };
        }
    }

    fn moving(self, now: Duration) -> bool {
        self.started.is_some_and(|started| under_way(started, now))
    }
}

fn under_way(started: Duration, now: Duration) -> bool {
    now.saturating_sub(started) < GLIDE
}

/// The row of a line of the list, counted from its top. Neighbours stay neighbours: half a
/// line rounds the same way for all of them.
fn screen_row(line: f32, scroll: f32) -> f32 {
    (line - scroll + 0.5).floor()
}

fn on_screen(row: f32, list: Rect) -> Option<u16> {
    (row >= 0.0 && row < f32::from(list.height)).then(|| list.y + row as u16)
}

/// An entry of the list in the last frame.
struct Spot {
    line: Glide,
    came: Option<Duration>,
    /// What its chat asks, by `key`, and since when.
    asks: (u64, Duration),
    /// The row it was drawn on, if it was in view.
    y: Option<u16>,
    frame: u64,
}

/// What an entry looked like when it left the list.
struct Ghost {
    line: f32,
    left: Duration,
    cells: Vec<Cell>,
}

struct Highlight {
    chat: u64,
    /// The row it was drawn on. Between two rows it is on both, in part.
    row: f32,
    /// Rows left to the focused chat.
    away: Glide,
}

pub(super) enum Drawn {
    /// By its index in the list.
    Entry(usize),
    Ghost(usize),
}

/// Something to draw on row `y`, and how.
pub(super) struct Placed {
    pub what: Drawn,
    pub y: u16,
    /// How much of its ink it has, from 0 to 1.
    pub ink: f32,
    /// When its chat began to ask what it asks.
    pub asked: Duration,
    /// What is drawn over what: the fainter below, then what has the furthest to go, and the
    /// focused chat on top.
    pub layer: f32,
}

#[derive(Default)]
pub(crate) struct Motion {
    /// Set by the command that shows or hides the sidebar. Other changes of its width, such as
    /// a drag of its edge, apply at once.
    pub toggled: bool,
    /// Columns in view.
    edge: Glide,
    scroll: Glide,
    highlight: Option<Highlight>,
    /// The focused chat in this frame, and its row.
    focused: Option<(u64, f32)>,
    spots: HashMap<u64, Spot>,
    ghosts: Vec<Ghost>,
    /// The sidebar as the last frame drew it.
    last: Buffer,
    window: Size,
    list: Rect,
    frame: u64,
    at_once: bool,
    sliding: bool,
    moving: bool,
}

impl Motion {
    /// Whether a short motion needs frames sooner than the marks do.
    pub fn moving(&self) -> bool {
        self.moving
    }

    /// Whether the last frame drew the sidebar and the terminals away from their places.
    pub fn sliding(&self) -> bool {
        self.sliding
    }

    /// Starts a frame in which the sidebar is to take up `columns`. Returns how many are in
    /// view while it comes or goes. Under a dialog, or when the window changes size, it does so
    /// at once.
    pub(in crate::ui) fn begin(
        &mut self,
        window: Size,
        columns: u16,
        dialog: bool,
        now: Duration,
    ) -> Option<u16> {
        let target = f32::from(columns);
        let toggled = std::mem::take(&mut self.toggled);
        let resized = self.window != window;
        let at_once = dialog || resized || (!toggled && self.edge.to != target);
        self.edge.aim(target, now, at_once);
        let edge = self.edge.at(now).round();
        // It has arrived once the rest is less than a column, which would not show.
        let sliding = edge != target;
        if !sliding {
            self.edge = Glide::still(target);
            if columns == 0 {
                // Nothing is left to continue from when it opens again.
                *self = Self::default();
            }
        }
        self.window = window;
        self.sliding = sliding;
        self.moving = sliding;
        sliding.then_some(edge as u16)
    }

    /// Starts a frame of the list in `area`. The first one shows everything in place, and so
    /// does one of another size.
    pub(super) fn begin_list(&mut self, area: Rect) {
        self.at_once = self.spots.is_empty() || self.list != area;
        self.list = area;
        self.frame += 1;
    }

    pub(super) fn scroll_to(&mut self, line: usize, now: Duration) -> f32 {
        self.scroll.aim(line as f32, now, self.at_once);
        self.moving |= self.scroll.moving(now);
        self.scroll.at(now)
    }

    /// Moves the entry with this `key` towards `line`; `None` while it is out of view.
    pub(super) fn place(
        &mut self,
        mut key: u64,
        index: usize,
        line: usize,
        asks: u64,
        focused: bool,
        now: Duration,
    ) -> Option<Placed> {
        let (frame, at_once) = (self.frame, self.at_once);
        let spot = loop {
            match self.spots.entry(key) {
                // Two entries can have the same name. Each keeps a place of its own.
                Slot::Occupied(spot) if spot.get().frame == frame => key = key.wrapping_add(1),
                Slot::Occupied(spot) => break spot.into_mut(),
                Slot::Vacant(slot) => {
                    break slot.insert(Spot {
                        line: Glide::still(line as f32),
                        came: (!at_once).then_some(now),
                        asks: (asks, now),
                        y: None,
                        frame,
                    });
                }
            }
        };
        spot.frame = frame;
        spot.line.aim(line as f32, now, at_once);
        spot.came = spot.came.filter(|&came| !at_once && under_way(came, now));
        if spot.asks.0 != asks {
            spot.asks = (asks, now);
        }
        let at = spot.line.at(now);
        let row = screen_row(at, self.scroll.at(now));
        if focused {
            self.focused = Some((key, row));
        }
        spot.y = on_screen(row, self.list);
        self.moving |= spot.came.is_some() || spot.line.moving(now);
        let ink = spot
            .came
            .map_or(1.0, |came| ease_out(now.saturating_sub(came), GLIDE));
        Some(Placed {
            what: Drawn::Entry(index),
            y: spot.y?,
            ink,
            asked: spot.asks.1,
            layer: if focused {
                f32::INFINITY
            } else {
                ink - 1.0 + (at - spot.line.to).abs()
            },
        })
    }

    /// Adds the entries that are no longer in the list, to fade where they were. The others
    /// close the gap over them.
    pub(super) fn place_ghosts(&mut self, placed: &mut Vec<Placed>, now: Duration) {
        let (frame, last) = (self.frame, &self.last);
        if self.at_once {
            self.ghosts.clear();
        }
        self.ghosts.retain(|ghost| under_way(ghost.left, now));
        let columns = usize::from(self.list.width.min(last.area.width));
        for spot in self.spots.values().filter(|spot| spot.frame != frame) {
            if let Some(y) = spot.y.filter(|&y| !self.at_once && y < last.area.bottom()) {
                let start = last.index_of(0, y);
                let mut cells = last.content[start..start + columns].to_vec();
                // The highlight goes on without it.
                cells[0].set_symbol(" ");
                for cell in &mut cells {
                    cell.bg = Color::Reset;
                }
                self.ghosts.push(Ghost {
                    line: spot.line.at(now),
                    left: now,
                    cells,
                });
            }
        }
        self.spots.retain(|_, spot| spot.frame == frame);
        self.moving |= !self.ghosts.is_empty();
        let scroll = self.scroll.at(now);
        placed.extend(self.ghosts.iter().enumerate().filter_map(|(index, ghost)| {
            let ink = 1.0 - ease_out(now.saturating_sub(ghost.left), GLIDE);
            Some(Placed {
                what: Drawn::Ghost(index),
                y: on_screen(screen_row(ghost.line, scroll), self.list)?,
                ink,
                asked: now,
                layer: ink - 1.0,
            })
        }));
    }

    pub(super) fn draw_ghost(&self, buffer: &mut Buffer, index: usize, y: u16) {
        let start = buffer.index_of(0, y);
        let cells = &self.ghosts[index].cells;
        let columns = cells.len().min(usize::from(self.list.width));
        buffer.content[start..start + columns].clone_from_slice(&cells[..columns]);
    }

    /// Puts the highlight on the focused chat, or on its way there from the one before.
    pub(super) fn draw_highlight(
        &mut self,
        buffer: &mut Buffer,
        palette: Option<crate::kitty::WindowColors>,
        now: Duration,
    ) {
        let Some((chat, row)) = self.focused.take() else {
            self.highlight = None;
            return;
        };
        let highlight = self.highlight.get_or_insert(Highlight {
            chat,
            row,
            away: Glide::still(0.0),
        });
        if highlight.chat != chat {
            highlight.chat = chat;
            highlight.away = Glide::still(highlight.row - row);
        }
        highlight.away.aim(0.0, now, self.at_once);
        highlight.row = row + highlight.away.at(now);
        self.moving |= highlight.away.moving(now);
        let (upper, share) = (highlight.row.floor(), highlight.row - highlight.row.floor());
        for (row, cover) in [(upper, 1.0 - share), (upper + 1.0, share)] {
            let Some(y) = on_screen(row, self.list).filter(|_| cover > 0.0) else {
                continue;
            };
            if let Some(colors) = palette {
                let weight = |full: f32| tab_color(colors, (full * cover).round() as u16);
                for x in 0..self.list.width {
                    buffer[(x, y)].bg = weight(32.0);
                }
                buffer[(0, y)].set_symbol("▎").set_fg(weight(256.0));
            } else if cover >= 0.5 {
                buffer[(0, y)].set_symbol("▎");
            }
        }
    }

    /// Keeps a copy of the finished sidebar for what leaves it, or for when it closes.
    pub(in crate::ui) fn remember(&mut self, buffer: &Buffer, columns: u16) {
        let area = Rect::new(0, 0, columns, buffer.area.height);
        if self.last.area != area {
            self.last = Buffer::empty(area);
        }
        let columns = usize::from(columns);
        for y in 0..area.height {
            let (from, to) = (buffer.index_of(0, y), self.last.index_of(0, y));
            self.last.content[to..to + columns]
                .clone_from_slice(&buffer.content[from..from + columns]);
        }
    }

    /// Moves a finished frame so that `edge` columns of the sidebar are in view at its left and
    /// the terminals begin there. They already have their final size, so programs lay out
    /// their screens only once. The button and the toolbar, from `toolbar` on, stay in place.
    pub(in crate::ui) fn slide(&self, buffer: &mut Buffer, edge: u16, columns: u16, toolbar: u16) {
        let window = buffer.area;
        let top = terminal_area(window.as_size(), 0).y;
        let hidden = self.last.area.width.saturating_sub(edge);
        for y in 0..window.height {
            let (first, end) = if y == 0 {
                (TOGGLE.width, toolbar)
            } else {
                (0, window.width)
            };
            if end <= first {
                continue;
            }
            let start = buffer.index_of(0, y);
            let cells = &mut buffer.content[start..start + usize::from(window.width)];
            let row = cells.to_vec();
            // What was beyond the window's edge continues the colours at the edge.
            let mut blank = row[usize::from(end) - 1].clone();
            blank.set_diff_option(CellDiffOption::None);
            if y == 0 || y >= top {
                blank.set_symbol(" ");
            }
            if y >= top {
                blank.modifier &= Modifier::REVERSED;
            }
            for x in first..end {
                let source = if x < edge && y < self.last.area.height {
                    self.last.cell((x + hidden, y))
                } else {
                    // The terminals' own first column is `columns` in the finished frame.
                    let from = x - edge.min(x) + columns;
                    let button = y == 0 && from < TOGGLE.width;
                    row.get(usize::from(from)).filter(|_| from < end && !button)
                };
                let target = &mut cells[usize::from(x)];
                target.clone_from(source.unwrap_or(&blank));
                if x + 1 == end && target.symbol().width() > 1 {
                    // Only half of it is in view.
                    target.set_symbol(" ");
                }
            }
        }
    }

    /// When the next frame of a motion is due.
    pub(in crate::ui) fn tick(&self) -> Option<Duration> {
        self.moving.then_some(FRAME)
    }
}

/// Leaves text only this much of its `ink`, from 0 to 1. Where the terminal does not tell its
/// colours, the text dims and then goes.
pub(super) fn fade(
    buffer: &mut Buffer,
    area: Rect,
    palette: Option<crate::kitty::WindowColors>,
    ink: f32,
) {
    if ink >= 1.0 {
        return;
    }
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            let cell = &mut buffer[(x, y)];
            let Some(colors) = palette else {
                if ink < 0.25 {
                    cell.set_symbol(" ");
                } else if ink < 0.75 {
                    cell.modifier |= Modifier::DIM;
                }
                continue;
            };
            let text = match cell.fg {
                Color::Reset => colors.foreground,
                Color::Rgb(r, g, b) => [r, g, b],
                _ => continue,
            };
            let [r, g, b] = std::array::from_fn(|i| {
                let (from, to) = (f32::from(colors.background[i]), f32::from(text[i]));
                (from + (to - from) * ink).round() as u8
            });
            cell.fg = Color::Rgb(r, g, b);
        }
    }
}
