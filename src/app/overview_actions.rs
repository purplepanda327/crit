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
            | SwitchProject => {}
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
