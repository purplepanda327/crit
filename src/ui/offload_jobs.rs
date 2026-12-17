//! Job inventory and handoff controls share the picker surface with the active terminal.
use super::{
    ACCENT, AMBER, App, Chrome, Color, Frame, GREEN, MUTED, Rect, Style, middle_ellipsis, picker,
};
use crate::app::{ChatMenu, ChatMenuRow, OffloadDevice, OffloadFilter};
use crate::link::JobState;
use picker::{Ink, write};
use unicode_width::UnicodeWidthStr;

fn field(row: Rect, offset: u16, width: u16) -> Rect {
    let x = row.x + offset.min(row.width);
    Rect::new(x, row.y, width.min(row.right() - x), row.height)
}

fn device_ink(app: &App, device: &OffloadDevice) -> Style {
    if crossterm::style::Colored::ansi_color_disabled_memoized() {
        return Style::default();
    }
    let tones = if Chrome::new(app.window_colors).0.is_some() {
        [
            [27, 70, 132],
            [98, 55, 134],
            [9, 94, 98],
            [143, 55, 90],
            [53, 85, 142],
        ]
    } else {
        [
            [144, 191, 255],
            [202, 174, 239],
            [128, 208, 201],
            [233, 170, 193],
            [169, 184, 240],
        ]
    };
    let [r, g, b] = tones[device.tone % tones.len()];
    Style::default().fg(Color::Rgb(r, g, b))
}

fn status(state: JobState, online: bool) -> (&'static str, Color) {
    if !online {
        return ("× Offline", MUTED);
    }
    match state {
        JobState::Running => ("● Running", ACCENT),
        JobState::Waiting => ("◆ Waiting", AMBER),
        JobState::Idle => ("○ Idle", GREEN),
        JobState::Stopped => ("– Stopped", MUTED),
    }
}

fn action(row: &ChatMenuRow) -> &str {
    match row.hint {
        crate::chat_transfer::OPENCODE_MOVE_UNSUPPORTED => "View only",
        "Reopen this chat on its host" | "Chat stopped on host" => "Reopen on host",
        "Open in another Crit window" => "Other window",
        "No eligible device online" => "No destination",
        other => other,
    }
}

fn device_tabs(frame: &mut Frame, row: Rect, filter: &OffloadFilter, app: &App, ink: &Ink) {
    let mut hits = filter.hits.borrow_mut();
    hits.clear();
    let selected = filter.selected;
    let widths: Vec<_> = filter
        .devices
        .iter()
        .enumerate()
        .map(|(i, d)| (d.label.width() + if i == 1 { 7 } else { 0 }).min(24) as u16 + 2)
        .collect();
    let total = widths
        .iter()
        .map(|w| usize::from(*w) + 1)
        .sum::<usize>()
        .saturating_sub(1);
    let overflow = total > usize::from(row.width);
    let tabs = if overflow {
        let last = filter.devices.len();
        let prev = field(row, 0, 2);
        let next = field(row, row.width - 2, 2);
        write(frame, prev, "‹", ink.secondary);
        write(frame, next, " ›", ink.secondary);
        hits.extend([
            (prev, (selected + last - 1) % last),
            (next, (selected + 1) % last),
        ]);
        field(row, 2, row.width - 4)
    } else {
        row
    };
    let mut start = selected;
    let mut used = widths[start].min(tabs.width);
    while start > 0 && used + 1 + widths[start - 1] <= tabs.width {
        start -= 1;
        used += 1 + widths[start];
    }
    let mut x = 0;
    for (i, device) in filter.devices.iter().enumerate().skip(start) {
        let wanted = widths[i].min(tabs.width);
        if x + wanted > tabs.width {
            break;
        }
        let tab = field(tabs, x, wanted);
        let mut style = if i == 0 {
            Style::default()
        } else {
            device_ink(app, device)
        };
        if i == selected {
            style = style.patch(ink.selection).bold().underlined();
            frame.buffer_mut().set_style(tab, style);
        }
        let suffix = if i == 1 { " (here)" } else { "" };
        let label = middle_ellipsis(
            &device.label,
            usize::from(wanted.saturating_sub(2)).saturating_sub(suffix.len()),
        ) + suffix;
        write(
            frame,
            field(tab, 1, tab.width.saturating_sub(2)),
            &label,
            style,
        );
        hits.push((tab, i));
        x += wanted + 1;
    }
}

fn rule(frame: &mut Frame, row: Rect, ink: &Ink) {
    for x in row.x..row.right() {
        frame.buffer_mut()[(x, row.y)]
            .set_symbol("─")
            .set_style(ink.rule);
    }
}

