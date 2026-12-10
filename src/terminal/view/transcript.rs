//! Codex emits completed chat messages as word-wrapped, cursor-independent
//! terminal rows. Its explicit CRLF and two-cell gutter survive an attachment
//! snapshot. Lay them out again at the reader's width.

use super::{Layout, background, blank};

pub(super) struct Line<'a> {
    pub row: &'a vt100::Row,
    index: usize,
    prefix: u16,
    end: usize,
    marker: bool,
    pub list_indent: Option<usize>,
    right_margin: u16,
}

impl<'a> Line<'a> {
    pub fn new(
        index: usize,
        row: &'a vt100::Row,
        width: u16,
        cursor: Option<(usize, u16)>,
        previous: Option<&Self>,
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
        let marker = matches!(cells[0].contents(), "›" | "•" | "?");
        if !(marker || blank(&cells[0])) || !blank(&cells[1]) {
            return None;
        }
        let end = cells.iter().rposition(|cell| !blank(cell))? + 1;
        let list = list_marker(&cells[..end]);
        let continued = previous.filter(|p| {
            p.list_indent.is_some()
                && cells
                    .get(..usize::from(p.prefix))
                    .is_some_and(|gutter| gutter.iter().all(blank))
        });
        let prefix = list
            .as_ref()
            .map(|marker| marker.end)
            .or_else(|| continued.map(|p| usize::from(p.prefix)))
            .unwrap_or(2);
        if prefix >= end || prefix + 2 > usize::from(width) || blank(&cells[prefix]) {
            return None;
        }
        let body = &cells[prefix..end];
        // Keep code indentation, aligned columns, borders and controls on their
        // own physical rows. A prompt with the cursor is excluded above.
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
            prefix: prefix as u16,
            end,
            marker: marker || list.is_some(),
            list_indent: list
                .map(|marker| marker.start)
                .or_else(|| continued.and_then(|p| p.list_indent)),
            // The shaded user prompt reserves a right-hand cell. Markdown replies
            // and questions may use the viewer's last column.
            right_margin: u16::from(
                cells[0].contents() == "›" || cells[0].bgcolor() != vt100::Color::Default,
            ),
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
            list_indent: None,
            right_margin: 1,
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
            || self.prefix != next.prefix
            || self.list_indent != next.list_indent
            || cells.len() != following.len()
            || cells[0].bgcolor() != following[0].bgcolor()
            || cells.last().unwrap().bgcolor() != following.last().unwrap().bgcolor()
        {
            return false;
        }
        // A word that would have fit before the right margin starts a
        // deliberately separate line.
        let first_word = following[usize::from(next.prefix)..next.end]
            .iter()
            .take_while(|c| !blank(c))
            .count();
        let margin = cells.len() - self.end;
        (usize::from(self.right_margin)..=first_word + usize::from(self.right_margin))
            .contains(&margin)
    }
}

// The first two cells are the outer chat gutter. Within it Markdown paints
// a bullet or a numbered marker, followed by a space and the item's text.
fn list_marker(cells: &[vt100::Cell]) -> Option<std::ops::Range<usize>> {
    if cells.first()?.bgcolor() != vt100::Color::Default {
        return None;
    }
    let at = 2 + cells.get(2..)?.iter().position(|cell| !blank(cell))?;
    let separator = if matches!(cells[at].contents(), "•" | "◦" | "▪") {
        at + 1
    } else {
        let digits = cells[at..]
            .iter()
            .take_while(|c| matches!(c.contents().as_bytes(), [b'0'..=b'9']))
            .count();
        if digits == 0 || !matches!(cells.get(at + digits)?.contents(), "." | ")") {
            return None;
        }
        at + digits + 1
    };
    cells
        .get(separator)
        .is_some_and(blank)
        .then_some(at..separator + 1)
}

pub(super) fn list_sibling(row: &vt100::Row, indent: usize) -> bool {
    let cells = row.as_slice();
    !row.wrapped()
        && matches!(cells, [a, b, ..] if blank(a) && blank(b))
        && list_marker(cells)
            .is_some_and(|m| m.start == indent && cells.get(m.end).is_some_and(|c| !blank(c)))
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

/// Codex paints turn headers and tool disclosures as one dim, clickable row.
/// Keep the visible cells tied to that control when its preview is clipped.
pub(super) fn draw_disclosure(layout: &mut Layout, index: usize, row: &vt100::Row) -> bool {
    if row.wrapped() || layout.cursor.is_some_and(|(y, _)| y == index) {
        return false;
    }
    let cells = row.as_slice();
    let activity_indent = (cells.len() / 4).min(4);
    let Some(indent) = cells
        .iter()
        .take(activity_indent + 1)
        .position(|c| !blank(c))
    else {
        return false;
    };
    let marker = &cells[indent];
    if (indent != 0 && indent != activity_indent)
        || !matches!(marker.contents(), "▸" | "▾" | "⌕")
        || !marker.dim()
        || !cells.get(indent + 1).is_some_and(blank)
        || !cells[indent + 1..]
            .iter()
            .all(|c| c.dim() || blank(c) || c.is_wide_continuation())
    {
        return false;
    }
    let width = usize::from(layout.width);
    let gutter = indent.min(width / 4);
    let mut end = cells.len().min(indent + width - gutter);
    if cells
        .get(end)
        .is_some_and(vt100::Cell::is_wide_continuation)
    {
        end -= 1;
    }
    layout.line.append(index, 0..gutter as u16);
    layout.line.append(index, indent as u16..end as u16);
    layout.line.padding = false;
    layout.line.fill = background(index, cells);
    layout.finish(false);
    true
}

pub(super) fn draw(layout: &mut Layout, lines: &[Line<'_>]) {
    let first = &lines[0];
    let width = layout.width - first.right_margin;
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
                if span > width.saturating_sub(layout.line.width) {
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
