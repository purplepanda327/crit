//! Shared presentation for Crit's pickers and their child dialogs.
use super::{put_clipped, tab_color};
use crate::{
    app::App,
    dialog_size::{DialogSizes, TerminalCell},
    kitty::WindowColors,
};
use ratatui::{
    Frame,
    buffer::{Buffer, Cell},
    layout::{Margin, Rect, Size},
    style::{Color, Modifier, Style},
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub(crate) struct Ink {
    terminal_foreground: Option<Color>,
    pub surface: Style,
    pub selection: Style,
    pub secondary: Style,
    pub rule: Style,
}

impl Ink {
    pub fn for_window(app: &App) -> Self {
        Self::new(
            app.window_colors
                .filter(|_| !crossterm::style::Colored::ansi_color_disabled_memoized()),
        )
    }

    pub fn new(colors: Option<WindowColors>) -> Self {
        let tone = |weight| {
            colors.map_or_else(
                || Style::default().dim(),
                |c| Style::default().fg(tab_color(c, weight)),
            )
        };
        let wash = |weight| {
            colors.map_or_else(Style::default, |c| {
                Style::default().bg(tab_color(c, weight))
            })
        };
        Self {
            terminal_foreground: colors.map(|c| {
                let [r, g, b] = c.foreground;
                Color::Rgb(r, g, b)
            }),
            surface: wash(16),
            selection: wash(46),
            secondary: tone(174),
            rule: tone(89),
        }
    }

    /// A reversed cell displays its foreground as its background. Without a
    /// palette, retain reverse video to express the terminal's default foreground.
    fn backdrop(&self, cell: &Cell) -> Cell {
        let mut blank = Cell::EMPTY;
        if cell.modifier.contains(Modifier::REVERSED) {
            match (cell.fg, self.terminal_foreground) {
                (Color::Reset, None) => blank.modifier = Modifier::REVERSED,
                (Color::Reset, Some(fg)) | (fg, _) => blank.bg = fg,
            }
        } else {
            blank.bg = cell.bg;
        }
        blank
    }

    // A continuation gets its displayed color from its wide glyph's lead.
    // If the frame cuts that glyph in half, clear the other half as well.
    fn pane_stroke(&self, buffer: &mut Buffer, area: Rect, x: u16, y: u16, glyph: &str) {
        let lead = if x > buffer.area.x && buffer[(x - 1, y)].symbol().width() > 1 {
            x - 1
        } else {
            x
        };
        let mut cell = self.backdrop(&buffer[(lead, y)]);
        if lead < area.x {
            buffer[(lead, y)] = cell.clone();
        }
        if glyph != " " {
            cell.set_symbol(glyph).set_style(self.rule);
        }
        buffer[(x, y)] = cell;
    }

    pub(super) fn draw_frame(&self, frame: &mut Frame, area: Rect, cell: TerminalCell) -> Rect {
        let area = area.intersection(frame.area());
        let inner = area.inner(Margin::new(1, 1));
        if area.is_empty() {
            return inner;
        }
        let outline = Outline::for_cell(cell, self.surface.bg.is_some());
        let mut paper = Cell::EMPTY;
        paper.set_style(self.surface);
        let mut top = paper.clone();
        let mut bottom = paper.clone();
        let bottom_y = area.bottom() - 1;
        let outer_cap = match outline.caps {
            Caps::Lower if area.width >= 4 && area.height >= 2 => Some((area.y, "▁", "🭼", "🭿")),
            Caps::Upper if area.width >= 4 && area.height >= 2 => Some((bottom_y, "▔", "🭽", "🭾")),
            _ => None,
        };
        if let Some((_, glyph, _, _)) = outer_cap {
            top.set_symbol(glyph).set_style(self.rule);
            bottom = top.clone();
        } else if self.surface.bg.is_some() {
            // Seven eighths of paper leave a narrow rule flush with the face.
            top.set_symbol("▇").set_style(self.rule.reversed());
            bottom.set_symbol("🮆").set_style(self.rule.reversed());
        } else {
            // Dim applies to the foreground. Use that channel on every edge.
            top.set_symbol("▔").set_style(self.rule);
            bottom.set_symbol("▁").set_style(self.rule);
        }
        let buffer = frame.buffer_mut();
        let right = area.right() - 1;
        for y in area.y..area.bottom() {
            if right + 1 < buffer.area.right() && buffer[(right, y)].symbol().width() > 1 {
                buffer[(right + 1, y)] = self.backdrop(&buffer[(right, y)]);
            }
            if let Some((_, cap, _, _)) = outer_cap.filter(|(row, ..)| *row == y) {
                // Read a wide glyph's continuation before replacing its lead.
                for x in (area.x..=right).rev() {
                    let glyph = if x == area.x || x == right { " " } else { cap };
                    self.pane_stroke(buffer, area, x, y, glyph);
                }
                continue;
            }
            self.pane_stroke(buffer, area, right, y, outline.right);
            self.pane_stroke(buffer, area, area.x, y, outline.left);
            if area.width > 2 {
                let face = if y == area.y {
                    &top
                } else if y == bottom_y {
                    &bottom
                } else {
                    &paper
                };
                let start = buffer.index_of(area.x + 1, y);
                let end = start + usize::from(area.width - 2);
                buffer.content[start..end].fill(face.clone());
                if let Some((_, _, left_corner, right_corner)) = outer_cap {
                    let (left, right_glyph) = if y == area.y || y == bottom_y {
                        (left_corner, right_corner)
                    } else {
                        ("▏", "▕")
                    };
                    buffer[(area.x + 1, y)]
                        .set_symbol(left)
                        .set_style(self.rule);
                    buffer[(right - 1, y)]
                        .set_symbol(right_glyph)
                        .set_style(self.rule);
                }
            }
        }
        inner
    }

    /// Reserve the heading and controls before spacing the content. Compact
    /// panels give their rows to choices or warnings, not decorative padding.
    fn panel(&self, frame: &mut Frame, area: Rect, min_content: u16, cell: TerminalCell) -> Panel {
        let inner = self.draw_frame(frame, area, cell);
        let pad = (if inner.width >= 42 { 2 } else { 1 }).min(inner.width / 2);
        let body = Rect::new(inner.x + pad, inner.y, inner.width - 2 * pad, inner.height);
        if body.height < 2 {
            return Panel {
                header: body,
                content: Rect::default(),
                footer: Rect::default(),
            };
        }
        let spare = body.height.saturating_sub(min_content.saturating_add(2));
        let inset = u16::from(body.height >= 10 && spare >= 2);
        let gap = u16::from(body.height >= 9 && spare > 2 * inset);
        let header = line(body, body.y + inset);
        let footer = line(body, body.bottom() - 1 - inset);
        let top = header.bottom() + gap;
        Panel {
            header,
            content: Rect::new(body.x, top, body.width, footer.y.saturating_sub(top)),
            footer,
        }
    }

    pub fn dialog(
        &self,
        frame: &mut Frame,
        dialogs: &DialogSizes,
        bounds: Rect,
        title: &'static str,
        desired: Size,
        min_content: u16,
    ) -> Panel {
        let area = dialogs.bounds(bounds, title, desired);
        let panel = self.panel(frame, area, min_content, dialogs.cell);
        write(frame, panel.header, title.trim(), Style::default().bold());
        panel
    }
}

enum Caps {
    Inside,
    Upper,
    Lower,
}

struct Outline {
    left: &'static str,
    right: &'static str,
    caps: Caps,
}

impl Outline {
    fn for_cell(cell: TerminalCell, inverse_caps: bool) -> Self {
        let (w, h) = (u32::from(cell.pixels.width), u32::from(cell.pixels.height));
        // Kitty truncates fractional blocks. Ghostty and Alacritty round them.
        // An inverse cap is the remainder after rounding seven eighths of
        // paper, so a half pixel rounds down. A direct foreground rounds up.
        let cap = if cell.kitty {
            h / 8
        } else if inverse_caps {
            (h + 3) / 8
        } else {
            (h + 4) / 8
        };
        let quarter = if cell.kitty { w / 4 } else { (w + 2) / 4 };
        let eighth = if cell.kitty { w / 8 } else { (w + 4) / 8 };
        let eighths = ("▕", "▏");
        let quarters = ("🮇", "▎");
        // A cap takes up one eighth of the cell height. At the usual 2:1
        // aspect ratio, a quarter of its width gives the same physical stroke.
        let ((left, right), caps) = if w == 0 || h == 0 {
            (quarters, Caps::Inside)
        } else if 2 * h < 3 * w {
            (eighths, Caps::Inside)
        } else if cap > quarter || (h == 2 * w && w % 4 != 0) {
            // At these sizes opposite fractional blocks can round differently.
            // Straddle the cell boundary with an extra eighth on the inside,
            // and use the same cap glyph on both rows to match its raster.
            let outer = if h == 2 * w || cap <= 2 * eighth.max(1) {
                eighths
            } else {
                quarters
            };
            let caps = if h == 2 * w && w % 8 >= 4 {
                Caps::Upper
            } else {
                Caps::Lower
            };
            (outer, caps)
        } else {
            (quarters, Caps::Inside)
        };
        Self { left, right, caps }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Panel {
    pub header: Rect,
    pub content: Rect,
    pub footer: Rect,
}

pub(crate) fn line(area: Rect, y: u16) -> Rect {
    Rect::new(
        area.x,
        y,
        area.width,
        u16::from(y >= area.y && y < area.bottom()),
    )
}

pub(crate) fn indented(row: Rect, columns: u16) -> Rect {
    let inset = columns.min(row.width);
    Rect::new(row.x + inset, row.y, row.width - inset, row.height)
}

pub(crate) fn write(frame: &mut Frame, area: Rect, value: &str, style: Style) {
    if !area.is_empty() {
        let cleaned;
        let value = if value.contains(char::is_control) {
            cleaned = value.replace(char::is_control, "�");
            &cleaned
        } else {
            value
        };
        put_clipped(frame.buffer_mut(), area.x, area.y, value, area.width, style);
    }
}

pub(crate) fn option(
    frame: &mut Frame,
    row: Rect,
    label: &str,
    hint: &str,
    selected: bool,
    ink: &Ink,
) {
    if row.is_empty() {
        return;
    }
    let label_area = indented(row, 2);
    // A short label leaves its unused columns to the hint. When both are long,
    // keep room for the label as well.
    let spare = usize::from(label_area.width).saturating_sub(label.width() + 2);
    let hint_width = hint
        .width()
        .min(spare.max(usize::from(label_area.width / 2))) as u16;
    let trailing = if hint_width == 0 { 0 } else { hint_width + 2 };
    write(
        frame,
        Rect {
            width: label_area.width.saturating_sub(trailing),
            ..label_area
        },
        label,
        if selected {
            Style::default().bold()
        } else {
            Style::default()
        },
    );
    if hint_width != 0 {
        write(
            frame,
            Rect::new(row.right() - 1 - hint_width, row.y, hint_width, 1),
            hint,
            ink.secondary,
        );
    }
    if selected {
        write(frame, Rect::new(row.x, row.y, 1, 1), "▎", Style::default());
        frame.buffer_mut().set_style(row, ink.selection);
    }
}

/// Navigation hints on the left; activation and escape on the right. Returned
/// rectangles are the actual action labels, for menus with pointer input.
#[derive(Clone, Copy, Default)]
pub(crate) struct Actions {
    pub accept: Rect,
    pub back: Rect,
}

pub(crate) fn footer(
    frame: &mut Frame,
    row: Rect,
    hint: &str,
    accept: &str,
    back: &str,
    ink: &Ink,
) -> Actions {
    if row.is_empty() {
        return Actions::default();
    }
    let mut right = row.right();
    let mut take = |label: &str| {
        let width = label.width().min(usize::from(right - row.x)) as u16;
        let area = Rect::new(right - width, row.y, width, 1);
        if width > 0 {
            right = area.x.saturating_sub(2).max(row.x);
        }
        area
    };
    let back_hit = take(back);
    let accept_hit = take(accept);
    write(frame, back_hit, back, ink.secondary);
    write(frame, accept_hit, accept, Style::default());
    write(
        frame,
        Rect::new(row.x, row.y, right - row.x, 1),
        hint,
        ink.secondary,
    );
    Actions {
        accept: accept_hit,
        back: back_hit,
    }
}
