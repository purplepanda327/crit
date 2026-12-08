//! Jobs on paired devices: starting one there, moving one there, and bringing one here.
//!
//! Nothing here waits on a peer. A checkout travels in a child process whose end arrives as
//! `Event::LinkOffloaded`; requests and their answers pass through the link's spool files,
//! which `poll_link_requests` reads about once a second.

use super::*;
use crate::link::{DeviceId, Host, Inbound, JobId, Landed, RequestId, Requests};

/// How long a peer has to answer a request.
const ANSWER: Duration = Duration::from_secs(30);
/// How long a peer that agreed to move a job here may take before this window forgets it asked.
const ARRIVAL: Duration = Duration::from_secs(600);
const TITLE: &str = "Linked devices";
const SILENT: &str = "did not answer. Check that Crit is open there and is this version.";

/// The dialog that moves a session: a choice of device, then the move's progress.
pub struct MoveJob {
    pub session: u64,
    pub name: String,
    pub hosts: Vec<Host>,
    pub selected: usize,
    /// The transfer, once a device is chosen.
    pub moving: Option<u64>,
    pub error: Option<String>,
    checkout: PathBuf,
}

/// A request this window made of `host`, until its answer.
pub(super) struct Pending {
    host: Host,
    deadline: Instant,
    purpose: Purpose,
}

enum Purpose {
    /// The launcher whose `opening` is `token` waits for the pane to open there.
    Launch { token: u64, program: AgentKind },
    /// Pane `session` closes here once its chat is open in `path` there. `asked` is that
    /// device's own request for the job, when the move was its idea.
    Moved {
        token: u64,
        session: u64,
        path: String,
        asked: Option<RequestId>,
    },
    /// The device was asked to move one of its jobs here.
    Fetch { accepted: bool },
}

/// A checkout on its way to `host`. `checkout` is the project's main checkout here.
pub(super) struct Transfer {
    host: Host,
    checkout: PathBuf,
    purpose: Sending,
}

enum Sending {
    Launch {
        program: AgentKind,
    },
    Move {
        session: u64,
        kind: String,
        asked: Option<RequestId>,
    },
}

/// A job that `device` asked for, while its project opens.
pub(super) struct Opening {
    request: RequestId,
    device: DeviceId,
    checkout: PathBuf,
    path: PathBuf,
    program: AgentKind,
    resume: Option<String>,
}

/// Refuses a chat that a peer names but this device does not hold.
fn check_resume(kind: &str, identity: &str, cwd: &Path) -> Result<()> {
    integration::validate_resume(kind, identity)?;
    let held = match kind {
        "codex" => crate::codex_chat::exists(cwd, identity)?,
        "gemini" => crate::gemini_chat::exists(cwd, identity)?,
        "opencode" => integration::opencode_chats(&[identity], &[])?
            .existing
            .contains(identity),
        _ => true,
    };
    anyhow::ensure!(held, "the chat did not arrive");
    Ok(())
}

impl App {
    fn requests(&self) -> Result<Requests> {
        let window = self
            .link
            .as_ref()
            .context("Linked devices are unavailable in this window")?;
        Ok(Requests::new(
            self.settings_path.parent().unwrap(),
            &window.state_dir,
        ))
    }

    /// The main checkout of the project in `slot`, and the devices that can host the project.
    pub(super) fn link_hosts(&self, slot: Option<usize>) -> Result<(PathBuf, Vec<Host>)> {
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let checkout = project
            .trees
            .iter()
            .find(|tree| tree.is_main && tree.is_checkout())
            .context("Open a Git project first")?;
        let hosts = self.requests()?.hosts(&checkout.path)?;
        Ok((checkout.path.clone(), hosts))
    }

