use super::{Theme, ui, write};
use crate::app::{App, Cleanup, CleanupStep};
use ratatui::{
    Frame,
    layout::{Rect, Size},
    style::Style,
    text::Span,
    widgets::{Block, Clear, Padding, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

pub(crate) fn draw(frame: &mut Frame, app: &App, cleanup: &Cleanup) {
    let (title, height) = match cleanup.step {
        CleanupStep::Browse => (
            " Clean worktrees ",
            cleanup.trees.len().clamp(2, 12) as u16 + 6,
        ),
        CleanupStep::Confirm => (" Confirm removal ", 10),
        CleanupStep::Removing => (" Removing worktree ", 10),
    };
    let theme = Theme::for_window(app);
    let surface = theme.palette.map_or(Style::default(), |c| {
        Style::default().bg(ui::tab_color(c, 8))
    });
    let area = app
        .dialogs
        .bounds(frame.area(), title, Size::new(72, height));
    let block = Block::bordered()
        .border_style(theme.muted)
        .style(surface)
        .title(Span::styled(title, theme.accent.bold()))
        .padding(Padding::horizontal(u16::from(area.width >= 42)));
    let inner = block.inner(area);
    cleanup.bounds.set(inner);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    ui::draw_dialog_grip(frame, area);
    if inner.is_empty() {
        return;
    }
    let line = |y| Rect::new(inner.x, y, inner.width, 1);
    let footer = inner.bottom() - 1;
    let path = |tree: &crate::worktree::Worktree| {
        ui::middle_ellipsis(
            &tree.path.to_string_lossy().replace(char::is_control, "�"),
            inner.width.into(),
        )
    };
    match cleanup.step {
        CleanupStep::Browse => {
            write(frame, line(inner.y), &cleanup.name, theme.primary.bold());
            let rows = usize::from(inner.height.saturating_sub(3));
            let first = cleanup.first_visible(rows);
            if cleanup.trees.is_empty() {
                write(
                    frame,
                    line(inner.y + 1),
                    "No linked worktrees to clean.",
                    theme.muted,
                );
            }
            for (index, tree) in cleanup.trees.iter().enumerate().skip(first).take(rows) {
                let row = line(inner.y + 1 + (index - first) as u16);
                let status = app.cleanup_status(tree);
                let info_width = (status.width() as u16).min(row.width / 2);
                let label_width = row
                    .width
                    .saturating_sub(2 + info_width + u16::from(info_width > 0));
                let label = ui::middle_ellipsis(tree.label(), label_width.into());
                let chosen = index == cleanup.selected;
                let ink = if chosen {
                    theme.primary.bold()
                } else {
                    theme.primary
                };
                write(
                    frame,
                    Rect::new(row.x + 2, row.y, label_width, 1),
                    &label,
                    ink,
                );
                write(
                    frame,
                    Rect::new(row.right() - info_width, row.y, info_width, 1),
                    &status,
                    theme.muted,
                );
                if chosen {
                    write(frame, row, "›", theme.accent.bold());
                    ui::paint_tab_reveal(frame.buffer_mut(), row, theme.palette, ui::TAB_REVEAL);
                }
            }
            if let Some(tree) = cleanup.tree() {
                write(frame, line(footer - 1), &path(tree), theme.muted);
            }
        }
        CleanupStep::Confirm => {
            if let Some(tree) = cleanup.tree() {
                let name = ui::middle_ellipsis(tree.label(), inner.width.into());
                let (question, contents) = if tree.prunable {
                    ("Remove Git registration?", "Directory is missing")
                } else {
                    ("Delete checkout?", "Ignored files are removed")
                };
                let retained = if tree.branch.is_empty() {
                    "Detached commit kept"
                } else {
                    "Git branch is kept"
                };
                for (i, (text, style)) in [
                    (question, theme.primary.bold()),
                    (&name, theme.accent.bold()),
                    (path(tree).as_str(), theme.muted),
                    (contents, theme.primary),
                    (retained, theme.primary),
                ]
                .into_iter()
                .take(usize::from(inner.height.saturating_sub(1)))
                .enumerate()
                {
                    write(frame, line(inner.y + i as u16), text, style);
                }
            }
        }
        CleanupStep::Removing => {
            if let Some(tree) = cleanup.tree() {
                frame.render_widget(
                    Paragraph::new(format!("Removing {}…", tree.label()))
                        .wrap(Wrap { trim: false }),
                    inner,
                );
            }
        }
    }
    cleanup.controls(|hit, label, key| {
        if hit.x > inner.x {
            write(frame, Rect::new(hit.x - 2, hit.y, 1, 1), "·", theme.muted);
        }
        write(
            frame,
            hit,
            label,
            if key.is_some() {
                theme.primary.bold()
            } else {
                theme.muted
            },
        );
    });
}
