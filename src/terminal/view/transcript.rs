//! Codex emits completed chat messages as word-wrapped, cursor-independent
//! terminal rows. Its explicit CRLF and two-cell gutter survive an attachment
//! snapshot. Lay them out again at the reader's width.

use super::{Layout, background, blank};

pub(super) struct Line<'a> {
    pub row: &'a vt100::Row,
    index: usize,
    prefix: u16,
    end: usize,
    pub marker: bool,
}

impl<'a> Line<'a> {
    pub fn new(
        index: usize,
        row: &'a vt100::Row,
        width: u16,
        cursor: Option<(usize, u16)>,
    ) -> Option<Self> {
        let cells = row.as_slice();
        if width < 6
            || cells.len() < 3
            || cells.len() == usize::from(width)
            || row.wrapped()
            || cursor.is_some_and(|(y, _)| y == index)
        {
            return None;
        }
        let marker = matches!(cells[0].contents(), "›" | "•");
        if !(marker || blank(&cells[0])) || !blank(&cells[1]) || blank(&cells[2]) {
            return None;
        }
        let end = cells.iter().rposition(|cell| !blank(cell))? + 1;
        let body = &cells[2..end];
        // Leave lists, code indentation, aligned columns, borders and controls
        // on their own physical rows. A prompt with the cursor is excluded above.
        if (cells.len() - end <= 1 && body.iter().all(|c| !blank(c)))
            || !body[0]
                .contents()
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '\'' | '"' | '('))
            || body
                .windows(2)
                .any(|pair| blank(&pair[0]) && blank(&pair[1]))
            || body
                .iter()
                .any(|c| matches!(c.contents(), "│" | "┃" | "║" | "{" | "}" | "─"))
            || body.iter().take_while(|c| !blank(c)).all(|c| {
                c.contents()
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | ')'))
            })
        {
            return None;
        }
        Some(Self {
            row,
            index,
            prefix: 2,
            end,
            marker,
        })
    }

    /// A numbered, full-width patch row as drawn by Codex, e.g. "    58 +text".
    /// Keep its sign and line number on the first line and align wrapped code underneath.
    pub fn diff(
        index: usize,
        row: &'a vt100::Row,
        width: u16,
        cursor: Option<(usize, u16)>,
    ) -> Option<Self> {
        let cells = row.as_slice();
        if row.wrapped()
            || cells.len() <= usize::from(width)
            || cursor.is_some_and(|(y, _)| y == index)
        {
            return None;
        }
        let end = cells.iter().rposition(|cell| !blank(cell))? + 1;
        if end <= usize::from(width)
            || cells[0].bgcolor() == vt100::Color::Default
            || cells[0].bgcolor() != cells.last()?.bgcolor()
        {
            return None;
        }
        let digit = |c: &vt100::Cell| matches!(c.contents().as_bytes(), [b'0'..=b'9']);
        let number = cells[..end].iter().position(|c| !blank(c))?;
        let space = number + cells[number..end].iter().take_while(|c| digit(c)).count();
        let prefix = space + 2;
        if space == number
            || prefix >= end
            || !blank(&cells[space])
            || !matches!(cells[space + 1].contents(), "+" | "-")
            || prefix + 3 > usize::from(width)
        {
            return None;
        }
        Some(Self {
            row,
            index,
            prefix: prefix as u16,
            end,
            marker: true,
        })
    }

    pub fn starts_message(&self) -> bool {
        let cells = self.row.as_slice();
        // A snapshot can open halfway through the full-width colored user
        // message. Unmarked plain rows outside a known message stay independent.
        self.marker
            || (cells[0].bgcolor() != vt100::Color::Default
                && cells[0].bgcolor() == cells.last().unwrap().bgcolor())
    }

    pub fn continues(&self, next: &Self) -> bool {
        let cells = self.row.as_slice();
        let following = next.row.as_slice();
        if next.marker
            || cells.len() != following.len()
            || cells[0].bgcolor() != following[0].bgcolor()
            || cells.last().unwrap().bgcolor() != following.last().unwrap().bgcolor()
        {
            return false;
        }
        // The formatter reserves one cell on the right. A word that would
        // have fit before that margin starts a deliberately separate line.
        let first_word = following[2..next.end]
            .iter()
            .take_while(|c| !blank(c))
            .count();
        let margin = cells.len() - self.end;
        margin > 0 && margin <= first_word + 1
    }
}

