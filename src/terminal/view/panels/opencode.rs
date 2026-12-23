use super::{Grid, ViewRow, blank};
use std::ops::Range;

impl Grid<'_> {
    /// OpenCode paints a bordered list over its composer. Each option takes
    /// one row, with the spare columns used for the description.
    pub(super) fn command_row(&self, y: usize, cols: &Range<usize>, width: u16) -> Option<ViewRow> {
        if !self.screen.alternate_screen() || self.cursor.is_some_and(|(row, _)| row == y) {
            return None;
        }
        let cells = self.rows[y];
        let ink = self.ink(y, cols)?;
        let right = ink.end - 1;
        let rail = cells[ink.start].contents();
        if !matches!(rail, "│" | "┃") || cells[right].contents() != rail || right - ink.start < 5
        {
            return None;
        }
        let body = ink.start + 1..right;
        let text = self.ink(y, &body)?;
        let color = cells[body.start].bgcolor();
        if cells[text.start].contents() != "/"
            || !blank(&cells[body.start])
            || !blank(&cells[body.end - 1])
            || color == cells[ink.start].bgcolor()
            || !cells[body.clone()].iter().all(|c| c.bgcolor() == color)
        {
            return None;
        }
        let command_end = (text.start..text.end)
            .find(|&x| blank(&cells[x]))
            .unwrap_or(text.end);
        let head = ink.start - cols.start;
        let tail = cols.end - right;
        let room = usize::from(width).checked_sub(head + 1 + tail)?;
        if room == 0 {
            return None;
        }
        let mut end = (body.start + room).min(text.end);
        if end > command_end && end < text.end && !blank(&cells[end]) {
            // Drop a partial description word when an earlier one fits.
            let first_word = (command_end..text.end).find(|&x| !blank(&cells[x]));
            if let Some(start) = first_word
                && let Some(space) = (start + 1..end).rfind(|&x| blank(&cells[x]))
            {
                end = space;
            }
        }
        if cells[end].is_wide_continuation() {
            end -= 1;
        }
        let mut row = ViewRow::new();
        row.padding = false;
        row.append(y, cols.start as u16..end as u16);
        let content_width = (head + 1 + room) as u16;
        // Preserve blank click targets at the far side of the choice. Extra
        // padding uses the same paint and has no source coordinate.
        let padding = usize::from(content_width - row.width).min(body.end - text.end);
        row.append(y, (body.end - padding) as u16..body.end as u16);
        if row.width < content_width {
            row.stretches
                .push((row.width..content_width, (y, (body.end - 1) as u16)));
        }
        row.append(y, right as u16..cols.end as u16);
        row.width = width;
        Some(row)
    }

    /// The row below the composer's shadow has a checkout label on the left
    /// and key hints on the right. Keep those hints on the status row.
    pub(super) fn composer_status(
        &self,
        y: usize,
        cols: &Range<usize>,
        width: u16,
    ) -> Option<ViewRow> {
        let shadow = y.checked_sub(1)?;
        let rail = self.ink(shadow, cols)?.start;
        if self.rows[shadow][rail].contents() != "╹"
            || self.rows[shadow].get(rail + 1)?.contents() != "▀"
        {
            return None;
        }
        let cells = self.rows[y];
        let ink = self.ink(y, cols)?;
        let gap = ink
            .clone()
            .filter(|&x| blank(&cells[x]) && !blank(&cells[x - 1]))
            .map(|x| x..x + cells[x..ink.end].iter().take_while(|c| blank(c)).count())
            .max_by_key(Range::len)
            .filter(|r| r.len() >= 4)?;
        let margin = (cols.end - ink.end).min(3);
        let end = usize::from(width).checked_sub(margin)?;
        let label_start = ink.start - cols.start;
        let hint_budget = end.saturating_sub(label_start + 2 + end / 3);
        let first_hint = (gap.end..ink.end)
            .find(|&x| {
                !blank(&cells[x])
                    && (x == gap.end || (blank(&cells[x - 1]) && blank(&cells[x - 2])))
                    && ink.end - x <= hint_budget
            })
            .unwrap_or(ink.end);
        let left_end = end - (ink.end - first_hint);
        let budget = left_end.checked_sub(label_start + 2)?;
        let mut label = gap.start.saturating_sub(budget).max(ink.start);
        if cells[label].is_wide_continuation() {
            label += 1;
        }
        let mut row = ViewRow::new();
        row.padding = false;
        row.append(y, cols.start as u16..ink.start as u16);
        row.append(y, label as u16..gap.start as u16);
        if row.width < left_end as u16 {
            row.stretches
                .push((row.width..left_end as u16, (y, gap.start as u16)));
        }
        row.append(y, first_hint as u16..(ink.end + margin) as u16);
        row.width = width;
        Some(row)
    }
}
