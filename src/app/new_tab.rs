use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewTabDestination {
    Automatic,
    Home,
    Folder,
    NewWorktree,
    ExistingWorktree,
    /// On the paired device `hosts[i]`: the project's main checkout there, as it is.
    HostCheckout(usize),
    /// On the paired device `hosts[i]`: a copy of the focused checkout, sent there first.
    SendCheckout(usize),
}

const DESTINATIONS: &[NewTabDestination] = &[
    NewTabDestination::Home,
    NewTabDestination::Folder,
    NewTabDestination::NewWorktree,
    NewTabDestination::ExistingWorktree,
];

pub enum NewTabStep {
    Destinations,
    Folder(Box<ProjectPicker>),
    Branch {
        input: String,
        request: u64,
    },
    Worktrees {
        request: u64,
        trees: Option<Vec<Worktree>>,
        selected: usize,
    },
}

pub struct NewTabPicker {
    pub step: NewTabStep,
    /// Where the tab can open: on this device, then two rows for each of `hosts`.
    pub destinations: Vec<NewTabDestination>,
    pub selected: usize,
    pub programs: Vec<AgentKind>,
    pub program: usize,
    pub project_name: Option<String>,
    pub opening: Option<u64>,
    pub error: Option<String>,
    /// The paired devices that can host this project.
    pub hosts: Vec<link::Host>,
    pub(crate) pointer: NewTabPointer,
    pub(super) pending_paste: Option<PickerPaste>,
    explicit_program: bool,
    base: PathBuf,
    project_root: PathBuf,
    folder_request: u64,
    repository: Option<worktree::Repository>,
    origin: String,
    /// The project's main checkout, by which paired devices know the project.
    checkout: PathBuf,
}

enum Outcome {
    Stay,
    Opened,
    Creating,
}

impl NewTabPicker {
    pub(super) fn new(app: &mut App) -> Result<Self> {
        let (programs, program) = app.program_choices()?;
        let base = app.focused().tree.path.clone();
        let repository = app
            .project
            .repository
            .as_ref()
            .map(|repo| worktree::Repository {
                root: base.clone(),
                common_dir: repo.common_dir.clone(),
            });
        let local = if repository.is_some() {
            DESTINATIONS
        } else {
            &DESTINATIONS[..2]
        };
        // A project that no paired device holds simply has no rows for one.
        let (checkout, hosts) = app.link_hosts(None).unwrap_or_default();
        let remote = (0..hosts.len()).flat_map(|host| {
            [
                NewTabDestination::HostCheckout(host),
                NewTabDestination::SendCheckout(host),
            ]
        });
        Ok(Self {
            step: NewTabStep::Destinations,
            destinations: (!hosts.is_empty())
                .then_some(NewTabDestination::Automatic)
                .into_iter()
                .chain(local.iter().copied())
                .chain(remote)
                .collect(),
            hosts,
            checkout,
            selected: 0,
            programs,
            program,
            project_name: repository.as_ref().map(|_| app.project.name.clone()),
            opening: None,
            error: None,
            pointer: Default::default(),
            pending_paste: None,
            explicit_program: false,
            project_root: app.settings.project_root(&base),
            folder_request: app.new_request(),
            base,
            repository,
            origin: app.focused().tree.id.clone(),
        })
    }

    pub fn select_program(&mut self, index: usize) {
        if self.opening.is_none() && index < self.programs.len() && index != self.program {
            if let NewTabStep::Folder(picker) = &mut self.step {
                picker.submit_after_search = false;
            }
            if let Some(paste) = &mut self.pending_paste {
                paste.submit = false;
            }
            self.program = index;
            self.explicit_program = true;
            self.error = None;
            self.pointer.invalidate();
        }
    }

    pub(super) fn clipboard_request(&self) -> Option<u64> {
        if self.opening.is_some() {
            return None;
        }
        match &self.step {
            NewTabStep::Destinations => Some(self.folder_request),
            NewTabStep::Branch { request, .. } => Some(*request),
            NewTabStep::Folder(picker) => Some(picker.request),
            _ => None,
        }
    }

    fn browse_folders(&mut self, jobs: &SyncSender<Job>) -> Result<()> {
        let folder = ProjectPicker::new(self.project_root.clone(), jobs, self.folder_request)?;
        self.show_folders(folder);
        Ok(())
    }

    fn show_folders(&mut self, folder: ProjectPicker) {
        self.selected = self
            .destinations
            .iter()
            .position(|d| *d == NewTabDestination::Folder)
            .expect("every launcher has a folder destination");
        self.step = NewTabStep::Folder(Box::new(folder));
        self.pointer.invalidate();
    }

