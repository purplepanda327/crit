use super::*;

use std::sync::atomic::Ordering;
use unicode_width::UnicodeWidthStr;

/// Keep the identifying ends of a path or session label when the panel narrows.
pub(super) fn middle(frame: &mut Frame, area: Rect, text: &str, style: Style) {
    if text.width() > usize::from(area.width) {
        write(
            frame,
            area,
            &ui::middle_ellipsis(text, area.width.into()),
            style,
        );
    } else {
        write(frame, area, text, style);
    }
}

fn caption(frame: &mut Frame, area: Rect, left: (&str, Style), right: (&str, Style)) -> u16 {
    let width = usize::from(area.width / 2).min(right.0.width()) as u16;
    let left_width = if width == 0 {
        area.width
    } else {
        area.width.saturating_sub(width + 2)
    };
    middle(
        frame,
        Rect {
            width: left_width,
            ..area
        },
        left.0,
        left.1,
    );
    if width > 0 {
        let tail = Rect::new(area.right() - width, area.y, width, 1);
        middle(frame, tail, right.0, right.1);
    }
    left_width
}

fn progress_rule(frame: &mut Frame, area: Rect, progress: Option<u8>, theme: Theme) {
    let percent = u32::from(progress.unwrap_or(0).min(100));
    let filled = (u32::from(area.width) * percent / 100) as u16;
    let fill = if theme.palette.is_some() {
        theme.accent.dim()
    } else {
        theme.primary
    };
    if filled > 0 {
        rule(frame, Rect::new(area.x, area.y, filled - 1, 1), fill);
        write(
            frame,
            Rect::new(area.x + filled - 1, area.y, 1, 1),
            "━",
            theme.accent,
        );
    }
    rule(
        frame,
        Rect::new(area.x + filled, area.y, area.width - filled, 1),
        theme.rule,
    );
}