    /// What moving pane `id` takes: its project's slot, its agent, what reopens its chat here,
    /// and its folder.
    fn movable(&self, id: u64) -> Result<(Option<usize>, String, String, PathBuf)> {
        let (slot, workspace, index) = self.find_session(id).context("The session has closed")?;
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let workspace = &project.workspaces[workspace];
        let pane = &workspace.sessions[index];
        anyhow::ensure!(
            AgentKind::from_kind(&pane.kind).is_some_and(|agent| agent != AgentKind::Shell),
            "Only an agent's chat can move. A terminal stays on its device."
        );
        anyhow::ensure!(live_link_pane(pane), "The session has ended");
        anyhow::ensure!(
            ui::state_name(pane) != "working",
            "The agent is in the middle of a turn. Move it once it waits for you."
        );
        anyhow::ensure!(
            pane.launch_cwd == workspace.tree.path,
            "The agent runs in a subfolder of its checkout, where its chat cannot follow"
        );
        let resume = self
            .saved_session(pane, &workspace.tree.path, None)
            .resume
            .context("Crit does not know which chat this pane has open, so it cannot move it")?;
        Ok((slot, pane.kind.clone(), resume, pane.launch_cwd.clone()))
    }

    /// Opens the dialog that moves pane `id` to a paired device.
    pub(super) fn begin_move(&mut self, id: u64) -> Result<()> {
        let (slot, ..) = self.movable(id)?;
        let (checkout, hosts) = self.link_hosts(slot)?;
        let (_, workspace, index) = self.find_session(id).unwrap();
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let workspace = &project.workspaces[workspace];
        let pane = &workspace.sessions[index];
        let name = job_description(
            pane.label.as_deref(),
            &pane.kind,
            &project.name,
            workspace.label(),
        );
        self.modal = Some(Modal::MoveJob(MoveJob {
            session: id,
            name,
            selected: hosts.iter().position(|host| host.reachable).unwrap_or(0),
            hosts,
            moving: None,
            error: None,
            checkout,
        }));
        Ok(())
    }

    pub(super) fn move_key(&mut self, dialog: &mut MoveJob, key: KeyEvent) {
        if dialog.moving.is_some() {
            return;
        }
        navigate(key, &mut dialog.selected, dialog.hosts.len());
        if key.code == KeyCode::Enter {
            let host = dialog.hosts[dialog.selected].clone();
            match self.send_job(dialog.session, host, dialog.checkout.clone(), None) {
                Ok(token) => {
                    dialog.moving = Some(token);
                    dialog.error = None;
                }
                Err(error) => dialog.error = Some(format!("{error:#}")),
            }
        }
    }

    /// Sends the checkout that holds `cwd` to `host`, with a chat `(agent, identity)`, off
    /// the UI thread. `Event::LinkOffloaded` carries `token` and how it went.
    fn offload(
        &self,
        token: u64,
        host: &Host,
        cwd: PathBuf,
        chat: Option<(String, String)>,
    ) -> Result<()> {
        let tx = self.tx.clone();
        let device = host.device.clone();
        std::thread::Builder::new()
            .name("crit-offload".into())
            .spawn(move || {
                let chat = chat
                    .as_ref()
                    .map(|(agent, identity)| (agent.as_str(), identity.as_str()));
                let result = Requests::offload(&device, &cwd, chat).map_err(|e| format!("{e:#}"));
                let _ = tx.send(Event::LinkOffloaded { token, result });
            })?;
        Ok(())
    }

    /// Starts moving pane `session` to `host`: its checkout and chat go first.
    fn send_job(
        &mut self,
        session: u64,
        host: Host,
        checkout: PathBuf,
        asked: Option<RequestId>,
    ) -> Result<u64> {
        anyhow::ensure!(host.reachable, "{} is not connected", host.label);
        let (_, kind, resume, cwd) = self.movable(session)?;
        let moving = self.link_transfers.values().any(|transfer| {
            matches!(transfer.purpose, Sending::Move { session: moving, .. } if moving == session)
        }) || self.link_requests.values().any(|pending| {
            matches!(pending.purpose, Purpose::Moved { session: moving, .. } if moving == session)
        });
        anyhow::ensure!(!moving, "This session is already moving");
        let token = self.new_request();
        self.offload(token, &host, cwd, Some((kind.clone(), resume)))?;
        self.link_transfers.insert(
            token,
            Transfer {
                host,
                checkout,
                purpose: Sending::Move {
                    session,
                    kind,
                    asked,
                },
            },
        );
        Ok(token)
    }

