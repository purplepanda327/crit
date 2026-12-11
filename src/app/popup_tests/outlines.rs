//! All framed picker families over ordinary and reverse-video terminal output.
use super::*;
use ratatui::{
    buffer::Buffer,
    style::{Color, Modifier, Style},
};

fn striped_screen(width: u16, height: u16, draw: impl FnOnce(&mut ratatui::Frame)) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|frame| {
        for row in frame.area().rows() {
            let style = match row.y % 4 {
                0 => Style::default().bg(Color::Indexed(238)),
                1 => Style::default().fg(Color::Indexed(239)).reversed(),
                2 => Style::default().reversed(),
                _ => Style::default(),
            };
            frame.buffer_mut().set_style(row, style);
        }
        draw(frame);
    })
    .unwrap();
    term.backend().buffer().clone()
}

#[derive(Clone, Copy)]
struct Edges {
    sides: (&'static str, &'static str),
    // When the sides straddle a cell boundary, both caps use this glyph.
    shared_cap: Option<&'static str>,
}

fn assert_dialog_outline(
    name: &str,
    screen: &Buffer,
    under: &Buffer,
    default_fg: Color,
    edges: Edges,
) {
    let mut caps = screen.area.positions().filter(|&p| {
        matches!(
            screen[p].symbol(),
            "▇" | "🮆" | "▔" | "▁" | "🭽" | "🭾" | "🭼" | "🭿"
        )
    });
    let top = caps
        .next()
        .unwrap_or_else(|| panic!("{name} has no top edge at {:?}", screen.area));
    let end = caps
        .last()
        .unwrap_or_else(|| panic!("{name} has no bottom edge"));
    let inverted = screen[top].symbol() == "▇";
    let (top_rule, bottom_rule) = match edges.shared_cap {
        Some(cap) => (cap, cap),
        None if inverted => ("▇", "🮆"),
        None => ("▔", "▁"),
    };
    let exterior = match edges.shared_cap {
        Some("▁") => Some(top.y),
        Some("▔") => Some(end.y),
        _ => None,
    };
    let filled = Rect::new(top.x, top.y, end.x - top.x + 1, end.y - top.y + 1);
    let background = |cell: &ratatui::buffer::Cell| {
        if !cell.modifier.contains(Modifier::REVERSED) {
            cell.bg
        } else if cell.fg == Color::Reset {
            default_fg
        } else {
            cell.fg
        }
    };
    for y in filled.y..filled.bottom() {
        let sides = if Some(y) == exterior {
            (" ", " ")
        } else {
            edges.sides
        };
        assert_eq!(screen[(top.x - 1, y)].symbol(), sides.0, "{name} left edge");
        assert_eq!(
            screen[(end.x + 1, y)].symbol(),
            sides.1,
            "{name} right edge"
        );
        if exterior.is_some() && y > top.y && y < end.y {
            assert_eq!(screen[(top.x, y)].symbol(), "▏", "{name} inside left");
            assert_eq!(screen[(end.x, y)].symbol(), "▕", "{name} inside right");
        }
    }
    for (y, rule, left_corner, right_corner) in
        [(top.y, top_rule, "🭽", "🭾"), (end.y, bottom_rule, "🭼", "🭿")]
    {
        for x in filled.x..filled.right() {
            let glyph = match exterior {
                Some(outer) if y != outer && x == top.x => left_corner,
                Some(outer) if y != outer && x == end.x => right_corner,
                _ => rule,
            };
            assert_eq!(screen[(x, y)].symbol(), glyph, "{name} cap at {x},{y}");
            if Some(y) != exterior {
                assert_eq!(
                    screen[(x, y)].modifier.contains(Modifier::REVERSED),
                    inverted
                );
            }
        }
    }
    for pos in screen
        .area
        .positions()
        .filter(|p| !filled.contains(*p) || Some(p.y) == exterior)
    {
        assert_eq!(
            background(&screen[pos]),
            background(&under[pos]),
            "{name} at {pos:?}"
        );
    }
    assert!(
        screen.content.iter().all(|cell| cell.symbol() != "◢"),
        "{name}"
    );
}

