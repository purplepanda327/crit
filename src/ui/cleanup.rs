use crate::{
    app::{App, Cleanup, CleanupStep},
    ui::{
        middle_ellipsis,
        picker::{self, Ink, line, write},
    },
};
use ratatui::{
    Frame,
    layout::{Rect, Size},
    style::Style,
    widgets::{Paragraph, Wrap},
};

pub(crate) fn draw(frame: &mut Frame, app: &App, cleanup: &Cleanup) {
    let (title, height, min_content) = match cleanup.step {
        CleanupStep::Browse => (
            " Clean worktrees ",
            cleanup.trees.len().clamp(2, 12) as u16 + 6,
            4,
        ),
        CleanupStep::Confirm => (" Confirm removal ", 10, 5),
        CleanupStep::Removing => (" Removing worktree ", 10, 1),
    };
    let ink = Ink::for_window(app);
    let bounds = frame.area();
    let panel = ink.dialog(
        frame,
        &app.dialogs,
        bounds,
        title,
        Size::new(72, height),
        min_content,
    );
    let content = panel.content;
    let bold = Style::default().bold();
    let path = |tree: &crate::worktree::Worktree| {
        middle_ellipsis(
            &tree.path.to_string_lossy().replace(char::is_control, "�"),
            content.width.into(),
        )
    };
    let mut rows = Rect::default();
    let mut first = 0;
    let mut scroll = Rect::default();
    let (hint, accept, back) = match cleanup.step {
        CleanupStep::Browse => {
            if !panel.footer.is_empty() {
                scroll = panel.header.union(panel.footer);
            }
            if !content.is_empty() {
                write(frame, line(content, content.y), &cleanup.name, bold);
                let count = content.height.saturating_sub(2);
                first = cleanup.first_visible(count.into());
                rows = Rect::new(
                    content.x,
                    content.y + 1,
                    content.width,
                    usize::from(count).min(cleanup.trees.len() - first) as u16,
                );
                if cleanup.trees.is_empty() && content.height >= 2 {
                    write(
                        frame,
                        line(content, content.y + 1),
                        "No linked worktrees to clean.",
                        ink.secondary,
                    );
                }
                for (offset, tree) in cleanup.trees[first..]
                    .iter()
                    .take(rows.height.into())
                    .enumerate()
                {
                    picker::option(
                        frame,
                        line(rows, rows.y + offset as u16),
                        tree.label(),
                        &app.cleanup_status(tree),
                        first + offset == cleanup.selected,
                        &ink,
                    );
                }
                if content.height >= 2
                    && let Some(tree) = cleanup.tree()
                {
                    write(
                        frame,
                        line(content, content.bottom() - 1),
                        &path(tree),
                        ink.secondary,
                    );
                }
            }
            let (hint, accept) = if panel.footer.width >= 34 {
                ("↑↓ select", "Enter review")
            } else {
                ("↑↓", "Enter")
            };
            (
                hint,
                if cleanup.trees.is_empty() { "" } else { accept },
                "Esc back",
            )
        }
        CleanupStep::Confirm => {
            if let Some(tree) = cleanup.tree() {
                let (question, warning) = if tree.prunable {
                    ("Remove Git registration?", "Directory is missing")
                } else {
                    ("Delete checkout?", "Deletes ignored files")
                };
                let retained = if tree.branch.is_empty() {
                    "Detached commit kept"
                } else {
                    "Git branch is kept"
                };
                let mut y = content.y;
                if content.height >= 5 {
                    write(frame, line(content, y), question, bold);
                    y += 1;
                }
                if content.height >= 3 {
                    write(
                        frame,
                        line(content, y),
                        &middle_ellipsis(tree.label(), content.width.into()),
                        bold,
                    );
                    y += 1;
                }
                if content.height >= 4 {
                    write(frame, line(content, y), &path(tree), ink.secondary);
                    y += 1;
                }
                for text in [warning, retained] {
                    if y == content.bottom() {
                        break;
                    }
                    write(frame, line(content, y), text, Style::default());
                    y += 1;
                }
            }
            ("", "y confirm", "Esc cancel")
        }
        CleanupStep::Removing => {
            if !content.is_empty()
                && let Some(tree) = cleanup.tree()
            {
                frame.render_widget(
                    Paragraph::new(format!("Removing {}…", tree.label()))
                        .wrap(Wrap { trim: false }),
                    content,
                );
            }
            ("removal continues", "", "Esc back")
        }
    };
    let footer = picker::footer(frame, panel.footer, hint, accept, back, &ink);
    cleanup.set_hits(scroll, rows, first, footer);
}
