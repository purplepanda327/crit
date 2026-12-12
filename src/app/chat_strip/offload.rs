//! Inventory and handoff actions for the F2 picker.
use super::*;

pub(crate) struct OffloadDetail {
    pub device: usize,
    pub state: JobState,
    pub work: bool,
    pub available: bool,
}

pub(crate) struct OffloadDevice {
    pub(super) scope: Scope,
    pub label: String,
    pub tone: usize,
    pub reachable: bool,
}

pub(crate) struct OffloadFilter {
    pub devices: Vec<OffloadDevice>,
    pub selected: usize,
    pub total_jobs: usize,
    pub hits: std::cell::RefCell<Vec<(Rect, usize)>>,
    pub sync: Box<ProjectSync>,
}

/// This switch is for the local project behind F2, independent of job and
/// device selection. Inventory refreshes must retain its pending request.
#[derive(Clone)]
pub(crate) struct ProjectSync {
    pub path: Option<PathBuf>,
    pub status: Option<link::auto::Status>,
    pub error: Option<String>,
    pub saving: bool,
    pub hit: Cell<Rect>,
    request: Option<u64>,
    toggle_after_read: bool,
    refresh: Instant,
}

impl ProjectSync {
    fn open(app: &mut App) -> Box<Self> {
        let mut control = Box::new(Self {
            path: app.sync_target().map(Path::to_owned),
            status: None,
            error: None,
            saving: false,
            hit: Cell::default(),
            request: None,
            toggle_after_read: false,
            refresh: Instant::now(),
        });
        let request = app.new_request();
        control.request(&app.jobs, request, None);
        control
    }

    fn request(&mut self, jobs: &SyncSender<Job>, request: u64, enabled: Option<bool>) {
        let Some(path) = &self.path else { return };
        self.refresh = Instant::now() + Duration::from_secs(5);
        if jobs
            .try_send(Job::ProjectSync {
                request,
                path: path.clone(),
                enabled,
            })
            .is_ok()
        {
            self.request = Some(request);
            self.saving = enabled.is_some();
            self.error = None;
        } else {
            self.error = Some("Busy, try again".into());
        }
    }

    pub(super) fn toggle(&mut self, app: &mut App) {
        if self.path.as_deref() != app.sync_target() || self.saving {
            return;
        }
        let enabled = match &self.status {
            Some(status) if status.available || status.enabled => Some(!status.enabled),
            Some(_) => return,
            // F2 and s can arrive together, before the initial read completes.
            None if self.request.is_some() => {
                self.toggle_after_read = true;
                return;
            }
            None => None,
        };
        let request = app.new_request();
        self.request(&app.jobs, request, enabled);
    }
}

impl Modal {
    fn project_sync(&mut self) -> Option<&mut ProjectSync> {
        let Self::ChatMenu(menu) = self else {
            return None;
        };
        let ChatMenuKind::Offload(filter) = &mut menu.kind else {
            return None;
        };
        Some(&mut filter.sync)
    }
}

impl OffloadFilter {
    pub(super) fn hit(&self, column: u16, row: u16) -> Option<usize> {
        self.hits
            .borrow()
            .iter()
            .find_map(|(area, index)| area.contains((column, row).into()).then_some(*index))
    }
}

impl ChatMenuRow {
    fn offload(
        key: ChatId,
        name: Option<&str>,
        device: usize,
        state: JobState,
        work: bool,
        action: std::result::Result<&'static str, &'static str>,
    ) -> Self {
        Self {
            label: name.filter(|s| !s.is_empty()).unwrap_or("Chat").to_owned(),
            offload: Some(OffloadDetail {
                device,
                state,
                work,
                available: action.is_ok(),
            }),
            hint: action.unwrap_or_else(|reason| reason),
            choice: Choice::Offload(key),
        }
    }

    pub(crate) fn unavailable(&self) -> bool {
        self.offload
            .as_ref()
            .is_some_and(|detail| !detail.available)
    }
}

impl App {
    fn sync_target(&self) -> Option<&Path> {
        if self
            .focused_session()
            .is_some_and(|pane| pane.remote_host.is_some())
        {
            return None;
        }
        let path = if self.project.repository.is_some() {
            self.project.main_checkout()?
        } else {
            self.focused().tree.path.as_path()
        };
        (path.parent().is_some() && std::env::var_os("HOME").as_deref() != Some(path.as_os_str()))
            .then_some(path)
    }