    /// Starts `program` on `host` in the project whose main checkout here is `checkout`: in
    /// that device's main checkout, or in a copy of the checkout that holds `send`, sent
    /// first. The launcher's `opening` holds the returned token until the device answers.
    pub(super) fn launch_on(
        &mut self,
        host: &Host,
        checkout: &Path,
        send: Option<&Path>,
        program: AgentKind,
    ) -> Result<u64> {
        anyhow::ensure!(
            program != AgentKind::Shell,
            "Choose an agent: a terminal on {} could not be used from here",
            host.label
        );
        anyhow::ensure!(host.reachable, "{} is not connected", host.label);
        let token = self.new_request();
        match send {
            Some(cwd) => {
                self.offload(token, host, cwd.to_owned(), None)?;
                self.link_transfers.insert(
                    token,
                    Transfer {
                        host: host.clone(),
                        checkout: checkout.to_owned(),
                        purpose: Sending::Launch { program },
                    },
                );
            }
            None => self.request_start(
                host.clone(),
                checkout,
                None,
                program.as_str(),
                None,
                Purpose::Launch { token, program },
            )?,
        }
        Ok(token)
    }

    /// The launcher stopped waiting for `token`. A request that already left is not recalled.
    pub(super) fn cancel_launch(&mut self, token: u64) {
        self.link_transfers.remove(&token);
        let request = self
            .link_requests
            .iter()
            .find(|(_, pending)| {
                matches!(pending.purpose, Purpose::Launch { token: launch, .. } if launch == token)
            })
            .map(|(request, _)| request.clone());
        if let Some(request) = request
            && let Some(pending) = self.link_requests.remove(&request)
            && let Ok(requests) = self.requests()
        {
            requests.retract(&pending.host.device, &request);
        }
    }

    fn request_start(
        &mut self,
        host: Host,
        checkout: &Path,
        path: Option<&str>,
        program: &str,
        resume: Option<&str>,
        purpose: Purpose,
    ) -> Result<()> {
        let request = self
            .requests()?
            .start(&host.device, checkout, path, program, resume)?;
        self.link_requests.insert(
            request,
            Pending {
                host,
                deadline: Instant::now() + ANSWER,
                purpose,
            },
        );
        Ok(())
    }

    /// A checkout reached its device, or did not: asks that device to open the pane.
    pub(super) fn link_offloaded(&mut self, token: u64, result: Result<Landed, String>) {
        let Some(Transfer {
            host,
            checkout,
            purpose,
        }) = self.link_transfers.remove(&token)
        else {
            return;
        };
        match purpose {
            Sending::Launch { program } => {
                let started = result.and_then(|landed| {
                    self.request_start(
                        host.clone(),
                        &checkout,
                        Some(&landed.path),
                        program.as_str(),
                        None,
                        Purpose::Launch { token, program },
                    )
                    .map_err(|error| format!("{error:#}"))
                });
                if let Err(error) = started {
                    self.launch_failed(token, &host.label, &error);
                }
            }
            Sending::Move {
                session,
                kind,
                asked,
            } => {
                let started = result.and_then(|landed| {
                    let Some(resume) = &landed.resume else {
                        return Err(format!(
                            "its Crit is too old to take a chat. The checkout is at {} there.",
                            landed.path
                        ));
                    };
                    let purpose = Purpose::Moved {
                        token,
                        session,
                        path: landed.path.clone(),
                        asked: asked.clone(),
                    };
                    self.request_start(
                        host.clone(),
                        &checkout,
                        Some(&landed.path),
                        &kind,
                        Some(resume),
                        purpose,
                    )
                    .map_err(|error| format!("{error:#}"))
                });
                if let Err(error) = started {
                    self.move_failed(token, &host, asked.as_ref(), &error);
                }
            }
        }
    }

