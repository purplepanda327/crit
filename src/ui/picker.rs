//! Shared presentation for Crit's pickers and their child dialogs.
use super::{put_clipped, tab_color};
use crate::{app::App, dialog_size::DialogSizes, kitty::WindowColors};
use ratatui::{
    Frame,
    buffer::Cell,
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

    pub(super) fn draw_frame(&self, frame: &mut Frame, area: Rect) -> Rect {
        let area = area.intersection(frame.area());
        let inner = area.inner(Margin::new(1, 1));
        if area.is_empty() {
            return inner;
        }
        // The side strokes face inward on the pane background. The caps sit on
        // the outer pixel edges of the panel background. Their fills meet at a
        // cell boundary in every row, including where a highlighted line crosses.
        let mut paper = Cell::EMPTY;
        paper.set_style(self.surface);
        let mut top = paper.clone();
        top.set_symbol("▔").set_style(self.rule);
        let mut bottom = paper.clone();
        bottom.set_symbol("▁").set_style(self.rule);
        let buffer = frame.buffer_mut();
        let right = area.right() - 1;
        for y in area.y..area.bottom() {
            // Only full glyphs can survive outside the panel. A continuation
            // gets its displayed color from its lead, before that cell is cleared.
            if right + 1 < buffer.area.right() && buffer[(right, y)].symbol().width() > 1 {
                buffer[(right + 1, y)] = self.backdrop(&buffer[(right, y)]);
            }
            for (x, stroke) in [(right, "▏"), (area.x, "▕")] {
                let lead = if x > buffer.area.x && buffer[(x - 1, y)].symbol().width() > 1 {
                    x - 1
                } else {
                    x
                };
                let mut side = self.backdrop(&buffer[(lead, y)]);
                if lead < area.x {
                    buffer[(lead, y)] = side.clone();
                }
                side.set_symbol(stroke).set_style(self.rule);
                buffer[(x, y)] = side;
            }
            if area.width > 2 {
                let start = buffer.index_of(area.x + 1, y);
                let end = start + usize::from(area.width - 2);
                let face = if y == area.y {
                    &top
                } else if y + 1 == area.bottom() {
                    &bottom
                } else {
                    &paper
                };
                buffer.content[start..end].fill(face.clone());
            }
        }
        inner
    }

    /// Reserve the heading and controls before spacing the content. Compact
    /// panels give their rows to choices or warnings, not decorative padding.
    pub fn panel(&self, frame: &mut Frame, area: Rect, min_content: u16) -> Panel {
        let inner = self.draw_frame(frame, area);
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
        let panel = self.panel(frame, area, min_content);
        write(frame, panel.header, title.trim(), Style::default().bold());
        panel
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
