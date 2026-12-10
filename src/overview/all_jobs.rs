use super::*;
use crate::app::PairedDevice;
use ratatui::{
    text::Line,
    widgets::{Paragraph, Wrap},
};

#[derive(Clone)]
enum Key {
    Local(link::JobId),
    Remote(remote::JobKey),
    Device(link::DeviceId),
}

#[derive(Clone)]
pub(super) struct Selection(Option<Key>);

impl Selection {
    pub(super) fn first(app: &App) -> Self {
        Self(
            inventory(
                app.local_link_jobs(),
                &app.remote_jobs,
                &app.chat_strip.peers,
            )
            .next()
            .map(Row::key),
        )
    }

    pub(super) fn for_job(device: Option<&link::DeviceId>, id: &link::JobId) -> Self {
        Self(Some(match device {
            Some(device) => Key::Remote(remote::JobKey::new(device.clone(), id.to_string())),
            None => Key::Local(id.clone()),
        }))
    }
}

#[derive(Clone, Copy)]
enum Row<'a> {
    Local(&'a link::Published),
    Remote(&'a RemoteJob),
    EmptyDevice(&'a PairedDevice),
}

impl<'a> Row<'a> {
    fn key(self) -> Key {
        match self {
            Self::Local(job) => Key::Local(job.id.clone()),
            Self::Remote(job) => Key::Remote(job.key()),
            Self::EmptyDevice(device) => Key::Device(device.id.clone()),
        }
    }

    fn matches(self, key: &Key) -> bool {
        match (self, key) {
            (Self::Local(job), Key::Local(id)) => job.id == *id,
            (Self::Remote(job), Key::Remote(key)) => key.matches(job),
            (Self::EmptyDevice(peer), Key::Device(id)) => peer.id == *id,
            _ => false,
        }
    }

    fn host(self) -> &'a str {
        match self {
            Self::Local(_) => link::local_host_name(),
            Self::Remote(job) => &job.owner,
            Self::EmptyDevice(device) => &device.label,
        }
    }

    fn metadata(self) -> (&'static str, bool, Option<&'a str>) {
        match self {
            Self::Local(job) => (job.state.as_str(), job.work, job.description.as_deref()),
            Self::Remote(job) => (job.state.as_str(), job.work, job.description.as_deref()),
            Self::EmptyDevice(device) => (
                if device.reachable {
                    "no jobs"
                } else {
                    "offline"
                },
                device.work,
                None,
            ),
        }
    }

    fn access(self, app: &App) -> Access {
        match self {
            Self::Local(job) => match app.local_job_session(&job.id) {
                Some(session) => Access::Focus(app.offload_target(session, job.work)),
                None => Access::OtherWindow,
            },
            Self::Remote(job) => remote_access(job, app.allows_remote_job(&job.device, job.work)),
            Self::EmptyDevice(device) if !device.allows_job(app.link_is_work(), device.work) => {
                Access::StatusOnly
            }
            Self::EmptyDevice(_) => Access::NoJobs,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Focus(Option<Target>),
    OtherWindow,
    OpenRemote,
    StatusOnly,
    Disconnected,
    Stopped,
    NoJobs,
}

impl Access {
    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::Focus(Some(_)) => {
                "Enter focuses this chat. Offload lets you choose its next host."
            }
            Self::Focus(None) => "Enter focuses this job's pane.",
            Self::OtherWindow => "Switch to the Crit window that owns this job to open it.",
            Self::OpenRemote => "Enter opens its terminal here; m moves the job here.",
            Self::StatusOnly => "Status only. Chat and terminal stay on the execution host.",
            Self::Disconnected => "Reconnect to the execution host to open this job.",
            Self::Stopped => "Reopen the job on its execution host first.",
            Self::NoJobs => "No agent jobs have been reported by this device.",
        }
    }
}

pub(super) fn remote_access(job: &RemoteJob, allowed: bool) -> Access {
    if !allowed {
        Access::StatusOnly
    } else if !job.reachable {
        Access::Disconnected
    } else if job.state == link::JobState::Stopped {
        Access::Stopped
    } else {
        Access::OpenRemote
    }
}

fn inventory<'a>(
    local: &'a [link::Published],
    remote: &'a [RemoteJob],
    devices: &'a [PairedDevice],
) -> impl Iterator<Item = Row<'a>> {
    local
        .iter()
        .map(Row::Local)
        .chain(remote.iter().map(Row::Remote))
        .chain(devices.iter().filter(|p| !p.has_jobs).map(Row::EmptyDevice))
}