#[test]
fn popup_outlines_follow_the_visible_terminal_background() {
    for (foreground, background) in [
        ([225, 218, 225], [40, 30, 39]),
        ([41, 36, 41], [246, 242, 237]),
    ] {
        let [r, g, b] = foreground;
        let fg = Color::Rgb(r, g, b);
        for (width, height, cell_w, cell_h, kitty, sides, shared_cap) in [
            (30, 10, 0, 0, false, ("🮇", "▎"), None),
            (62, 16, 9, 20, true, ("🮇", "▎"), None),
            (62, 16, 9, 21, false, ("🮇", "▎"), Some("▁")),
            (80, 24, 9, 18, false, ("▕", "▏"), Some("▁")),
            (80, 24, 13, 26, false, ("▕", "▏"), Some("▔")),
            (80, 24, 11, 26, false, ("🮇", "▎"), None),
            (80, 24, 11, 26, true, ("🮇", "▎"), Some("▁")),
            (120, 36, 14, 18, false, ("▕", "▏"), None),
        ] {
            let edges = Edges { sides, shared_cap };
            let (mut app, jobs, _events) = interaction_app();
            app.dialogs.cell.kitty = kitty;
            app.dialogs.set_window_size(WindowSize {
                columns_rows: Size::new(width, height),
                pixels: Size::new(width * cell_w, height * cell_h),
            });
            app.window_colors = Some(crate::kitty::WindowColors {
                foreground,
                background,
            });
            let workspace = |app: &mut App| {
                striped_screen(width, height, |f| {
                    ui::draw_window(f, app, false);
                })
            };
            let under = workspace(&mut app);
            let check = |name: &str, app: &mut App| {
                assert!(
                    app.modal.is_some() || app.alert.is_some(),
                    "{name} did not open"
                );
                assert_dialog_outline(name, &workspace(app), &under, fg, edges);
            };
            for action in [
                Action::NewTab,
                Action::Launcher,
                Action::Palette,
                Action::OffloadJobs,
                Action::Quit,
            ] {
                app.modal = None;
                app.action(action).unwrap();
                check(&format!("{action:?}"), &mut app);
            }
            for command in [
                IntentCommand::Settings,
                IntentCommand::OpenProject,
                IntentCommand::NewWorktree,
                IntentCommand::NewSession,
                IntentCommand::CleanWorktrees,
            ] {
                app.modal = None;
                while jobs.try_recv().is_ok() {}
                app.run_command(command).unwrap();
                check(&format!("{command:?}"), &mut app);
            }
            for (name, step) in [
                ("Confirm removal", CleanupStep::Confirm),
                ("Removing worktree", CleanupStep::Removing),
            ] {
                let Some(Modal::Cleanup(dialog)) = &mut app.modal else {
                    panic!("missing worktree cleanup");
                };
                dialog.step = step;
                check(name, &mut app);
            }
            while jobs.try_recv().is_ok() {}
            let folder_picker = ProjectPicker::new(PathBuf::from("/demo"), &app.jobs, 1).unwrap();
            app.action(Action::NewTab).unwrap();
            for (name, step) in [
                (
                    "New tab folder",
                    NewTabStep::Folder(Box::new(folder_picker)),
                ),
                (
                    "New tab branch",
                    NewTabStep::Branch {
                        input: String::new(),
                        request: 1,
                    },
                ),
                (
                    "New tab worktrees",
                    NewTabStep::Worktrees {
                        request: 1,
                        trees: Some(vec![]),
                        selected: 0,
                    },
                ),
            ] {
                let Some(Modal::NewTab(picker)) = &mut app.modal else {
                    panic!("missing New tab");
                };
                picker.step = step;
                check(name, &mut app);
            }
            for (name, modal) in [
                (
                    "Rename",
                    Modal::Rename {
                        target: 1,
                        input: "demo".into(),
                        request: 1,
                    },
                ),
                (
                    "Split",
                    Modal::Split {
                        layout: LayoutMode::Vertical,
                        selected: 0,
                        pointer: Default::default(),
                    },
                ),
                ("Switch project", Modal::SwitchProject { selected: 0 }),
                (
                    "Open worktree",
                    Modal::OpenWorktree {
                        trees: app.project.trees.clone(),
                        selected: 0,
                        agent: None,
                        project: app.project.path().to_owned(),
                    },
                ),
                (
                    "Endpoint",
                    Modal::Preview {
                        urls: vec![],
                        selected: 0,
                    },
                ),
                (
                    "Loading",
                    Modal::Loading {
                        request: 1,
                        message: "Opening project",
                        retry: None,
                    },
                ),
                (
                    "Close",
                    Modal::CloseGroup {
                        empty_tabs: vec![],
                        sessions: vec![1],
                        viewers: vec![],
                        name: "demo".into(),
                    },
                ),
                (
                    "Closing view",
                    Modal::ClosingView {
                        session: 1,
                        owner: "Laptop".into(),
                    },
                ),
                (
                    "Close tab",
                    Modal::Confirm(Confirm::CloseWorktree { selected: 0 }),
                ),
                ("Confirm", Modal::Confirm(Confirm::CloseSession)),
                ("Stop checks", Modal::Confirm(Confirm::StopEnvironment)),
                ("Stop Compose", Modal::Confirm(Confirm::StopCompose)),
                (
                    "Removal",
                    Modal::Removal {
                        tree: "demo".into(),
                        confirm: Confirm::RemoveWorktree,
                        error: None,
                    },
                ),
            ] {
                app.modal = Some(modal);
                check(name, &mut app);
            }
            app.open_chat_filter();
            check("device filter", &mut app);
            app.open_chat_chip(None).unwrap();
            check("chat list", &mut app);
            app.show_alert("Offload unavailable", "No eligible device online");
            check("alert", &mut app);

            let base = striped_screen(width, height, |_| {});
            let settings =
                SettingsDialog::new(app.settings.clone(), PathBuf::from("/demo/settings.json"));
            let rendered = striped_screen(width, height, |f| {
                ui::draw_settings(f, &app.dialogs, &settings)
            });
            assert_dialog_outline("standalone settings", &rendered, &base, fg, edges);
            while jobs.try_recv().is_ok() {}
            let project = ProjectPicker::new(PathBuf::from("/demo"), &app.jobs, 2).unwrap();
            for error in [None, Some("Cannot open project")] {
                let rendered = striped_screen(width, height, |f| {
                    ui::draw_project_chooser(f, &app.dialogs, &project, error, false, false);
                });
                assert_dialog_outline(
                    "startup project chooser or error",
                    &rendered,
                    &base,
                    fg,
                    edges,
                );
            }
        }
    }
}