    pub(in crate::app) fn refresh_project_sync(&mut self) -> bool {
        let Some(Modal::ChatMenu(menu)) = &self.modal else {
            return false;
        };
        let Some(filter) = menu.offload_filter() else {
            return false;
        };
        if filter.sync.path.as_deref() != self.sync_target() {
            // A pane closed or focus moved while F2 was open.
            let scope = filter.devices[filter.selected].scope.clone();
            let sync = ProjectSync::open(self);
            self.modal = Some(Modal::ChatMenu(self.offload_jobs(&scope, sync)));
            return true;
        }
        if filter.sync.path.is_none()
            || filter.sync.request.is_some()
            || filter
                .sync
                .status
                .as_ref()
                .is_some_and(|s| !s.enabled && s.available)
            || Instant::now() < filter.sync.refresh
        {
            return false;
        }
        let request = self.new_request();
        if let Some(sync) = self.modal.as_mut().and_then(Modal::project_sync) {
            sync.request(&self.jobs, request, None);
            return sync.error.is_some();
        }
        false
    }

    pub(in crate::app) fn project_sync_result(
        &mut self,
        request: u64,
        result: Result<link::auto::Status, String>,
    ) -> bool {
        let target = self.sync_target().map(Path::to_owned);
        let Some(sync) = self.modal.as_mut().and_then(Modal::project_sync) else {
            return false;
        };
        if sync.request != Some(request) || sync.path != target {
            return false;
        }
        sync.request = None;
        sync.saving = false;
        let toggle = std::mem::take(&mut sync.toggle_after_read);
        match result {
            Ok(status) => sync.status = Some(status),
            Err(error) => sync.error = Some(error),
        }
        if toggle
            && let Some(status) = &sync.status
            && (status.available || status.enabled)
        {
            let enabled = !status.enabled;
            let next = self.new_request();
            if let Some(sync) = self.modal.as_mut().and_then(Modal::project_sync) {
                sync.request(&self.jobs, next, Some(enabled));
            }
        }
        true
    }

    pub(in crate::app) fn open_offload_jobs(&mut self) {
        self.refresh_link_jobs();
        let sync = ProjectSync::open(self);
        self.modal = Some(Modal::ChatMenu(self.offload_jobs(&Scope::All, sync)));
    }