fn project_sync(frame: &mut Frame, row: Rect, filter: &OffloadFilter, app: &App, ink: &Ink) {
    let sync = &filter.sync;
    let Some(path) = &sync.path else {
        write(
            frame,
            row,
            "Auto-sync unavailable · Open a local project",
            ink.secondary,
        );
        return;
    };
    let (state, active) = match &sync.status {
        _ if sync.saving => ("Saving…", false),
        Some(status) if status.enabled => ("On", true),
        Some(status) if status.available => ("Off", true),
        Some(_) => ("Unavailable", false),
        None if sync.error.is_some() => ("Retry", true),
        None => ("…", true),
    };
    let label = if active {
        format!("s Auto-sync {state}")
    } else {
        format!("Auto-sync {state}")
    };
    sync.hit.set(if active { row } else { Rect::default() });
    let width = label.width() as u16;
    let style = if active {
        Style::default().bold()
    } else {
        ink.secondary
    };
    write(frame, field(row, 0, width), &label, style);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let detail = sync
        .error
        .as_deref()
        .or_else(|| sync.status.as_ref().map(|status| status.detail.as_str()))
        .unwrap_or_default();
    let rest = row.width.saturating_sub(width + 2);
    let name = if path != &app.focused().tree.path {
        if rest >= 20 {
            format!(
                "Main checkout · {}",
                middle_ellipsis(&name, usize::from((rest - 16).min(18)))
            )
        } else {
            "Main checkout".into()
        }
    } else {
        middle_ellipsis(&name, usize::from(rest.min(22)))
    };
    let text = if rest >= name.width() as u16 + 12 && !detail.is_empty() {
        format!("{name} · {detail}")
    } else if sync.error.is_some() || !active || detail.starts_with("Paused") {
        detail.into()
    } else {
        name
    };
    write(frame, field(row, width + 2, rest), &text, ink.secondary);
}

