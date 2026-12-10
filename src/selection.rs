use ratatui::layout::{Position, Rect};
use std::ops::Range;

/// A frozen visible pane, not a copy of the session's scrollback. Output keeps
/// running underneath it, so a repaint cannot change text during a drag.
pub struct Selection {
    pub session: u64,
    pub body: Rect,
    pub dragging: bool,
    pub moved: bool,
    start: (u16, u16),
    end: (u16, u16),
    cols: u16,
    rows: u16,
    cells: Vec<vt100::Cell>,
    lines: Vec<TextLine>,
    panel: Option<Rect>,
}

#[derive(Clone, Copy)]
struct TextLine {
    start: u16,
    end: u16,
    space: bool,
    ending: RowEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowEnd {
    Line,
    Wrapped,
    ClippedToken,
}

fn link_separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '`')
}

impl Selection {
    pub fn new(session: u64, body: Rect, screen: &vt100::Screen, x: u16, y: u16) -> Self {
        let (rows, cols) = screen.size();
        let rows = rows.min(body.height);
        let cols = cols.min(body.width);
        let mut cells = Vec::with_capacity(usize::from(rows) * usize::from(cols));
        let mut lines = Vec::with_capacity(usize::from(rows));
        // vt100 gives every visible row at least the screen's width in cells.
        for row in screen.visible_rows().take(usize::from(rows)) {
            let mut source = row.cells();
            cells.extend(source.by_ref().take(usize::from(cols)).cloned());
            // Narrowed history retains its original width. The next visible
            // row cannot continue this one across a section that was hidden.
            let ending = match source.next() {
                Some(next)
                    if next.is_wide_continuation()
                        || next
                            .contents()
                            .chars()
                            .next()
                            .is_some_and(|c| !link_separator(c)) =>
                {
                    RowEnd::ClippedToken
                }
                None if row.wrapped() => RowEnd::Wrapped,
                _ => RowEnd::Line,
            };
            lines.push(TextLine {
                start: 0,
                end: cols,
                space: false,
                ending,
            });
        }
        let point = (
            y.saturating_sub(body.y).min(rows.saturating_sub(1)),
            x.saturating_sub(body.x).min(cols.saturating_sub(1)),
        );
        Self {
            session,
            body,
            dragging: true,
            moved: false,
            start: point,
            end: point,
            cols,
            rows,
            cells,
            lines,
            panel: None,
        }
    }

    pub(crate) fn anchor(&self) -> Position {
        Position::new(self.start.1, self.start.0)
    }

    pub(crate) fn set_panel(&mut self, panel: Option<Rect>) {
        self.panel = panel.map(|area| area.intersection(Rect::new(0, 0, self.cols, self.rows)));
    }

    /// A fitted transcript paints its gutter and background at the viewer's
    /// width. Copy and link detection operate on the words inside those cells.
    pub(crate) fn set_text_range(
        &mut self,
        row: usize,
        start: u16,
        end: u16,
        space: bool,
        wrapped: bool,
    ) {
        if let Some(line) = self.lines.get_mut(row) {
            line.start = start.min(self.cols);
            line.end = end.min(self.cols);
            line.space = space;
            if line.ending != RowEnd::ClippedToken {
                line.ending = if wrapped {
                    RowEnd::Wrapped
                } else {
                    RowEnd::Line
                };
            }
        }
    }

    fn area(&self) -> Rect {
        self.panel
            .filter(|area| area.contains(Position::new(self.end.1, self.end.0)))
            .unwrap_or(Rect::new(0, 0, self.cols, self.rows))
    }

    fn text_line(&self, row: u16) -> TextLine {
        // A deliberate drag into a different panel selects physical screen rows.
        if let Some(panel) = self.panel
            && (panel.y..panel.bottom()).contains(&row)
            && !panel.contains(Position::new(self.end.1, self.end.0))
        {
            return TextLine {
                start: 0,
                end: self.cols,
                space: false,
                ending: RowEnd::Line,
            };
        }
        self.lines[usize::from(row)]
    }

    pub fn update(&mut self, x: u16, y: u16) {
        self.end = (
            y.saturating_sub(self.body.y)
                .min(self.rows.saturating_sub(1)),
            x.saturating_sub(self.body.x)
                .min(self.cols.saturating_sub(1)),
        );
        self.moved |= self.end != self.start;
    }

