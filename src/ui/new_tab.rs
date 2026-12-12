use super::{
    input_line, message_chunks, middle_ellipsis,
    picker::{Ink, footer, indented, line, option, write},
    project_row_label,
};
use crate::app::{App, NewTabDestination, NewTabHit, NewTabPicker, NewTabStep, ProjectPicker};
use ratatui::{
    Frame,
    layout::{Rect, Size},
    style::Style,
};
use unicode_width::UnicodeWidthStr;

pub(super) fn draw(frame: &mut Frame, app: &App, picker: &NewTabPicker) {
    picker.pointer.begin();
    let ink = Ink::for_window(app);
    let bounds = frame.area();
    let panel = ink.dialog(
        frame,
        &app.dialogs,
        bounds,
        " New tab ",
        Size::new(
            56,
            match (&picker.project_name, picker.hosts.len().min(4) as u16) {
                _ if matches!(&picker.step, NewTabStep::Folder(folder) if folder.source().is_some()) => 17,
                (None, _) => 11,
                (Some(_), 0) => 14,
                // A label and a blank line for the paired devices, and two rows for each.
                (Some(_), hosts) => 17 + 2 * hosts,
            },
        ),
        4,
    );
    if panel.content.width < 5 || panel.content.is_empty() {
        return;
    }

    let error = picker
        .error
        .as_ref()
        .map(|s| s.replace(char::is_control, " "));
    let error_rows = error
        .as_deref()
        .map_or(0, |error| {
            if panel.content.height >= 5 && error.width() > usize::from(panel.content.width) {
                2
            } else {
                1
            }
        })
        .min(panel.content.height.saturating_sub(1));
    let content = Rect {
        height: panel.content.height - error_rows,
        ..panel.content
    };
    header(frame, panel.header, picker, &ink);

    let root = matches!(picker.step, NewTabStep::Destinations);
    // The paired device that the selected row starts the program on.
    let host = match picker.destinations.get(picker.selected) {
        Some(NewTabDestination::HostCheckout(host) | NewTabDestination::SendCheckout(host)) => {
            picker.hosts.get(*host)
        }
        _ => None,
    };
    let accept = match &picker.step {
        _ if picker.opening.is_some() => {
            let waiting = host.map_or_else(
                || "Opening tab…".to_owned(),
                |host| format!("Starting on {}…", host.label),
            );
            write(frame, line(content, content.y), &waiting, ink.secondary);
            ""
        }
        NewTabStep::Destinations => {
            let rows = picker.destinations.len() as u16;
            let hosted = u16::from(!picker.hosts.is_empty());
            // Each group has a label where all of them fit, and a blank line above it where
            // those fit too.
            let group = picker
                .project_name
                .as_deref()
                .filter(|_| content.height > rows + hosted);
            let spaced = content.height >= rows + 2 * (1 + hosted);
            let mut y = content.y;
            let first = (picker.selected + 1).saturating_sub(usize::from(content.height));
            for (idx, &destination) in picker
                .destinations
                .iter()
                .enumerate()
                .skip(first)
                .take(usize::from(content.height))
            {
                let heading = match destination {
                    NewTabDestination::NewWorktree => group
                        .map(|name| format!("Worktrees · {}", name.replace(char::is_control, "�"))),
                    NewTabDestination::HostCheckout(0) => {
                        group.map(|_| "Run on a paired device".to_owned())
                    }
                    _ => None,
                };
                if let Some(heading) = heading {
                    y += u16::from(spaced);
                    write(
                        frame,
                        line(indented(content, 2), y),
                        &heading,
                        ink.secondary,
                    );
                    y += 1;
                }
                let remote;
                let (label, hint) = match destination {
                    NewTabDestination::Automatic => {
                        ("This checkout · automatic host", "Jobs / CPU")
                    }
                    NewTabDestination::Home => ("Home", "~"),
                    NewTabDestination::Folder => ("Open folder", "Tab GitHub · ⇧Tab GitLab"),
                    NewTabDestination::NewWorktree => ("New branch", "›"),
                    NewTabDestination::ExistingWorktree => ("Open worktree", "›"),
                    NewTabDestination::HostCheckout(host)
                    | NewTabDestination::SendCheckout(host) => {
                        let host = &picker.hosts[host];
                        remote = format!(
                            "{} · {}{}",
                            host.label,
                            if matches!(destination, NewTabDestination::HostCheckout(_)) {
                                "its checkout as it is"
                            } else {
                                "send this checkout first"
                            },
                            if !host.reachable {
                                " (not connected)"
                            } else if !host.accepts_jobs() {
                                " (Crit unavailable)"
                            } else {
                                ""
                            },
                        );
                        (remote.as_str(), "")
                    }
                };
                option(
                    frame,
                    line(content, y),
                    label,
                    hint,
                    picker.selected == idx,
                    &ink,
                );
                picker.pointer.add(line(content, y), NewTabHit::Row(idx));
                if destination == NewTabDestination::Folder
                    && usize::from(content.width) >= label.width() + hint.width() + 4
                    && let Some((first, last)) = hint.split_once(" · ")
                {
                    let right = content.right() - 1;
                    picker.pointer.add(
                        Rect::new(right - hint.width() as u16, y, first.width() as u16, 1),
                        NewTabHit::Source(false),
                    );
                    picker.pointer.add(
                        Rect::new(right - last.width() as u16, y, last.width() as u16, 1),
                        NewTabHit::Source(true),
                    );
                }
                y += 1;
            }
            if host.is_some()
                || picker.destinations.get(picker.selected) == Some(&NewTabDestination::Automatic)
            {
                "Enter start"
            } else if matches!(
                picker.destinations.get(picker.selected),
                Some(NewTabDestination::Home)
            ) {
                "Enter open"
            } else {
                "Enter next"
            }
        }
        NewTabStep::Folder(folder) => {
            folder_page(frame, content, picker, folder, &ink);
            folder.source_action()
        }
        NewTabStep::Branch { input, .. } => {
            let mut y = content.y;
            if content.height >= 2 {
                write(
                    frame,
                    line(content, y),
                    "New branch",
                    Style::default().bold(),
                );
                y += 1 + u16::from(content.height >= 5);
            }
            if content.height >= 3 {
                write(frame, line(content, y), "Branch name", ink.secondary);
                y += 1;
            }
            edit(
                frame,
                line(content, y),
                input,
                "Existing or new branch",
                &ink,
            );
            "Enter create"
        }
        NewTabStep::Worktrees {
            trees, selected, ..
        } => {
            let mut y = content.y;
            if content.height >= 2 {
                write(
                    frame,
                    line(content, y),
                    "Open worktree",
                    Style::default().bold(),
                );
                y += 1 + u16::from(content.height >= 5);
            }
            let list = Rect::new(
                content.x,
                y,
                content.width,
                content.bottom().saturating_sub(y),
            );
            if let Some(trees) = trees {
                let first = (selected + 1).saturating_sub(list.height as usize);
                for (offset, tree) in trees
                    .iter()
                    .skip(first)
                    .take(list.height as usize)
                    .enumerate()
                {
                    let row = line(list, y + offset as u16);
                    let label = project_row_label(
                        tree.label(),
                        Some(&tree.path),
                        row.width.saturating_sub(3).into(),
                    );
                    option(frame, row, &label, "", *selected == first + offset, &ink);
                    picker.pointer.add(row, NewTabHit::Row(first + offset));
                }
                if trees.is_empty() && picker.error.is_none() {
                    write(
                        frame,
                        line(list, y),
                        "No worktrees available",
                        ink.secondary,
                    );
                }
                if trees.is_empty() { "" } else { "Enter open" }
            } else {
                if picker.error.is_none() {
                    write(frame, line(list, y), "Reading worktrees…", ink.secondary);
                }
                ""
            }
        }
    };

    if let Some(error) = error {
        // The first words explain the operation and the final words often carry Git's reason.
        let message = middle_ellipsis(&error, usize::from(content.width) * usize::from(error_rows));
        let mut y = content.bottom();
        message_chunks(&message, content.width, |part| {
            if y < panel.content.bottom() {
                write(frame, line(panel.content, y), part, Style::default().bold());
                y += 1;
            }
        });
    }
    footer_controls(frame, panel.footer, picker, root, accept, &ink);
}

