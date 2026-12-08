use super::*;
use crate::overview::{self, Column, Target};

/// An open dialog must keep pointing at the same object when a background process exits.
#[derive(Clone)]
pub struct OverviewTarget {
    column: Column,
    project: u64,
    workspace: u64,
    pane: Option<u64>,
}

impl OverviewTarget {
    fn capture(app: &App, target: Target, column: Column) -> Self {
        let project = app.overview_project(target);
        let workspace = &project.workspaces[target.workspace];
        Self {
            column,
            project: project.order,
            workspace: workspace.instance,
            pane: target
                .session
                .and_then(|i| workspace.sessions.get(i))
                .map(|s| s.id),
        }
    }

    pub(super) fn resolve(&self, app: &App) -> Option<Target> {
        let slot = app.project_slot(self.project)?;
        let project = slot.map_or(&app.project, |slot| &app.saved_projects[slot]);
        let workspace = project
            .workspaces
            .iter()
            .position(|w| w.instance == self.workspace)?;
        let session = match self.pane {
            Some(id) => Some(
                project.workspaces[workspace]
                    .sessions
                    .iter()
                    .position(|pane| pane.id == id)?,
            ),
            None => None,
        };
        Some(Target {
            slot,
            workspace,
            session,
        })
    }
}

impl Modal {
    pub(crate) fn dashboard_background(&self) -> Option<&overview::Overview> {
        match self {
            Modal::Settings(SettingsDialog {
                dashboard: back, ..
            })
            | Modal::Commands(CommandPalette {
                dashboard: back, ..
            })
            | Modal::Rename { back, .. }
            | Modal::CloseGroup { back, .. }
            | Modal::StopService(StopService { back, .. })
            | Modal::Cleanup(Cleanup { back, .. }) => back.as_ref(),
            Modal::Confirm(Confirm::OverviewStop { back, .. }) => back.as_deref(),
            _ => None,
        }
    }
}

impl App {
    pub(super) fn reconcile_overview_jobs(&mut self) {
        if !matches!(self.modal, Some(Modal::Overview(_))) {
            return;
        }
        let focus = (
            self.project.order,
            self.focused().instance,
            self.focused_session().map(|session| session.id),
        );
        if let Some(Modal::Overview(browser)) = &mut self.modal {
            browser.reconcile_jobs(&self.remote_jobs, focus);
        }
    }

    pub(super) fn restore_overview(&mut self, modal: &mut Modal) {
        if let Modal::Confirm(Confirm::OverviewStop { back, .. }) = modal {
            self.modal = back.take().map(|back| Modal::Overview(*back));
            return;
        }
        if let Modal::Settings(SettingsDialog {
            dashboard: back, ..
        })
        | Modal::Commands(CommandPalette {
            dashboard: back, ..
        })
        | Modal::Rename { back, .. }
        | Modal::CloseGroup { back, .. }
        | Modal::StopService(StopService { back, .. })
        | Modal::Cleanup(Cleanup { back, .. }) = modal
        {
            self.modal = back.take().map(Modal::Overview);
        }
    }

    pub(super) fn remember_overview(&mut self, source: &overview::Overview) {
        if let Some(Modal::Confirm(Confirm::OverviewStop { back, .. })) = &mut self.modal {
            *back = Some(Box::new(source.clone()));
            return;
        }
        if let Some(
            Modal::Settings(SettingsDialog {
                dashboard: back, ..
            })
            | Modal::Commands(CommandPalette {
                dashboard: back, ..
            })
            | Modal::Rename { back, .. }
            | Modal::CloseGroup { back, .. }
            | Modal::StopService(StopService { back, .. })
            | Modal::Cleanup(Cleanup { back, .. }),
        ) = &mut self.modal
        {
            *back = Some(source.clone());
        } else if self.modal.is_some() && !matches!(self.modal, Some(Modal::Overview(_))) {
            self.tool_dialog = Some(Box::new(source.clone()));
        }
    }