pub(super) fn draw(
    frame: &mut Frame,
    area: Rect,
    selected: &Selection<'_>,
    theme: Theme,
    activity: Option<usize>,
) {
    const TITLE: &str = "Live preview";
    if area.is_empty() {
        return;
    }
    let line = |y| Rect::new(area.x, y, area.width, 1);
    let title = line(area.y);
    let Some(session) = selected.session else {
        write(frame, title, TITLE, theme.primary.bold());
        if area.height > 1 {
            write(frame, line(area.y + 1), "No open session", theme.muted);
        }
        if area.height > 2 {
            middle(
                frame,
                line(area.y + 2),
                &selected.workspace.tree.path.to_string_lossy(),
                theme.muted,
            );
        }
        return;
    };

    let state = match ui::state_name(session) {
        "unknown" if session.kind == "shell" && session.alive.load(Ordering::Acquire) => "running",
        state => state,
    };
    let (mark, style) = match state {
        "working" => ("●", theme.accent),
        "input" | "blocked" => ("◆", theme.accent.bold()),
        "error" => ("×", theme.accent.bold()),
        "exited" => ("×", theme.muted),
        "done" => ("✓", theme.accent),
        _ => ("○", theme.muted),
    };
    let mut status = format!("{mark} {state}");
    ui::append_program_detail(&mut status, session);
    let progress = session
        .program_status
        .as_ref()
        .and_then(|report| report.detail.progress);
    let max_status = usize::from(area.width / 2);
    let compact;
    let mut shown = if status.width() > max_status
        && let Some(percent) = progress
    {
        compact = format!("{mark} {state}  {percent}%");
        compact.as_str()
    } else {
        status.as_str()
    };
    // At small widths keep complete fields, starting with the actual agent state.
    while shown.width() > max_status {
        let Some((shorter, _)) = shown.rsplit_once("  ") else {
            break;
        };
        shown = shorter;
    }
    let left_width = caption(frame, title, (TITLE, theme.primary.bold()), (shown, style));
    let trace_x = TITLE.len() as u16 + 2;
    if let Some(phase) = activity
        && trace_x + 4 <= left_width
    {
        let trace = ["⣤⣾⣶⣀", "⣀⣤⣶⣤", " ⣀⣤⣀", "  ⣀⣀"];
        write(
            frame,
            Rect::new(area.x + trace_x, area.y, 4, 1),
            trace[phase.min(3)],
            if phase < 2 { theme.accent } else { theme.muted },
        );
    }

    let mut next = area.y + 1;
    // Give the actual PTY the first available row, even in a shallow split.
    if area.height >= 3 {
        let program = crate::intent::Agent::from_kind(&session.kind)
            .map_or(session.kind.as_str(), |agent| agent.label());
        let identity = match session.label.as_deref() {
            Some(name)
                if !name.eq_ignore_ascii_case(program)
                    && !name.eq_ignore_ascii_case(&session.kind) =>
            {
                format!("{name} · {program} #{}", session.id)
            }
            _ => format!("{program} #{}", session.id),
        };
        let project = &selected.project.name;
        let workspace = selected.workspace.label();
        let context = if project == workspace {
            project.to_owned()
        } else {
            format!("{project} / {workspace}")
        };
        caption(
            frame,
            line(next),
            (&identity, theme.primary.bold()),
            (&context, theme.muted),
        );
        next += 1;
    }
    if area.height >= 5 {
        middle(
            frame,
            line(next),
            &session.launch_cwd.to_string_lossy(),
            theme.muted,
        );
        next += 1;
    }
    if area.height >= 7 {
        progress_rule(frame, line(next), progress, theme);
        next += 1;
    }

    // Rearm notifications under the snapshot lock; new output can now wake the overview.
    let parser = session.parser.lock();
    session.dirty.store(false, Ordering::Release);
    let screen = parser.screen();
    let body = Rect::new(area.x, next, area.width, area.bottom() - next);
    if body.is_empty() {
        return;
    }
    // A smaller preview follows the visible prompt. A scrolled pane keeps its chosen origin.
    let first = if screen.scrollback() == 0 && !screen.hide_cursor() {
        screen
            .cursor_position()
            .0
            .saturating_add(1)
            .saturating_sub(body.height)
    } else {
        0
    };
    for (row, y) in screen
        .visible_rows()
        .skip(usize::from(first))
        .zip(body.y..body.bottom())
    {
        ui::copy_row(frame.buffer_mut(), body, y, row.cells(), 0..0);
    }
}

pub(super) fn help(
    frame: &mut Frame,
    bounds: Rect,
    offset: usize,
    theme: Theme,
    entries: &[(&str, &str)],
) {
    if bounds.is_empty() {
        return;
    }
    let width = bounds.width.saturating_sub(2).min(72);
    let height = bounds.height.min(entries.len() as u16 + 5);
    let x = bounds.x + (bounds.width - width) / 2;
    let y = bounds.y + (bounds.height - height) / 2;
    let line = |row| Rect::new(x, row, width, 1);
    let page = usize::from(height.saturating_sub(5));
    let offset = offset.min(entries.len().saturating_sub(page));
    let paging = page > 0 && page < entries.len();
    let range = if paging {
        format!("{}–{} / {}", offset + 1, offset + page, entries.len())
    } else {
        String::new()
    };
    caption(
        frame,
        line(y),
        ("Keyboard shortcuts", theme.primary.bold()),
        (&range, theme.muted),
    );
    if height < 3 {
        return;
    }
    rule(frame, line(y + 1), theme.rule);
    let key_width = (width / 3).clamp(13, 17).min(width);
    for (i, (key, action)) in entries.iter().skip(offset).take(page).enumerate() {
        let row = y + 3 + i as u16;
        write(
            frame,
            Rect::new(x, row, key_width.saturating_sub(1), 1),
            key,
            theme.accent,
        );
        write(
            frame,
            Rect::new(x + key_width, row, width - key_width, 1),
            action,
            theme.primary,
        );
    }
    caption(
        frame,
        line(y + height - 1),
        ("Esc  Back", theme.primary),
        (if paging { "↑↓ scroll" } else { "" }, theme.muted),
    );
}
