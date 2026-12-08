use std::ops::Range;

/// A read-only copy of the active terminal buffer. The pane can continue printing,
/// resize, enter another screen, or drop old history without invalidating a match.
pub struct Find {
    pub request: u64,
    pub session: u64,
    pub query: String,
    text: String,
    rows: Vec<FindRow>,
    matches: Vec<usize>,
    selected: usize,
    initial_top: usize,
}

struct FindRow {
    cells: Vec<vt100::Cell>,
    bytes: Range<usize>,
}

fn cell_text(cell: &vt100::Cell) -> &str {
    if cell.is_wide_continuation() {
        ""
    } else if cell.has_contents() {
        cell.contents()
    } else {
        " "
    }
}

impl Find {
    pub fn new(request: u64, session: u64, screen: &vt100::Screen) -> Self {
        let mut rows = Vec::with_capacity(screen.history_rows() + usize::from(screen.size().0));
        let mut text = String::new();
        for source in screen.all_rows() {
            let cells: Vec<_> = source.cells().cloned().collect();
            let start = text.len();
            let mut end = start;
            for cell in &cells {
                text.push_str(cell_text(cell));
                if cell.has_contents() {
                    end = text.len();
                }
            }
            if !source.wrapped() {
                text.truncate(end);
            }
            rows.push(FindRow {
                cells,
                bytes: start..text.len(),
            });
            if !source.wrapped() {
                text.push('\n');
            }
        }
        // ASCII folding preserves byte offsets into the original terminal cells.
        text.make_ascii_lowercase();
        Self {
            session,
            request,
            query: String::new(),
            text,
            rows,
            matches: Vec::new(),
            selected: 0,
            initial_top: screen.history_rows().saturating_sub(screen.scrollback()),
        }
    }

    pub fn edit(&mut self, edit: impl FnOnce(&mut String)) {
        let previous = self.query.len();
        edit(&mut self.query);
        if self.query.len() == previous {
            return;
        }
        self.matches.clear();
        self.selected = 0;
        if !self.query.is_empty() {
            let needle = self.query.to_ascii_lowercase();
            self.matches
                .extend(self.text.match_indices(&needle).map(|(byte, _)| byte));
            if let Some(row) = self.rows.get(self.initial_top) {
                let index = self.matches.partition_point(|&byte| byte < row.bytes.start);
                if index < self.matches.len() {
                    self.selected = index;
                }
            }
        }
    }

    pub fn step(&mut self, backward: bool) {
        let count = self.matches.len();
        if count > 0 {
            self.selected = if backward {
                (self.selected + count - 1) % count
            } else {
                (self.selected + 1) % count
            };
        }
    }

    pub fn count(&self) -> (usize, usize) {
        (
            if self.matches.is_empty() {
                0
            } else {
                self.selected + 1
            },
            self.matches.len(),
        )
    }

    // Most search hits are already inside the user's original viewport. Center
    // offscreen hits, also panning right for a history row from a wider window.
    pub fn viewport(&self, height: usize, width: usize) -> (usize, usize) {
        let last = self.rows.len().saturating_sub(height);
        let top = self.initial_top.min(last);
        let Some(&byte) = self.matches.get(self.selected) else {
            return (top, 0);
        };
        let index = self.rows.partition_point(|row| row.bytes.end <= byte);
        let Some(row) = self.rows.get(index) else {
            return (top, 0);
        };
        let top = if (top..top + height).contains(&index) {
            top
        } else {
            index.saturating_sub(height / 2).min(last)
        };
        let mut position = row.bytes.start;
        let mut first = None;
        let mut right = 0;
        for (col, cell) in row.cells.iter().enumerate() {
            position += cell_text(cell).len();
            if position > byte {
                first.get_or_insert(col);
                right = col + 1 + usize::from(cell.is_wide());
            }
            if position >= row.bytes.end || position >= byte + self.query.len() {
                break;
            }
        }
        let column = first.unwrap_or(0);
        let mut left = if right <= width {
            0
        } else {
            column
                .saturating_sub(width / 3)
                .max((right - width).min(column))
        };
        if left > 0 && row.cells[left].is_wide_continuation() {
            // The chosen hit starts on a lead cell, so this half-cell precedes it.
            left += 1;
        }
        (top, left)
    }