    pub(super) fn overview_project(&self, target: Target) -> &Project {
        target
            .slot
            .map_or(&self.project, |slot| &self.saved_projects[slot])
    }

    fn begin_rename(&mut self, column: Column, target: Target) {
        let request = self.new_request();
        let project = self.overview_project(target);
        let workspace = &project.workspaces[target.workspace];
        let pane = target.session.and_then(|i| workspace.sessions.get(i));
        let input = match column {
            Column::Project => project.name.as_str(),
            Column::Workspace => workspace.label(),
            Column::Session => {
                let Some(pane) = pane else { return };
                pane.label.as_deref().unwrap_or(&pane.kind)
            }
        }
        .to_owned();
        self.modal = Some(Modal::Rename {
            input,
            request,
            back: None,
            target: OverviewTarget::capture(self, target, column),
        });
    }

    pub(super) fn rename_focused(&mut self) {
        self.begin_rename(
            Column::Session,
            Target {
                slot: None,
                workspace: self.focused_index(),
                session: Some(self.focused_session_index()),
            },
        );
    }

    pub(super) fn finish_rename(&mut self, target: &OverviewTarget, text: &str) {
        let label = text.trim();
        if label.is_empty() || label.len() > 96 || label.chars().any(char::is_control) {
            return;
        }
        let Some(slot) = self.project_slot(target.project) else {
            return;
        };
        let project = self.project_mut(slot);
        match target.column {
            Column::Project => {
                project.name = label.to_owned();
                project.custom_name = true;
            }
            Column::Workspace => {
                let Some(work) = project
                    .workspaces
                    .iter_mut()
                    .find(|w| w.instance == target.workspace)
                else {
                    return;
                };
                work.custom_name = Some(label.to_owned());
            }
            Column::Session => {
                let Some(pane) = project
                    .workspaces
                    .iter_mut()
                    .flat_map(|w| &mut w.sessions)
                    .find(|p| Some(p.id) == target.pane)
                else {
                    return;
                };
                pane.label = Some(label.to_owned());
            }
        }
        self.tab_views.clear();
        self.state_dirty = true;
    }

    /// Some tools open a terminal or change its layout. Only commit focus once that
    /// action is chosen. Selecting a workspace without panes must not start a default agent.
    fn focus_tool_target(&mut self, target: Target) {
        if let Some(slot) = target.slot {
            self.swap_project(slot);
        }
        if self.focused_index() != target.workspace {
            self.focus_workspace(target.workspace);
        }
        if let Some(index) = target.session
            && index != self.focused_session_index()
        {
            self.select_session(index);
        }
    }

    fn open_compose_output(&mut self, command: IntentCommand, target: Target) -> Result<()> {
        let action = match command {
            IntentCommand::ComposeStatus => "status",
            IntentCommand::ComposeLogs => "logs",
            _ => unreachable!(),
        };
        self.spawn_compose(target.slot, target.workspace, action, None)?;
        let selected = self.overview_project(target).workspaces[target.workspace]
            .sessions
            .len()
            - 1;
        self.focus_tab(target.slot, target.workspace, Some(selected))
    }