    pub(super) fn paste(&mut self, text: &str, jobs: &SyncSender<Job>) -> Result<bool> {
        self.pending_paste = None;
        if self.opening.is_some() {
            return Ok(false);
        }
        if matches!(self.step, NewTabStep::Destinations) && !text.trim().is_empty() {
            self.browse_folders(jobs)?;
        }
        let inserted = match &mut self.step {
            NewTabStep::Folder(picker) => picker.paste(text),
            NewTabStep::Branch { input, .. } => {
                let previous = input.len();
                paste_input(input, text, 256);
                !input[previous..].trim().is_empty()
            }
            _ => return Ok(false),
        };
        self.pointer.invalidate();
        self.error = None;
        Ok(inserted)
    }

    pub(super) fn explicit_choice(&self) -> Option<AgentKind> {
        self.explicit_program.then_some(self.programs[self.program])
    }

    fn open_path(&mut self, app: &mut App, path: PathBuf, fresh_tab: bool) -> Result<()> {
        let request = app.new_request();
        app.queue_open_path(request, path, self.explicit_choice(), fresh_tab)?;
        self.opening = Some(request);
        self.pointer.invalidate();
        Ok(())
    }

    fn key(&mut self, app: &mut App, key: KeyEvent) -> Result<Outcome> {
        if self.opening.is_some() {
            return Ok(Outcome::Stay);
        }
        let clicked_folder = self.pointer.take_folder();
        if self.error.take().is_some() {
            self.pointer.invalidate();
        }
        let count = self.programs.len();
        if matches!(key.code, KeyCode::Left | KeyCode::Right) && key.modifiers.is_empty() {
            let offset = if key.code == KeyCode::Right {
                1
            } else {
                count - 1
            };
            self.select_program((self.program + offset) % count);
            return Ok(Outcome::Stay);
        }
        if matches!(self.step, NewTabStep::Destinations)
            && matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
        {
            // Going directly to a provider needs no Local discovery.
            let mut folder =
                ProjectPicker::empty(self.project_root.clone(), &app.jobs, self.folder_request);
            folder.change_source(key.code == KeyCode::BackTab)?;
            self.show_folders(folder);
            return Ok(Outcome::Stay);
        }
        if matches!(self.step, NewTabStep::Destinations)
            && let KeyCode::Char(c) = key.code
            && !c.is_control()
            && !c.is_whitespace()
            && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
            self.browse_folders(&app.jobs)?;
        }
        match &mut self.step {
            NewTabStep::Destinations => {
                navigate(key, &mut self.selected, self.destinations.len());
                if key.code == KeyCode::Enter {
                    self.pointer.invalidate();
                    match self.destinations[self.selected] {
                        NewTabDestination::Automatic => {
                            let program = self.programs[self.program];
                            // The selection may have stayed open through a disconnect.
                            let hosts = app
                                .requests()
                                .and_then(|r| r.hosts(&self.checkout))
                                .unwrap_or_default();
                            let local =
                                link::Capacity::new(link::Capacity::cpus(), app.local_link_jobs());
                            if program != AgentKind::Shell
                                && let Some(host) = link::execution_host(&hosts, Some(local))
                            {
                                self.opening = Some(app.launch_on(
                                    host,
                                    &self.checkout,
                                    Some(&self.base),
                                    program,
                                    true,
                                )?);
                            } else {
                                self.open_path(app, self.base.clone(), true)?;
                            }
                        }
                        NewTabDestination::Home => {
                            self.open_path(app, project_path("~", &self.base)?, true)?;
                        }
                        NewTabDestination::Folder => {
                            self.browse_folders(&app.jobs)?;
                        }
                        NewTabDestination::NewWorktree => {
                            self.step = NewTabStep::Branch {
                                input: String::new(),
                                request: app.new_request(),
                            };
                        }
                        NewTabDestination::ExistingWorktree => {
                            let repository = self
                                .repository
                                .clone()
                                .context("Open a Git project first")?;
                            let request = app.new_request();
                            app.jobs
                                .try_send(Job::List {
                                    request,
                                    repository,
                                    agent: None,
                                })
                                .context("command queue is busy")?;
                            self.step = NewTabStep::Worktrees {
                                request,
                                trees: None,
                                selected: 0,
                            };
                        }
                        destination @ (NewTabDestination::HostCheckout(host)
                        | NewTabDestination::SendCheckout(host)) => {
                            let send = matches!(destination, NewTabDestination::SendCheckout(_))
                                .then_some(self.base.as_path());
                            let program = self.programs[self.program];
                            let selected = &self.hosts[host].device;
                            let hosts = app.requests()?.hosts(&self.checkout)?;
                            let host = hosts
                                .iter()
                                .find(|host| &host.device == selected)
                                .context("The selected device no longer shares this project")?;
                            self.opening =
                                Some(app.launch_on(host, &self.checkout, send, program, false)?);
                        }
                    }
                }
            }
            NewTabStep::Folder(folder) => {
                let previous = (folder.selected, folder.input.len(), folder.source());
                let choice = match (key.code, clicked_folder) {
                    (KeyCode::Enter, Some(path)) if folder.source().is_none() => {
                        Some(ProjectSelection::Folder(path))
                    }
                    _ => folder.key(key)?,
                };
                if previous != (folder.selected, folder.input.len(), folder.source())
                    || (folder.source().is_some() && key.code == KeyCode::Enter)
                {
                    self.pointer.invalidate();
                }
                if let Some(ProjectSelection::Folder(path)) = choice {
                    // Hosted New tab reuses the checkout, but needs its own session.
                    // Local folder selection keeps its existing switch-to-tab behavior.
                    let fresh_tab = folder.source().is_some();
                    self.open_path(app, path, fresh_tab)?;
                }
            }
            NewTabStep::Branch { input, .. } => {
                if key.code == KeyCode::Enter {
                    let branch = input.trim();
                    anyhow::ensure!(!branch.is_empty(), "Enter a branch name");
                    let repository = self
                        .repository
                        .clone()
                        .context("Open a Git project first")?;
                    anyhow::ensure!(
                        project_slots(&app.project, &app.saved_projects).any(
                            |(_, project)| project.common_dir()
                                == Some(repository.common_dir.as_path())
                                && project.workspaces.iter().any(|ws| ws.tree.id == self.origin
                                    && ws.tree.path == repository.root)
                        ),
                        "The original workspace closed or moved. Reopen New tab in the desired checkout."
                    );
                    let program = if self.explicit_program {
                        self.programs[self.program]
                    } else {
                        app.local_default_agent()
                    };
                    app.queue_worktree(&repository, branch, None, program)?;
                    self.pointer.invalidate();
                    return Ok(Outcome::Creating);
                } else {
                    edit_input(key, input, 256);
                }
            }
            NewTabStep::Worktrees {
                trees: Some(trees),
                selected,
                ..
            } => {
                let previous = *selected;
                navigate(key, selected, trees.len());
                if *selected != previous {
                    self.pointer.invalidate();
                }
                if key.code == KeyCode::Enter
                    && let Some(tree) = trees.get(*selected)
                {
                    let project = &self
                        .repository
                        .as_ref()
                        .context("Open a Git project first")?
                        .common_dir;
                    let program = self.explicit_program.then_some(self.programs[self.program]);
                    app.open_checkout(project, tree, program)?;
                    return Ok(Outcome::Opened);
                }
            }
            NewTabStep::Worktrees { trees: None, .. } => {}
        }
        Ok(Outcome::Stay)
    }

    pub(super) fn worktree_request(&self, project: &Path, request: u64) -> bool {
        self.repository
            .as_ref()
            .is_some_and(|repo| repo.common_dir == project)
            && matches!(self.step, NewTabStep::Worktrees {request: wanted, trees: None, ..} if wanted == request)
    }
}

