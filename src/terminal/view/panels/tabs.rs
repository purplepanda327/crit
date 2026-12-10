//! Fit the application's painted tab buttons and adjacent add button onto one row.
use super::{ViewRow, blank, panel_widths};
use std::ops::Range;

pub(super) struct TabBar<'a> {
    cells: &'a [vt100::Cell],
    tabs: Vec<Range<usize>>,
    add: usize,
}

fn close(cell: &vt100::Cell) -> bool {
    matches!(cell.contents(), "✕" | "×" | "✖")
}

impl<'a> TabBar<'a> {
    pub fn controls_end(&self) -> u16 {
        (self.add + 2).min(self.cells.len()) as u16
    }

    pub fn read(cells: &'a [vt100::Cell]) -> Option<Self> {
        // OpenCode paints each tab on a button background. Its final standalone
        // plus is outside those buttons. A line of prose ending in '+' is not a bar.
        let add = cells.iter().rposition(|c| !blank(c))?;
        if cells[add].contents() != "+" || add < 3 || !blank(&cells[add - 1]) {
            return None;
        }
        let background = cells[add].bgcolor();
        let buttons = &cells[..add - 1];
        if !buttons
            .iter()
            .any(|c| !blank(c) && c.bgcolor() != background)
        {
            return None;
        }
        let end = buttons
            .iter()
            .rposition(|c| !blank(c) || c.bgcolor() != background)?
            + 1;
        let gutter = buttons[..end].iter().take_while(|c| blank(c)).count();
        let mut tabs = Vec::new();
        let mut start = 0;
        let mut last_ink = None;
        for x in 0..end {
            if blank(&cells[x]) {
                continue;
            }
            if let Some(last) = last_ink {
                // Neighboring inactive tabs can have the same background. Their
                // title gutters still delimit the click targets. Hover shows a
                // close button inside a tab, not another title.
                let decoration =
                    (last + 1..=x).find(|&i| cells[i].bgcolor() != cells[i - 1].bgcolor());
                let boundary =
                    decoration.or_else(|| (gutter >= 2 && x - last > gutter).then(|| x - gutter));
                if let Some(next) = boundary
                    && !close(&cells[x])
                {
                    tabs.push(start..next);
                    start = next;
                }
            }
            last_ink = Some(x);
        }
        last_ink?;
        tabs.push(start..end);
        Some(Self { cells, tabs, add })
    }

    pub fn fit(&self, width: u16, cursor: Option<(usize, u16)>) -> ViewRow {
        let width = usize::from(width);
        let mut row = ViewRow::new();
        row.padding = false;
        // Preserve native spacing and hit targets whenever the actual controls fit.
        // A wider pane adds empty space after the bar, never between the tabs and '+'.
        if self.add < width {
            row.append(0, 0..width.min(self.cells.len()) as u16);
        } else {
            let last = self.add + 1;
            let button = if width >= 4 {
                self.add - 1..(last + 1).min(self.cells.len())
            } else {
                self.add..last
            };
            let room = width - button.len();
            if room > 0 {
                let count = (room / 5).max(1).min(self.tabs.len());
                let selected = self
                    .tabs
                    .iter()
                    .position(|tab| {
                        self.cells[tab.clone()]
                            .iter()
                            .any(|c| !blank(c) && (c.bold() || c.inverse()))
                    })
                    .unwrap_or(0);
                let start = selected
                    .saturating_sub(count / 2)
                    .min(self.tabs.len() - count);
                let shown = &self.tabs[start..start + count];
                let sizes: Vec<_> = shown.iter().map(Range::len).collect();
                for (tab, budget) in shown.iter().zip(panel_widths(&sizes, room as u16)) {
                    self.append_tab(&mut row, tab.clone(), usize::from(budget));
                }
            }
            row.append(0, button.start as u16..button.end as u16);
        }
        if let Some((0, x)) = cursor {
            row.cursor = (0..row.width).find(|&col| row.target(col) == Some((0, x)));
        }
        if self.cells.last().is_some_and(blank) {
            row.fill = Some((0, self.cells.len() as u16 - 1));
        }
        row
    }