pub(super) fn draw(frame: &mut Frame, app: &App, menu: &ChatMenu, filter: &OffloadFilter) {
    let ink = Ink::for_window(app);
    let chrome = Chrome::new(app.window_colors);
    let bounds = super::terminal_area(frame.area().as_size(), 0);
    let width = if bounds.width >= 64 {
        bounds.width - 4
    } else {
        bounds.width
    }
    .min(104);
    let stacked = width < 63;
    let actions_column = width >= 89;
    let stride = if stacked { 2 } else { 1 };
    let filter_rule = u16::from(bounds.height >= 12);
    let header_rows = if stacked { 4 } else { 5 };
    let height = (header_rows + filter_rule + 3 + stride * filter.total_jobs.clamp(2, 10) as u16)
        .min(bounds.height);
    let area = Rect::new(
        bounds.x + (bounds.width - width) / 2,
        bounds.y + (bounds.height - height) / 2,
        width,
        height,
    );
    ink.draw_frame(frame, area, app.dialogs.cell);
    menu.bounds.set(area);
    let line = |y| Rect::new(area.x + 2, y, area.width.saturating_sub(4), 1);
    let title = line(area.y + 1);
    write(frame, title, menu.title, Style::default().bold());
    project_sync(frame, line(title.y + 1), filter, app, &ink);
    device_tabs(frame, line(title.y + 2), filter, app, &ink);

    let inner = title.width;
    let action_width = if actions_column { 16 } else { 0 };
    let state_width = 11;
    let host_width = if stacked {
        0
    } else {
        (inner / 4).clamp(14, 23)
    };
    let state_x = inner.saturating_sub(state_width + action_width);
    let host_x = state_x.saturating_sub(host_width);
    let mut y = title.y + 3;
    if filter_rule > 0 {
        rule(frame, line(y), &ink);
        y += 1;
    }
    if !stacked {
        let head = line(y);
        write(
            frame,
            field(head, 2, host_x.saturating_sub(3)),
            "Chat",
            ink.secondary,
        );
        write(
            frame,
            field(head, host_x, host_width),
            "Device",
            ink.secondary,
        );
        write(
            frame,
            field(head, state_x, state_width),
            "Status",
            ink.secondary,
        );
        if actions_column {
            write(
                frame,
                field(head, inner - action_width, action_width),
                "Action",
                ink.secondary,
            );
        }
        y += 1;
    }
    let foot = area.bottom() - 2;
    let detail_y = foot - 1;
    let capacity = detail_y.saturating_sub(y) / stride;
    let limit = usize::from(capacity);
    let first = menu
        .first
        .get()
        .min(menu.selected)
        .max((menu.selected + 1).saturating_sub(limit))
        .min(menu.rows.len().saturating_sub(limit));
    menu.first.set(first);
    let count = if limit == 1 && menu.rows.len() > 1 {
        format!("{} of {}", first + 1, menu.rows.len())
    } else if menu.rows.len() > limit {
        format!(
            "{}–{} of {}",
            first + 1,
            (first + limit).min(menu.rows.len()),
            menu.rows.len()
        )
    } else {
        format!(
            "{} {}",
            menu.rows.len(),
            if menu.rows.len() == 1 { "job" } else { "jobs" }
        )
    };
    let count_width = count.width() as u16;
    write(
        frame,
        field(title, title.width.saturating_sub(count_width), count_width),
        &count,
        ink.secondary,
    );
    let mut hits = menu.visible_rows.borrow_mut();
    hits.clear();
    for (index, row) in menu.rows.iter().enumerate().skip(first).take(limit) {
        let data = row.offload.as_ref().unwrap();
        let device = &filter.devices[data.device];
        let selected = index == menu.selected;
        let line1 = line(y + hits.len() as u16);
        let name_width = if stacked {
            inner - 2
        } else {
            host_x.saturating_sub(3)
        };
        let name_ink = if selected {
            Style::default().bold()
        } else {
            Style::default()
        };
        if selected {
            frame.buffer_mut().set_style(
                Rect {
                    height: stride,
                    ..line1
                },
                ink.selection,
            );
            write(frame, field(line1, 0, 1), "▎", name_ink);
        }
        write(
            frame,
            field(line1, 2, name_width),
            &middle_ellipsis(&row.label, usize::from(name_width)),
            name_ink,
        );
        let data_line = if stacked { line(line1.y + 1) } else { line1 };
        let host_area = if stacked {
            field(data_line, 2, state_x.saturating_sub(3))
        } else {
            field(data_line, host_x, host_width.saturating_sub(1))
        };
        let class = if data.work { " [Work]" } else { "" };
        let host = middle_ellipsis(
            &device.label,
            usize::from(host_area.width).saturating_sub(class.len()),
        ) + class;
        write(frame, host_area, &host, device_ink(app, device));
        let (status, color) = status(data.state, device.reachable);
        let tone = if crossterm::style::Colored::ansi_color_disabled_memoized() {
            Style::default()
        } else {
            chrome.fg(color)
        };
        write(frame, field(data_line, state_x, state_width), status, tone);
        if actions_column {
            write(
                frame,
                field(line1, inner - action_width, action_width),
                action(row),
                if data.available {
                    Style::default()
                } else {
                    ink.secondary
                },
            );
        }
        hits.extend(std::iter::repeat_n(index, usize::from(stride)));
    }
    menu.list.set(Rect {
        height: hits.len() as u16,
        ..line(y)
    });
    if menu.rows.is_empty() {
        let empty = if filter.selected != 0 && !filter.devices[filter.selected].reachable {
            "Device offline"
        } else if filter.selected == 0 && filter.devices.len() == 2 {
            "Pair a device to offload a chat."
        } else {
            "No reported jobs"
        };
        write(frame, line(y), empty, ink.secondary);
    }
    let selected = menu.rows.get(menu.selected);
    let compact = inner < 40;
    let show_detail = selected.is_some_and(|r| r.unavailable() || compact);
    if show_detail {
        let row = selected.unwrap();
        let source = &filter.devices[row.offload.as_ref().unwrap().device];
        let reason = if !source.reachable {
            format!(
                "Offline · last reported {}",
                row.offload.as_ref().unwrap().state.as_str()
            )
        } else {
            row.hint.to_owned()
        };
        write(
            frame,
            line(detail_y),
            &reason,
            if row.unavailable() {
                ink.secondary
            } else {
                Style::default().bold()
            },
        );
    } else if area.height >= 11 {
        rule(frame, line(detail_y), &ink);
    }
    let keys = if inner >= 42 {
        "←→ device  ↑↓ job"
    } else {
        "←→ device  ↑↓"
    };
    let accept = match selected {
        None => "",
        Some(row) if row.unavailable() => {
            if compact {
                "Enter"
            } else {
                "Enter details"
            }
        }
        Some(_) if compact => "Enter",
        Some(row) if row.offload.as_ref().is_some_and(|job| job.device == 1) => "Enter send to…",
        Some(_) => "Enter offload here",
    };
    menu.actions.set(picker::footer(
        frame,
        line(foot),
        keys,
        accept,
        if inner < 57 { "Esc" } else { "Esc close" },
        &ink,
    ));
}
