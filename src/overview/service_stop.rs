use crate::{
    app::{App, StopService},
    ui::{
        middle_ellipsis,
        picker::{self, Ink, line, write},
    },
};
use ratatui::{Frame, layout::Size, style::Style};

pub(crate) fn draw(frame: &mut Frame, app: &App, stop: &StopService) {
    let ink = Ink::for_window(app);
    let bounds = frame.area();
    let panel = ink.dialog(
        frame,
        &app.dialogs,
        bounds,
        " Stop service ",
        Size::new(66, 8),
        3,
    );
    let content = panel.content;
    let mut y = content.y;
    if content.height >= 2 {
        write(
            frame,
            line(content, y),
            &middle_ellipsis(&stop.service, content.width.into()),
            Style::default().bold(),
        );
        y += 1;
    }
    if content.height >= 3 {
        write(
            frame,
            line(content, y),
            &middle_ellipsis(
                &stop.path.to_string_lossy().replace(char::is_control, "�"),
                content.width.into(),
            ),
            ink.secondary,
        );
        y += 1;
    }
    if y < content.bottom() {
        write(
            frame,
            line(content, y),
            "Stops Compose service",
            Style::default(),
        );
    }
    stop.controls.set(picker::footer(
        frame,
        panel.footer,
        "",
        "y stop",
        "Esc cancel",
        &ink,
    ));
}
