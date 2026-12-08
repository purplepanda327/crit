use super::*;
use crate::compose::services::{self, Operation};
use crate::overview::Target;
use crate::ui::picker::Actions;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceAction {
    Refresh,
    Start(String),
    Stop(String),
    Logs(String),
    OpenPort(String, std::net::SocketAddr),
}

#[derive(Clone, Default)]
pub struct ServiceInventory {
    pub rows: Vec<compose::Service>,
    pub loaded: bool,
    pub error: Option<String>,
    pub pending: Option<String>,
}

pub struct StopService {
    pub service: String,
    pub path: PathBuf,
    pub workspace: u64,
    pub back: Option<crate::overview::Overview>,
    pub(crate) controls: Cell<Actions>,
    pub click: Option<(u16, u16, Instant)>,
}

impl StopService {
    pub(super) fn mouse(&self, event: crossterm::event::MouseEvent) -> Option<KeyCode> {
        if event.kind != MouseEventKind::Down(MouseButton::Left) {
            return None;
        }
        let controls = self.controls.get();
        let point = (event.column, event.row).into();
        if controls.back.contains(point) {
            return Some(KeyCode::Esc);
        }
        if controls.accept.contains(point)
            && !self.click.is_some_and(|(x, y, t)| {
                x == event.column && y == event.row && t.elapsed() < Duration::from_millis(500)
            })
        {
            return Some(KeyCode::Char('y'));
        }
        None
    }
}

impl App {
    pub(super) fn service_action(&mut self, target: Target, action: ServiceAction) -> Result<bool> {
        let workspace = &self.overview_project(target).workspaces[target.workspace];
        let path = workspace.tree.path.clone();
        let instance = workspace.instance;
        if workspace.removing || self.pending_removals.values().any(|p| path.starts_with(p)) {
            self.show_error("This checkout is being removed.");
            return Ok(true);
        }
        // The logs helper verifies a fresh container snapshot itself and pins each stream
        // to the verified container ID, including while the inventory worker runs.
        if self.service_jobs.contains(&path) && !matches!(action, ServiceAction::Logs(_)) {
            return Ok(true);
        }
        if let ServiceAction::Start(name) | ServiceAction::Stop(name) | ServiceAction::Logs(name) =
            &action
            && (!workspace.services.loaded
                || !workspace.services.rows.iter().any(|row| row.name == *name))
        {
            self.show_error(
                "This service is no longer in the workspace inventory. Refresh the list.",
            );
            return Ok(true);
        }
        match action {
            ServiceAction::Refresh => self.start_service_job(path, Operation::Refresh)?,
            ServiceAction::Start(name) => self.start_service_job(path, Operation::Start(name))?,
            ServiceAction::Stop(name) => {
                self.modal = Some(Modal::StopService(StopService {
                    service: name,
                    path,
                    workspace: instance,
                    back: None,
                    controls: Cell::default(),
                    click: None,
                }));
                return Ok(false);
            }
            ServiceAction::OpenPort(name, endpoint) => {
                if workspace.services.loaded
                    && workspace.services.rows.iter().any(|s| {
                        s.name == name
                            && matches!(s.state.as_str(), "running" | "mixed")
                            && s.ports.iter().any(|p| p.tcp_endpoint() == Some(endpoint))
                    })
                {
                    self.open_link(format!("http://{endpoint}"))?;
                } else {
                    self.show_error("This port is no longer published by a running service. Refresh the services.");
                }
            }
            ServiceAction::Logs(name) => {
                self.spawn_compose(target.slot, target.workspace, "logs", Some(name))?;
                let index = self.overview_project(target).workspaces[target.workspace]
                    .sessions
                    .len()
                    - 1;
                self.focus_tab(target.slot, target.workspace, Some(index))?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn spawn_compose(
        &mut self,
        slot: Option<usize>,
        workspace: usize,
        action: &str,
        service: Option<String>,
    ) -> Result<()> {
        // Validate the folder before opening a pane. Docker runs only in the pane helper,
        // which checks the containers at execution time using this checkout as its cwd.
        services::args(&self.project_mut(slot).workspaces[workspace].tree.path)?;
        let mut args = vec!["__compose-project".to_owned(), action.to_owned()];
        args.extend(service);
        self.spawn_in(
            slot,
            workspace,
            "compose",
            Some((crate::platform::executable_argument()?, args)),
        )
    }

    pub(super) fn overview_stack(&mut self, target: Target, down: bool) -> Result<()> {
        let path = self.project_mut(target.slot).workspaces[target.workspace]
            .tree
            .path
            .clone();
        self.start_service_job(
            path,
            if down {
                Operation::Down
            } else {
                Operation::StartAll
            },
        )
    }

    pub(super) fn confirm_service_stop(&mut self, dialog: &StopService) -> Result<()> {
        let exists = project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, project)| &project.workspaces)
            .any(|w| {
                w.instance == dialog.workspace
                    && w.tree.path == dialog.path
                    && !w.removing
                    && w.services.loaded
                    && w.services.rows.iter().any(|s| s.name == dialog.service)
            });
        if !exists {
            self.show_error("The selected workspace or service changed. Refresh its services before stopping it.");
            return Ok(());
        }
        self.start_service_job(dialog.path.clone(), Operation::Stop(dialog.service.clone()))
    }

    fn start_service_job(&mut self, path: PathBuf, operation: Operation) -> Result<()> {
        self.ensure_checkout_available(&path)?;
        if self.service_jobs.contains(&path) {
            return Ok(());
        }
        let pending = match &operation {
            Operation::Refresh => "Reading services…".to_owned(),
            Operation::StartAll => "Starting Compose project…".to_owned(),
            Operation::Down => "Stopping Compose project…".to_owned(),
            Operation::Start(name) => format!("Starting {name}…"),
            Operation::Stop(name) => format!("Stopping {name}…"),
        };
        let cwd = path.clone();
        let tx = self.tx.clone();
        std::thread::Builder::new()
            .name("compose-services".into())
            .spawn(move || {
                let result = services::run(&cwd, operation).map_err(|e| {
                    format!("{e:#}")
                        .replace(char::is_control, " ")
                        .chars()
                        .take(1536)
                        .collect()
                });
                let _ = tx.send(Event::Services { path: cwd, result });
            })?;
        for w in self.all_workspaces_mut().filter(|w| w.tree.path == path) {
            w.services.pending = Some(pending.clone());
            w.services.error = None;
        }
        self.service_jobs.insert(path);
        Ok(())
    }

    pub(super) fn finish_service_job(
        &mut self,
        path: &Path,
        result: std::result::Result<Vec<compose::Service>, String>,
    ) {
        self.service_jobs.remove(path);
        let inventory = match result {
            Ok(rows) => ServiceInventory {
                rows,
                loaded: true,
                ..Default::default()
            },
            Err(error) => ServiceInventory {
                error: Some(error),
                ..Default::default()
            },
        };
        for w in self.all_workspaces_mut().filter(|w| w.tree.path == path) {
            w.services.clone_from(&inventory);
        }
    }
}
