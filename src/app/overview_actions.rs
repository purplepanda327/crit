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
    /// Cheap availability checks for the selected job. The handoff revalidates the saved
    /// conversation, linked checkout and destination before stopping the agent.
    pub(crate) fn offload_target(&self, session: u64, work: bool) -> Option<Target> {
        let (slot, workspace, index) = self.find_session(session)?;
        let pane = &self.project_at(slot).workspaces[workspace].sessions[index];
        let has_peer = self
            .chat_strip
            .peers
            .iter()
            .any(|peer| peer.reachable && peer.allows_job(self.link_is_work(), work));
        (has_peer
            && live_link_pane(pane)
            && AgentKind::from_kind(&pane.kind).is_some_and(AgentKind::can_move_chat))
        .then_some(Target {
            slot,
            workspace,
            session: Some(index),
        })
    }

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
            browser.reconcile_jobs(&self.chat_strip.peers, &self.remote_jobs, focus);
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
                self.refresh_settings()?;
                let path = self.overview_project(target).workspaces[target.workspace]
                    .tree
                    .path
                    .clone();
                let request = self.new_request();
                self.modal = Some(Modal::OpenProject(ProjectPicker::new(
                    self.settings.project_root(&path),
                    &self.jobs,
                    request,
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
            Settings | ToggleAgentPriority | ToggleNative | Quit | Worktrees | NextAttention
            | SwitchProject | FilterChats => {}
            _ => self.focus_tool_target(target),
        }
        self.run_command(command)?;
        Ok(self.modal.is_none() && (self.alert.is_some() || command == ToggleAgentPriority))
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
                    self.allows_remote_job(&device, job.work),
                    "This pairing shares only status for this job."
                );
                anyhow::ensure!(job.reachable, "{} is not connected.", job.owner);
                anyhow::ensure!(
                    job.state != link::JobState::Stopped,
                    "Reopen this job on {} first.",
                    job.owner
                );
                self.modal = Some(Modal::Confirm(Confirm::Fetch {
                    device: job.device.clone(),
                    job: job.id.parse()?,
                    owner: job.owner.clone(),
                    description: job.description.clone().unwrap_or_default(),
                    pointer: Default::default(),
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
                self.confirm_close_group(name, sessions, empty_tabs);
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
        link::{JobState, PeerView},
        overview::{Action, Overview},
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

    fn linked_peers() -> Vec<PeerView> {
        [
            ("Linux", true, JobState::Running, false, "Personal task"),
            ("MacBook", true, JobState::Running, false, "Review"),
            ("Workbox", false, JobState::Waiting, true, "Compile"),
        ]
        .into_iter()
        .enumerate()
        .map(
            |(i, (label, reachable, state, work, description))| PeerView {
                device: format!("{:032x}", i + 100).parse().unwrap(),
                label: label.into(),
                reachable,
                work,
                work_trusted: false,
                jobs: vec![link::Summary {
                    id: format!("{:032x}", i + 1).parse().unwrap(),
                    state,
                    work,
                    description: Some(description.into()),
                }],
            },
        )
        .collect()
    }

    #[test]
    fn overview_without_pairings_keeps_the_local_frame() {
        let (mut app, _jobs, _events) = interaction_app();
        app.window_focused = false;
        let mut browser = Overview::open(&app);
        let baseline = render(&app, &browser, 32, 10);
        locate(&baseline, "Workspace overview");
        let (_, y) = locate(&baseline, "Local─");
        assert_eq!(
            lines(&baseline)
                .nth(y as usize)
                .unwrap()
                .trim()
                .trim_end_matches('─'),
            "Local"
        );
        locate(&baseline, "Projects Workspaces");
        locate(&baseline, "Live preview");
        locate(&baseline, "? keys");
        assert!(!lines(&baseline).any(|line| line.contains("Personal") || line.contains("Work─")));
        app.set_link_peers(linked_peers());
        assert_eq!(key(&mut browser, &app, KeyCode::Char(']')), Action::None);
        app.modal = Some(Modal::Overview(browser));
        app.set_link_peers(Vec::new());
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
        let (mut app, _jobs, _events) = interaction_app();
        app.background_agents = true;
        let mut browser = Overview::open(&app);
        let frame = render(&app, &browser, 160, 42);
        let (x, y) = locate(&frame, "Unavailable");
        locate(&frame, "Background priority");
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
    fn overview_device_tabs_show_only_their_host_and_switch_by_click_or_keyboard() {
        for (width, height, sidebar) in [(160, 30, false), (160, 30, true), (42, 22, false)] {
            let (mut app, _jobs, _events) = interaction_app();
            app.overview_sidebar = sidebar;
            let peers = linked_peers();
            let linux_device = peers[0].device.clone();
            let linux_job = peers[0].jobs[0].id.to_string();
            app.set_link_peers(peers);
            let mut browser = Overview::open(&app);
            let local = render(&app, &browser, width, height);
            locate(&local, "Projects");
            let (local_x, tabs_y) = locate(&local, "Local─Workbox─Linux─MacBook");
            let (linux_x, _) = locate(&local, "Linux");
            let (work_x, _) = locate(&local, "Workbox");
            assert_eq!(click(&mut browser, &app, linux_x, tabs_y), Action::None);
            let personal = render(&app, &browser, width, height);
            locate(&personal, "Linux · running · Personal task");
            assert!(
                !lines(&personal)
                    .any(|line| line.contains("MacBook ·") || line.contains("Waiting for Workbox"))
            );
            key(&mut browser, &app, KeyCode::Down);
            assert_eq!(
                key(&mut browser, &app, KeyCode::Enter),
                Action::View(linux_device.clone(), linux_job.clone())
            );
            assert_eq!(
                key(&mut browser, &app, KeyCode::Char('m')),
                Action::Fetch(linux_device, linux_job)
            );
            assert_eq!(click(&mut browser, &app, work_x, tabs_y), Action::None);
            let work = render(&app, &browser, width, height);
            let (x, y) = locate(&work, "Waiting for Workbox · Compile");
            assert!(work[(x, y)].modifier.contains(Modifier::DIM));
            assert!(!lines(&work).any(|line| line.contains("Linux · running")));
            assert_eq!(key(&mut browser, &app, KeyCode::Char(']')), Action::None);
            locate(&render(&app, &browser, width, height), "Linux · running");
            assert_eq!(key(&mut browser, &app, KeyCode::Char(']')), Action::None);
            let mac = render(&app, &browser, width, height);
            locate(&mac, "MacBook · running · Review");
            assert!(!lines(&mac).any(|line| line.contains("Linux · running")));
            let (all_x, all_y) = locate(&mac, "a All jobs");
            assert_eq!(click(&mut browser, &app, all_x, all_y), Action::None);
            let all = render(&app, &browser, width, height);
            locate(&all, "All jobs · Crit UI on");
            locate(&all, "Linux · personal · running");
            locate(&all, "MacBook · personal · running");
            let (x, y) = locate(&all, "Workbox · work · waiting (stale)");
            assert_eq!(click(&mut browser, &app, x, y), Action::None);
            assert_eq!(key(&mut browser, &app, KeyCode::Enter), Action::None);
            assert_eq!(key(&mut browser, &app, KeyCode::Char('m')), Action::None);
            assert_eq!(key(&mut browser, &app, KeyCode::Char('a')), Action::None);
            locate(&render(&app, &browser, width, height), "MacBook · running");
            key(&mut browser, &app, KeyCode::Char('a'));
            assert_eq!(click(&mut browser, &app, local_x, tabs_y), Action::None);
            locate(&render(&app, &browser, width, height), "Projects");
        }
    }

    #[test]
    fn narrow_overview_pages_peer_names_with_clicks_and_keeps_the_keyboard_selection_visible() {
        let (mut app, _, _) = interaction_app();
        let mut peers = linked_peers();
        peers[1].label = "奥田のMacBook".into();
        peers[2].label = "Build workstation".into();
        app.set_link_peers(peers);
        let mut browser = Overview::open(&app);
        let narrow = |browser: &Overview| render(&app, browser, 18, 20);
        let (x, y) = locate(&narrow(&browser), "›");
        click(&mut browser, &app, x, y);
        let linux = narrow(&browser);
        let (x, y) = locate(&linux, "Linux");
        assert!(linux[(x, y)].modifier.contains(Modifier::UNDERLINED));
        let (next, _) = locate(&linux, "›");
        click(&mut browser, &app, next, y);
        let last = narrow(&browser);
        assert!((0..last.area.width).any(|x| {
            last[(x, y)].symbol() == "…" && last[(x, y)].modifier.contains(Modifier::UNDERLINED)
        }));
        let expanded = render(&app, &browser, 100, 20);
        let (first, y) = locate(&expanded, "Local─Build workstation─Linux─");
        let first_wide_cell = first + "Local─Build workstation─Linux─".chars().count() as u16;
        assert_eq!(expanded[(first_wide_cell, y)].symbol(), "奥");
        assert!(
            expanded[(first_wide_cell, y)]
                .modifier
                .contains(Modifier::UNDERLINED)
        );
        key(&mut browser, &app, KeyCode::Char(']'));
        locate(&narrow(&browser), "Projects");
        key(&mut browser, &app, KeyCode::Char('['));
        let last = narrow(&browser);
        let (previous, y) = locate(&last, "‹");
        click(&mut browser, &app, previous, y);
        let linux = narrow(&browser);
        let (x, y) = locate(&linux, "Linux");
        assert!(linux[(x, y)].modifier.contains(Modifier::UNDERLINED));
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
                false,
                None,
            )
            .unwrap(),
        );
        let mut peers = linked_peers();
        peers[2].reachable = true;
        app.set_link_peers(peers);
        let mut browser = Overview::open(&app);
        assert_eq!(browser.preview_session(&app), Some(1));
        assert_eq!(key(&mut browser, &app, KeyCode::Char(']')), Action::None);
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
                KeyCode::Char('m'),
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
        let (x, y) = locate(&work, "Workbox · waiting");
        for _ in 0..2 {
            assert_eq!(click(&mut browser, &app, x, y), Action::None);
        }
        let work = render(&app, &browser, 160, 30);
        for detail in [
            "Owner: Workbox",
            "State: waiting",
            "Work-linked: yes",
            "Crit ID: 00000000000000000000000000000003",
            "Chat and terminal stay on the execution host.",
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
        let work = render(&app, &browser, 160, 30);
        assert!(!lines(&work).any(|line| line.contains("Owner: Workbox")));
        let (x, y) = locate(&work, "? keys");
        assert_eq!(click(&mut browser, &app, x, y), Action::None);
        key(&mut browser, &app, KeyCode::End);
        locate(&render(&app, &browser, 160, 30), "Switch devices");
        assert_eq!(key(&mut browser, &app, KeyCode::Esc), Action::None);
        assert_eq!(key(&mut browser, &app, KeyCode::Char('q')), Action::Dismiss);
    }

    #[test]
    fn device_jobs_sort_by_id_and_respect_each_jobs_work_classification() {
        let (mut app, _, _) = interaction_app();
        let mut peers = linked_peers();
        let mut work_job = peers[0].jobs[0].clone();
        work_job.id = format!("{:032x}", 9).parse().unwrap();
        work_job.work = true;
        work_job.description = Some("Work task".to_owned());
        peers[0].jobs.insert(0, work_job);
        app.set_link_peers(peers);
        let mut browser = Overview::open(&app);
        key(&mut browser, &app, KeyCode::Char(']'));
        key(&mut browser, &app, KeyCode::Char(']'));
        let frame = render(&app, &browser, 160, 30);
        let (_, first) = locate(&frame, "Linux · running · Personal task");
        let (_, second) = locate(&frame, "Linux · running · Work task");
        assert!(first < second);
        key(&mut browser, &app, KeyCode::End);
        locate(&render(&app, &browser, 160, 30), "Status only.");
        assert_eq!(key(&mut browser, &app, KeyCode::Enter), Action::None);
        assert_eq!(key(&mut browser, &app, KeyCode::Char('m')), Action::None);
    }

    #[test]
    fn all_jobs_keeps_chat_names_visible_beside_a_long_device_name() {
        let (mut app, _, _) = interaction_app();
        let mut peers = linked_peers();
        peers.truncate(1);
        let host = &mut peers[0];
        host.label = "開発用-MacBook-with-a-very-long-hostname-and-domain.example".into();
        host.jobs[0].description = Some("One".into());
        let mut second = host.jobs[0].clone();
        second.id = format!("{:032x}", 2).parse().unwrap();
        second.description = Some("Two".into());
        host.jobs.push(second);
        app.set_link_peers(peers);
        let mut browser = Overview::open(&app);
        key(&mut browser, &app, KeyCode::Char('a'));
        for width in [24, 28, 42, 74, 160] {
            let frame = render(&app, &browser, width, 22);
            for name in ["One", "Two"] {
                assert!(
                    lines(&frame).any(|line| line.contains(name) && line.contains("running")),
                    "missing {name} on its job row at width {width}"
                );
            }
        }
    }

    #[test]
    fn work_actions_follow_the_selected_devices_current_trust_in_both_job_views() {
        let (mut app, _, _) = interaction_app();
        let peers = |trusted| {
            let mut peers = linked_peers();
            peers[0].jobs[0].work = true;
            peers[2].work_trusted = trusted;
            peers[2].reachable = true;
            peers
        };
        let plain = peers(false);
        let workbox = plain[2].device.clone();
        let job = plain[2].jobs[0].id.to_string();
        app.set_link_peers(plain);
        let mut browser = Overview::open(&app);
        key(&mut browser, &app, KeyCode::Char(']'));
        key(&mut browser, &app, KeyCode::End);
        assert_eq!(key(&mut browser, &app, KeyCode::Enter), Action::None);
        assert!(app.set_link_peers(peers(true)));
        assert_eq!(
            key(&mut browser, &app, KeyCode::Enter),
            Action::View(workbox.clone(), job.clone())
        );
        assert_eq!(
            key(&mut browser, &app, KeyCode::Char('m')),
            Action::Fetch(workbox.clone(), job.clone())
        );
        key(&mut browser, &app, KeyCode::Char('a'));
        key(&mut browser, &app, KeyCode::End);
        for width in [18, 42, 160] {
            let frame = render(&app, &browser, width, 22);
            let (x, y) = locate(&frame, "m Offload here");
            assert_eq!(
                click(&mut browser, &app, x + 3, y),
                Action::Fetch(workbox.clone(), job.clone())
            );
        }
        assert_eq!(
            key(&mut browser, &app, KeyCode::Enter),
            Action::View(workbox, job)
        );
        app.set_link_peers(peers(false));
        assert!(!lines(&render(&app, &browser, 42, 22)).any(|row| row.contains("Offload")));
        assert_eq!(key(&mut browser, &app, KeyCode::Enter), Action::None);
        assert_eq!(key(&mut browser, &app, KeyCode::Char('m')), Action::None);
        app.set_link_peers(peers(true));
        key(&mut browser, &app, KeyCode::Home);
        assert_eq!(
            key(&mut browser, &app, KeyCode::Enter),
            Action::None,
            "another peer's trust cannot open the work row on Linux"
        );
    }

    #[test]
    fn device_selection_survives_renames_and_empty_jobs_until_unpaired() {
        let (mut app, _jobs, _events) = interaction_app();
        let (background, _, _) = interaction_app();
        let mut project = background.project;
        project.order = 1;
        project.name = "Background".into();
        app.saved_projects.push(project);
        app.set_link_peers(linked_peers());
        let mut browser = Overview::open(&app);
        assert_eq!(key(&mut browser, &app, KeyCode::Down), Action::None);
        assert!(matches!(
            key(&mut browser, &app, KeyCode::Char('r')),
            Action::Rename(_, Target { slot: Some(0), .. })
        ));
        assert_eq!(key(&mut browser, &app, KeyCode::Char('[')), Action::None);
        assert_eq!(key(&mut browser, &app, KeyCode::Down), Action::None);
        app.modal = Some(Modal::Overview(browser));
        let renamed = || {
            let mut peers = linked_peers();
            peers[1].label = "Air".into();
            peers[1].reachable = false;
            peers
        };
        app.set_link_peers(renamed());
        let frame = |app: &App| match &app.modal {
            Some(Modal::Overview(browser)) => render(app, browser, 160, 30),
            _ => panic!("dashboard closed"),
        };
        let renamed_frame = frame(&app);
        locate(&renamed_frame, "▎ Waiting for Air");
        locate(&renamed_frame, "Owner: Air");
        let mut empty = renamed();
        empty[1].jobs.clear();
        app.set_link_peers(empty);
        let offline = frame(&app);
        locate(&offline, "Air · personal · offline");
        assert!(
            !lines(&offline).any(|line| line.contains("Crit ID:") || line.contains("Projects"))
        );
        let mut online = renamed();
        online[1].jobs.clear();
        online[1].reachable = true;
        app.set_link_peers(online);
        locate(&frame(&app), "Air · personal · no jobs");
        let mut unpaired = linked_peers();
        unpaired.remove(1);
        app.set_link_peers(unpaired);
        let Some(Modal::Overview(browser)) = &app.modal else {
            panic!("dashboard closed")
        };
        let local = render(&app, browser, 30, 12);
        assert!(lines(&local).any(|line| line.contains("▎ fixture")));
        assert!(!lines(&local).any(|line| line.contains("Air") || line.contains("Owner:")));
        let mut browser = browser.clone();
        assert!(matches!(
            key(&mut browser, &app, KeyCode::Char('r')),
            Action::Rename(Column::Project, Target { slot: None, .. })
        ));
    }
}