pub(super) struct Rows<'a> {
    local: &'a [link::Published],
    remote: &'a [RemoteJob],
    devices: &'a [PairedDevice],
    index: Option<usize>,
}

impl<'a> Rows<'a> {
    pub(super) fn new(app: &'a App, selection: &Selection) -> Self {
        Self::from_inventory(
            app.local_link_jobs(),
            &app.remote_jobs,
            &app.chat_strip.peers,
            selection,
        )
    }

    fn from_inventory(
        local: &'a [link::Published],
        remote: &'a [RemoteJob],
        devices: &'a [PairedDevice],
        selection: &Selection,
    ) -> Self {
        Self {
            local,
            remote,
            devices,
            index: selection
                .0
                .as_ref()
                .and_then(|key| inventory(local, remote, devices).position(|row| row.matches(key))),
        }
    }

    fn count(&self) -> usize {
        self.local.len() + self.remote.len() + self.devices.iter().filter(|p| !p.has_jobs).count()
    }

    fn selected(&self) -> Option<Row<'a>> {
        self.index
            .and_then(|i| inventory(self.local, self.remote, self.devices).nth(i))
    }

    fn start(&self, area: Rect) -> usize {
        list_start(self.index.unwrap_or(0), self.count(), area.height)
    }

    fn layout(&self, app: &App, overview: &Overview, bounds: Rect) -> Layout {
        Layout::linked(
            bounds,
            overview.preview,
            app.overview_sidebar,
            self.count().max(1),
        )
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        app: &App,
        overview: &Overview,
        bounds: Rect,
        theme: Theme,
    ) {
        let layout = self.layout(app, overview, bounds);
        write(frame, layout.header, "▎", theme.accent);
        let header = Rect::new(
            layout.header.x + 2,
            layout.header.y,
            layout.header.width - 2,
            1,
        );
        preview::middle(
            frame,
            header,
            &format!("All jobs · Crit UI on {}", link::local_host_name()),
            theme.primary.bold(),
        );
        rule(frame, layout.separator, theme.rule);
        overview.draw_tabs(frame, app, layout.separator, theme);
        let area = layout.linked_rows;
        if self.count() == 0 {
            write(frame, area, "No agent jobs.", theme.muted);
            if !layout.preview.is_empty() {
                frame.render_widget(
                    Paragraph::new(
                        "Jobs on this host and directly paired devices appear here. Local shows all sessions.",
                    )
                    .style(theme.muted)
                    .wrap(Wrap { trim: true }),
                    layout.preview,
                );
            }
        }
        for ((index, job), y) in inventory(self.local, self.remote, self.devices)
            .enumerate()
            .skip(self.start(area))
            .zip(area.y..area.bottom())
        {
            let selected = self.index == Some(index);
            let row = Rect::new(area.x, y, area.width, 1);
            draw_row(frame, row, job, selected, theme);
        }
        let selected = self.selected().map(|job| (job, job.access(app)));
        if let Some((job, access)) = selected
            && !layout.preview.is_empty()
        {
            details(frame, layout.preview, job, access, theme);
        }
        shortcuts(
            &layout,
            selected.map(|(_, access)| access),
            |area, key, label| draw_shortcut(frame, area, key, label, theme),
        );
    }
}

pub(super) fn draw_empty_device(
    frame: &mut Frame,
    app: &App,
    layout: &Layout,
    device: &PairedDevice,
    theme: Theme,
) {
    let row = Row::EmptyDevice(device);
    if !layout.linked_rows.is_empty() {
        draw_row(
            frame,
            Rect {
                height: 1,
                ..layout.linked_rows
            },
            row,
            false,
            theme,
        );
    }
    if !layout.preview.is_empty() {
        details(frame, layout.preview, row, row.access(app), theme);
    }
}