    pub(super) fn overview_command(
        &mut self,
        command: IntentCommand,
        target: Target,
    ) -> Result<bool> {
        use IntentCommand::*;
        match command {
            Overview => return Ok(true),
            CloseSession => {
                return self.overview_action(overview::Action::Close(Column::Session, target));
            }
            CloseWorktree => {
                return self.overview_action(overview::Action::Close(Column::Workspace, target));
            }
            RemoveWorktree => return self.overview_action(overview::Action::Clean(target)),
            Rename => {
                return self.overview_action(overview::Action::Rename(Column::Session, target));
            }
            MoveSession => return self.overview_action(overview::Action::Move(target)),
            NewSession => {
                let workspace = &self.overview_project(target).workspaces[target.workspace];
                self.choose_agent(AgentTarget::Session {
                    workspace: workspace.instance,
                    session: target
                        .session
                        .and_then(|i| workspace.sessions.get(i))
                        .map(|s| s.id),
                })?;
                return Ok(false);
            }
            OpenProject => {
                let path = self.overview_project(target).workspaces[target.workspace]
                    .tree
                    .path
                    .clone();
                let request = self.new_request();
                self.modal = Some(Modal::OpenProject(ProjectPicker::new(
                    path, &self.jobs, request,
                )?));
                return Ok(false);
            }
            NewWorktree => {
                let project = self.overview_project(target);
                let repo = project
                    .repository
                    .as_ref()
                    .context("Open a Git project first.")?;
                let repository = worktree::Repository {
                    root: project.workspaces[target.workspace].tree.path.clone(),
                    common_dir: repo.common_dir.clone(),
                };
                self.modal = Some(Modal::NewWorktree {
                    request: self.new_request(),
                    repository,
                    input: String::new(),
                    split: None,
                });
                return Ok(false);
            }
            CheckStatus | RequestCheck | RebuildCheck => {
                let operation = match command {
                    RequestCheck => CheckOperation::Request,
                    RebuildCheck => CheckOperation::Rebuild,
                    _ => CheckOperation::Status,
                };
                self.check_target(target, operation)?;
                return Ok(true);
            }
            ReleaseCheck | ComposeDown => {
                let project = self.overview_project(target);
                let workspace = &project.workspaces[target.workspace];
                if command == ComposeDown {
                    crate::compose::services::args(&workspace.tree.path)?;
                } else {
                    anyhow::ensure!(project.repository.is_some(), "Open a Git project first.");
                }
                self.modal = Some(Modal::Confirm(Confirm::OverviewStop {
                    compose: command == ComposeDown,
                    path: workspace.tree.path.clone(),
                    target: OverviewTarget::capture(self, target, Column::Workspace),
                    back: None,
                }));
                return Ok(false);
            }
            ComposeUp => {
                self.overview_stack(target, false)?;
                return Ok(true);
            }
            ComposeStatus | ComposeLogs => {
                self.open_compose_output(command, target)?;
                return Ok(false);
            }
            Settings | ToggleAgentCpu | ToggleNative | Quit | Worktrees | NextAttention
            | SwitchProject | FilterChats => {}
            _ => self.focus_tool_target(target),
        }
        self.run_command(command)?;
        Ok(self.modal.is_none() && (self.alert.is_some() || command == ToggleAgentCpu))
    }