/// Older hosts advertise only their grid. A full-bleed, decorated user
/// message or a composer between Codex's horizontal rules identifies its layout.
pub(super) fn recognizable(screen: &vt100::Screen) -> bool {
    let mut rule = false;
    screen.visible_rows().any(|row| {
        let cells = row.as_slice();
        let found = cells.len() >= 3
            && cells[0].contents() == "›"
            && blank(&cells[1])
            && (rule
                || (cells[0].dim()
                    && cells[0].bgcolor() != vt100::Color::Default
                    && cells[0].bgcolor() == cells.last().unwrap().bgcolor()));
        rule = cells.first().is_some_and(|cell| cell.contents() == "─")
            && cells.iter().all(|cell| cell.contents() == "─");
        found
    })
}

/// A banner or an earlier tool result may contain a box while the reader
/// is still in the regular chat. An active Codex composer keeps its transcript layout.
pub(super) fn active_composer(screen: &vt100::Screen) -> bool {
    if screen.hide_cursor() {
        return false;
    }
    let (y, _) = screen.cursor_position();
    screen.buffer_row(screen.history_rows() + usize::from(y)).is_some_and(|row| {
        matches!(row.as_slice(), [marker, space, ..] if marker.contents() == "›" && blank(space))
    })
}

pub(super) fn draw(layout: &mut Layout, lines: &[Line<'_>]) {
    let first = &lines[0];
    let width = layout.width - 1;
    let gutter = lines.get(1).unwrap_or(first);
    layout.line.append(first.index, 0..first.prefix);
    layout.line.padding = false;
    for (i, line) in lines.iter().enumerate() {
        let cells = line.row.as_slice();
        let mut start = usize::from(line.prefix);
        // A formatter-inserted break consumed a single space between words.
        let mut space = (i != 0).then_some((line.index, 1..2));
        while start < line.end {
            let end = (start + 1..line.end)
                .find(|&x| blank(&cells[x]))
                .unwrap_or(line.end);
            if let Some((row, range)) = space.take() {
                if usize::from(layout.line.width) + range.len() + end - start > usize::from(width) {
                    wrap(layout, line, gutter, true);
                } else {
                    layout.line.append(row, range);
                }
            }
            for (x, cell) in cells.iter().enumerate().take(end).skip(start) {
                if cell.is_wide_continuation() {
                    continue;
                }
                let span = if cell.is_wide() { 2 } else { 1 };
                if layout.line.width + span > width {
                    wrap(layout, line, gutter, false);
                }
                layout.line.append(line.index, x as u16..x as u16 + span);
            }
            start = end + 1;
            space = Some((line.index, end as u16..start as u16));
        }
    }
    let last = lines.last().unwrap();
    layout.line.fill = background(last.index, last.row.as_slice());
    layout.finish(false);
}

fn wrap(layout: &mut Layout, line: &Line<'_>, gutter: &Line<'_>, space: bool) {
    layout.line.fill = background(line.index, line.row.as_slice());
    layout.line.text_end = Some((layout.line.width, space));
    layout.finish(true);
    // Use an actual blank from the gutter to preserve the message or diff background.
    if gutter.marker {
        let blank = (0..gutter.prefix)
            .find(|&x| blank(&gutter.row.as_slice()[usize::from(x)]))
            .unwrap();
        for _ in 0..gutter.prefix {
            layout.line.append(gutter.index, blank..blank + 1);
        }
    } else {
        layout.line.append(gutter.index, 0..gutter.prefix);
    }
    layout.line.text_start = gutter.prefix;
    layout.line.padding = false;
}