    fn launch_failed(&mut self, token: u64, label: &str, error: &str) {
        // A launcher that was closed meanwhile no longer asks.
        if let Some(Modal::NewTab(picker)) = &mut self.modal
            && picker.opening == Some(token)
        {
            picker.opening = None;
            picker.error = Some(format!("{label}: {error}"));
            picker.pointer.invalidate();
        }
    }

    /// The move that `token` names stopped: the device that asked for it hears why, or else
    /// the dialog that shows it does.
    fn move_failed(&mut self, token: u64, host: &Host, asked: Option<&RequestId>, error: &str) {
        if let Some(request) = asked {
            if let Ok(requests) = self.requests() {
                let _ = requests.answer(&host.device, request, false, error);
            }
            return;
        }
        let text = format!("{}: {error}", host.label);
        match &mut self.modal {
            Some(Modal::MoveJob(dialog)) if dialog.moving == Some(token) => {
                dialog.moving = None;
                dialog.error = Some(text);
            }
            _ => self.show_alert(TITLE, text),
        }
    }

    /// Takes what paired devices sent this window, and gives up on the requests they left
    /// unanswered. True when the screen changed.
    pub(super) fn poll_link_requests(&mut self) -> bool {
        let Some(window) = &mut self.link else {
            return false;
        };
        let now = Instant::now();
        let publisher = window.publisher.is_some();
        if now < window.next_inbox || !(publisher || !self.link_requests.is_empty()) {
            return false;
        }
        window.next_inbox = now + WindowLink::INBOX_INTERVAL;
        let Ok(requests) = self.requests() else {
            return false;
        };
        // A link whose files cannot be read is reported where it is set up and published.
        let inbound = requests
            .inbox(publisher, |request| {
                self.link_requests.contains_key(request)
            })
            .unwrap_or_default();
        let mut changed = !inbound.is_empty();
        for message in inbound {
            match message {
                Inbound::Start {
                    request,
                    device,
                    checkout,
                    path,
                    program,
                    resume,
                } => {
                    let opening = self.start_for_peer(&program).map(|program| Opening {
                        request: request.clone(),
                        device: device.clone(),
                        checkout,
                        path,
                        program,
                        resume,
                    });
                    let queued = opening.and_then(|opening| {
                        let token = self.new_request();
                        self.queue_open_path(token, opening.path.clone(), None, false)?;
                        self.link_opens.insert(token, opening);
                        Ok(())
                    });
                    if let Err(error) = queued {
                        let _ = requests.answer(&device, &request, false, &format!("{error:#}"));
                    }
                }
                Inbound::Move {
                    request,
                    device,
                    job,
                } => {
                    let moved = self.move_for_peer(&request, &device, &job);
                    let text = moved
                        .as_ref()
                        .err()
                        .map(|error| format!("{error:#}"))
                        .unwrap_or_default();
                    let _ = requests.answer(&device, &request, moved.is_ok(), &text);
                }
                Inbound::Answer { request, ok, text } => self.link_answered(&request, ok, &text),
            }
        }
        let unanswered: Vec<_> = self
            .link_requests
            .iter()
            .filter(|(_, pending)| now >= pending.deadline)
            .map(|(request, _)| request.clone())
            .collect();
        for request in unanswered {
            changed = true;
            self.link_unanswered(&request, &requests);
        }
        changed
    }

    /// The agent a paired device may start here.
    fn start_for_peer(&mut self, program: &str) -> Result<AgentKind> {
        self.refresh_settings()?;
        let program = AgentKind::from_kind(program)
            .filter(|agent| *agent != AgentKind::Shell)
            .context("that agent is unknown there")?;
        anyhow::ensure!(
            self.settings.allows(program),
            "{} is disabled in Crit settings there",
            program.label()
        );
        Ok(program)
    }