impl App {
    pub(super) fn new_tab_key(&mut self, mut picker: NewTabPicker, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            picker.pointer.invalidate();
            picker.error = None;
            // Cancel a pending open in place; the request ID prevents its reply stealing focus.
            if let Some(opening) = picker.opening.take() {
                self.cancel_launch(opening);
            } else {
                if matches!(picker.step, NewTabStep::Destinations) {
                    return;
                }
                if let NewTabStep::Folder(folder) = &mut picker.step
                    && folder.back_from_destination()
                {
                    self.modal = Some(Modal::NewTab(picker));
                    return;
                }
                picker.step = NewTabStep::Destinations;
                picker.folder_request = self.new_request();
            }
            self.modal = Some(Modal::NewTab(picker));
            return;
        }

        match picker.key(self, key) {
            Ok(Outcome::Creating) => {
                let project = picker.repository.as_ref().unwrap().common_dir.clone();
                self.pending_creations.push_back((
                    project,
                    picker.origin.clone(),
                    Modal::NewTab(picker),
                ));
                return;
            }
            Ok(Outcome::Opened) => {
                return;
            }
            Ok(Outcome::Stay) => {}
            Err(error) => {
                picker.error = Some(format!("{error:#}"));
                picker.pointer.invalidate();
            }
        }
        self.modal = Some(Modal::NewTab(picker));
    }
}
