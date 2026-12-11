use super::picker::{Ink, indented, line, write};
use crate::app::{NewTabHit, NewTabPointer};
use crate::dialog_size::DialogSizes;
use ratatui::{
    Frame,
    layout::{Alignment, Margin, Rect, Size},
    style::Style,
};

pub(super) fn draw(
    frame: &mut Frame,
    dialogs: &DialogSizes,
    pointer: &NewTabPointer,
    handoff: bool,
    ink: &Ink,
) {
    let area = dialogs.bounds(
        frame.area(),
        "Exit Crit?",
        Size::new(48, 9 + u16::from(handoff)),
    );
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
    let actions_y = footer.y - u16::from(handoff);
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
    if handoff {
        let label = if body.width >= 36 {
            "Hand off eligible chats and quit"
        } else {
            "Hand off & exit"
        };
        let hit = action(
            frame,
            line(body, actions_y),
            " M ",
            label,
            ink.selection.bold(),
            Alignment::Left,
        );
        pointer.add(hit, NewTabHit::Shortcut('m'));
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