    fn append_tab(&self, row: &mut ViewRow, tab: Range<usize>, width: usize) {
        if tab.len() <= width {
            row.append(0, tab.start as u16..tab.end as u16);
            return;
        }
        let first = tab.clone().find(|&x| !blank(&self.cells[x])).unwrap();
        let last = tab.clone().rfind(|&x| !blank(&self.cells[x])).unwrap();
        let keep_close = width > 1 && close(&self.cells[last]);
        let pad = usize::from(width >= 5 && first > tab.start);
        let budget = width - pad - usize::from(keep_close);
        let mut end = (first + budget).min(if keep_close { last } else { tab.end });
        // Preserve a complete glyph at the label's cut. The blank gutter is a
        // genuine cell of this button, so even that padding remains clickable.
        if end < tab.end && self.cells[end].is_wide_continuation() {
            end -= 1;
        }
        row.append(0, (first - pad) as u16..end as u16);
        if let Some(space) = tab.clone().find(|&x| blank(&self.cells[x])) {
            for _ in end - first..budget {
                row.append(0, space as u16..space as u16 + 1);
            }
        }
        if keep_close {
            row.append(0, last as u16..last as u16 + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::terminal::view::FittedView;
    use ratatui::layout::Position;

    #[test]
    fn tab_controls_stay_on_row_zero_with_or_without_a_matching_sidebar_edge() {
        for sidebar in [true, false] {
            let mut parser = vt100::Parser::new(22, 110, 0);
            parser.process(b"\x1b[?1049h\x1b[?25l");
            parser.process(
                format!(
                    "\x1b[44m{:<24}\x1b[45;1m   {:<19}✕ \x1b[22;44m{:<24}\x1b[0m +",
                    "   First conversation", "Second conversation", "   Third conversation"
                )
                .as_bytes(),
            );
            for y in 2..=22 {
                parser.process(format!("\x1b[{y};1Htranscript line {y}").as_bytes());
                if sidebar {
                    parser.process(format!("\x1b[{y};73H\x1b[46m\x1b[K\x1b[0m").as_bytes());
                }
            }
            let screen = parser.screen();
            for width in [179, 110, 75, 70, 42, 8, 1] {
                let fit = |offset| FittedView::new(screen, 8, width, offset, None, false).unwrap();
                let live = fit(None);
                assert!(live.max_offset > 0);
                let visible = |view: &FittedView| view.screen.rows(0, width).next().unwrap();
                let row = visible(&live);
                for offset in [0, 3, usize::MAX] {
                    let scrolled = fit(Some(offset));
                    assert_eq!(visible(&scrolled), row);
                    let hit = |glyph: &str| {
                        (0..width)
                            .find(|&x| scrolled.screen.cell(0, x).unwrap().contents() == glyph)
                            .unwrap()
                    };
                    assert_eq!(scrolled.source(hit("+"), 0), Some(Position::new(73, 0)));
                    assert!(scrolled.tab_at(hit("+"), 0));
                    assert!(!scrolled.scrolls_at(hit("+"), 0));
                    if width >= 8 {
                        assert_eq!(scrolled.source(hit("S"), 0), Some(Position::new(27, 0)));
                        assert_eq!(scrolled.source(hit("✕"), 0), Some(Position::new(46, 0)));
                    }
                    if width >= 42 {
                        assert_eq!(scrolled.source(hit("F"), 0), Some(Position::new(3, 0)));
                        assert_eq!(scrolled.source(hit("T"), 0), Some(Position::new(51, 0)));
                    }
                    if width >= 75 {
                        assert_eq!(
                            row.trim_end(),
                            screen.rows(0, 110).next().unwrap().trim_end()
                        );
                    }
                }
            }
        }
    }
}