    /// The project a paired device asked for has been read: opens the pane and answers.
    pub(super) fn open_for_peer(&mut self, opening: Opening, result: Result<Project, String>) {
        let opened = result
            .map_err(anyhow::Error::msg)
            .and_then(|project| self.spawn_for_peer(&opening, project));
        if let Ok(requests) = self.requests() {
            let text = opened
                .as_ref()
                .err()
                .map(|error| format!("{error:#}"))
                .unwrap_or_default();
            let _ = requests.answer(&opening.device, &opening.request, opened.is_ok(), &text);
        }
    }

    /// Opens the pane a paired device asked for in the project it named, in the background:
    /// whoever works at this window keeps the focus. Only a device that waits for a job it
    /// asked to have moved here gets that job in front.
    fn spawn_for_peer(&mut self, opening: &Opening, mut project: Project) -> Result<()> {
        let tree = project.workspaces[project.active].tree.clone();
        anyhow::ensure!(
            tree.path == opening.path
                && tree.is_checkout()
                && project
                    .trees
                    .iter()
                    .any(|tree| tree.is_main && tree.path == opening.checkout),
            "that folder is not a checkout of the linked project there"
        );
        let kind = opening.program.as_str();
        if let Some(identity) = &opening.resume {
            check_resume(kind, identity, &tree.path)?;
        }
        let open = project_slots(&self.project, &self.saved_projects)
            .find(|(_, open)| open.same_project(&project))
            .map(|(slot, _)| slot);
        // What this request adds besides the pane goes again when the pane cannot start.
        let (slot, index, added) = match open {
            Some(slot) => {
                if let Some(common_dir) = project.common_dir() {
                    self.note_tree(common_dir, &tree);
                }
                let workspaces = &mut self.project_mut(slot).workspaces;
                match workspaces.iter().position(|open| open.tree.id == tree.id) {
                    Some(index) => (slot, index, false),
                    None => {
                        workspaces.push(Workspace::new(tree));
                        (slot, workspaces.len() - 1, true)
                    }
                }
            }
            None => {
                project.order = self
                    .saved_projects
                    .last()
                    .map_or(0, |saved| saved.order)
                    .max(self.project.order)
                    + 1;
                let index = project.active;
                self.saved_projects.push(project);
                (Some(self.saved_projects.len() - 1), index, true)
            }
        };
        if added {
            self.workspace_changed();
        }
        let resume = opening.resume.as_deref().map(integration::Resume::Chat);
        if let Err(error) = self.spawn_session(slot, index, kind, None, resume, false) {
            if added && open.is_none() {
                self.saved_projects.pop();
            } else if added {
                self.project_mut(slot).workspaces.pop();
            }
            return Err(error);
        }
        let pane = self.project_mut(slot).workspaces[index].sessions.len() - 1;
        // The tab shows that something waits in it, as after a finished turn.
        self.project_mut(slot).workspaces[index].sessions[pane].completed = true;
        let awaited = self
            .link_requests
            .iter()
            .find(|(_, pending)| {
                pending.host.device == opening.device
                    && matches!(pending.purpose, Purpose::Fetch { accepted: true })
            })
            .map(|(request, _)| request.clone());
        if let Some(request) = awaited {
            self.link_requests.remove(&request);
            self.focus_tab(slot, index, Some(pane))?;
        }
        Ok(())
    }

    /// A paired device asks for the job `job` of this window.
    fn move_for_peer(&mut self, request: &RequestId, device: &DeviceId, job: &JobId) -> Result<()> {
        let session = self
            .link_ids
            .iter()
            .find(|(_, pane)| pane.id.as_ref() == Some(job))
            .map(|(session, _)| *session)
            .context("that job has ended")?;
        let (slot, ..) = self.movable(session)?;
        let (checkout, hosts) = self.link_hosts(slot)?;
        let host = hosts
            .into_iter()
            .find(|host| host.device == *device)
            .context("the job's project is not linked on the device that asks for it")?;
        self.send_job(session, host, checkout, Some(request.clone()))?;
        Ok(())
    }

