use super::*;
use ratatui::{
    text::Line,
    widgets::{Paragraph, Wrap},
};

#[derive(Clone)]
enum Key {
    Local(link::JobId),
    Remote(remote::JobKey),
}

#[derive(Clone)]
pub(super) struct Selection(Option<Key>);

impl Selection {
    pub(super) fn first(app: &App) -> Self {
        Self(
            jobs(app.local_link_jobs(), &app.remote_jobs)
                .next()
                .map(Job::key),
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
enum Job<'a> {
    Local(&'a link::Published),
    Remote(&'a RemoteJob),
}

impl<'a> Job<'a> {
    fn key(self) -> Key {
        match self {
            Self::Local(job) => Key::Local(job.id.clone()),
            Self::Remote(job) => Key::Remote(job.key()),
        }
    }

    fn matches(self, key: &Key) -> bool {
        match (self, key) {
            (Self::Local(job), Key::Local(id)) => job.id == *id,
            (Self::Remote(job), Key::Remote(key)) => key.matches(job),
            _ => false,
        }
    }

    fn host(self) -> &'a str {
        match self {
            Self::Local(_) => link::local_host_name(),
            Self::Remote(job) => &job.owner,
        }
    }

    fn metadata(self) -> (link::JobState, bool, Option<&'a str>) {
        match self {
            Self::Local(job) => (job.state, job.work, job.description.as_deref()),
            Self::Remote(job) => (job.state, job.work, job.description.as_deref()),
        }
    }

    fn access(self, app: &App) -> Access {
        match self {
            Self::Local(job) if app.local_job_session(&job.id).is_some() => Access::Focus,
            Self::Local(_) => Access::OtherWindow,
            Self::Remote(job) => remote_access(job, app.link_is_work()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Focus,
    OtherWindow,
    OpenRemote,
    StatusOnly,
    Disconnected,
    Stopped,
}

fn remote_access(job: &RemoteJob, work_profile: bool) -> Access {
    if job.work || work_profile {
        Access::StatusOnly
    } else if !job.reachable {
        Access::Disconnected
    } else if job.state == link::JobState::Stopped {
        Access::Stopped
    } else {
        Access::OpenRemote
    }
}

fn jobs<'a>(
    local: &'a [link::Published],
    remote: &'a [RemoteJob],
) -> impl Iterator<Item = Job<'a>> {
    local
        .iter()
        .map(Job::Local)
        .chain(remote.iter().map(Job::Remote))
}

pub(super) struct Rows<'a> {
    local: &'a [link::Published],
    remote: &'a [RemoteJob],
    index: Option<usize>,
}

impl<'a> Rows<'a> {
    pub(super) fn new(app: &'a App, selection: &Selection) -> Self {
        Self::from_jobs(app.local_link_jobs(), &app.remote_jobs, selection)
    }

    fn from_jobs(
        local: &'a [link::Published],
        remote: &'a [RemoteJob],
        selection: &Selection,
    ) -> Self {
        Self {
            local,
            remote,
            index: selection
                .0
                .as_ref()
                .and_then(|key| jobs(local, remote).position(|job| job.matches(key))),
        }
    }

    fn count(&self) -> usize {
        self.local.len() + self.remote.len()
    }

    fn selected(&self) -> Option<Job<'a>> {
        self.index
            .and_then(|i| jobs(self.local, self.remote).nth(i))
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
            &format!("Crit UI on {}", link::local_host_name()),
            theme.primary.bold(),
        );
        rule(frame, layout.separator, theme.rule);
        remote::draw_tabs(
            frame,
            self.remote,
            layout.separator,
            remote::Tab::All,
            theme,
        );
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
        for ((index, job), y) in jobs(self.local, self.remote)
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

fn draw_row(frame: &mut Frame, row: Rect, job: Job<'_>, selected: bool, theme: Theme) {
    let (state, work, description) = job.metadata();
    let stale = matches!(job, Job::Remote(job) if !job.reachable);
    let style = if selected {
        theme.primary.bold()
    } else if stale {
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
    // Six separator cells and up to seven state cells in the full label.
    let status = if usize::from(room) >= class.len() + 13 + marker.len() {
        format!(" · {class} · {state}{marker}")
    } else {
        let class = if work { "W" } else { "P" };
        if stale {
            format!(" {class} stale")
        } else {
            format!(" {class} {state}")
        }
    };
    let status_width = status.width() as u16;
    let host = job.host();
    let host_width = (room - status_width).min(host.width() as u16);
    let mut x = row.x + 2;
    preview::middle(frame, Rect::new(x, row.y, host_width, 1), host, style);
    x += host_width;
    write(frame, Rect::new(x, row.y, status_width, 1), &status, style);
    x += status_width;
    if row.right() - x > 3
        && let Some(description) = description.filter(|text| !text.is_empty())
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

fn details(frame: &mut Frame, area: Rect, job: Job<'_>, access: Access, theme: Theme) {
    let (state, work, description) = job.metadata();
    let stale = matches!(job, Job::Remote(job) if !job.reachable);
    let id = match job {
        Job::Local(job) => format!("Crit ID: {}", job.id),
        Job::Remote(job) => format!("Crit ID: {}", job.id),
    };
    let action = match access {
        Access::Focus => "Enter focuses this job's pane.",
        Access::OtherWindow => "Switch to the Crit window that owns this job to open it.",
        Access::OpenRemote => "Enter opens its terminal here; m moves the job here.",
        Access::StatusOnly => "Status only. Chat and terminal stay on the execution host.",
        Access::Disconnected => "Reconnect to the execution host to open this job.",
        Access::Stopped => "Reopen the job on its execution host first.",
    };
    let class = if work { "Work" } else { "Personal" };
    let mut lines = Vec::with_capacity(5);
    lines.push(Line::styled(
        format!("Execution host: {}", job.host()),
        theme.accent.bold(),
    ));
    lines.push(Line::from(format!(
        "{class} · {state}{}",
        if stale { " (last known; stale)" } else { "" }
    )));
    lines.push(Line::styled(action, theme.muted));
    if let Some(description) = description.filter(|text| !text.is_empty()) {
        lines.push(Line::from(description));
    }
    lines.push(Line::from(id));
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
    let enter = if access == Some(Access::Focus) {
        "focus"
    } else {
        "open"
    };
    for (key, label) in [
        ("a", "back"),
        ("Enter", enter),
        ("↗", "other Crit window"),
        ("m", "move here"),
        ("↑↓", "browse"),
        ("p", "details"),
        ("v", "layout"),
        ("?", "keys"),
        ("Esc", "close"),
    ] {
        if (key == "Enter" && !matches!(access, Some(Access::Focus | Access::OpenRemote)))
            || (key == "m" && access != Some(Access::OpenRemote))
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
            && let Some(job) = jobs(rows.local, rows.remote).nth(index)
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
            KeyCode::Char('[' | ']') if !app.remote_jobs.is_empty() => {
                let prior = self.linked_rows(app).map(|rows| rows.view);
                self.cycle_view(app, prior, key.code == KeyCode::Char('['));
            }
            KeyCode::Enter | KeyCode::Char('m') if key.kind == KeyEventKind::Press => {
                if let Some(job) = rows.selected() {
                    return match (job, job.access(app), key.code) {
                        (Job::Local(job), Access::Focus, KeyCode::Enter) => {
                            Action::OpenJob(job.id.clone())
                        }
                        (Job::Remote(job), Access::OpenRemote, KeyCode::Enter) => job.view(),
                        (Job::Remote(job), Access::OpenRemote, _) => job.fetch(),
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
        let rows = Rows::from_jobs(&local, &remote, &selection);
        let Some(Job::Remote(job)) = rows.selected() else {
            panic!("expected the selected peer's job");
        };
        assert_eq!(
            job.view(),
            Action::View(personal.device.clone(), id.to_string())
        );
        assert_eq!(remote_access(job, false), Access::OpenRemote);
        assert_eq!(remote_access(job, true), Access::StatusOnly);
        let remote = [personal, work];
        let reordered = Rows::from_jobs(&local, &remote, &selection);
        assert_eq!(reordered.index, Some(1));
        let departed = Rows::from_jobs(&local, &remote[1..], &selection);
        assert!(
            departed.selected().is_none(),
            "must not select another host's job on departure"
        );
    }
}
