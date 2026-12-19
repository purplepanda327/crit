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

/// What the confirmation says below the checkout's path, most important first, and the
/// label of the key that confirms: none until Git has told what the removal would lose.
fn consequences(app: &App, cleanup: &Cleanup, ink: &Ink) -> (Vec<(String, Style)>, &'static str) {
    let Some(tree) = cleanup.tree() else {
        return (Vec::new(), "");
    };
    let count = |number: usize, one: &str, many: &str| {
        format!("{number} {}", if number == 1 { one } else { many })
    };
    let bold = Style::default().bold();
    let plain = Style::default();
    let mut lines = Vec::new();
    let mut accept = "";
    let mut detached = "Detached commit kept";
    match &cleanup.loss {
        None => lines.push(("Checking for changes…".into(), ink.secondary)),
        Some(Err(error)) => lines.push((format!("Could not check it: {error}"), bold)),
        Some(Ok(loss)) => {
            accept = if loss.is_none() {
                "y confirm"
            } else {
                "y delete anyway"
            };
            if loss.files > 0 {
                let files = count(loss.files, "uncommitted file", "uncommitted files");
                lines.push((format!("Deletes {files}"), bold));
            }
            if loss.commits > 0 {
                let commits = count(loss.commits, "commit", "commits");
                lines.push((format!("Drops {commits} that no branch holds"), bold));
                detached = "";
            }
        }
    }
    // A checkout picked from the list has to have its tabs closed first.
    let panes = app.cleanup_sessions(tree);
    if cleanup.direct && panes > 0 {
        let panes = count(panes, "open pane", "open panes");
        lines.push((format!("Ends {panes}"), plain));
    }
    lines.push(if tree.prunable {
        ("Directory is missing".into(), plain)
    } else {
        ("Deletes ignored files".into(), plain)
    });
    let retained = if tree.branch.is_empty() {
        detached
    } else {
        "Git branch is kept"
    };
    if !retained.is_empty() {
        lines.push((retained.into(), plain));
    }
    (lines, accept)
}

pub(crate) fn draw(frame: &mut Frame, app: &App, cleanup: &Cleanup) {
    let ink = Ink::for_window(app);
    let (consequences, confirm) = match cleanup.step {
        CleanupStep::Confirm => consequences(app, cleanup, &ink),
        _ => (Vec::new(), ""),
    };
    let (title, height, min_content) = match cleanup.step {
        CleanupStep::Browse => (
            " Clean worktrees ",
            cleanup.trees.len().clamp(2, 12) as u16 + 6,
            4,
        ),
        // The question, the checkout's name and its path, then what removing it does.
        CleanupStep::Confirm => (" Confirm removal ", 8 + consequences.len() as u16, 5),
        CleanupStep::Removing => (" Removing worktree ", 10, 1),
    };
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
                let question = if tree.prunable {
                    "Remove Git registration?"
                } else {
                    "Delete checkout?"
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
                for (text, style) in &consequences {
                    if y == content.bottom() {
                        break;
                    }
                    write(frame, line(content, y), text, *style);
                    y += 1;
                }
            }
            ("", confirm, "Esc cancel")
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