fn header(frame: &mut Frame, area: Rect, picker: &NewTabPicker, ink: &Ink) {
    let name = picker.programs[picker.program].label();
    let editable = picker.programs.len() > 1 && picker.opening.is_none();
    // Keep the title and both program arrows inside the panel when a split gets narrow.
    let name_width = name.width() as u16;
    let inset = if editable {
        1 + u16::from(area.width >= 12 + name_width)
    } else {
        0
    };
    let label_width = name_width.min(area.width.saturating_sub(8 + 2 * inset));
    if label_width == 0 {
        return;
    }
    let width = label_width + 2 * inset;
    let x = area.right() - width;
    if x >= area.x + 16 {
        write(
            frame,
            Rect::new(x - 8, area.y, 8, 1),
            "Program",
            ink.secondary,
        );
    }
    if editable {
        write(frame, Rect::new(x, area.y, 1, 1), "‹", ink.secondary);
        write(
            frame,
            Rect::new(area.right() - 1, area.y, 1, 1),
            "›",
            ink.secondary,
        );
        picker
            .pointer
            .add(Rect::new(x, area.y, inset, 1), NewTabHit::PreviousProgram);
        picker.pointer.add(
            Rect::new(x + inset, area.y, width - inset, 1),
            NewTabHit::NextProgram,
        );
    }
    write(
        frame,
        Rect::new(x + inset, area.y, label_width, 1),
        name,
        Style::default().bold(),
    );
}

