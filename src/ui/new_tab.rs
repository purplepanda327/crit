use super::{
    input_line, message_chunks, middle_ellipsis, project_row_label, put_clipped, tab_color,
};
use crate::{
    app::{App, NewTabDestination, NewTabHit, NewTabPicker, NewTabStep, ProjectPicker},
    kitty::WindowColors,
};
use ratatui::{
    Frame,
    layout::{Rect, Size},
    style::Style,
    widgets::{Block, BorderType, Clear},
};
use unicode_width::UnicodeWidthStr;

struct Ink {
    surface: Style,
    selection: Style,
    secondary: Style,
    rule: Style,
}

impl Ink {
    fn new(colors: Option<WindowColors>) -> Self {
        let tone = |weight| {
            colors.map_or_else(
                || Style::default().dim(),
                |c| Style::default().fg(tab_color(c, weight)),
            )
        };
        let wash = |weight| {
            colors.map_or_else(Style::default, |c| {
                Style::default().bg(tab_color(c, weight))
            })
        };
        Self {
            surface: wash(16),
            selection: wash(46),
            secondary: tone(174),
            rule: tone(89),
        }
    }

    fn block(&self) -> Block<'static> {
        Block::bordered()
            .border_type(BorderType::Rounded)
            .style(self.surface)
            .border_style(self.rule)
    }
}

fn line(area: Rect, y: u16) -> Rect {
    Rect::new(area.x, y, area.width, 1)
}

fn write(frame: &mut Frame, area: Rect, value: &str, style: Style) {
    if !area.is_empty() {
        put_clipped(frame.buffer_mut(), area.x, area.y, value, area.width, style);
    }
}

