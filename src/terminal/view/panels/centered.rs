//! Fit the empty space around a centered composer before resizing its contents.
use super::{Grid, PanelScroll, ViewRow, place};
use ratatui::layout::Rect;

impl Grid<'_> {
    pub(super) fn centered(
        &self,
        height: u16,
        width: u16,
        offset: Option<usize>,
    ) -> Option<(Vec<ViewRow>, PanelScroll)> {
        let (cy, _) = self.cursor?;
        let full = 0..self.rows[cy].len();
        let body = self.card_body(cy, &full)?;
        let rail = body.start - 1;
        let right = full.end - body.end;
        // An ordinary chat has small fixed insets. A centered surface has
        // matching outer gutters and the same rail and paint on adjacent rows.
        if rail.min(right) < 4
            || rail.abs_diff(right) > 1
            || ![cy.checked_sub(1), Some(cy + 1)]
                .into_iter()
                .flatten()
                .any(|r| r < self.rows.len() && self.card_body(r, &full).as_ref() == Some(&body))
        {
            return None;
        }
        // Retain one outside cell on each side for the border and background
        // mapping even when a very narrow viewer has to wrap the draft again.
        let cols = rail - 1..body.end + 1;
        let outside = |y| {
            self.ink(y, &full)
                .is_some_and(|ink| ink.start < cols.start || ink.end > cols.end)
        };
        let header_end = (0..cy).rfind(|&y| outside(y)).map_or(0, |y| y + 1);
        let footer_start = (cy + 1..self.rows.len())
            .find(|&y| outside(y))
            .unwrap_or(self.rows.len());
        let start = (header_end..=cy).find(|&y| self.ink(y, &cols).is_some())?;
        let end = (cy..footer_start).rfind(|&y| self.ink(y, &cols).is_some())? + 1;

        let mut header = self.flow(0..header_end, full.clone(), width);
        let mut footer = self.flow(footer_start..self.rows.len(), full, width);
        let chrome = usize::from(height) - 1;
        header.truncate(chrome.div_ceil(2));
        footer.drain(..footer.len().saturating_sub(chrome - header.len()));
        let available = usize::from(height) - header.len() - footer.len();
        let inner = width.min(cols.len() as u16);
        let left = (width - inner).div_ceil(2);
        let content = self.flow(start..end, cols, inner);
        let visible = available.min(content.len());
        let free = available - visible;
        let above = start - header_end;
        let gaps = above + footer_start - end;
        let top = if gaps == 0 {
            free / 2
        } else {
            (free * above + gaps / 2) / gaps
        };
        let area = Rect::new(left, (header.len() + top) as u16, inner, visible as u16);
        let (body, offset, max_offset) = place(content, visible, offset, true);

        let mut margin = ViewRow::new();
        margin.fill = Some((cy, 0));
        margin.synthetic = true;
        header.extend(std::iter::repeat_n(margin.clone(), top));
        for part in body {
            let mut row = ViewRow::new();
            row.fill = margin.fill;
            row.add_part(left, margin.clone());
            row.add_text_part(inner, part);
            header.push(row);
        }
        header.extend(std::iter::repeat_n(margin, free - top));
        header.append(&mut footer);
        Some((
            header,
            PanelScroll {
                area,
                offset,
                max_offset,
            },
        ))
    }
}