    /// Returns true when the browser remains open.
    pub(super) fn overview_action(&mut self, action: overview::Action) -> Result<bool> {
        use overview::Action as A;
        match action {
            A::None => return Ok(true),
            A::Resize(sizes) => {
                self.state_dirty |= self.overview_sizes != sizes;
                self.overview_sizes = sizes;
                return Ok(true);
            }
            A::ToggleSidebar => {
                self.overview_sidebar = !self.overview_sidebar;
                self.state_dirty = true;
                return Ok(true);
            }
            A::Commands(target) => {
                let mut palette = CommandPalette::new(self.new_request());
                palette.target = Some(OverviewTarget::capture(self, target, Column::Session));
                self.modal = Some(Modal::Commands(palette));
            }
            A::Command(command, target) => return self.overview_command(command, target),
            A::Dismiss => {}
            A::Open(target) => self.focus_tab(target.slot, target.workspace, target.session)?,
            A::Create(column, target) => {
                self.focus_tab(target.slot, target.workspace, target.session)?;
                match column {
                    Column::Project => self.run_command(IntentCommand::OpenProject)?,
                    Column::Workspace => self.action(Action::NewTab)?,
                    Column::Session => self.run_command(IntentCommand::NewSession)?,
                }
            }
            A::Service(target, action) => return self.service_action(target, action),
            A::Clean(target) => {
                let project = self.overview_project(target);
                if project.repository.is_none() {
                    self.show_error("This project is a plain folder. Press x on its workspace to close it in Crit.");
                    return Ok(true);
                }
                self.modal = Some(Modal::Cleanup(Cleanup::new(project, target.workspace)));
            }
            A::Rename(column, target) => self.begin_rename(column, target),
            A::Move(target) => {
                let workspace = &self.overview_project(target).workspaces[target.workspace];
                let Some(pane) = target.session.and_then(|i| workspace.sessions.get(i)) else {
                    self.show_error("Select a session to move.");
                    return Ok(true);
                };
                let session = pane.id;
                self.begin_move(session)?;
            }
            A::OpenJob(id) => {
                let Some((slot, workspace, session)) = self
                    .local_job_session(&id)
                    .and_then(|session| self.find_session(session))
                else {
                    return Ok(true);
                };
                self.focus_tab(slot, workspace, Some(session))?;
            }
            A::View(device, id) => self.view_job(&device, &id)?,
            A::Fetch(device, id) => {
                let job = self
                    .remote_jobs
                    .iter()
                    .find(|job| job.device == device && job.id == id)
                    .context("That job is no longer listed.")?;
                anyhow::ensure!(
                    !self.link_is_work() && !job.work,
                    "Work profiles cannot move linked jobs between devices."
                );
                anyhow::ensure!(job.reachable, "{} is not connected.", job.owner);
                self.modal = Some(Modal::Confirm(Confirm::Fetch {
                    device: job.device.clone(),
                    job: job.id.parse()?,
                    owner: job.owner.clone(),
                    description: job.description.clone().unwrap_or_default(),
                }));
            }
            A::Close(column, target) => {
                let project = self.overview_project(target);
                let workspace = &project.workspaces[target.workspace];
                let (name, sessions) = match column {
                    Column::Project => (
                        project.name.clone(),
                        project
                            .workspaces
                            .iter()
                            .flat_map(|w| &w.sessions)
                            .map(|p| p.id)
                            .collect(),
                    ),
                    Column::Workspace => (
                        workspace.label().to_owned(),
                        workspace.sessions.iter().map(|p| p.id).collect(),
                    ),
                    Column::Session => {
                        let Some(pane) = target.session.and_then(|i| workspace.sessions.get(i))
                        else {
                            return Ok(true);
                        };
                        (
                            pane.label
                                .clone()
                                .unwrap_or_else(|| format!("{} #{}", pane.kind, pane.id)),
                            vec![pane.id],
                        )
                    }
                };
                let empty_tabs = match column {
                    Column::Project => project
                        .workspaces
                        .iter()
                        .filter(|w| w.sessions.is_empty())
                        .map(|w| w.instance)
                        .collect(),
                    Column::Workspace if workspace.sessions.is_empty() => vec![workspace.instance],
                    _ => Vec::new(),
                };
                self.modal = Some(Modal::CloseGroup {
                    empty_tabs,
                    sessions,
                    name,
                    back: None,
                });
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::tests::interaction_app,
        link::JobState,
        overview::{Action, Overview, remote::RemoteJob},
    };
    use crossterm::event::MouseEvent;
    use ratatui::{backend::TestBackend, buffer::Buffer, style::Modifier};

    fn render(app: &App, browser: &Overview, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                overview::draw(frame, app, browser);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn lines(buffer: &Buffer) -> impl Iterator<Item = String> + '_ {
        buffer
            .content
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
    }

    fn key(browser: &mut Overview, app: &App, code: KeyCode) -> Action {
        browser.key(app, KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn click(browser: &mut Overview, app: &App, column: u16, row: u16) -> Action {
        browser.mouse(
            app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            },
        )
    }

    fn locate(buffer: &Buffer, text: &str) -> (u16, u16) {
        lines(buffer)
            .enumerate()
            .find_map(|(row, line)| {
                let (before, _) = line.split_once(text)?;
                Some((
                    unicode_width::UnicodeWidthStr::width(before) as u16,
                    row as u16,
                ))
            })
            .unwrap_or_else(|| {
                panic!(
                    "{text:?} not visible:\n{}",
                    lines(buffer).collect::<Vec<_>>().join("\n")
                )
            })
    }

    fn linked_jobs() -> Vec<RemoteJob> {
        [
            ("Linux", true, JobState::Running, false, "Personal task"),
            ("Mac", true, JobState::Running, true, "Review"),
            ("Workbox", false, JobState::Waiting, true, "Compile"),
        ]
        .into_iter()
        .enumerate()
        .map(
            |(i, (owner, reachable, state, work, description))| RemoteJob {
                device: format!("{:032x}", i + 100).parse().unwrap(),
                id: format!("{:032x}", i + 1),
                owner: owner.into(),
                reachable,
                state,
                work,
                description: Some(description.into()),
            },
        )
        .collect()
    }

    #[test]
    fn overview_without_linked_jobs_keeps_the_local_frame() {
        let (mut app, _jobs, _events) = interaction_app();
        app.window_focused = false;
        let mut browser = Overview::open(&app);
        let baseline = render(&app, &browser, 32, 10);
        locate(&baseline, "Workspace overview");
        locate(&baseline, "Local─All jobs");
        locate(&baseline, "Projects Workspaces");
        locate(&baseline, "Live preview");
        locate(&baseline, "? keys");
        assert!(!lines(&baseline).any(|line| line.contains("Personal") || line.contains("Work─")));
        app.set_remote_jobs(linked_jobs());
        assert_eq!(key(&mut browser, &app, KeyCode::Char(']')), Action::None);
        app.modal = Some(Modal::Overview(browser));
        app.set_remote_jobs(Vec::new());
        let Some(Modal::Overview(browser)) = &mut app.modal else {
            panic!("dashboard closed")
        };
        let mut browser = browser.clone();
        assert_eq!(key(&mut browser, &app, KeyCode::Char(']')), Action::None);
        assert_eq!(render(&app, &browser, 32, 10), baseline);
    }

    #[test]
    fn double_clicking_a_service_keeps_its_details_open_without_starting_it() {
        let (mut app, _jobs, _events) = interaction_app();
        let path = app.focused().tree.path.clone();
        app.finish_service_job(
            &path,
            Ok(vec![compose::Service {
                name: "fixture-web".into(),
                ..Default::default()
            }]),
        );
        let mut browser = Overview::open(&app);
        let frame = render(&app, &browser, 160, 42);
        let (x, y) = locate(&frame, "Services");
        assert_eq!(click(&mut browser, &app, x, y), Action::None);
        let (x, y) = locate(&render(&app, &browser, 160, 42), "fixture-web");
        assert_eq!(click(&mut browser, &app, x, y), Action::None);
        let details = render(&app, &browser, 160, 42);
        assert_eq!(locate(&details, "Start service"), (x, y));
        assert_eq!(click(&mut browser, &app, x, y), Action::None);
        assert_eq!(
            locate(&render(&app, &browser, 160, 42), "Start service"),
            (x, y)
        );
        assert!(
            matches!(click(&mut browser, &app, x, y), Action::Service(_, ServiceAction::Start(name)) if name == "fixture-web")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_dashboard_shows_priority_and_offers_only_supported_check_actions() {
        let (app, _jobs, _events) = interaction_app();
        app.limiter.set_limited(true);
        let mut browser = Overview::open(&app);
        let frame = render(&app, &browser, 160, 42);
        let (x, y) = locate(&frame, "Unavailable");
        locate(&frame, "LOW");
        assert_eq!(click(&mut browser, &app, x, y), Action::None);
        let frame = render(&app, &browser, 160, 42);
        locate(&frame, "unavailable on macOS");
        locate(&frame, "Check status");
        assert!(lines(&frame).all(|line| !line.contains("Request environment")));
        assert!(
            COMMANDS
                .iter()
                .any(|(_, cmd)| *cmd == IntentCommand::CheckStatus)
        );
        assert!(COMMANDS.iter().all(|(_, cmd)| !matches!(
            cmd,
            IntentCommand::RequestCheck
                | IntentCommand::ReleaseCheck
                | IntentCommand::RebuildCheck
                | IntentCommand::CheckLogs
                | IntentCommand::Preview
        )));
    }

    #[test]
    fn overview_linked_views_are_disjoint_and_clickable_in_every_layout() {
        for (width, height, sidebar) in [(160, 30, false), (160, 30, true), (42, 22, false)] {
            let (mut app, _jobs, _events) = interaction_app();
            app.overview_sidebar = sidebar;
            app.set_remote_jobs(linked_jobs());
            let mut browser = Overview::open(&app);
            let local = render(&app, &browser, width, height);
            locate(&local, "Projects");
            let (personal_x, tabs_y) = locate(&local, "Personal");
            let (work_x, _) = locate(&local, "Work─");
            let (all_x, _) = locate(&local, "All jobs");
            assert_eq!(click(&mut browser, &app, personal_x, tabs_y), Action::None);
            let personal = render(&app, &browser, width, height);
            locate(&personal, "Linux · running · Personal task");
            assert!(
                !lines(&personal)
                    .any(|line| line.contains("Mac ·") || line.contains("Waiting for Workbox"))
            );
            assert_eq!(click(&mut browser, &app, work_x, tabs_y), Action::None);
            let work = render(&app, &browser, width, height);
            locate(&work, "Mac · running · Review");
            let (x, y) = locate(&work, "Waiting for Workbox · Compile");
            assert!(work[(x, y)].modifier.contains(Modifier::DIM));
            assert!(!lines(&work).any(|line| line.contains("Linux · running")));
            assert_eq!(key(&mut browser, &app, KeyCode::Char('[')), Action::None);
            locate(
                &render(&app, &browser, width, height),
                "Linux · running · Personal task",
            );
            assert_eq!(click(&mut browser, &app, all_x, tabs_y), Action::None);
            let all = render(&app, &browser, width, height);
            locate(&all, "Crit UI on");
            locate(&all, "Linux · personal · running");
            locate(&all, "Mac · work · running");
            let (x, y) = locate(&all, "Workbox · work · waiting (stale)");
            assert_eq!(click(&mut browser, &app, x, y), Action::None);
            assert_eq!(key(&mut browser, &app, KeyCode::Enter), Action::None);
            assert_eq!(key(&mut browser, &app, KeyCode::Char('m')), Action::None);
        }
    }

    #[test]
    fn overview_linked_selection_cannot_target_the_local_pane_or_tools() {
        let (mut app, _jobs, _events) = interaction_app();
        let directory = tempfile::tempdir().unwrap();
        app.project.workspaces[0].sessions.push(
            Session::spawn(
                1,
                "shell",
                None,
                directory.path(),
                &app.socket,
                app.tx.clone(),
                10,
                40,
                Some(("/bin/sh".into(), vec!["-c".into(), "exit 0".into()])),
                None,
                None,
            )
            .unwrap(),
        );
        let mut jobs = linked_jobs();
        jobs[2].state = JobState::Stopped;
        jobs[0].state = JobState::Idle;
        app.set_remote_jobs(jobs);
        let mut browser = Overview::open(&app);
        assert_eq!(browser.preview_session(&app), Some(1));
        assert_eq!(key(&mut browser, &app, KeyCode::Char('[')), Action::None);
        assert!(browser.preview_pane(&app).is_none());
        for selected_row in [false, true] {
            if selected_row {
                assert_eq!(key(&mut browser, &app, KeyCode::Down), Action::None);
            }
            for code in [
                KeyCode::Char('c'),
                KeyCode::Char('r'),
                KeyCode::Char('x'),
                KeyCode::Char('d'),
                KeyCode::Enter,
                KeyCode::Char('t'),
                KeyCode::Tab,
            ] {
                assert_eq!(key(&mut browser, &app, code), Action::None, "{code:?}");
            }
            assert!(browser.preview_pane(&app).is_none());
            assert_eq!(browser.preview_session(&app), None);
        }
        let work = render(&app, &browser, 160, 30);
        let (x, y) = locate(&work, "Mac · running");
        for _ in 0..2 {
            assert_eq!(click(&mut browser, &app, x, y), Action::None);
        }
        let (x, y) = locate(&work, "? keys");
        assert_eq!(click(&mut browser, &app, x, y), Action::None);
        let work = render(&app, &browser, 160, 30);
        for detail in [
            "Owner: Mac",
            "State: running",
            "Work-linked: yes",
            "Crit ID: 00000000000000000000000000000002",
            "Chat and terminal stay on the owner.",
        ] {
            locate(&work, detail);
        }
        let footer = lines(&work).last().unwrap();
        assert!(
            !["tools", "create", "rename", "close", "clean", "open"]
                .iter()
                .any(|label| footer.contains(label))
        );
        assert_eq!(key(&mut browser, &app, KeyCode::Char('p')), Action::None);
        assert!(!lines(&render(&app, &browser, 160, 30)).any(|line| line.contains("Owner: Mac")));
        assert_eq!(key(&mut browser, &app, KeyCode::Char('?')), Action::None);
        key(&mut browser, &app, KeyCode::End);
        locate(&render(&app, &browser, 160, 30), "Switch linked-job views");
        assert_eq!(key(&mut browser, &app, KeyCode::Esc), Action::None);
        assert_eq!(key(&mut browser, &app, KeyCode::Char('q')), Action::Dismiss);
    }

    #[test]
    fn overview_linked_rows_order_by_owner_then_job_id() {
        let (mut app, _, _) = interaction_app();
        let mut jobs = linked_jobs();
        let mut same_owner = jobs[0].clone();
        same_owner.id = format!("{:032x}", 9);
        same_owner.description = Some("Later ID".to_owned());
        jobs[1].work = false;
        jobs[1].id = format!("{:032x}", 0);
        jobs.insert(0, same_owner);
        jobs.swap(2, 3);
        app.set_remote_jobs(jobs);
        let mut browser = Overview::open(&app);
        key(&mut browser, &app, KeyCode::Char(']'));
        let frame = render(&app, &browser, 160, 30);
        let (_, first) = locate(&frame, "Linux · running · Personal task");
        let (_, second) = locate(&frame, "Linux · running · Later ID");
        let (_, third) = locate(&frame, "Mac · running · Review");
        assert!(first < second && second < third);
    }

    #[test]
    fn overview_linked_selection_follows_its_id_then_returns_to_the_focused_project() {
        let (mut app, _jobs, _events) = interaction_app();
        let (background, _, _) = interaction_app();
        let mut project = background.project;
        project.order = 1;
        project.name = "Background".into();
        app.saved_projects.push(project);
        let mut jobs = linked_jobs();
        app.set_remote_jobs(jobs.clone());
        let mut browser = Overview::open(&app);
        assert_eq!(key(&mut browser, &app, KeyCode::Down), Action::None);
        assert!(matches!(
            key(&mut browser, &app, KeyCode::Char('r')),
            Action::Rename(_, Target { slot: Some(0), .. })
        ));
        assert_eq!(key(&mut browser, &app, KeyCode::Char('[')), Action::None);
        assert_eq!(key(&mut browser, &app, KeyCode::Down), Action::None);
        app.modal = Some(Modal::Overview(browser));
        jobs[2].owner = "A Workbox".into();
        app.set_remote_jobs(jobs.clone());
        let Some(Modal::Overview(browser)) = &app.modal else {
            panic!("dashboard closed")
        };
        locate(&render(&app, browser, 160, 30), "Owner: Mac");
        jobs.retain(|job| job.owner == "Linux");
        app.set_remote_jobs(jobs);
        let Some(Modal::Overview(browser)) = &app.modal else {
            panic!("dashboard closed")
        };
        let local = render(&app, browser, 30, 12);
        assert!(lines(&local).any(|line| line.contains("▎ fixture")));
        assert!(!lines(&local).any(|line| line.contains("Work─") || line.contains("Owner:")));
        let mut browser = browser.clone();
        assert!(matches!(
            key(&mut browser, &app, KeyCode::Char('r')),
            Action::Rename(Column::Project, Target { slot: None, .. })
        ));
    }
}