    /// Asks the device that owns a linked job to move it here.
    pub(super) fn fetch_job(&mut self, device: &DeviceId, owner: &str, job: &JobId) -> Result<()> {
        let request = self.requests()?.fetch(device, job)?;
        self.link_requests.insert(
            request,
            Pending {
                host: Host {
                    device: device.clone(),
                    label: owner.to_owned(),
                    reachable: true,
                },
                deadline: Instant::now() + ANSWER,
                purpose: Purpose::Fetch { accepted: false },
            },
        );
        Ok(())
    }

    fn link_answered(&mut self, request: &RequestId, ok: bool, text: &str) {
        let Some(pending) = self.link_requests.get_mut(request) else {
            return;
        };
        if ok && let Purpose::Fetch { accepted } = &mut pending.purpose {
            // The job itself arrives as that device's request to start it here.
            *accepted = true;
            pending.deadline = Instant::now() + ARRIVAL;
            let label = pending.host.label.clone();
            self.show_alert(
                TITLE,
                format!("{label} is moving the job here. It opens in its project's tab."),
            );
            return;
        }
        let Pending { host, purpose, .. } = self.link_requests.remove(request).unwrap();
        match purpose {
            Purpose::Launch { token, .. } if !ok => self.launch_failed(token, &host.label, text),
            Purpose::Launch { token, program } => {
                if matches!(&self.modal, Some(Modal::NewTab(picker)) if picker.opening == Some(token))
                {
                    self.modal = None;
                    self.tool_dialog = None;
                    self.show_alert(
                        TITLE,
                        format!(
                            "{} is starting on {}. F4 → Personal lists it.",
                            program.label(),
                            host.label
                        ),
                    );
                }
            }
            Purpose::Moved {
                token,
                session,
                asked,
                ..
            } if ok => self.finish_move(token, session, &host, asked.is_some()),
            Purpose::Moved {
                token, path, asked, ..
            } => self.move_failed(
                token,
                &host,
                asked.as_ref(),
                &format!(
                    "{text}. The checkout is at {path} there, and the session stays open here."
                ),
            ),
            Purpose::Fetch { .. } => self.show_alert(TITLE, format!("{}: {text}", host.label)),
        }
    }

    /// The chat is open on `host`: the pane that held it here closes, as any closed pane does.
    fn finish_move(&mut self, token: u64, session: u64, host: &Host, asked: bool) {
        if matches!(&self.modal, Some(Modal::MoveJob(dialog)) if dialog.moving == Some(token))
            || matches!(&self.modal, Some(Modal::Find(find)) if find.session == session)
        {
            self.modal = None;
            self.tool_dialog = None;
        }
        if let Some((slot, workspace, index)) = self.find_session(session)
            && let Err(error) = self.close_session(slot, workspace, index)
        {
            self.show_error(format!("{error:#}"));
        }
        // Nobody reads a dialog on the device that gave the job away on request.
        if !asked && !self.should_quit {
            self.show_alert(
                TITLE,
                format!(
                    "The session now runs on {}. F4 → Personal lists it.",
                    host.label
                ),
            );
        }
    }

    fn link_unanswered(&mut self, request: &RequestId, requests: &Requests) {
        let Some(Pending { host, purpose, .. }) = self.link_requests.remove(request) else {
            return;
        };
        requests.retract(&host.device, request);
        match purpose {
            Purpose::Launch { token, .. } => self.launch_failed(token, &host.label, SILENT),
            Purpose::Moved {
                token, path, asked, ..
            } => self.move_failed(
                token,
                &host,
                asked.as_ref(),
                &format!(
                    "did not confirm that the chat opened. The checkout is at {path} there, and \
                     the session stays open here."
                ),
            ),
            Purpose::Fetch { accepted: false } => {
                self.show_alert(TITLE, format!("{} {SILENT}", host.label));
            }
            Purpose::Fetch { accepted: true } => {}
        }
    }
}
