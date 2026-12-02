use super::{Theme, ui, write};
use crate::app::{App, StopService};
use ratatui::{
    Frame,
    layout::{Rect, Size},
    text::Span,
    widgets::{Block, Clear, Padding},
};

pub(crate) fn draw(frame: &mut Frame, app: &App, stop: &StopService) {
    let theme = Theme::for_window(app);
    let area = app
        .dialogs
        .bounds(frame.area(), " Stop service ", Size::new(66, 8));
    let block = Block::bordered()
        .style(
            theme
                .palette
                .map_or(theme.primary, |c| theme.primary.bg(ui::tab_color(c, 8))),
        )
        .border_style(theme.muted)
        .title(Span::styled(" Stop service ", theme.accent.bold()))
        .padding(Padding::horizontal(u16::from(area.width >= 42)));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    ui::draw_dialog_grip(frame, area);
    let line = |y| Rect::new(inner.x, y, inner.width, 1);
    write(
        frame,
        line(inner.y),
        &ui::middle_ellipsis(&stop.service, inner.width.into()),
        theme.primary.bold(),
    );
    write(
        frame,
        line(inner.y + 1),
        &ui::middle_ellipsis(
            &stop.path.to_string_lossy().replace(char::is_control, "�"),
            inner.width.into(),
        ),
        theme.muted,
    );
    write(
        frame,
        line(inner.y + 3),
        "Stops this Compose service.",
        theme.primary,
    );
    let footer = line(inner.bottom() - 1);
    write(frame, footer, "y stop · Esc cancel", theme.primary.bold());
    stop.controls.set(footer);
}