fn draw_row(frame: &mut Frame, row: Rect, job: Row<'_>, selected: bool, theme: Theme) {
    let (state, work, description) = job.metadata();
    let stale = matches!(job, Row::Remote(job) if !job.reachable);
    let style = if selected {
        theme.primary.bold()
    } else if stale || matches!(job, Row::EmptyDevice(device) if !device.reachable) {
        theme.muted
    } else {
        theme.primary
    };
    if selected {
        write(frame, Rect { width: 1, ..row }, "▎", theme.accent);
    }
    let class = if work { "work" } else { "personal" };
    let marker = if stale { " (stale)" } else { "" };
    let room = row.width.saturating_sub(2);
    let full_status = format!(" · {class} · {state}{marker}");
    let status = if usize::from(room) >= full_status.width() + 6 {
        full_status
    } else {
        let class = if work { "W" } else { "P" };
        if stale {
            format!(" {class} stale")
        } else {
            format!(" {class} {state}")
        }
    };
    let status_width = room.min(status.width() as u16);
    let available = room.saturating_sub(status_width);
    let description = description.filter(|text| !text.is_empty());
    // In a tiny pane the details already name the host. Give the row's only label
    // to the chat. Elsewhere, keep a short hostname and share space with the chat.
    let (label, description) = match description {
        Some(name) if available <= 11 => (name, None),
        _ => (job.host(), description),
    };
    let label_budget = description.map_or(available, |name| {
        let both = available.saturating_sub(3);
        (both / 2)
            .max(8)
            .max(both.saturating_sub(name.width() as u16))
    });
    let label_width = label_budget.min(label.width() as u16);
    let mut x = row.x + 2;
    preview::middle(frame, Rect::new(x, row.y, label_width, 1), label, style);
    x += label_width;
    write(frame, Rect::new(x, row.y, status_width, 1), &status, style);
    x += status_width;
    if row.right().saturating_sub(x) > 3
        && let Some(description) = description
    {
        write(frame, Rect::new(x, row.y, 3, 1), " · ", style);
        preview::middle(
            frame,
            Rect::new(x + 3, row.y, row.right() - x - 3, 1),
            description,
            style,
        );
    }
}

