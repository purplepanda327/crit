//! Keep the painted border and margins of an inset message around its fitted text.
use super::{Grid, ViewRow, blank};
use std::ops::Range;

impl Grid<'_> {
    /// The body begins after the vertical rail and ends at the outside margin.
    pub(super) fn card_body(&self, y: usize, cols: &Range<usize>) -> Option<Range<usize>> {
        let cells = &self.rows[y][cols.clone()];
        let rail = cells.iter().position(|c| !blank(c))?;
        let outside = cells.last()?.bgcolor();
        if !matches!(cells[rail].contents(), "┃" | "│" | "║")
            || !cells[..rail].iter().all(|c| c.bgcolor() == outside)
        {
            return None;
        }
        let last = cells
            .iter()
            .rposition(|c| c.bgcolor() != outside || !blank(c))?;
        // In a draft the rail is on the outer background. In a submitted
        // message the same rail is on the message background.
        let color = cells[last].bgcolor();
        (last > rail
            && color != outside
            && (cells[rail].bgcolor() == color || cells[rail + 1].bgcolor() == color))
            .then_some(cols.start + rail + 1..cols.start + last + 1)
    }

    pub(super) fn flow_card(
        &self,
        rows: Range<usize>,
        cols: &Range<usize>,
        body: Range<usize>,
        width: u16,
        out: &mut Vec<ViewRow>,
    ) {
        let fixed = cols.len() - body.len();
        if usize::from(width) <= fixed {
            out.extend(self.flow_region(rows, body, width, true));
            return;
        }
        // Only reserve inner padding that exists on both sides of every text row.
        // Keep a blank input cell with the text when the cursor is there.
        let mut pad = rows
            .clone()
            .filter_map(|y| self.ink(y, &body))
            .map(|ink| (ink.start - body.start).min(body.end - ink.end))
            .min()
            .unwrap_or(0)
            .min((usize::from(width) - fixed - 1) / 2);
        if let Some((y, x)) = self.cursor
            && rows.contains(&y)
            && body.contains(&usize::from(x))
        {
            let x = usize::from(x);
            pad = pad.min(x - body.start).min(body.end - 1 - x);
        }
        let text = body.start + pad..body.end - pad;
        let room = width - (fixed + 2 * pad) as u16;
        for mut part in self.flow_region(rows.clone(), text.clone(), room, true) {
            let y = part.cell(0).map_or(rows.start, |(r, _)| r);
            let cells = self.rows[y];
            // A host line can end on a glyph. Take the background for any new
            // display cells from a real painted blank inside this same message.
            if part.fill.is_none() {
                let color = cells[body.end - 1].bgcolor();
                part.fill = body
                    .clone()
                    .rev()
                    .find(|&x| blank(&cells[x]) && cells[x].bgcolor() == color)
                    .map(|x| (y, x as u16));
            }
            let padding = part.padding;
            let mut row = ViewRow::new();
            let left = self.source_row(y, cols.start..text.start);
            row.add_part(left.width, left);
            row.add_text_part(room, part);
            let right = self.source_row(y, text.end..cols.end);
            row.add_part(right.width, right);
            row.padding = padding;
            out.push(row);
        }
    }
}