pub(super) fn draw(frame: &mut Frame, app: &App, picker: &NewTabPicker) {
    picker.pointer.begin();
    let area = app.dialogs.bounds(
        frame.area(),
        " New tab ",
        Size::new(
            56,
            if picker.project_name.is_some() {
                14
            } else {
                11
            },
        ),
    );
    let ink = Ink::new(
        app.window_colors
            .filter(|_| !crossterm::style::Colored::ansi_color_disabled_memoized()),
    );
    frame.render_widget(Clear, area);
    let block = ink.block();
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let pad = if inner.width >= 42 { 2 } else { 1 };
    let body = Rect::new(
        inner.x + pad,
        inner.y,
        inner.width.saturating_sub(2 * pad),
        inner.height,
    );
    if body.width < 5 || body.height < 4 {
        return;
    }

    // Keep all four choices, the program and the controls visible even at 30 × 10.
    let roomy = body.height >= 9;
    let header_y = body.y + u16::from(body.height >= 10);
    let footer_y = body.bottom() - 1 - u16::from(body.height >= 10);
    let content_y = header_y + 1 + u16::from(roomy);
    let error = picker
        .error
        .as_ref()
        .map(|s| s.replace(char::is_control, " "));
    let error_rows = error.as_deref().map_or(0, |error| {
        if footer_y - content_y >= 5 && error.width() > usize::from(body.width) {
            2
        } else {
            1
        }
    });
    let content_end = footer_y - error_rows;
    let content = Rect::new(
        body.x,
        content_y,
        body.width,
        content_end.saturating_sub(content_y),
    );
    header(frame, line(body, header_y), picker, &ink);

    let root = matches!(picker.step, NewTabStep::Destinations);
    let host = picker
        .host
        .and_then(|host| picker.hosts.get(host))
        .map(|host| host.label.as_str());
    // The spacer under the header names the device, where a paired one can host the project.
    if roomy && root && !picker.hosts.is_empty() {
        run_on(
            frame,
            line(body, header_y + 1),
            host.unwrap_or("This device"),
            picker,
            &ink,
        );
    }
    let accept = match &picker.step {
        _ if picker.opening.is_some() => {
            let waiting = host.map_or_else(
                || "Opening tab…".to_owned(),
                |host| format!("Starting on {host}…"),
            );
            write(frame, line(content, content.y), &waiting, ink.secondary);
            ""
        }
        NewTabStep::Destinations => {
            let group = picker
                .project_name
                .as_deref()
                .filter(|_| content.height > picker.destinations.len() as u16);
            let mut y = content.y;
            let first = (picker.selected + 1).saturating_sub(usize::from(content.height));
            for (idx, &destination) in picker
                .destinations
                .iter()
                .enumerate()
                .skip(first)
                .take(usize::from(content.height))
            {
                if idx == 2
                    && let Some(name) = group
                {
                    if content.height >= 6 {
                        y += 1;
                    }
                    let label = format!("Worktrees · {}", name.replace(char::is_control, "�"));
                    write(frame, line(indented(content, 2), y), &label, ink.secondary);
                    y += 1;
                }
                let remote;
                let (label, hint) = match destination {
                    NewTabDestination::Home => ("Home", "~"),
                    NewTabDestination::Folder => ("Open folder", "›"),
                    NewTabDestination::NewWorktree => ("New branch", "›"),
                    NewTabDestination::ExistingWorktree => ("Open worktree", "›"),
                    NewTabDestination::HostCheckout => {
                        remote = format!("{}: its checkout as it is", host.unwrap_or_default());
                        (remote.as_str(), "")
                    }
                    NewTabDestination::SendCheckout => {
                        remote = format!("{}: send this checkout first", host.unwrap_or_default());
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
                y += 1;
            }
            if host.is_some() {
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
            "Enter open"
        }
        NewTabStep::Branch { input, .. } => {
            write(
                frame,
                line(content, content.y),
                "New branch",
                Style::default().bold(),
            );
            let y = content.y + 1 + u16::from(content.height >= 5);
            write(frame, line(content, y), "Branch name", ink.secondary);
            edit(
                frame,
                line(content, y + 1),
                input,
                "Existing or new branch",
                &ink,
            );
            "Enter create"
        }
        NewTabStep::Worktrees {
            trees, selected, ..
        } => {
            write(
                frame,
                line(content, content.y),
                "Open worktree",
                Style::default().bold(),
            );
            let y = content.y + 1 + u16::from(content.height >= 5);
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

    let footer = line(body, footer_y);
    if let Some(error) = error {
        // The first words explain the operation and the final words often carry Git's reason.
        let message = middle_ellipsis(&error, usize::from(body.width) * usize::from(error_rows));
        let mut y = content_end;
        message_chunks(&message, body.width, |part| {
            if y < footer_y {
                write(frame, line(body, y), part, Style::default().bold());
                y += 1;
            }
        });
    }
    footer_controls(frame, footer, picker, root, accept, &ink);
}

/// The device that runs the tab's program, under the program: Tab or a click changes it.
fn run_on(frame: &mut Frame, area: Rect, name: &str, picker: &NewTabPicker, ink: &Ink) {
    if area.width < 16 {
        return;
    }
    let editable = picker.opening.is_none();
    let arrows = if editable { 4 } else { 0 };
    let shown = (name.width() as u16).min(area.width.saturating_sub(arrows + 8));
    let width = shown + arrows;
    let x = area.right() - width;
    write(
        frame,
        Rect::new(x - 7, area.y, 7, 1),
        "Run on",
        ink.secondary,
    );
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
            .add(Rect::new(x, area.y, width, 1), NewTabHit::RunOn);
    }
    write(
        frame,
        Rect::new(x + arrows / 2, area.y, shown, 1),
        name,
        Style::default().bold(),
    );
}

fn header(frame: &mut Frame, area: Rect, picker: &NewTabPicker, ink: &Ink) {
    write(frame, area, "New tab", Style::default().bold());
    let name = picker.programs[picker.program].label();
    let editable = picker.programs.len() > 1 && picker.opening.is_none();
    let width = name.width() as u16 + if editable { 4 } else { 0 };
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
            .add(Rect::new(x, area.y, 2, 1), NewTabHit::PreviousProgram);
        picker.pointer.add(
            Rect::new(x + 2, area.y, width - 2, 1),
            NewTabHit::NextProgram,
        );
    }
    write(
        frame,
        Rect::new(
            x + if editable { 2 } else { 0 },
            area.y,
            name.width() as u16,
            1,
        ),
        name,
        Style::default().bold(),
    );
}

fn option(frame: &mut Frame, row: Rect, label: &str, hint: &str, selected: bool, ink: &Ink) {
    let trailing = if hint.is_empty() { 0 } else { 3 };
    write(
        frame,
        Rect::new(row.x + 2, row.y, row.width.saturating_sub(2 + trailing), 1),
        label,
        if selected {
            Style::default().bold()
        } else {
            Style::default()
        },
    );
    if !hint.is_empty() {
        write(
            frame,
            Rect::new(row.right() - 2, row.y, 1, 1),
            hint,
            ink.secondary,
        );
    }
    if selected {
        write(frame, Rect::new(row.x, row.y, 1, 1), "▎", Style::default());
        frame.buffer_mut().set_style(row, ink.selection);
    }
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
    write(
        frame,
        line(area, area.y),
        "Open folder",
        Style::default().bold(),
    );
    edit(
        frame,
        line(area, area.y + 1),
        &folder.input,
        "Filter or enter a path",
        ink,
    );
    let y = area.y + 2 + u16::from(area.height >= 6);
    if area.width >= 38 {
        let base = folder.base.to_string_lossy().replace(char::is_control, "�");
        let base = middle_ellipsis(&base, usize::from(area.width - 18));
        let label = format!("From {base}");
        let width = label.width() as u16;
        write(
            frame,
            Rect::new(area.right() - width, area.y, width, 1),
            &label,
            ink.secondary,
        );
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
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let row = line(area, y + (index - rows.start) as u16);
        let label = project_row_label(&name, path.parent(), row.width.saturating_sub(3).into());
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
    let close = if picker.opening.is_some() {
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

    let back = Rect::new(
        area.right() - close.width() as u16,
        area.y,
        close.width() as u16,
        1,
    );
    write(frame, back, close, ink.secondary);
    picker.pointer.add(back, NewTabHit::Back);

    let mut right = back.x.saturating_sub(2);
    if !submit.is_empty() {
        let hit = Rect::new(
            right - submit.width() as u16,
            area.y,
            submit.width() as u16,
            1,
        );
        write(frame, hit, submit, Style::default());
        picker.pointer.add(hit, NewTabHit::Accept);
        right = hit.x.saturating_sub(2);
    }
    if picker.opening.is_none() {
        let room = right.saturating_sub(area.x);
        let vertical = !matches!(picker.step, NewTabStep::Branch { .. });
        let hint = match (vertical, picker.programs.len() > 1) {
            (true, true) if room >= 21 => "↑↓ choose  ←→ program",
            (true, true) => "↑↓  ←→",
            (true, false) => "↑↓ choose",
            (false, true) => "←→ program",
            (false, false) => "",
        };
        let devices = root && !picker.hosts.is_empty() && usize::from(room) >= hint.width() + 12;
        let hint = if devices {
            format!("{hint}  Tab device")
        } else {
            hint.to_owned()
        };
        write(
            frame,
            Rect::new(area.x, area.y, room, 1),
            &hint,
            ink.secondary,
        );
    }
}

fn indented(row: Rect, columns: u16) -> Rect {
    Rect::new(
        row.x + columns,
        row.y,
        row.width.saturating_sub(columns),
        row.height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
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
                    frame.render_widget(ink.block(), area);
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
            assert_eq!(buffer[(1, 1)].bg, panel);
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