fn details(frame: &mut Frame, area: Rect, job: Row<'_>, access: Access, theme: Theme) {
    let (state, work, description) = job.metadata();
    let stale = matches!(job, Row::Remote(job) if !job.reachable);
    let id = match job {
        Row::Local(job) => Some(job.id.as_str()),
        Row::Remote(job) => Some(job.id.as_str()),
        Row::EmptyDevice(_) => None,
    };
    let class = if work { "Work" } else { "Personal" };
    let mut lines = Vec::with_capacity(5);
    let heading = if id.is_some() {
        "Execution host"
    } else {
        "Paired device"
    };
    lines.push(Line::styled(
        format!("{heading}: {}", job.host()),
        theme.accent.bold(),
    ));
    lines.push(Line::from(format!(
        "{class} · {state}{}",
        if stale { " (last known; stale)" } else { "" }
    )));
    lines.push(Line::styled(access.hint(), theme.muted));
    if let Some(description) = description.filter(|text| !text.is_empty()) {
        lines.push(Line::from(description));
    }
    if let Some(id) = id {
        lines.push(Line::from(format!("Crit ID: {id}")));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.primary)
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn shortcuts(layout: &Layout, access: Option<Access>, mut visit: impl FnMut(Rect, &str, &str)) {
    let area = layout.footer;
    let mut x = area.x;
    let enter = if matches!(access, Some(Access::Focus(_))) {
        "focus"
    } else {
        "open"
    };
    let offload = match access {
        Some(Access::Focus(Some(_))) => "Offload…",
        Some(Access::OpenRemote) => "Offload here",
        _ => "",
    };
    for (key, label) in [
        ("m", offload),
        ("a", "back"),
        ("Enter", enter),
        ("↗", "other Crit window"),
        ("↑↓", "browse"),
        ("p", "details"),
        ("v", "layout"),
        ("?", "keys"),
        ("Esc", "close"),
    ] {
        if label.is_empty()
            || (key == "Enter" && !matches!(access, Some(Access::Focus(_) | Access::OpenRemote)))
            || (key == "↗" && access != Some(Access::OtherWindow))
            || (key == "v" && !layout.can_split)
        {
            continue;
        }
        let width = (key.width() + 1 + label.width()) as u16;
        if width <= area.right().saturating_sub(x) {
            visit(Rect::new(x, area.y, width, 1), key, label);
            x = x.saturating_add(width + 2);
        }
    }
}

impl Overview {
    fn select_all_job(&mut self, rows: &Rows<'_>, index: usize) {
        if rows.index != Some(index)
            && let Some(job) = inventory(rows.local, rows.remote, rows.devices).nth(index)
        {
            self.all_jobs = Some(Selection(Some(job.key())));
        }
    }

    fn move_all_job(&mut self, rows: &Rows<'_>, delta: isize) {
        if rows.count() != 0 {
            let index = rows.index.map_or(0, |i| i.saturating_add_signed(delta));
            self.select_all_job(rows, index.min(rows.count() - 1));
        }
    }

    pub(super) fn all_jobs_key(&mut self, app: &App, rows: &Rows<'_>, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Action::Dismiss,
            KeyCode::Char('?') => self.help = Some(0),
            KeyCode::Char('p') => self.preview = !self.preview,
            KeyCode::Char('v')
                if key.kind == KeyEventKind::Press
                    && rows.layout(app, self, self.bounds.get()).can_split =>
            {
                return Action::ToggleSidebar;
            }
            KeyCode::Char('[' | ']') if !app.chat_strip.peers.is_empty() => {
                self.cycle_view(app, key.code == KeyCode::Char('['));
            }
            KeyCode::Enter | KeyCode::Char('m') if key.kind == KeyEventKind::Press => {
                if let Some(job) = rows.selected() {
                    return match (job, job.access(app), key.code) {
                        (Row::Local(job), Access::Focus(_), KeyCode::Enter) => {
                            Action::OpenJob(job.id.clone())
                        }
                        (Row::Local(_), Access::Focus(Some(target)), KeyCode::Char('m')) => {
                            Action::Move(target)
                        }
                        (Row::Remote(job), Access::OpenRemote, KeyCode::Enter) => job.view(),
                        (Row::Remote(job), Access::OpenRemote, _) => job.fetch(),
                        _ => Action::None,
                    };
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_all_job(rows, -1),
            KeyCode::Down | KeyCode::Char('j') => self.move_all_job(rows, 1),
            KeyCode::Home => self.select_all_job(rows, 0),
            KeyCode::End if rows.count() != 0 => self.select_all_job(rows, rows.count() - 1),
            _ => {}
        }
        Action::None
    }

    pub(super) fn all_jobs_mouse(
        &mut self,
        app: &App,
        rows: &Rows<'_>,
        point: Position,
        event: MouseEvent,
    ) -> Action {
        let layout = rows.layout(app, self, self.bounds.get());
        if self.click_view(app, &layout, point, event) {
            return Action::None;
        }
        if layout.footer.contains(point) && event.kind == MouseEventKind::Down(MouseButton::Left) {
            let mut key = None;
            shortcuts(
                &layout,
                rows.selected().map(|job| job.access(app)),
                |hit, label, _| {
                    if hit.contains(point) {
                        key = shortcut_key(label);
                    }
                },
            );
            return key.map_or(Action::None, |code| {
                self.key(app, KeyEvent::new(code, KeyModifiers::NONE))
            });
        }
        let area = layout.linked_rows;
        if area.contains(point) {
            match event.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.select_all_job(rows, rows.start(area) + usize::from(point.y - area.y));
                }
                MouseEventKind::ScrollUp => self.move_all_job(rows, -1),
                MouseEventKind::ScrollDown => self.move_all_job(rows, 1),
                _ => {}
            }
        }
        Action::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_distinguishes_devices_even_when_job_ids_match() {
        let id: link::JobId = "1".repeat(32).parse().unwrap();
        let local = [link::Published {
            id: id.clone(),
            state: link::JobState::Running,
            work: false,
            description: None,
        }];
        let work = RemoteJob {
            device: "2".repeat(32).parse().unwrap(),
            id: id.to_string(),
            owner: "Workbox".into(),
            reachable: true,
            state: link::JobState::Running,
            work: true,
            description: None,
        };
        let personal = RemoteJob {
            device: "3".repeat(32).parse().unwrap(),
            owner: "Linux".into(),
            work: false,
            ..work.clone()
        };
        let selection = Selection::for_job(Some(&personal.device), &id);
        let remote = [work.clone(), personal.clone()];
        let rows = Rows::from_inventory(&local, &remote, &[], &selection);
        let Some(Row::Remote(job)) = rows.selected() else {
            panic!("expected the selected peer's job");
        };
        assert_eq!(
            job.view(),
            Action::View(personal.device.clone(), id.to_string())
        );
        assert_eq!(remote_access(job, true), Access::OpenRemote);
        assert_eq!(remote_access(job, false), Access::StatusOnly);
        let remote = [personal, work];
        let reordered = Rows::from_inventory(&local, &remote, &[], &selection);
        assert_eq!(reordered.index, Some(1));
        let departed = Rows::from_inventory(&local, &remote[1..], &[], &selection);
        assert!(
            departed.selected().is_none(),
            "must not select another host's job on departure"
        );
    }
}