    pub(super) fn offload_jobs(&self, requested: &Scope, sync: Box<ProjectSync>) -> ChatMenu {
        let mut devices = vec![
            OffloadDevice {
                scope: Scope::All,
                label: "All devices".into(),
                tone: 0,
                reachable: true,
            },
            OffloadDevice {
                scope: Scope::Local,
                label: link::local_host_name().into(),
                tone: 0,
                reachable: true,
            },
        ];
        let mut identities: Vec<_> = self.chat_strip.peers.iter().map(|p| &p.id).collect();
        identities.sort_unstable();
        let mut peer_indices = HashMap::new();
        for peer in &self.chat_strip.peers {
            peer_indices.insert(&peer.id, devices.len());
            devices.push(OffloadDevice {
                scope: Scope::Peer(peer.id.clone()),
                label: peer.label.clone(),
                reachable: peer.reachable,
                tone: 1 + identities.binary_search(&&peer.id).unwrap(),
            });
        }
        let filter = devices
            .iter()
            .position(|d| &d.scope == requested)
            .unwrap_or(0);
        let mut rows = Vec::new();
        let local_panes: HashMap<_, _> = project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, project)| &project.workspaces)
            .flat_map(|workspace| &workspace.sessions)
            .filter_map(|pane| Some((self.link_ids.get(&pane.id)?.id.as_ref()?, pane)))
            .collect();
        if filter <= 1 {
            for job in self.local_link_jobs() {
                let action = if job.state == JobState::Stopped {
                    Err("Reopen this chat on its host")
                } else {
                    self.local_offload_session(local_panes.get(&job.id).copied(), job.work)
                        .map(|_| "Send to…")
                };
                rows.push(ChatMenuRow::offload(
                    ChatId {
                        device: None,
                        job: job.id.clone(),
                    },
                    job.description.as_deref(),
                    1,
                    job.state,
                    job.work,
                    action,
                ));
            }
        }
        for row in &self.remote_jobs {
            let Some(&device) = peer_indices.get(&row.device) else {
                continue;
            };
            if filter != 0 && filter != device {
                continue;
            }
            let Ok(job) = row.id.parse::<JobId>() else {
                continue;
            };
            let action = self
                .check_viewer_access(&row.device, Some(row))
                .map(|_| "Offload here")
                .map_err(|reason| reason.label());
            rows.push(ChatMenuRow::offload(
                ChatId {
                    device: Some(row.device.clone()),
                    job,
                },
                row.description.as_deref(),
                device,
                row.state,
                row.work,
                action,
            ));
        }
        // Keep each device together. An inventory refresh or rename can reorder rows,
        // so selection and transfers use the job's identity.
        rows.sort_by(|a, b| {
            let order = |row: &ChatMenuRow| {
                let detail = row.offload.as_ref().unwrap();
                (detail.device, detail.state == JobState::Stopped)
            };
            order(a).cmp(&order(b)).then_with(|| a.label.cmp(&b.label))
        });
        let focus = self.focused_session().and_then(|pane| {
            let (device, job) = match &pane.remote_host {
                Some(host) => (Some(host.device.clone()), host.job.clone()),
                None => (None, self.link_ids.get(&pane.id)?.id.clone()?),
            };
            Some(Choice::Offload(ChatId { device, job }))
        });
        let selected = rows
            .iter()
            .position(|row| Some(&row.choice) == focus.as_ref())
            .or_else(|| rows.iter().position(|row| !row.unavailable()))
            .unwrap_or(0);
        let filter = OffloadFilter {
            devices,
            selected: filter,
            total_jobs: self.local_link_jobs().len() + self.remote_jobs.len(),
            hits: Default::default(),
            sync,
        };
        ChatMenu::new(
            ChatMenuKind::Offload(filter),
            "Offload jobs",
            rows,
            selected,
        )
    }

    fn local_offload_session(
        &self,
        pane: Option<&Session>,
        work: bool,
    ) -> std::result::Result<u64, &'static str> {
        let pane = pane.ok_or("Open in another Crit window")?;
        if !live_link_pane(pane) {
            return Err("Session closed");
        }
        if !AgentKind::from_kind(&pane.kind).is_some_and(AgentKind::can_move_chat) {
            return Err(if pane.kind == "opencode" {
                crate::chat_transfer::OPENCODE_MOVE_UNSUPPORTED
            } else {
                "View only"
            });
        }
        if self.chat_strip.peers.is_empty() {
            return Err("Pair a device");
        }
        if !self
            .chat_strip
            .peers
            .iter()
            .any(|p| p.reachable && p.allows_job(self.link_is_work(), work))
        {
            return Err("No eligible device online");
        }
        Ok(pane.id)
    }

    pub(super) fn select_offload(&mut self, key: &ChatId) -> Result<()> {
        if let Some(device) = &key.device {
            let row = self
                .viewer_job(device, &key.job)
                .map_err(|reason| anyhow::anyhow!("{}", reason.label()))?;
            self.modal = Some(Modal::Confirm(Confirm::Fetch {
                device: device.clone(),
                job: key.job.clone(),
                owner: row.owner.clone(),
                description: row.description.clone().unwrap_or_else(|| "Chat".into()),
                pointer: Default::default(),
            }));
        } else {
            let job = self
                .local_link_jobs()
                .iter()
                .find(|j| j.id == key.job && j.state != JobState::Stopped)
                .context("This chat is no longer active.")?;
            let pane = self
                .local_job_session(&key.job)
                .and_then(|id| self.find_session(id))
                .map(|(slot, workspace, index)| {
                    &self.project_at(slot).workspaces[workspace].sessions[index]
                });
            let session = self
                .local_offload_session(pane, job.work)
                .map_err(anyhow::Error::msg)?;
            self.begin_move(session)?;
        }
        Ok(())
    }

    pub(super) fn filtered_offload(&self, menu: &ChatMenu, index: usize) -> ChatMenu {
        let filter = menu.offload_filter().unwrap();
        let mut next = self.offload_jobs(&filter.devices[index].scope, filter.sync.clone());
        if let Some(old) = menu.rows.get(menu.selected)
            && let Some(at) = next.rows.iter().position(|row| row.choice == old.choice)
        {
            next.selected = at;
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offload_sync_preserves_the_local_target_and_ignores_stale_results() {
        use ratatui::{Terminal, backend::TestBackend};
        let (mut app, jobs, _events) = crate::app::tests::interaction_app();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fairy");
        app.project = Project::terminal_folder(path.clone());
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let next = |expected| {
            let Job::ProjectSync {
                request,
                path: root,
                enabled,
            } = jobs.try_recv().unwrap()
            else {
                panic!("expected a sync request")
            };
            assert_eq!(path, root);
            assert_eq!(enabled, expected);
            request
        };
        let complete = |request, enabled| Event::ProjectSync {
            request,
            result: Ok(link::auto::Status {
                enabled,
                available: true,
                detail: "Paused · both changed".into(),
            }),
        };
        app.open_offload_jobs();
        let read = next(None);
        // F2 + s can arrive before the worker replies. Changing filters and
        // rebuilding the inventory must not lose or redirect the user's choice.
        app.modal_key(key(KeyCode::Char('s'))).unwrap();
        app.modal_key(key(KeyCode::Right)).unwrap();
        app.refresh_chat_menu(false);
        assert!(jobs.try_recv().is_err());
        assert!(app.handle(complete(read, false)).unwrap());
        let enable = next(Some(true));
        app.modal_key(key(KeyCode::Char('s'))).unwrap();
        assert!(jobs.try_recv().is_err());
        assert!(app.handle(complete(enable, true)).unwrap());
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| {
            ui::draw_window(f, &mut app, false);
        })
        .unwrap();
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!()
        };
        let sync = &menu.offload_filter().unwrap().sync;
        let row = sync.hit.get();
        let line: String = (row.x..row.right())
            .map(|x| term.backend().buffer()[(x, row.y)].symbol())
            .collect();
        assert!(
            line.contains("s Auto-sync On") && line.contains("fairy") && line.contains("Paused"),
            "{line}"
        );
        app.chat_menu_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 3,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        })
        .unwrap();
        let disable = next(Some(false));
        app.modal_key(key(KeyCode::Esc)).unwrap();
        app.open_offload_jobs();
        let read = next(None);
        assert!(!app.handle(complete(disable, false)).unwrap());
        app.handle(Event::ProjectSync {
            request: read,
            result: Err("Cannot read setting".into()),
        })
        .unwrap();
        assert!(app.alert.is_none());
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!()
        };
        assert_eq!(
            menu.offload_filter().unwrap().sync.error.as_deref(),
            Some("Cannot read setting")
        );
    }

    #[test]
    fn offload_sync_targets_main_checkout_and_rejects_a_changed_project() {
        let (mut app, jobs, _events) = crate::app::tests::interaction_app();
        let main = app.project.workspaces[0].tree.clone();
        app.project.trees = vec![main.clone()];
        app.project.active = 1;
        app.open_offload_jobs();
        let Job::ProjectSync { request, path, .. } = jobs.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(path, main.path);
        let toggle = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
        app.modal_key(toggle).unwrap();
        app.project = Project::terminal_folder(PathBuf::from("/"));
        assert!(!app.project_sync_result(
            request,
            Ok(link::auto::Status {
                enabled: false,
                available: true,
                detail: String::new(),
            })
        ));
        app.refresh_project_sync();
        app.modal_key(toggle).unwrap();
        assert!(jobs.try_recv().is_err());
    }

    #[test]
    fn offload_device_filters_keep_reported_states_and_fit_a_short_terminal() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = crate::app::strip_test_app();
        let peer = |id: char, label: &str, work, reachable, jobs: &[(&str, JobState)]| PeerView {
            device: id.to_string().repeat(32).parse().unwrap(),
            label: label.into(),
            work,
            work_trusted: false,
            reachable,
            jobs: jobs
                .iter()
                .enumerate()
                .map(|(i, (name, state))| link::Published {
                    id: format!("{i:032x}").parse().unwrap(),
                    state: *state,
                    work,
                    description: Some(name.to_string()),
                })
                .collect(),
        };
        app.set_link_peers(vec![
            peer(
                '1',
                "MacBook",
                false,
                true,
                &[
                    ("Fix terminal wrapping", JobState::Running),
                    ("Review the release notes", JobState::Idle),
                ],
            ),
            peer(
                '2',
                "Workbox",
                true,
                true,
                &[
                    ("Firmware regression", JobState::Waiting),
                    ("Toolchain upgrade", JobState::Stopped),
                ],
            ),
            peer(
                '3',
                "Studio",
                false,
                false,
                &[("Search index rebuild", JobState::Running)],
            ),
        ]);
        app.open_offload_jobs();
        for (width, height, light) in [
            (120, 30, false),
            (80, 24, false),
            (46, 18, false),
            (30, 10, false),
            (80, 24, true),
        ] {
            app.window_colors = Some(crate::kitty::WindowColors {
                foreground: if light { [44, 41, 51] } else { [231, 225, 234] },
                background: if light { [249, 247, 250] } else { [29, 26, 33] },
            });
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|f| {
                ui::draw_window(f, &mut app, false);
            })
            .unwrap();
            let Some(Modal::ChatMenu(m)) = &app.modal else {
                panic!("offload picker closed")
            };
            assert!(m.bounds.get().right() <= width && m.bounds.get().bottom() <= height);
            assert!(m.list.get().height > 0);
            assert_eq!(m.rows.len(), 5);
            let buffer = term.backend().buffer();
            let symbol = |mark: &str| buffer.content.iter().find(|c| c.symbol() == mark);
            assert!(symbol("▎").is_some() && symbol("●").is_some());
            if width >= 80 {
                for mark in ["◆", "○", "–", "×"] {
                    assert!(symbol(mark).is_some(), "missing {mark} at {width}×{height}");
                }
                if !crossterm::style::Colored::ansi_color_disabled_memoized() {
                    assert_ne!(symbol("●").unwrap().fg, symbol("◆").unwrap().fg);
                    assert_ne!(symbol("◆").unwrap().fg, symbol("○").unwrap().fg);
                }
            }
        }
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!("missing offload picker")
        };
        let filter = menu.offload_filter().unwrap();
        let (tab, _) = filter
            .hits
            .borrow()
            .iter()
            .copied()
            .find(|(_, index)| filter.devices[*index].label == "Workbox")
            .expect("Workbox tab visible at 80 columns");
        assert!(
            app.chat_menu_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tab.x + 1,
                row: tab.y,
                modifiers: KeyModifiers::NONE,
            })
            .unwrap()
        );
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!("click closed the picker")
        };
        assert_eq!(
            menu.rows
                .iter()
                .map(|r| r.label.as_str())
                .collect::<Vec<_>>(),
            ["Firmware regression", "Toolchain upgrade"]
        );
        assert!(!app.chat_strip.is_filtered());
        app.open_offload_jobs();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.modal_key(key(KeyCode::Right)).unwrap();
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!()
        };
        assert!(menu.rows.is_empty());
        app.modal_key(key(KeyCode::Right)).unwrap();
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!()
        };
        assert_eq!(menu.rows.len(), 2);
        assert!(!app.chat_strip.is_filtered());
        app.modal_key(key(KeyCode::Right)).unwrap();
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!()
        };
        assert!(menu.rows.iter().all(ChatMenuRow::unavailable));
        assert!(
            menu.rows
                .iter()
                .any(|row| row.offload.as_ref().unwrap().state == JobState::Stopped)
        );
    }

    #[test]
    fn offload_keeps_its_selected_job_across_refresh_and_rechecks_trust_on_confirm() {
        let mut app = crate::app::strip_test_app();
        let device: DeviceId = "1".repeat(32).parse().unwrap();
        let job: JobId = "2".repeat(32).parse().unwrap();
        let peer = |trusted, label: &str| PeerView {
            device: device.clone(),
            label: label.into(),
            work: true,
            work_trusted: trusted,
            reachable: true,
            jobs: vec![link::Published {
                id: job.clone(),
                state: JobState::Idle,
                work: true,
                description: Some("Long conversation about the client’s export format".into()),
            }],
        };
        app.set_link_peers(vec![peer(true, "Workbox")]);
        app.open_offload_jobs();
        app.set_link_peers(vec![peer(true, "Office")]);
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            panic!("missing picker");
        };
        let row = &menu.rows[menu.selected];
        let detail = row.offload.as_ref().unwrap();
        assert!(detail.work);
        assert_eq!(
            menu.offload_filter().unwrap().devices[detail.device].label,
            "Office"
        );
        app.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert!(
            matches!(&app.modal, Some(Modal::Confirm(Confirm::Fetch { device: d, job: j, .. })) if d == &device && j == &job)
        );
        app.set_link_peers(vec![peer(false, "Office")]);
        let error = app
            .modal_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .unwrap_err();
        assert!(error.to_string().contains("Status only"), "{error}");
        assert!(app.link_requests.is_empty());
    }
}
