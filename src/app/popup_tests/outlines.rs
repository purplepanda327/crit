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

fn assert_dialog_outline(name: &str, screen: &Buffer, under: &Buffer, default_fg: Color) {
    let top = screen
        .area
        .positions()
        .find(|&p| screen[p].symbol() == "▔")
        .unwrap_or_else(|| panic!("{name} has no top edge at {:?}", screen.area));
    let end = screen
        .area
        .positions()
        .filter(|&p| screen[p].symbol() == "▁")
        .last()
        .unwrap_or_else(|| panic!("{name} has no bottom edge"));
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
        assert_eq!(screen[(top.x - 1, y)].symbol(), "▕", "{name} left edge");
        assert_eq!(screen[(end.x + 1, y)].symbol(), "▏", "{name} right edge");
    }
    for x in filled.x..filled.right() {
        assert_eq!(screen[(x, top.y)].symbol(), "▔", "{name} top edge");
        assert_eq!(screen[(x, end.y)].symbol(), "▁", "{name} bottom edge");
    }
    for pos in screen.area.positions().filter(|p| !filled.contains(*p)) {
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
        for (width, height) in [(30, 10), (62, 16), (80, 24), (120, 36)] {
            let (mut app, jobs, _events) = interaction_app();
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
                assert_dialog_outline(name, &workspace(app), &under, fg);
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
            assert_dialog_outline("standalone settings", &rendered, &base, fg);
            while jobs.try_recv().is_ok() {}
            let project = ProjectPicker::new(PathBuf::from("/demo"), &app.jobs, 2).unwrap();
            for error in [None, Some("Cannot open project")] {
                let rendered = striped_screen(width, height, |f| {
                    ui::draw_project_chooser(f, &app.dialogs, &project, error, false, false);
                });
                assert_dialog_outline("startup project chooser or error", &rendered, &base, fg);
            }
        }
    }
}