    fn cell(&self, row: u16, col: u16) -> Option<&vt100::Cell> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.cells
            .get(usize::from(row) * usize::from(self.cols) + usize::from(col))
            .filter(|cell| {
                (!cell.is_wide() || col + 1 < self.cols)
                    && (col != 0 || !cell.is_wide_continuation())
            })
    }

    fn displayed_text(&self, row: u16, col: u16, line: TextLine) -> &str {
        if col < line.start || col >= line.end {
            return "";
        }
        match self.cell(row, col) {
            Some(cell) if cell.is_wide_continuation() => "",
            Some(cell) if cell.has_contents() => cell.contents(),
            // A wide glyph wraps one cell early when it cannot fit across the edge.
            // That unused cell is not part of the text or a link carried to the next row.
            Some(_)
                if line.ending == RowEnd::Wrapped
                    && col + 1 == self.area().right()
                    && self
                        .cell(row + 1, self.area().x)
                        .is_some_and(vt100::Cell::is_wide) =>
            {
                ""
            }
            _ => " ",
        }
    }

    fn range(&self) -> ((u16, u16), (u16, u16)) {
        let (mut start, mut end) = if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        };
        if self
            .cell(start.0, start.1)
            .is_some_and(vt100::Cell::is_wide_continuation)
        {
            start.1 = start.1.saturating_sub(1);
        }
        if self.cell(end.0, end.1).is_some_and(vt100::Cell::is_wide) {
            end.1 = end.1.saturating_add(1).min(self.cols.saturating_sub(1));
        }
        (start, end)
    }

    /// The frozen rows from the top, each with the columns the selection highlights on it
    /// (an empty range where it highlights none), so a frame draws them a row at a time.
    pub fn rows(&self) -> impl Iterator<Item = (&[vt100::Cell], Range<u16>)> {
        let ((top, left), (bottom, right)) = self.range();
        let (moved, cols) = (self.moved, self.cols);
        let area = self.area();
        // `chunks` rejects a size of zero, and a snapshot without columns has no cells.
        self.cells
            .chunks(usize::from(cols).max(1))
            .zip(0..self.rows)
            .map(move |(cells, row)| {
                let highlight = if moved && (top..=bottom).contains(&row) {
                    let first = if row == top { left } else { area.x };
                    let end = if row == bottom {
                        right + 1
                    } else {
                        area.right()
                    };
                    first..end
                } else {
                    0..0
                };
                (cells, highlight)
            })
    }

    pub fn text(&self) -> String {
        let (start, end) = self.range();
        let mut text = String::new();
        if self.rows == 0 || self.cols == 0 {
            return text;
        }
        let area = self.area();
        for row in start.0..=end.0 {
            let line = self.text_line(row);
            let first = if row == start.0 { start.1 } else { area.x };
            let last = if row == end.0 {
                end.1
            } else {
                area.right() - 1
            };
            for col in first..=last {
                text.push_str(self.displayed_text(row, col, line));
            }
            if line.ending == RowEnd::Wrapped && row != end.0 {
                if line.space {
                    text.push(' ');
                }
            } else {
                text.truncate(text.trim_end_matches(' ').len());
                if row != end.0 {
                    text.push('\n');
                }
            }
        }
        text
    }

    pub fn link(&self) -> Option<String> {
        let (row, mut col) = self.start;
        let cell = self.cell(row, col)?;
        if cell.is_wide_continuation() {
            col = col.saturating_sub(1);
        }
        if let Some(uri) = self.cell(row, col)?.hyperlink() {
            return Some(uri.to_owned());
        }
        let clicked = self.text_line(row);
        if !(clicked.start..clicked.end).contains(&col) {
            return None;
        }
        let area = self.area();
        let mut first = row;
        while first > area.y && self.text_line(first - 1).ending == RowEnd::Wrapped {
            first -= 1;
        }
        let mut last = row;
        while last + 1 < area.bottom() && self.text_line(last).ending == RowEnd::Wrapped {
            last += 1;
        }
        let mut line = String::new();
        let mut position = 0;
        for r in first..=last {
            let text = self.text_line(r);
            for c in area.x..area.right() {
                if (r, c) == (row, col) {
                    position = line.len();
                }
                line.push_str(self.displayed_text(r, c, text));
            }
            if text.space && r < last {
                line.push(' ');
            }
        }
        let start = line[..position]
            .rfind(link_separator)
            .map_or(0, |i| i + line[i..].chars().next().unwrap().len_utf8());
        let end = line[position..]
            .find(link_separator)
            .map_or(line.len(), |i| position + i);
        if end == line.len() && self.text_line(last).ending == RowEnd::ClippedToken {
            return None;
        }
        let token = &line[start..end];
        let offset = ["https://", "http://", "mailto:", "file://"]
            .into_iter()
            .filter_map(|scheme| token.find(scheme))
            .min()?;
        let mut uri = token[offset..].trim_end_matches(['.', ',', ';', ':', '!']);
        if uri.ends_with([')', ']', '}']) {
            // Strip unmatched closers from the outside in, keeping balanced URI path components.
            let pairs = [('(', ')'), ('[', ']'), ('{', '}')];
            let mut excess = pairs.map(|(open, close)| {
                uri.matches(close)
                    .count()
                    .saturating_sub(uri.matches(open).count())
            });
            uri = uri.trim_end_matches(|ch| {
                let Some(index) = pairs.iter().position(|&(_, close)| close == ch) else {
                    return false;
                };
                if excess[index] == 0 {
                    return false;
                }
                excess[index] -= 1;
                true
            });
        }
        let link_start = start + offset;
        (position >= link_start && position < link_start + uri.len()).then(|| uri.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_preserves_unicode_wraps_and_frozen_output() {
        let mut parser = vt100::Parser::new(4, 8, 4);
        parser.process("ab界e\u{301}fghijk\r\nnext".as_bytes());
        let mut selection = Selection::new(1, Rect::new(1, 3, 8, 4), parser.screen(), 3, 3);
        selection.update(4, 5);
        parser.process(b"\x1b[2Jreplaced");
        assert_eq!(selection.text(), "界e\u{301}fghijk\nnext");
    }
    #[test]
    fn links_join_wrapped_rows_and_exclude_surrounding_punctuation() {
        let mut parser = vt100::Parser::new(5, 14, 4);
        parser.process(b"See (https://example.org/a(b)).");
        let selection = Selection::new(1, Rect::new(0, 0, 14, 5), parser.screen(), 4, 1);
        assert_eq!(
            selection.link().as_deref(),
            Some("https://example.org/a(b)")
        );
    }
    #[test]
    fn links_discard_nested_surrounding_delimiters_in_any_order() {
        let mut parser = vt100::Parser::new(3, 24, 0);
        parser.process(b"See [{(https://example.org/a(b))}].");
        let body = Rect::new(0, 0, 24, 3);
        let clicked = |x, y| Selection::new(1, body, parser.screen(), x, y).link();
        assert_eq!(clicked(10, 0).as_deref(), Some("https://example.org/a(b)"));
        assert_eq!(clicked(7, 1), None); // the outer closing parenthesis
    }

    #[test]
    fn selection_survives_widened_scrollback() {
        let mut parser = vt100::Parser::new(4, 40, 100);
        for line in 0..20 {
            parser.process(format!("line-{line:02}\r\n").as_bytes());
        }
        parser.screen_mut().set_size(4, 80);
        parser.screen_mut().set_scrollback(6);
        let mut selection = Selection::new(1, Rect::new(1, 3, 80, 4), parser.screen(), 1, 3);
        selection.update(80, 6);
        assert_eq!(selection.text(), "line-11\nline-12\nline-13\nline-14");
    }
    #[test]
    fn clipped_history_glyphs_are_neither_copied_nor_opened() {
        let mut parser = vt100::Parser::new(2, 5, 3);
        parser.process("ab\x1b]8;;https://example.org\x07界\x1b]8;;\x07\r\nx\r\ny".as_bytes());
        parser.screen_mut().set_size(2, 3);
        parser.screen_mut().set_scrollback(1);
        let mut selection = Selection::new(1, Rect::new(0, 0, 3, 2), parser.screen(), 2, 0);
        assert_eq!(selection.link(), None);
        selection.update(0, 0);
        assert_eq!(selection.text(), "ab");
    }
    #[test]
    fn narrowed_history_never_joins_visible_fragments_into_a_different_url() {
        let mut parser = vt100::Parser::new(2, 14, 4);
        parser.process(b"https://bad.x/example.org\r\nnext\r\nlast");
        parser.screen_mut().set_size(2, 8);
        parser.screen_mut().set_scrollback(2);
        let body = Rect::new(0, 0, 8, 2);
        let mut selection = Selection::new(1, body, parser.screen(), 0, 0);
        assert_eq!(selection.link(), None);
        selection.update(7, 1);
        assert_eq!(selection.text(), "https://\nexample.");
    }
    #[test]
    fn highlights_cover_whole_wide_characters_and_full_middle_rows() {
        let mut parser = vt100::Parser::new(4, 8, 0);
        parser.process("one\r\ntwo\r\nab界def\r\n界x".as_bytes());
        let body = Rect::new(2, 1, 8, 4);
        let highlights = |selection: &Selection| {
            selection
                .rows()
                .map(|(_, columns)| columns)
                .collect::<Vec<_>>()
        };
        // Nothing shows before the pointer moves; ending on the left half of 界 takes both.
        let mut selection = Selection::new(1, body, parser.screen(), 3, 1);
        assert_eq!(highlights(&selection), [0..0, 0..0, 0..0, 0..0]);
        selection.update(4, 3);
        assert_eq!(highlights(&selection), [1..8, 0..8, 0..4, 0..0]);
        assert_eq!(selection.text(), "ne\ntwo\nab界");
        // Starting on the right half of 界 takes both as well.
        let mut selection = Selection::new(1, body, parser.screen(), 5, 3);
        selection.update(4, 4);
        assert_eq!(highlights(&selection), [0..0, 0..0, 2..8, 0..3]);
        assert_eq!(selection.text(), "界def\n界x");
    }
}