fn edit(frame: &mut Frame, row: Rect, value: &str, placeholder: &str, ink: &Ink) {
    input_line(frame, row, value, true);
    if value.is_empty() {
        write(frame, indented(row, 2), placeholder, ink.secondary);
    }
}

fn folder_page(
    frame: &mut Frame,
    area: Rect,
    picker: &NewTabPicker,
    folder: &ProjectPicker,
    ink: &Ink,
) {
    let heading = u16::from(area.height >= 2);
    if heading != 0 {
        super::project_sources(frame, line(area, area.y), folder, &picker.pointer, ink);
    }
    edit(
        frame,
        line(area, area.y + heading),
        &folder.input,
        folder.source_hint(),
        ink,
    );
    let y = area.y + heading + 1 + u16::from(area.height >= 6);
    let body = Rect::new(area.x, y, area.width, area.bottom().saturating_sub(y));
    if super::clone_destination(frame, body, folder, &picker.pointer, ink)
        || super::hosted_status(frame, body, folder, ink)
    {
        return;
    }
    let rows = folder.visible_rows(usize::from(area.bottom().saturating_sub(y)));
    if rows.is_empty() {
        if picker.error.is_none() {
            let status = if folder.searching {
                "Finding projects…"
            } else if folder.input.is_empty() {
                "Type a folder path to open it"
            } else {
                "Enter opens the typed path"
            };
            write(frame, line(area, y), status, ink.secondary);
        }
        return;
    }
    for (index, path) in rows.clone().zip(folder.visible_projects(rows.start)) {
        let row = line(area, y + (index - rows.start) as u16);
        let label = super::picker_project_label(folder, path, row.width.saturating_sub(3).into());
        option(frame, row, &label, "", folder.selected == index, ink);
        picker.pointer.add(row, NewTabHit::Row(index));
    }
}

fn footer_controls(
    frame: &mut Frame,
    area: Rect,
    picker: &NewTabPicker,
    root: bool,
    accept: &str,
    ink: &Ink,
) {
    let busy = picker.opening.is_some()
        || matches!(&picker.step, NewTabStep::Folder(folder) if folder.hosted_busy());
    let close = if busy {
        "Esc cancel"
    } else if root {
        "Esc close"
    } else {
        "Esc back"
    };
    let narrow = area.width < 38;
    let close = if narrow { "Esc" } else { close };
    let submit = if narrow && !accept.is_empty() {
        "Enter"
    } else {
        accept
    };

    let hint = if busy {
        ""
    } else {
        let vertical = !matches!(picker.step, NewTabStep::Branch { .. });
        match (vertical, picker.programs.len() > 1) {
            (true, true) if usize::from(area.width) >= close.width() + submit.width() + 25 => {
                "↑↓ choose  ←→ program"
            }
            (true, true) => "↑↓  ←→",
            (true, false) => "↑↓ choose",
            (false, true) => "←→ program",
            (false, false) => "",
        }
    };
    let actions = footer(frame, area, hint, submit, close, ink);
    picker.pointer.add(actions.accept, NewTabHit::Accept);
    picker.pointer.add(actions.back, NewTabHit::Back);
}

#[cfg(test)]
mod tests {
    use super::super::tab_color;
    use super::*;
    use crate::kitty::WindowColors;
    use ratatui::{Terminal, backend::TestBackend, style::Color};

    #[test]
    fn terminal_palette_reaches_the_form_input_and_selected_row() {
        for colors in [
            Some(WindowColors {
                background: [40, 30, 39],
                foreground: [225, 218, 225],
            }),
            Some(WindowColors {
                background: [246, 242, 237],
                foreground: [41, 36, 41],
            }),
            None,
        ] {
            let ink = Ink::new(colors);
            let panel = colors.map_or(Color::Reset, |c| tab_color(c, 16));
            let selected = colors.map_or(Color::Reset, |c| tab_color(c, 46));
            let mut terminal = Terminal::new(TestBackend::new(34, 7)).unwrap();
            terminal
                .draw(|frame| {
                    let area = Rect::new(1, 1, 32, 5);
                    ink.draw_frame(frame, area, Default::default());
                    edit(
                        frame,
                        Rect::new(2, 2, 30, 1),
                        "",
                        "Filter or enter a path",
                        &ink,
                    );
                    option(frame, Rect::new(2, 3, 30, 1), "Folder", "›", true, &ink);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, 0)].bg, Color::Reset);
            assert_eq!(buffer[(1, 1)].bg, Color::Reset);
            assert_eq!(buffer[(4, 2)].symbol(), "F");
            assert_eq!(buffer[(4, 2)].bg, panel);
            assert_eq!(buffer[(30, 2)].bg, panel);
            assert_eq!(buffer[(2, 3)].symbol(), "▎");
            for x in 2..32 {
                assert_eq!(buffer[(x, 3)].bg, selected);
            }
        }
    }
}
