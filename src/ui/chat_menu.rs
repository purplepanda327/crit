//! The chat strip's popovers share one cell layout for painting, scrolling and pointer input.
use super::{App, Frame, Rect, Style, UnicodeWidthStr, picker};
use crate::app::ChatMenu;
use ratatui::widgets::Clear;

pub(super) fn draw(frame: &mut Frame, app: &App, menu: &ChatMenu) {
    if let Some(filter) = menu.offload_filter() {
        return super::offload_jobs::draw(frame, app, menu, filter);
    }
    let bounds = super::terminal_area(frame.area().as_size());
    let natural = |label: &str, hint: &str| {
        2 + label.width() + if hint.is_empty() { 0 } else { 2 + hint.width() }
    };
    let widths: Vec<_> = menu
        .rows
        .iter()
        .map(|r| natural(&r.label, r.hint))
        .collect();
    let footer_width = "↑↓ choose  Enter select  Esc close".width();
    // Two border cells and one inset on either side of the text.
    let wanted = widths
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(menu.title.width())
        .max(footer_width)
        + 4;
    let width = wanted.min(usize::from(bounds.width)) as u16;
    let inner = width.saturating_sub(4);
    let heights: Vec<_> = menu
        .rows
        .iter()
        .zip(&widths)
        .map(|(row, &needed)| 1 + usize::from(!row.hint.is_empty() && needed > usize::from(inner)))
        .collect();
    let lines = heights.iter().sum::<usize>().clamp(1, 12) as u16;
    let gap = u16::from(bounds.height >= lines + 5);
    let rule = u16::from(bounds.height >= lines + 6);
    let height = (4 + gap + rule + lines).min(bounds.height);
    let anchor = if menu.is_device_filter() {
        app.chat_strip.filter_hit
    } else {
        app.chat_strip
            .hits
            .iter()
            .find(|(_, index)| index.is_none())
            .map(|(r, _)| *r)
    };
    let x = anchor.map_or(bounds.x, |r| r.x).min(bounds.right() - width);
    let area = Rect::new(x, bounds.y, width, height);
    let ink = picker::Ink::for_window(app);
    frame.render_widget(Clear, area);
    frame.render_widget(ink.block(), area);
    let row = Rect::new(x + 2, area.y + 1, inner, 1);
    picker::write(frame, row, menu.title, Style::default().bold());
    let list = Rect::new(
        row.x,
        row.y + 1 + gap,
        inner,
        height.saturating_sub(4 + gap + rule),
    );
    menu.bounds.set(area);
    let space = usize::from(list.height);
    let mut first = menu.first.get().min(menu.selected);
    let mut occupied: usize = heights
        .get(first..=menu.selected)
        .unwrap_or_default()
        .iter()
        .sum();
    while occupied > space && first < menu.selected {
        occupied -= heights[first];
        first += 1;
    }
    // A taller window or shorter roster can bring earlier choices back into view.
    let mut remaining: usize = heights[first..].iter().take(space).sum();
    while first > 0 && remaining + heights[first - 1] <= space {
        first -= 1;
        remaining += heights[first];
    }
    menu.first.set(first);
    let mut hits = menu.visible_rows.borrow_mut();
    hits.clear();
    for (index, item) in menu.rows.iter().enumerate().skip(first) {
        let room = space - hits.len();
        if room == 0 || (heights[index] > room && !hits.is_empty()) {
            break;
        }
        let line = picker::line(list, list.y + hits.len() as u16);
        let selected = index == menu.selected;
        let stacked = heights[index] == 2 && room >= 2;
        picker::option(
            frame,
            line,
            &item.label,
            if stacked { "" } else { item.hint },
            selected,
            &ink,
        );
        hits.push(index);
        if stacked {
            let detail = picker::line(list, line.y + 1);
            picker::write(frame, picker::indented(detail, 2), item.hint, ink.secondary);
            if selected {
                frame.buffer_mut().set_style(detail, ink.selection);
            }
            hits.push(index);
        }
    }
    menu.list.set(Rect {
        height: hits.len() as u16,
        ..list
    });
    if menu.rows.is_empty() {
        picker::write(frame, list, "No active chats", ink.secondary);
    }
    let clipped = first > 0 || hits.last().is_some_and(|&last| last + 1 < menu.rows.len());
    let hint = if clipped {
        format!("↑↓ {}/{}", menu.selected + 1, menu.rows.len())
    } else {
        "↑↓ choose".into()
    };
    let (accept, close) = if usize::from(inner) >= footer_width {
        ("Enter select", "Esc close")
    } else {
        ("Enter", "Esc")
    };
    let footer = Rect {
        y: area.bottom() - 2,
        ..row
    };
    if rule > 0 {
        for x in footer.x..footer.right() {
            frame.buffer_mut()[(x, footer.y - 1)]
                .set_symbol("─")
                .set_style(ink.rule);
        }
    }
    menu.actions.set(picker::footer(
        frame,
        footer,
        &hint,
        if menu.rows.is_empty() { "" } else { accept },
        close,
        &ink,
    ));
}
