use super::picker::{Ink, indented, line, write};
use crate::app::{NewTabHit, NewTabPointer};
use crate::dialog_size::DialogSizes;
use ratatui::{
    Frame,
    layout::{Alignment, Margin, Rect, Size},
    style::Style,
};

/// What can be done instead of closing every session, beside staying.
#[derive(Default)]
pub(super) struct Choices {
    /// The workspace can go on without its windows.
    pub leave: bool,
    pub handoff: bool,
    pub update: Option<u64>,
}

impl Choices {
    fn rows(&self, wide: bool) -> Vec<(char, String)> {
        let mut rows = Vec::new();
        if self.leave {
            let label = if wide {
                "Leave it running and close this view"
            } else {
                "Leave it running"
            };
            rows.push(('d', label.into()));
        }
        if self.handoff {
            let label = if wide {
                "Hand off eligible chats and quit"
            } else {
                "Hand off & exit"
            };
            rows.push(('m', label.into()));
        }
        if let Some(build) = self.update {
            let on = if wide { "on build" } else { "on" };
            rows.push(('u', format!("Restart {on} {build}")));
        }
        rows
    }
}

pub(super) fn draw(
    frame: &mut Frame,
    dialogs: &DialogSizes,
    pointer: &NewTabPointer,
    choices: &Choices,
    ink: &Ink,
) {
    let count = choices.rows(false).len() as u16;
    let area = dialogs.bounds(frame.area(), "Exit Crit?", Size::new(48, 9 + count));
    ink.draw_frame(frame, area, dialogs.cell);

    let pad = if area.width >= 42 { 3 } else { 2 };
    let body = area.inner(Margin::new(pad, 1));
    write(
        frame,
        line(body, body.y),
        "Exit Crit?",
        Style::default().bold(),
    );
    let footer = line(body, body.bottom() - 1);
    let mut actions_y = footer.y - count;
    let first = body.y + 1;
    let show_divider = actions_y.saturating_sub(first) > 3;
    let divider = actions_y - u16::from(show_divider);
    let details = first + divider.saturating_sub(first + 3) / 2;
    for (offset, (label, detail, compact)) in [
        (
            "On exit",
            "Sessions and owned checks stop",
            "Sessions & checks stop",
        ),
        ("On launch", "Saved chats reopen", "Saved chats reopen"),
        (
            "On disk",
            "Checkouts and volumes stay",
            "Checkouts/volumes stay",
        ),
    ]
    .into_iter()
    .enumerate()
    .take(usize::from(divider.saturating_sub(details)))
    {
        let row = line(body, details + offset as u16);
        if body.width >= 41 {
            write(frame, row, label, ink.secondary);
            write(frame, indented(row, 11), detail, Style::default());
        } else {
            let text = if detail.len() <= usize::from(row.width) {
                detail
            } else {
                compact
            };
            write(frame, row, text, Style::default());
        }
    }
    if show_divider {
        for x in body.x..body.right() {
            frame.buffer_mut()[(x, divider)]
                .set_symbol("─")
                .set_style(ink.rule);
        }
    }

    pointer.begin();
    for (key, label) in choices.rows(body.width >= 40) {
        let hit = action(
            frame,
            line(body, actions_y),
            &format!(" {} ", key.to_ascii_uppercase()),
            &label,
            ink.selection.bold(),
            Alignment::Left,
        );
        pointer.add(hit, NewTabHit::Shortcut(key));
        actions_y += 1;
    }
    let stay = if body.width >= 25 {
        "Keep open"
    } else {
        "Stay"
    };
    let back = action(
        frame,
        footer,
        " Esc ",
        stay,
        Style::default().reversed().bold(),
        Alignment::Left,
    );
    let exit = action(
        frame,
        footer,
        " Y ",
        "Exit",
        ink.selection.bold(),
        Alignment::Right,
    );
    pointer.add(back, NewTabHit::Back);
    pointer.add(exit, NewTabHit::Accept);
}

fn action(
    frame: &mut Frame,
    row: Rect,
    key: &str,
    label: &str,
    key_style: Style,
    align: Alignment,
) -> Rect {
    let key_width = key.len() as u16;
    let width = key_width + 1 + label.len() as u16;
    let x = if align == Alignment::Right {
        row.right() - width
    } else {
        row.x
    };
    let hit = Rect::new(x, row.y, width, 1);
    write(frame, hit, key, key_style);
    write(frame, indented(hit, key_width + 1), label, Style::default());
    hit
}
