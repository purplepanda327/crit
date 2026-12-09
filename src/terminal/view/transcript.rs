//! Codex emits completed chat messages as word-wrapped, cursor-independent
//! terminal rows. Its explicit CRLF and two-cell gutter survive an attachment
//! snapshot. Only those rows can be laid out as prose in a smaller viewer.

use super::{Layout, background, blank};

pub(super) struct Line<'a> {
    pub row: &'a vt100::Row,
    index: usize,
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
            || cells.len() <= usize::from(width)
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
            end,
            marker,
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

pub(super) fn draw(layout: &mut Layout, lines: &[Line<'_>]) {
    let first = &lines[0];
    let width = layout.width - 1;
    let gutter = lines.get(1).unwrap_or(first);
    layout.line.append(first.index, 0..2);
    layout.line.padding = false;
    for (i, line) in lines.iter().enumerate() {
        let cells = line.row.as_slice();
        let mut start = 2;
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
    // Continuations inherit the message's two blank gutter cells. A one-row
    // message only has its marker and a blank, so use the blank for both.
    if gutter.marker {
        layout.line.append(gutter.index, 1..2);
        layout.line.append(gutter.index, 1..2);
    } else {
        layout.line.append(gutter.index, 0..2);
    }
    layout.line.text_start = 2;
    layout.line.padding = false;
}
