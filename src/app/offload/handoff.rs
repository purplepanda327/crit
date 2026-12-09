//! Workspace shutdown, inbound checkpoint installation, and durable ownership receipts.

use super::*;

pub(in crate::app) struct Drain {
    queue: VecDeque<u64>,
    deadline: Instant,
    _lease: std::fs::File,
}

impl App {
    pub(crate) fn offers_shutdown_handoff(&self) -> bool {
        self.link.as_ref().is_some_and(|w| w.publisher.is_some())
            && (!self.link_is_work() || self.chat_strip.peers.iter().any(|p| p.work_trusted))
    }

    pub(in crate::app) fn begin_shutdown_handoff(&mut self, budget: Duration) {
        if self.link.as_ref().is_some_and(|w| w.drain.is_some()) {
            return;
        }
        self.refresh_link_jobs();
        if !self.offers_shutdown_handoff() {
            self.should_quit = true;
            return;
        }
        let queue: VecDeque<_> = project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, project)| &project.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .filter(|p| {
                live_link_pane(p)
                    && AgentKind::from_kind(&p.kind).is_some_and(|agent| agent != AgentKind::Shell)
            })
            .map(|p| p.id)
            .collect();
        let lease = self.requests().and_then(|r| r.drain_lease());
        if let Ok(lease) = lease
            && !queue.is_empty()
        {
            self.link.as_mut().unwrap().drain = Some(Drain {
                queue,
                deadline: Instant::now() + budget,
                _lease: lease,
            });
            self.advance_shutdown_handoff();
        } else {
            self.should_quit = true;
        }
    }

    pub(in crate::app) fn advance_shutdown_handoff(&mut self) {
        let Some(drain) = self.link.as_ref().and_then(|w| w.drain.as_ref()) else {
            return;
        };
        if Instant::now() >= drain.deadline {
            self.should_quit = true;
            return;
        }
        if self
            .link_transfers
            .values()
            .any(|t| matches!(t.purpose, Sending::Move { .. }))
        {
            return;
        }
        while let Some(session) = self
            .link
            .as_mut()
            .unwrap()
            .drain
            .as_mut()
            .unwrap()
            .queue
            .pop_front()
        {
            let Ok((slot, ..)) = self.movable(session) else {
                continue;
            };
            let Ok((checkout, hosts)) = self.move_hosts(slot, session) else {
                continue;
            };
            let Some(host) = link::execution_host(&hosts, None) else {
                continue;
            };
            if self.send_job(session, host.clone(), checkout, None).is_ok() {
                return;
            }
        }
        self.should_quit = !self
            .link_requests
            .values()
            .any(|r| matches!(r.purpose, Purpose::Moved { .. }));
    }

    pub(super) fn handoff_retry(&mut self, job: &JobId, error: &str) {
        let window = self.link.as_mut().unwrap();
        if window
            .retry_handoffs
            .insert(job.clone(), Instant::now() + ANSWER)
            .is_none()
        {
            self.show_alert(
                TITLE,
                format!("Could not reopen inherited chat {job}: {error}. Crit will retry."),
            );
        }
    }

    pub(super) fn prepare_next_handoff(&mut self, requests: &Requests) {
        let window = self.link.as_mut().unwrap();
        if window.preparing.is_some()
            || !window.settling.is_empty()
            || self
                .link_opens
                .values()
                .any(|opening| opening.claim.is_some())
        {
            return;
        }
        let Some(cache) = &mut window.handoffs else {
            return;
        };
        let Ok(jobs) = cache.read(requests) else {
            return;
        };
        let now = Instant::now();
        let Some(job) = jobs
            .iter()
            .find(|job| {
                window
                    .retry_handoffs
                    .get(*job)
                    .is_none_or(|retry| *retry <= now)
            })
            .cloned()
        else {
            return;
        };
        let (requests, moving, tx) = (requests.clone(), job.clone(), self.tx.clone());
        match std::thread::Builder::new()
            .name("crit-inherit".into())
            .spawn(move || {
                let result = requests.claim(&moving).map_err(|e| format!("{e:#}"));
                let _ = tx.send(Event::HandoffPrepared {
                    job: moving,
                    result,
                });
            }) {
            Ok(_) => self.link.as_mut().unwrap().preparing = Some(job),
            Err(error) => self.handoff_retry(&job, &error.to_string()),
        }
    }

    pub(in crate::app) fn handoff_prepared(
        &mut self,
        job: JobId,
        result: Result<Option<HandoffClaim>, String>,
    ) {
        let Some(window) = &mut self.link else { return };
        window.preparing = None;
        if !window.owns_workspace || window.drain.is_some() {
            return;
        }
        let queued = (|| -> Result<()> {
            let Some(claim) = result.map_err(anyhow::Error::msg)? else {
                return Ok(());
            };
            let handoff = &claim.handoff;
            let program = self.start_for_peer(&handoff.program)?;
            let opening = Opening {
                request: handoff.request.clone(),
                device: handoff.device.clone(),
                checkout: handoff.checkout.clone(),
                path: handoff.path.clone(),
                program,
                resume: Some(handoff.resume.clone()),
                claim: Some(claim),
            };
            let token = self.new_request();
            self.queue_open_path(token, opening.path.clone(), None, false)?;
            self.link_opens.insert(token, opening);
            self.link.as_mut().unwrap().retry_handoffs.remove(&job);
            Ok(())
        })();
        if let Err(error) = queued {
            self.handoff_retry(&job, &format!("{error:#}"));
        }
    }

    /// The guarded receiver only acknowledges a chat after this window's atomic workspace save.
    pub(in crate::app) fn settle_handoffs(&mut self, owns_workspace: bool) {
        let Some(window) = &mut self.link else { return };
        window.owns_workspace = owns_workspace;
        if window.settling.is_empty() {
            return;
        }
        let claims = std::mem::take(&mut window.settling);
        let Ok(requests) = self.requests() else {
            self.link.as_mut().unwrap().settling = claims;
            return;
        };
        for claim in claims {
            let job = &claim.handoff.job;
            let session = self
                .local_job_session(job)
                .and_then(|id| self.find_session(id));
            let persisted = owns_workspace
                && self.last_saved.as_ref().is_some_and(|saved| {
                    saved
                        .projects
                        .iter()
                        .flat_map(|p| &p.workspaces)
                        .filter(|w| w.path == claim.handoff.path)
                        .flat_map(|w| &w.sessions)
                        .any(|s| {
                            s.job.as_deref() == Some(job.as_str())
                                && s.resume.as_deref() == Some(claim.handoff.resume.as_str())
                        })
                });
            if persisted {
                if self
                    .link
                    .as_ref()
                    .unwrap()
                    .retry_handoffs
                    .get(job)
                    .is_some_and(|until| *until > Instant::now())
                {
                    self.link.as_mut().unwrap().settling.push(claim);
                    continue;
                }
                if let Err(error) = requests.installed(&claim) {
                    self.handoff_retry(job, &format!("{error:#}"));
                    self.link.as_mut().unwrap().settling.push(claim);
                } else {
                    let _ = requests.answer(
                        &claim.handoff.device,
                        &claim.handoff.request,
                        true,
                        job.as_str(),
                    );
                    self.link.as_mut().unwrap().retry_handoffs.remove(job);
                }
            } else if !owns_workspace || session.is_none() {
                // Fence the just-started process through its supervisor's exit before releasing
                // the claim to another workspace window after a failed disk checkpoint.
                if let Some((slot, workspace, pane)) = session {
                    let child = &mut self.project_mut(slot).workspaces[workspace].sessions[pane];
                    if child.alive.load(Ordering::Acquire) {
                        child.stop_unsaved_handoff();
                        self.link.as_mut().unwrap().settling.push(claim);
                        continue;
                    }
                    let _ = self.close_session(slot, workspace, pane);
                }
                self.handoff_retry(job, "workspace checkpoint unavailable");
            } else {
                self.state_dirty = true;
                self.link.as_mut().unwrap().settling.push(claim);
            }
        }
    }
}
