//! Jobs on paired devices: starting one there, moving one there, and bringing one here.
//!
//! Nothing here waits on a peer. A checkout travels in a child process whose end arrives as
//! `Event::LinkOffloaded`; requests and their answers pass through the link's spool files,
//! which `poll_link_requests` reads about once a second.

mod handoff;
pub(super) use handoff::Drain;

use super::*;
use crate::link::{DeviceId, HandoffClaim, Host, Inbound, JobId, Landed, RequestId, Requests};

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
    pub(crate) pointer: NewTabPointer,
    checkout: PathBuf,
}

/// A request this window made of `host`, until its answer.
pub(super) struct Pending {
    host: Host,
    deadline: Instant,
    purpose: Purpose,
}

/// Pin a confirmation to this local viewer pane and the attachment it had when reviewed.
pub struct ViewerClose {
    pub session: u64,
    pub owner: String,
    pub view: Option<RequestId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewerUnavailable {
    Offline,
    Unlisted,
    Stopped,
    Unpaired,
    StatusOnly,
}

impl ViewerUnavailable {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Offline => "Device offline",
            Self::Unlisted => "Chat no longer listed",
            Self::Stopped => "Chat stopped on host",
            Self::Unpaired => "Device unpaired",
            Self::StatusOnly => "Status only",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ViewerAction {
    Reconnect,
    Close,
}

enum Purpose {
    /// The launcher whose `opening` is `token` waits for the pane to open there.
    Launch {
        token: u64,
        program: AgentKind,
        local_fallback: Option<PathBuf>,
    },
    /// Pane `session` closes here once its chat is open in `path` there. `asked` is that
    /// device's own request for the job, when the move was its idea.
    Moved {
        token: u64,
        session: u64,
        path: String,
        asked: Option<RequestId>,
    },
    /// The device was asked to move one of its jobs here.
    Fetch {
        job: JobId,
        accepted: bool,
    },
    Close {
        session: u64,
    },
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
        local_fallback: Option<PathBuf>,
    },
    Move {
        session: u64,
        job: JobId,
        kind: String,
        stopped: Arc<AtomicBool>,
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
    claim: Option<HandoffClaim>,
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
    pub(super) fn requests(&self) -> Result<Requests> {
        let window = self
            .link
            .as_ref()
            .context("Linked devices are unavailable in this window")?;
        Ok(Requests::new(
            self.settings_path.parent().unwrap(),
            window
                .state_dir
                .as_deref()
                .context("Link state is unavailable")?,
        ))
    }

    /// The main checkout of the project in `slot`, and the devices that can host the project.
    pub(super) fn link_hosts(&self, slot: Option<usize>) -> Result<(PathBuf, Vec<Host>)> {
        let checkout = self
            .project_at(slot)
            .main_checkout()
            .context("Open a Git project first")?;
        let hosts = self.requests()?.hosts(checkout)?;
        Ok((checkout.to_owned(), hosts))
    }

    /// A work job keeps its access boundary after a handoff, even if its project is relinked.
    fn move_hosts(&self, slot: Option<usize>, session: u64) -> Result<(PathBuf, Vec<Host>)> {
        let (checkout, mut hosts) = self.link_hosts(slot)?;
        if let Some(job) = self
            .link_ids
            .get(&session)
            .and_then(|pane| pane.id.as_ref())
        {
            let requests = self.requests()?;
            hosts.retain(|host| {
                requests
                    .authorize_local_job(&host.device, job, Some(&checkout))
                    .is_ok()
            });
            anyhow::ensure!(!hosts.is_empty(), "No paired device can run this job.");
        }
        Ok((checkout, hosts))
    }

    /// What moving pane `id` takes: its project's slot, its agent, what reopens its chat here,
    /// and its folder.
    fn movable(&self, id: u64) -> Result<(Option<usize>, String, String, PathBuf)> {
        let (slot, workspace, index) = self.find_session(id).context("The session has closed")?;
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let workspace = &project.workspaces[workspace];
        let pane = &workspace.sessions[index];
        let agent = AgentKind::from_kind(&pane.kind)
            .filter(|agent| *agent != AgentKind::Shell)
            .context("Only an agent's chat can move. A terminal stays on its device.")?;
        anyhow::ensure!(
            agent.can_move_chat(),
            crate::chat_transfer::OPENCODE_MOVE_UNSUPPORTED
        );
        anyhow::ensure!(live_link_pane(pane), "The session has ended");
        let state = ui::state_name(pane);
        let draining = self.link.as_ref().is_some_and(|w| w.drain.is_some());
        anyhow::ensure!(
            matches!(state, "idle" | "done" | "input" | "blocked" | "error")
                || (pane.kind == "codex" && matches!(state, "running" | "unknown"))
                || (draining
                    && state == "working"
                    && matches!(pane.kind.as_str(), "claude" | "omp" | "codex")),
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
        let (checkout, hosts) = self.move_hosts(slot, id)?;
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
            selected: hosts.iter().position(Host::accepts_jobs).unwrap_or(0),
            hosts,
            moving: None,
            error: None,
            pointer: Default::default(),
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
                    dialog.pointer.invalidate();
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
        anyhow::ensure!(
            host.accepts_jobs(),
            "{} is unavailable to run this chat",
            host.label
        );
        let (_, kind, resume, cwd) = self.movable(session)?;
        let moving = self.link_transfers.values().any(|transfer| {
            matches!(transfer.purpose, Sending::Move { session: moving, .. } if moving == session)
        }) || self.link_requests.values().any(|pending| {
            matches!(pending.purpose, Purpose::Moved { session: moving, .. } if moving == session)
        });
        anyhow::ensure!(!moving, "This session is already moving");
        let token = self.new_request();
        let job = match self.link_ids.get(&session).and_then(|pane| pane.id.clone()) {
            Some(job) => job,
            None => JobId::random()?,
        };
        let requests = self.requests()?;
        requests.authorize_local_job(&host.device, &job, Some(&checkout))?;
        requests.can_handoff(&job, &host.device)?;
        let (slot, workspace, index) = self
            .find_session(session)
            .context("The session has closed")?;
        let draining = self.link.as_ref().is_some_and(|w| w.drain.is_some());
        let pane = &self.project_mut(slot).workspaces[workspace].sessions[index];
        let reported = ui::state_name(pane);
        let label = pane.label.clone();
        let stop = pane.stop_for_handoff()?;
        let stopped = Arc::new(AtomicBool::new(false));
        let finished = stopped.clone();
        let (device, moving, program, identity, tx) = (
            host.device.clone(),
            job.clone(),
            kind.clone(),
            resume.clone(),
            self.tx.clone(),
        );
        self.project_mut(slot).workspaces[workspace].sessions[index].pause_handoff_input(true);
        let worker = std::thread::Builder::new()
            .name("crit-move".into())
            .spawn(move || {
                let result = (|| -> Result<Landed> {
                    let writer = (program == "codex")
                        .then(|| crate::codex_chat::prepare_checkpoint(&identity))
                        .transpose()?;
                    let interrupted = match &writer {
                        Some(writer) => match (writer.active_turn(), reported) {
                            (_, "input" | "blocked" | "error") => false,
                            (Some(active), _) => active,
                            (None, "working") => true,
                            (None, "idle" | "done") => false,
                            _ => anyhow::bail!("Could not verify the last Codex turn in this chat"),
                        },
                        None => reported == "working",
                    };
                    anyhow::ensure!(draining || !interrupted, "The agent is still working");
                    stop().context("stopping the source agent")?;
                    finished.store(true, Ordering::Release);
                    let guard = writer
                        .map(|writer| writer.wait(Duration::from_secs(4)))
                        .transpose()?;
                    let interrupted = interrupted
                        && (guard.is_none()
                            || crate::codex_chat::checkpoint_needs_continuation(&identity));
                    let mut landed = Requests::offload_job(
                        &device,
                        &cwd,
                        &moving,
                        &program,
                        &identity,
                        interrupted,
                        label.as_deref(),
                    )?;
                    landed.writer_guard = guard;
                    Ok(landed)
                })()
                .map_err(|error| format!("{error:#}"));
                let _ = tx.send(Event::LinkOffloaded { token, result });
            });
        if let Err(error) = worker {
            self.project_mut(slot).workspaces[workspace].sessions[index].pause_handoff_input(false);
            return Err(error.into());
        }
        let pane = self.link_ids.entry(session).or_default();
        pane.id = Some(job.clone());
        pane.paused_resume = Some(resume);
        self.state_dirty = true;
        self.link_transfers.insert(
            token,
            Transfer {
                host,
                checkout,
                purpose: Sending::Move {
                    session,
                    job,
                    kind,
                    stopped,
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
        automatic: bool,
    ) -> Result<u64> {
        anyhow::ensure!(
            program != AgentKind::Shell,
            "Choose an agent: remote jobs run agents, not standalone terminals"
        );
        anyhow::ensure!(
            host.accepts_jobs(),
            "{} is unavailable to run this chat",
            host.label
        );
        let token = self.new_request();
        match send {
            Some(cwd) => {
                self.offload(token, host, cwd.to_owned(), None)?;
                self.link_transfers.insert(
                    token,
                    Transfer {
                        host: host.clone(),
                        checkout: checkout.to_owned(),
                        purpose: Sending::Launch {
                            program,
                            local_fallback: automatic.then(|| cwd.to_owned()),
                        },
                    },
                );
            }
            None => self.request_start(
                host.clone(),
                checkout,
                None,
                program.as_str(),
                None,
                Purpose::Launch {
                    token,
                    program,
                    local_fallback: None,
                },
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
            Sending::Launch {
                program,
                local_fallback,
            } => {
                // A failed copy cannot have started a job. Once Start is posted only its
                // owner can establish the outcome, even if its reply goes missing.
                if result.is_err()
                    && let Some(path) = &local_fallback
                    && let Some(Modal::NewTab(picker)) = &self.modal
                    && picker.opening == Some(token)
                {
                    if let Err(error) =
                        self.queue_open_path(token, path.clone(), picker.explicit_choice(), true)
                    {
                        self.launch_failed(token, "This device", &format!("{error:#}"));
                    }
                    return;
                }
                let started = result.and_then(|landed| {
                    self.request_start(
                        host.clone(),
                        &checkout,
                        Some(&landed.path),
                        program.as_str(),
                        None,
                        Purpose::Launch {
                            token,
                            program,
                            local_fallback,
                        },
                    )
                    .map_err(|error| format!("{error:#}"))
                });
                if let Err(error) = started {
                    self.launch_failed(token, &host.label, &error);
                }
            }
            Sending::Move {
                session,
                job,
                kind,
                stopped,
                asked,
            } => {
                let released = (|| -> Result<()> {
                    let landed = result.map_err(anyhow::Error::msg)?;
                    anyhow::ensure!(
                        self.find_session(session).is_some(),
                        "The source pane closed while sending the checkout"
                    );
                    let request = self
                        .requests()?
                        .release(&job, &host.device, &landed, &kind)?;
                    self.link_requests.insert(
                        request,
                        Pending {
                            host: host.clone(),
                            deadline: Instant::now() + ANSWER,
                            purpose: Purpose::Moved {
                                token,
                                session,
                                path: landed.path,
                                asked: asked.clone(),
                            },
                        },
                    );
                    Ok(())
                })();
                if let Err(error) = released {
                    // A durable grant may already exist after an I/O error. Consult it before
                    // reviving anything here. A failure after release stays fenced.
                    let recovery = if !stopped.load(Ordering::Acquire) {
                        if let Some((slot, workspace, pane)) = self.find_session(session) {
                            self.project_mut(slot).workspaces[workspace].sessions[pane]
                                .pause_handoff_input(false);
                        }
                        if let Some(entry) = self.link_ids.get_mut(&session) {
                            entry.paused_resume = None;
                        }
                        Ok(())
                    } else if self.link.as_ref().is_some_and(|w| w.drain.is_some()) {
                        Ok(())
                    } else {
                        self.reopen_after_failed_move(session, &job, &kind)
                    };
                    let text = match recovery {
                        Ok(()) => format!("{error:#}"),
                        Err(recovery) => format!("{error:#}. {recovery:#}"),
                    };
                    self.move_failed(token, &host, asked.as_ref(), &text);
                }
            }
        }
    }

    fn reopen_after_failed_move(&mut self, session: u64, job: &JobId, kind: &str) -> Result<()> {
        let Some((slot, workspace, index)) = self.find_session(session) else {
            return Ok(());
        };
        anyhow::ensure!(
            self.requests()?.can_restore(job)?,
            "Ownership was released to the other device"
        );
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let pane = &project.workspaces[workspace].sessions[index];
        let label = pane.label.clone();
        let identity = self
            .link_ids
            .get(&session)
            .and_then(|old| old.paused_resume.clone())
            .context("Missing source chat identity")?;
        self.spawn_session(
            slot,
            workspace,
            kind,
            None,
            Some(integration::Resume::Chat(&identity)),
            false,
        )?;
        let pane = self.project_mut(slot).workspaces[workspace]
            .sessions
            .last_mut()
            .unwrap();
        pane.label = label;
        let new = pane.id;
        let work = self
            .link_ids
            .remove(&session)
            .is_some_and(|source| source.work);
        self.link_ids.insert(
            new,
            PaneJob {
                id: Some(job.clone()),
                work,
                ..PaneJob::default()
            },
        );
        self.close_session(slot, workspace, index)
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
        let accepts_starts = window
            .publisher
            .as_ref()
            .is_some_and(link::Runtime::accepts_starts);
        let Ok(requests) = self.requests() else {
            return false;
        };
        // A link whose files cannot be read is reported where it is set up and published.
        let inbound = requests
            .inbox(
                accepts_starts,
                |id| publisher && self.local_job_session(id).is_some(),
                |request| self.link_requests.contains_key(request),
            )
            .unwrap_or_default();
        let mut changed = !inbound.is_empty();
        if self
            .link
            .as_ref()
            .is_some_and(|w| w.owns_workspace && w.drain.is_none())
        {
            self.prepare_next_handoff(&requests);
        }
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
                    let job = request.job_id();
                    if self.local_job_session(&job).is_some() {
                        let _ = requests.answer(&device, &request, true, job.as_str());
                        continue;
                    }
                    if self
                        .link_opens
                        .values()
                        .any(|opening| opening.request == request)
                    {
                        continue;
                    }
                    let opening = self.start_for_peer(&program).map(|program| Opening {
                        request: request.clone(),
                        device: device.clone(),
                        checkout,
                        path,
                        program,
                        resume,
                        claim: None,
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
                Inbound::View {
                    request,
                    device,
                    job,
                    rows,
                    cols,
                    native_size,
                    viewer_dials,
                } => {
                    if let Err(error) = self.view_for_peer(
                        &request,
                        &device,
                        &job,
                        (rows, cols),
                        native_size,
                        viewer_dials,
                    ) {
                        let _ = requests.answer(&device, &request, false, &format!("{error:#}"));
                    }
                }
                Inbound::Close {
                    request,
                    device,
                    job,
                    view,
                } => match self.close_for_peer(&device, &job, &view) {
                    Ok(view) => {
                        let answered = requests.answer(&device, &request, true, "");
                        if self.should_quit
                            && answered.is_ok()
                            && let Some(window) = &mut self.link
                        {
                            window.closing_view = Some(view);
                        }
                    }
                    Err(error) => {
                        let _ = requests.answer(&device, &request, false, &format!("{error:#}"));
                    }
                },
                Inbound::Answer {
                    device,
                    request,
                    ok,
                    text,
                } => self.link_answered(&device, &request, ok, &text),
            }
            if self.should_quit {
                return true;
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
        anyhow::ensure!(
            self.link.as_ref().is_none_or(|w| w.drain.is_none()),
            "This device is shutting down"
        );
        self.refresh_settings()?;
        let program = AgentKind::from_kind(program)
            .filter(|agent| *agent != AgentKind::Shell)
            .context("that agent is unknown there")?;
        anyhow::ensure!(
            self.settings.allows(program),
            "{} is disabled in Crit settings there",
            program.label()
        );
        anyhow::ensure!(
            crate::updates::locate(program.as_str())?.is_some(),
            "{} is not installed on this device",
            program.label()
        );
        Ok(program)
    }

    /// The project a paired device asked for has been read: opens the pane, and answers with
    /// the new job's Crit ID, by which that device can watch it.
    pub(super) fn open_for_peer(&mut self, opening: Opening, result: Result<Project, String>) {
        let opened = result
            .map_err(anyhow::Error::msg)
            .and_then(|project| self.spawn_for_peer(&opening, project));
        if let Some(claim) = opening.claim {
            match opened {
                Ok(_) => self.link.as_mut().unwrap().settling.push(claim),
                Err(error) => self.handoff_retry(&claim.handoff.job, &format!("{error:#}")),
            }
            return;
        }
        if let Ok(requests) = self.requests() {
            let text = match &opened {
                Ok(job) => job.to_string(),
                Err(error) => format!("{error:#}"),
            };
            let _ = requests.answer(&opening.device, &opening.request, opened.is_ok(), &text);
        }
    }

    /// Opens the pane a paired device asked for in the project it named, in the background:
    /// whoever works at this window keeps the focus. Only a device that waits for a job it
    /// asked to have moved here gets that job in front.
    fn spawn_for_peer(&mut self, opening: &Opening, mut project: Project) -> Result<JobId> {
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
        let job = match &opening.claim {
            Some(claim) => claim.handoff.job.clone(),
            None => {
                let job = opening.request.job_id();
                self.requests()?.authorize_local_job(
                    &opening.device,
                    &job,
                    Some(&opening.checkout),
                )?;
                job
            }
        };
        let previous = self.local_job_session(&job);
        if let Some(old) = previous {
            anyhow::ensure!(
                self.link_ids
                    .get(&old)
                    .is_some_and(|entry| entry.paused_resume.is_some()),
                "This chat already has a local owner"
            );
        }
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
        let continue_turn = match &opening.claim {
            Some(claim) if claim.handoff.interrupted => {
                self.requests()?.take_continuation(claim)?
            }
            _ => false,
        };
        let resume = opening.resume.as_deref().map(|id| {
            if continue_turn {
                integration::Resume::Interrupted(id)
            } else {
                integration::Resume::Chat(id)
            }
        });
        if let Err(error) = self.spawn_session(slot, index, kind, None, resume, false) {
            if added && open.is_none() {
                self.saved_projects.pop();
            } else if added {
                self.project_mut(slot).workspaces.pop();
            }
            return Err(error);
        }
        let pane = self.project_mut(slot).workspaces[index].sessions.len() - 1;
        let session = &mut self.project_mut(slot).workspaces[index].sessions[pane];
        // The tab shows that something waits in it, as after a finished turn.
        session.completed = true;
        if let Some(claim) = &opening.claim {
            let name = claim
                .handoff
                .label
                .as_deref()
                .unwrap_or(kind)
                .trim_end_matches(" (inherited)");
            // Match the workspace label length limit while reserving room for the marker.
            let mut end = name.len().min(96 - " (inherited)".len());
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            session.label = Some(format!("{} (inherited)", &name[..end]));
        }
        let session = session.id;
        let published = self.link_ids.entry(session).or_default();
        published.id = Some(job.clone());
        published.work |= opening
            .claim
            .as_ref()
            .is_some_and(|claim| claim.handoff.work);
        self.state_dirty = true;
        let awaited = self
            .link_requests
            .iter()
            .find(|(_, pending)| {
                pending.host.device == opening.device
                    && matches!(&pending.purpose, Purpose::Fetch { job: wanted, .. } if *wanted == job)
            })
            .map(|(request, _)| request.clone());
        if let Some(request) = awaited {
            self.link_requests.remove(&request);
            if let Err(error) = self.focus_tab(slot, index, Some(pane)) {
                self.show_error(format!("{error:#}"));
            }
        }
        if let Some(old) = previous
            && let Some((slot, workspace, pane)) = self.find_session(old)
        {
            self.link_ids.remove(&old);
            if let Err(error) = self.close_session(slot, workspace, pane) {
                self.show_error(format!("{error:#}"));
            }
        }
        Ok(job)
    }

    fn authorized_hosted_pane(
        &mut self,
        device: &DeviceId,
        job: &JobId,
    ) -> Result<(Option<usize>, usize, usize, PathBuf)> {
        let session = self.local_job_session(job).context("That job has ended.")?;
        let (slot, workspace, index) = self.find_session(session).context("That job has ended.")?;
        let requests = self.requests()?;
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let ws = &project.workspaces[workspace];
        let pane = &ws.sessions[index];
        let checkout = self
            .link_ids
            .get_mut(&session)
            .unwrap()
            .checkout(project, ws, pane)?;
        if let Some(main) = project.main_checkout().filter(|main| *main != checkout) {
            requests.authorize_local_job(device, job, Some(main))?;
        }
        requests.authorize_local_job(device, job, Some(checkout))?;
        Ok((slot, workspace, index, checkout.to_owned()))
    }

    /// A paired device wants to watch the job `job` of this window, in a terminal of `size`
    /// rows and columns. This window's end of the stream is a child process: see
    /// `link::stream`.
    fn view_for_peer(
        &mut self,
        request: &RequestId,
        device: &DeviceId,
        job: &JobId,
        size: (u16, u16),
        native_size: Option<(u16, u16)>,
        viewer_dials: bool,
    ) -> Result<()> {
        let (slot, workspace, index, checkout) = self.authorized_hosted_pane(device, job)?;
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let pane = &project.workspaces[workspace].sessions[index];
        anyhow::ensure!(live_link_pane(pane), "that job has ended");
        // A shell can retain a published job ID after its foreground agent exits.
        // Do not hand over an interactive shell, even through an old job listing.
        anyhow::ensure!(
            AgentKind::from_kind(&pane.kind).is_some_and(|agent| agent != AgentKind::Shell),
            "only dedicated agent panes can be opened remotely"
        );
        use std::os::{fd::OwnedFd, unix::net::UnixStream};
        use std::process::{Command, Stdio};

        let (socket, bridge) = UnixStream::pair()?;
        let mut cmd = Command::new(crate::platform::running_executable()?);
        cmd.args([crate::CURRENT_BUILD_ARG, "link", "stream"]);
        if viewer_dials {
            cmd.arg("--listen");
        }
        cmd.arg(device.to_string())
            .arg(request.to_string())
            .arg(job.as_str());
        if checkout.is_absolute() {
            cmd.arg(checkout);
        }
        cmd.stdin(OwnedFd::from(bridge.try_clone()?))
            .stdout(OwnedFd::from(bridge))
            .stderr(Stdio::null());
        let requests = self.requests()?;
        let (peer, request) = (device.clone(), request.clone());
        // Spawn inside the worker: if the thread cannot start there is no child to reap.
        std::thread::Builder::new()
            .name("crit-stream".into())
            .spawn(move || {
                let error = match cmd.status() {
                    Ok(status) if status.success() => return,
                    Ok(status) => format!("terminal bridge exited with {status}"),
                    Err(error) => error.to_string(),
                };
                let _ = requests.answer(&peer, &request, false, &error);
            })?;
        let tx = self.tx.clone();
        self.project_mut(slot).workspaces[workspace].sessions[index].view_on_peer(
            device,
            size,
            native_size,
            socket,
            tx,
        )
    }

    fn close_for_peer(
        &mut self,
        device: &DeviceId,
        job: &JobId,
        view: &RequestId,
    ) -> Result<crate::terminal::ClosingView> {
        let (slot, workspace, at, _) = self.authorized_hosted_pane(device, job)?;
        let pane = &self.project_mut(slot).workspaces[workspace].sessions[at];
        anyhow::ensure!(live_link_pane(pane), "That chat has ended.");
        let closing = pane
            .take_closing_view(device, view)
            .context("This view has disconnected. Reopen the chat before closing it.")?;
        // Only dedicated agent panes can issue a token. Moving a job also drops its mirrors.
        if let Err(error) = self.close_session(slot, workspace, at) {
            // The hosted pane was removed. Opening its local replacement can separately fail.
            self.show_error(format!("{error:#}"));
        }
        Ok(closing)
    }

    pub(super) fn confirm_close_group(
        &mut self,
        name: String,
        sessions: Vec<u64>,
        empty_tabs: Vec<u64>,
    ) {
        let viewers = sessions
            .iter()
            .filter_map(|&session| {
                let (slot, ws, at) = self.find_session(session)?;
                let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
                let pane = &project.workspaces[ws].sessions[at];
                let host = pane.remote_host.as_ref()?;
                Some(ViewerClose {
                    session,
                    owner: host.label.clone(),
                    view: live_link_pane(pane)
                        .then(|| pane.remote_close_token())
                        .flatten(),
                })
            })
            .collect();
        self.modal = Some(Modal::CloseGroup {
            empty_tabs,
            sessions,
            viewers,
            name,
        });
    }

    pub(super) fn close_viewer(&mut self, target: &ViewerClose) -> Result<()> {
        let Some((slot, workspace, at)) = self.find_session(target.session) else {
            return Ok(());
        };
        let Some(view) = &target.view else {
            // This confirmation explicitly offered to remove only the local view.
            return self.close_session(slot, workspace, at);
        };
        let pane = &self.project_mut(slot).workspaces[workspace].sessions[at];
        let host = pane
            .remote_host
            .as_ref()
            .context("This pane is no longer a remote view.")?;
        anyhow::ensure!(
            live_link_pane(pane) && pane.remote_close_token().as_ref() == Some(view),
            "The connection to {} ended. Reopen the chat before closing it.",
            host.label
        );
        let (device, job) = (host.device.clone(), host.job.clone());
        let pending = self.link_requests.values().any(|pending|
            matches!(pending.purpose, Purpose::Close { session } if session == target.session));
        if !pending {
            let request = self.requests()?.close_view(&device, &job, view)?;
            self.link_requests.insert(
                request,
                Pending {
                    host: Host {
                        device,
                        label: target.owner.clone(),
                        reachable: true,
                        capacity: None,
                    },
                    deadline: Instant::now() + ANSWER,
                    purpose: Purpose::Close {
                        session: target.session,
                    },
                },
            );
        }
        self.modal = Some(Modal::ClosingView {
            session: target.session,
            owner: target.owner.clone(),
        });
        Ok(())
    }

    /// Only a reachable host's inventory can retire a viewer. A broken mirror can still
    /// reconnect, and a newly started job may not have appeared in any inventory yet.
    pub(super) fn track_viewer_inventory(&mut self) {
        let strip = &mut self.chat_strip;
        strip.closed_viewers.clear();
        let panes = std::iter::once(&mut self.project)
            .chain(&mut self.saved_projects)
            .flat_map(|project| &mut project.workspaces)
            .flat_map(|workspace| &mut workspace.sessions);
        for pane in panes {
            let Some(host) = &mut pane.remote_host else {
                continue;
            };
            if !strip
                .peers
                .iter()
                .any(|peer| peer.id == host.device && peer.reachable)
            {
                continue;
            }
            let job = self
                .remote_jobs
                .iter()
                .find(|row| row.device == host.device && row.id == host.job.as_str());
            match job.map(|row| row.state) {
                Some(link::JobState::Stopped) => strip.closed_viewers.push(pane.id),
                Some(_) => host.listed_once = true,
                None if host.listed_once => strip.closed_viewers.push(pane.id),
                None => {}
            }
        }
    }

    pub(super) fn finish_viewer_close(&mut self, session: u64, result: Result<()>) {
        if matches!(self.modal, Some(Modal::ClosingView { session: waiting, .. }) if waiting == session)
        {
            self.modal = None;
        }
        // The host's inventory can reach us before its reply to an explicit close.
        let Some((slot, workspace, index)) = self.find_session(session) else {
            return;
        };
        let result = result.and_then(|()| {
            match &mut self.modal {
                Some(Modal::Find(find)) if find.session == session => self.modal = None,
                Some(Modal::CloseGroup {
                    sessions,
                    viewers,
                    empty_tabs,
                    ..
                }) if sessions.contains(&session) => {
                    sessions.retain(|&id| id != session);
                    viewers.retain(|viewer| viewer.session != session);
                    if sessions.is_empty() && empty_tabs.is_empty() {
                        self.modal = None;
                    }
                }
                _ => {}
            }
            self.close_session(slot, workspace, index)
        });
        if let Err(error) = result {
            self.show_alert(TITLE, format!("{error:#}"));
        }
    }

    pub(crate) fn viewer_job(
        &self,
        device: &DeviceId,
        job: &JobId,
    ) -> std::result::Result<&RemoteJob, ViewerUnavailable> {
        let row = self
            .remote_jobs
            .iter()
            .find(|row| row.device == *device && row.id == job.as_str());
        self.check_viewer_access(device, row)
    }

    pub(super) fn check_viewer_access<'a>(
        &self,
        device: &DeviceId,
        row: Option<&'a RemoteJob>,
    ) -> std::result::Result<&'a RemoteJob, ViewerUnavailable> {
        let peer = self
            .chat_strip
            .peers
            .iter()
            .find(|peer| peer.id == *device)
            .ok_or(ViewerUnavailable::Unpaired)?;
        if !peer.reachable || row.is_some_and(|r| !r.reachable) {
            return Err(ViewerUnavailable::Offline);
        }
        if !peer.allows_job(self.link_is_work(), row.is_some_and(|r| r.work)) {
            return Err(ViewerUnavailable::StatusOnly);
        }
        let row = row.ok_or(ViewerUnavailable::Unlisted)?;
        if row.state == link::JobState::Stopped {
            return Err(ViewerUnavailable::Stopped);
        }
        Ok(row)
    }

    /// A job has one viewer in this window, even after a disconnect. A start or move
    /// supplies the host and description because its reply can precede the job listing.
    fn open_view(
        &mut self,
        target: (Option<usize>, usize),
        device: &DeviceId,
        job: &JobId,
        started: Option<(&str, &str)>,
    ) -> Result<()> {
        self.refresh_link_jobs();
        if started.is_some() {
            let work = self
                .remote_jobs
                .iter()
                .any(|r| r.device == *device && r.id == job.as_str() && r.work);
            anyhow::ensure!(
                self.allows_remote_job(device, work),
                "This pairing shares only status for this job."
            );
        }
        let existing = self
            .viewer_session(device, job)
            .and_then(|id| self.find_session(id));
        let available = self.viewer_job(device, job);
        if started.is_none()
            && matches!(
                available,
                Err(ViewerUnavailable::Offline
                    | ViewerUnavailable::Unpaired
                    | ViewerUnavailable::Stopped
                    | ViewerUnavailable::Unlisted)
            )
        {
            return Ok(());
        }
        if let Some((slot, workspace, at)) = existing {
            let live = live_link_pane(&self.project_at(slot).workspaces[workspace].sessions[at]);
            let permitted = !matches!(
                available,
                Err(ViewerUnavailable::Unpaired | ViewerUnavailable::StatusOnly)
            );
            if (live && permitted) || (!live && started.is_none() && available.is_err()) {
                // A disconnected pane retains the last output and its local close action.
                return self.focus_tab(slot, workspace, Some(at));
            }
        }
        let (owner, description) = match started {
            Some(details) => details,
            None => {
                let Ok(listed) = available else {
                    self.show_alert(
                        "Status only",
                        "Chat and terminal stay on the execution host for this pairing.",
                    );
                    return Ok(());
                };
                (
                    listed.owner.as_str(),
                    listed.description.as_deref().unwrap_or_default(),
                )
            }
        };
        let command = (
            crate::platform::executable_argument()?,
            vec![
                crate::CURRENT_BUILD_ARG.to_owned(),
                "link".to_owned(),
                "view".to_owned(),
                device.to_string(),
                job.to_string(),
            ],
        );
        if let Some((slot, workspace, at)) = existing {
            // Create the replacement before dropping the old screen. A fresh session ID
            // keeps late PTY events from the failed attempt out of the new connection.
            let mut next = match self.start_session(slot, workspace, "remote", Some(command), None)
            {
                Ok(next) => next,
                Err(error) => {
                    if let Some(host) =
                        &mut self.project_mut(slot).workspaces[workspace].sessions[at].remote_host
                    {
                        host.reconnect_error = Some(format!("{error:#}"));
                    }
                    return self.focus_tab(slot, workspace, Some(at));
                }
            };
            let open = &mut self.project_mut(slot).workspaces[workspace];
            let previous = &mut open.sessions[at];
            for split in &mut open.terminal_splits {
                if split.primary == previous.id {
                    split.primary = next.id;
                } else if split.secondary == previous.id {
                    split.secondary = next.id;
                }
            }
            next.remote_host = previous.remote_host.take();
            if let Some(host) = &mut next.remote_host {
                host.reconnect_error = None;
            }
            next.label = previous.label.take();
            *previous = next;
            return self.focus_tab(slot, workspace, Some(at));
        }
        let host = crate::terminal::RemoteHost {
            reconnect_error: None,
            listed_once: available.is_ok(),
            label: owner.to_owned(),
            device: device.clone(),
            job: job.clone(),
        };
        let label = self
            .chat_strip
            .viewer_label(device, job, owner, description);
        let (slot, index) = target;
        self.spawn_session(slot, index, "remote", Some(command), None, true)?;
        let pane = self.project_mut(slot).workspaces[index]
            .sessions
            .last_mut()
            .unwrap();
        pane.remote_host = Some(host);
        pane.label = Some(label.chars().filter(|c| !c.is_control()).take(96).collect());
        Ok(())
    }

    /// Opens the terminal of a linked job, identified by its Crit ID, in the focused tab.
    pub(super) fn view_job(&mut self, device: &DeviceId, id: &str) -> Result<()> {
        self.open_view((None, self.focused_index()), device, &id.parse()?, None)
    }

    pub(super) fn reconnect_focused_viewer(&mut self) -> Result<()> {
        if let Some(pane) = self.focused_session()
            && let Some(host) = &pane.remote_host
            && !live_link_pane(pane)
        {
            let (device, job) = (host.device.clone(), host.job.clone());
            self.open_view((None, self.focused_index()), &device, &job, None)?;
        }
        Ok(())
    }

    pub(super) fn exited_viewer_action(&mut self, id: u64, action: ViewerAction) -> Result<()> {
        let Some((slot, workspace, at)) = self.find_session(id) else {
            return Ok(());
        };
        let pane = &self.project_at(slot).workspaces[workspace].sessions[at];
        let Some(host) = &pane.remote_host else {
            return Ok(());
        };
        if pane.state != AgentState::Exited {
            return Ok(());
        }
        match action {
            ViewerAction::Close => self.close_session(slot, workspace, at),
            ViewerAction::Reconnect => {
                let (device, job) = (host.device.clone(), host.job.clone());
                self.open_view((slot, workspace), &device, &job, None)
            }
        }
    }

    /// A paired device asks for the job `job` of this window.
    fn move_for_peer(&mut self, request: &RequestId, device: &DeviceId, job: &JobId) -> Result<()> {
        let (slot, workspace, index, _) = self.authorized_hosted_pane(device, job)?;
        let session = self.project_at(slot).workspaces[workspace].sessions[index].id;
        let (checkout, hosts) = self.link_hosts(slot)?;
        let host = hosts
            .into_iter()
            .find(|host| host.device == *device)
            .context("the job's project is not linked on the device that asks for it")?;
        self.send_job(session, host, checkout, Some(request.clone()))?;
        Ok(())
    }

    /// Asks the device that owns a linked job to move it here.
    pub(super) fn fetch_job(&mut self, device: &DeviceId, job: &JobId) -> Result<()> {
        let row = self
            .viewer_job(device, job)
            .map_err(|reason| anyhow::anyhow!("{}", reason.label()))?;
        let owner = row.owner.clone();
        let request = self.requests()?.fetch(device, job)?;
        self.link_requests.insert(
            request,
            Pending {
                host: Host {
                    device: device.clone(),
                    label: owner,
                    reachable: true,
                    capacity: None,
                },
                deadline: Instant::now() + ANSWER,
                purpose: Purpose::Fetch {
                    job: job.clone(),
                    accepted: false,
                },
            },
        );
        Ok(())
    }

    fn show_remote_launch(&mut self, token: u64, program: AgentKind, host: &Host, text: &str) {
        if matches!(&self.modal, Some(Modal::NewTab(picker)) if picker.opening == Some(token)) {
            self.modal = None;
        }
        // The job runs there and is used from here. An older Crit names no job.
        let description = format!("{} · {}", program.as_str(), self.project.name);
        let target = (None, self.focused_index());
        let shown = text.parse().and_then(|job| {
            self.open_view(
                target,
                &host.device,
                &job,
                Some((&host.label, &description)),
            )
        });
        if let Err(error) = shown {
            self.show_alert(
                TITLE,
                format!(
                    "{} is starting on {}, but its terminal could not be shown here: {error:#}",
                    program.label(),
                    host.label
                ),
            );
        }
    }

    fn link_answered(&mut self, device: &DeviceId, request: &RequestId, ok: bool, text: &str) {
        let Some(pending) = self
            .link_requests
            .get_mut(request)
            .filter(|pending| &pending.host.device == device)
        else {
            return;
        };
        if ok && let Purpose::Fetch { accepted, .. } = &mut pending.purpose {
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
            Purpose::Launch {
                token,
                local_fallback,
                ..
            } if !ok => {
                if let Some(path) = local_fallback
                    && let Some(Modal::NewTab(picker)) = &self.modal
                    && picker.opening == Some(token)
                {
                    if let Err(error) =
                        self.queue_open_path(token, path, picker.explicit_choice(), true)
                    {
                        self.launch_failed(token, "This device", &format!("{error:#}"));
                    }
                } else {
                    self.launch_failed(token, &host.label, text);
                }
            }
            Purpose::Launch { token, program, .. } => {
                self.show_remote_launch(token, program, &host, text);
            }
            Purpose::Moved {
                token,
                session,
                asked,
                ..
            } if ok => self.finish_move(token, session, &host, asked.is_some(), text),
            Purpose::Moved {
                token, path, asked, ..
            } => self.move_failed(
                token,
                &host,
                asked.as_ref(),
                &format!("{text}. The checkpoint is at {path} there. That device owns the chat."),
            ),
            Purpose::Fetch { .. } => self.show_alert(TITLE, format!("{}: {text}", host.label)),
            Purpose::Close { session } => {
                let result = if ok {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("{}: {text}", host.label))
                };
                self.finish_viewer_close(session, result);
            }
        }
    }

    /// The chat is open on `host` as the job `job`: the pane that held it here gives way to a
    /// view of that job, unless `host` asked for the job itself.
    fn finish_move(&mut self, token: u64, session: u64, host: &Host, asked: bool, job: &str) {
        if matches!(&self.modal, Some(Modal::MoveJob(dialog)) if dialog.moving == Some(token))
            || matches!(&self.modal, Some(Modal::Find(find)) if find.session == session)
        {
            self.modal = None;
        }
        let Some((slot, workspace, index)) = self.find_session(session) else {
            return;
        };
        // Opened before the pane closes, so that the tab and the window stay.
        let draining = self.link.as_ref().is_some_and(|w| w.drain.is_some());
        let shown = !asked && !draining && {
            let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
            let open = &project.workspaces[workspace];
            let pane = &open.sessions[index];
            let description = job_description(
                pane.label.as_deref(),
                &pane.kind,
                &project.name,
                open.label(),
            );
            let shown = job.parse().and_then(|job| {
                self.open_view(
                    (slot, workspace),
                    &host.device,
                    &job,
                    Some((&host.label, &description)),
                )
            });
            shown.is_ok()
        };
        if let Some((slot, workspace, index)) = self.find_session(session)
            && let Err(error) = self.close_session(slot, workspace, index)
        {
            self.show_error(format!("{error:#}"));
        }
        // Nobody reads a dialog on the device that gave the job away on request.
        if !asked && !shown && !draining && !self.should_quit {
            self.show_alert(
                TITLE,
                format!(
                    "The session now runs on {}. Select its chat in the top row.",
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
            Purpose::Launch { token, program, .. } => {
                // The remote could have committed its start and lost only the reply.
                let job = request.job_id();
                let running = self.remote_jobs.iter().any(|row| {
                    row.device == host.device && row.id == job.as_str()
                        && row.reachable && self.allows_remote_job(&host.device, row.work) && row.state != link::JobState::Stopped
                });
                if running {
                    self.show_remote_launch(token, program, &host, job.as_str());
                } else {
                    self.launch_failed(token, &host.label,
                        "Start is unconfirmed. Check the chat list when the device reconnects.");
                }
            }
            Purpose::Moved {
                token, path, asked, ..
            } => self.move_failed(
                token,
                &host,
                asked.as_ref(),
                &format!(
                    "has yet to confirm the handoff. It owns the staged chat at {path}. Crit retries when connected."
                ),
            ),
            Purpose::Fetch { accepted: false, .. } => {
                self.show_alert(TITLE, format!("{} {SILENT}", host.label));
            }
            Purpose::Fetch { accepted: true, .. } => {}
            Purpose::Close { session } => self.finish_viewer_close(session, Err(anyhow::anyhow!(
                "{} did not confirm closing the chat. Check its jobs when connected.", host.label
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_requested_host_can_accept_or_refuse_a_launch() {
        let (mut app, _, _) = crate::app::tests::interaction_app();
        let request: RequestId = "1".repeat(32).parse().unwrap();
        let owner: DeviceId = "2".repeat(32).parse().unwrap();
        let other: DeviceId = "3".repeat(32).parse().unwrap();
        app.link_requests.insert(
            request.clone(),
            Pending {
                host: Host {
                    device: owner.clone(),
                    label: "host".into(),
                    reachable: true,
                    capacity: None,
                },
                deadline: Instant::now() + ANSWER,
                purpose: Purpose::Launch {
                    token: 1,
                    program: AgentKind::Claude,
                    local_fallback: None,
                },
            },
        );
        for ok in [false, true] {
            app.link_answered(&other, &request, ok, "another device's answer");
            assert!(app.link_requests.contains_key(&request));
        }
        app.link_answered(&owner, &request, false, "agent disabled");
        assert!(!app.link_requests.contains_key(&request));
    }
}