    pub fn cells(&self, index: usize) -> Option<&[vt100::Cell]> {
        Some(&self.rows.get(index)?.cells)
    }

    /// Column ranges covering matches on one row. Wide glyphs, combining marks,
    /// and a match across a soft wrap keep their original terminal coordinates.
    pub fn highlights(
        &self,
        index: usize,
        left: usize,
        width: usize,
        mut mark: impl FnMut(Range<usize>, bool),
    ) {
        if self.matches.is_empty() {
            return;
        }
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let mut hit = self
            .matches
            .partition_point(|&start| start + self.query.len() <= row.bytes.start);
        let mut byte = row.bytes.start;
        let selected = self.matches[self.selected];
        for (col, cell) in row
            .cells
            .iter()
            .enumerate()
            .take(left.saturating_add(width))
        {
            if byte >= row.bytes.end || hit == self.matches.len() {
                break;
            }
            let next = byte + cell_text(cell).len();
            while hit < self.matches.len() && self.matches[hit] + self.query.len() <= byte {
                hit += 1;
            }
            let end = col + 1 + usize::from(cell.is_wide());
            if col >= left
                && end <= left.saturating_add(width)
                && next > byte
                && self.matches.get(hit).is_some_and(|&start| start < next)
            {
                mark(
                    col - left..end - left,
                    selected < next && selected + self.query.len() > byte,
                );
            }
            byte = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_joins_soft_wraps_and_highlights_wide_combining_cells() {
        let mut parser = vt100::Parser::new(3, 4, 5);
        parser.process("a界be\u{301}f\r\nother".as_bytes());
        let mut find = Find::new(1, 2, parser.screen());
        find.edit(|query| query.push_str("界be\u{301}"));
        assert_eq!(find.count(), (1, 1));
        let mut cols = Vec::new();
        find.highlights(0, 0, 4, |range, selected| {
            assert!(selected);
            cols.extend(range);
        });
        assert_eq!(cols, [1, 2, 3]);
        cols.clear();
        find.highlights(1, 0, 4, |range, _| cols.extend(range));
        assert_eq!(cols, [0]);
        find.edit(|query| query.clear());
        find.edit(|query| query.push_str("foth"));
        assert_eq!(find.count(), (0, 0));
    }

    #[test]
    fn alternate_buffer_excludes_primary_history_and_survives_live_repaints() {
        let mut parser = vt100::Parser::new(3, 12, 8);
        parser.process(b"first\r\nsecond\r\nprimary text\r\nlast");
        parser.process(b"\x1b[?1049h\x1b[2J\x1b[Halternate");
        let mut find = Find::new(1, 2, parser.screen());
        parser.process(b"\x1b[?1049l");
        find.edit(|query| query.push_str("primary"));
        assert_eq!(find.count(), (0, 0));
        find.edit(|query| query.clear());
        find.edit(|query| query.push_str("ALTERNATE"));
        assert_eq!(find.count(), (1, 1));
    }

    #[test]
    fn narrowed_history_shows_the_whole_selected_wide_match() {
        let mut parser = vt100::Parser::new(2, 10, 4);
        parser.process("abc界xy\r\nnext\r\nlast".as_bytes());
        parser.screen_mut().set_size(2, 4);
        let mut find = Find::new(1, 2, parser.screen());
        find.edit(|q| q.push_str("界x"));
        let (top, left) = find.viewport(2, 4);
        assert_eq!(top, 0);
        assert!(left <= 3 && left + 4 >= 6);
        let mut marked = Vec::new();
        find.highlights(top, left, 4, |range, _| marked.extend(range));
        assert_eq!(marked.len(), 3);
        // The same glyph would be blank on another row whose viewport cuts it in half.
        find.highlights(top, 0, 4, |_, _| panic!("highlighted half a glyph"));
    }
}
