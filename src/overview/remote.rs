use super::*;
use crate::app::PairedDevice;
use ratatui::{
    text::Line,
    widgets::{Paragraph, Wrap},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteJob {
    pub device: crate::link::DeviceId,
    pub id: String,
    pub owner: String,
    pub reachable: bool,
    pub state: crate::link::JobState,
    pub work: bool,
    pub description: Option<String>,
}

#[derive(Clone)]
pub(super) struct JobKey {
    device: link::DeviceId,
    id: String,
}

impl JobKey {
    pub(super) fn new(device: link::DeviceId, id: String) -> Self {
        Self { device, id }
    }

    pub(super) fn matches(&self, job: &RemoteJob) -> bool {
        self.device == job.device && self.id == job.id
    }
}

impl RemoteJob {
    pub(super) fn key(&self) -> JobKey {
        JobKey::new(self.device.clone(), self.id.clone())
    }

    pub(super) fn view(&self) -> Action {
        Action::View(self.device.clone(), self.id.clone())
    }

    pub(super) fn fetch(&self) -> Action {
        Action::Fetch(self.device.clone(), self.id.clone())
    }

    pub(crate) fn status(&self) -> String {
        if self.reachable {
            format!("{} · {}", self.owner, self.state)
        } else {
            format!("Waiting for {}", self.owner)
        }
    }
}

#[derive(Clone)]
pub(super) struct Selection {
    device: link::DeviceId,
    job: Option<String>,
}

fn ordered_peers(peers: &[PairedDevice]) -> Vec<&PairedDevice> {
    let mut ordered: Vec<_> = peers.iter().collect();
    ordered.sort_unstable_by_key(|peer| (!peer.work, &peer.label));
    ordered
}

struct Tab<'a> {
    device: Option<&'a link::DeviceId>,
    area: Rect,
    label: &'a str,
}

/// Keep Local pinned. A narrow bar shortens names by display cells, then pages
/// around the current device. Each chevron selects its nearest hidden peer.
fn tab_areas<'a>(
    peers: &'a [PairedDevice],
    area: Rect,
    active: Option<&link::DeviceId>,
) -> Vec<Tab<'a>> {
    let peers = ordered_peers(peers);
    let mut tabs = Vec::new();
    let mut x = area.x;
    let mut add = |device, label: &'a str, width: usize| {
        let width = width.min(usize::from(area.right().saturating_sub(x))) as u16;
        tabs.push(Tab {
            device,
            area: Rect::new(x, area.y, width, area.height),
            label,
        });
        x = x.saturating_add(width).saturating_add(1);
    };
    add(None, "Local", 5);
    let room = usize::from(area.width.saturating_sub(6));
    if peers.is_empty() || room == 0 {
        return tabs;
    }
    let needed = peers
        .iter()
        .map(|p| p.label.width().max(1) + 1)
        .sum::<usize>()
        - 1;
    if needed <= room {
        for peer in peers {
            add(Some(&peer.id), &peer.label, peer.label.width().max(1));
        }
        return tabs;
    }
    // Allow at least five cells per shortened name before introducing paging.
    let all_fit = peers.len() <= (room + 1) / 6;
    let page_size = if all_fit {
        peers.len()
    } else {
        ((room.saturating_sub(4) + 1) / 6).max(1)
    };
    let current = peers
        .iter()
        .position(|p| Some(&p.id) == active)
        .unwrap_or(0);
    let start = current / page_size * page_size;
    let end = (start + page_size).min(peers.len());
    let mut budget = room - (end - start - 1);
    if start > 0 {
        add(Some(&peers[start - 1].id), "‹", 1);
        budget = budget.saturating_sub(2);
    }
    if end < peers.len() {
        budget = budget.saturating_sub(2);
    }
    for (i, peer) in peers[start..end].iter().enumerate() {
        let width = peer.label.width().max(1).min(budget / (end - start - i));
        add(Some(&peer.id), &peer.label, width);
        budget -= width;
    }
    if end < peers.len() {
        add(Some(&peers[end].id), "›", 1);
    }
    tabs
}

pub(super) struct Rows<'a> {
    jobs: &'a [RemoteJob],
    device: &'a PairedDevice,
    index: Option<usize>,
    count: usize,
}

impl<'a> Rows<'a> {
    pub(super) fn interactive_job(&self, app: &App) -> Option<&'a RemoteJob> {
        self.index.and_then(|i| self.jobs().nth(i)).filter(|job| {
            all_jobs::remote_access(job, self.device.allows_job(app.link_is_work(), job.work))
                == all_jobs::Access::OpenRemote
        })
    }

    fn new(app: &'a App, selection: &Selection) -> Option<Self> {
        let device = app
            .chat_strip
            .peers
            .iter()
            .find(|p| p.id == selection.device)?;
        let jobs = &app.remote_jobs;
        let mut count = 0;
        let mut index = None;
        for job in jobs.iter().filter(|job| job.device == device.id) {
            if selection.job.as_deref() == Some(job.id.as_str()) {
                index = Some(count);
            }
            count += 1;
        }
        Some(Self {
            jobs,
            device,
            index,
            count,
        })
    }

    fn jobs(&self) -> impl Iterator<Item = &'a RemoteJob> + '_ {
        self.jobs.iter().filter(|job| job.device == self.device.id)
    }

    fn start(&self, area: Rect) -> usize {
        list_start(self.index.unwrap_or(0), self.count, area.height)
    }

    pub(super) fn layout(&self, app: &App, bounds: Rect, preview: bool) -> Layout {
        Layout::linked(bounds, preview, app.overview_sidebar, self.count.max(1))
    }

    pub(super) fn draw(&self, frame: &mut Frame, app: &App, layout: &Layout, theme: Theme) {
        if self.count == 0 {
            all_jobs::draw_empty_device(frame, app, layout, self.device, theme);
            return;
        }
        let area = layout.linked_rows;
        let start = self.start(area);
        for ((index, job), y) in self
            .jobs()
            .enumerate()
            .skip(start)
            .zip(area.y..area.bottom())
        {
            let selected = self.index == Some(index);
            let style = if !job.reachable {
                theme.muted
            } else if selected {
                theme.primary.bold()
            } else {
                theme.primary
            };
            if selected {
                write(frame, Rect::new(area.x, y, 1, 1), "▎", theme.accent);
            }
            let status = job.status();
            let limit = area.width.saturating_sub(2);
            let row = Rect::new(area.x + 2, y, limit, 1);
            preview::middle(frame, row, &status, style);
            let status_width = status.width();
            if status_width + 3 < usize::from(limit)
                && let Some(description) =
                    job.description.as_deref().filter(|text| !text.is_empty())
            {
                let x = row.x + status_width as u16;
                write(frame, Rect::new(x, y, 3, 1), " · ", style);
                preview::middle(
                    frame,
                    Rect::new(x + 3, y, row.right() - x - 3, 1),
                    description,
                    style,
                );
            }
        }
        if !layout.preview.is_empty()
            && let Some(job) = self.jobs().nth(self.index.unwrap_or(0))
        {
            details(
                frame,
                layout.preview,
                job,
                all_jobs::remote_access(job, self.device.allows_job(app.link_is_work(), job.work)),
                theme,
            );
        }
    }
}

fn details(frame: &mut Frame, area: Rect, job: &RemoteJob, access: all_jobs::Access, theme: Theme) {
    let mut lines = Vec::with_capacity(5);
    lines.push(Line::styled(
        format!("Owner: {}", job.owner),
        theme.accent.bold(),
    ));
    let state = if job.reachable {
        format!("State: {}", job.state)
    } else {
        format!("State: {} (last known) · {}", job.state, job.status())
    };
    lines.push(Line::from(state));
    lines.extend([
        Line::from(if job.work {
            "Work-linked: yes"
        } else {
            "Work-linked: no"
        }),
        Line::from(format!("Crit ID: {}", job.id)),
        Line::styled(access.hint(), theme.muted),
    ]);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.primary)
            .wrap(Wrap { trim: true }),
        area,
    );
}

impl Overview {
    fn device(&self) -> Option<&link::DeviceId> {
        self.remote.as_ref().map(|selection| &selection.device)
    }

    pub(super) fn draw_tabs(&self, frame: &mut Frame, app: &App, area: Rect, theme: Theme) {
        for tab in tab_areas(&app.chat_strip.peers, area, self.device()) {
            let style = if self.all_jobs.is_none() && tab.device == self.device() {
                theme.accent.bold().underlined()
            } else {
                theme.primary
            };
            preview::middle(frame, tab.area, tab.label, Style::reset().patch(style));
        }
    }

    pub(super) fn linked_rows<'a>(&self, app: &'a App) -> Option<Rows<'a>> {
        Rows::new(app, self.remote.as_ref()?)
    }

    pub(crate) fn reconcile_jobs(
        &mut self,
        peers: &[PairedDevice],
        jobs: &[RemoteJob],
        focus: (u64, u64, Option<u64>),
    ) {
        let Some(selection) = &mut self.remote else {
            return;
        };
        if !peers.iter().any(|peer| peer.id == selection.device) {
            self.remote = None;
            (self.project, self.workspace, self.session) = focus;
            self.column = Column::Project;
        } else if selection.job.as_ref().is_some_and(|id| {
            !jobs
                .iter()
                .any(|job| job.device == selection.device && job.id == *id)
        }) {
            selection.job = None;
        }
    }

    fn switch_view(&mut self, app: &App, device: Option<&link::DeviceId>) {
        self.remote = device.map(|id| Selection {
            device: id.clone(),
            job: None,
        });
        self.all_jobs = None;
        self.view_changed(app);
    }

    pub(super) fn toggle_all_jobs(&mut self, app: &App) {
        self.all_jobs = self
            .all_jobs
            .is_none()
            .then(|| all_jobs::Selection::first(app));
        self.view_changed(app);
    }

    fn view_changed(&mut self, app: &App) {
        self.tools_focused = false;
        self.last_click = None;
        self.resizing = None;
        if self.dragging.take().is_some() {
            self.sizes = app.overview_sizes;
        }
        self.motion.stop();
    }

    pub(super) fn cycle_view(&mut self, app: &App, backwards: bool) {
        let peers = ordered_peers(&app.chat_strip.peers);
        let current = peers
            .iter()
            .position(|p| Some(&p.id) == self.device())
            .map_or(0, |i| i + 1);
        let next = if backwards {
            current.checked_sub(1).unwrap_or(peers.len())
        } else {
            (current + 1) % (peers.len() + 1)
        };
        self.switch_view(app, next.checked_sub(1).map(|i| &peers[i].id));
    }

    fn select_job(&mut self, rows: &Rows<'_>, index: usize) {
        if rows.index != Some(index)
            && let Some(job) = rows.jobs().nth(index)
            && let Some(selection) = &mut self.remote
        {
            selection.job = Some(job.id.clone());
        }
    }

    fn move_job(&mut self, rows: &Rows<'_>, delta: isize) {
        // The view itself sits one step above its first job.
        let index = rows.index.map_or(0, |index| index + 1);
        let next = index.saturating_add_signed(delta).min(rows.count);
        if next == 0 {
            if let Some(selection) = &mut self.remote {
                selection.job = None;
            }
        } else {
            self.select_job(rows, next - 1);
        }
    }

    pub(super) fn linked_key(&mut self, app: &App, rows: &Rows<'_>, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Action::Dismiss,
            KeyCode::Char('?') => self.help = Some(0),
            KeyCode::Char('p') => self.preview = !self.preview,
            KeyCode::Char('v')
                if key.kind == KeyEventKind::Press
                    && rows.layout(app, self.bounds.get(), self.preview).can_split =>
            {
                return Action::ToggleSidebar;
            }
            KeyCode::Char('[' | ']') => self.cycle_view(app, key.code == KeyCode::Char('[')),
            KeyCode::Enter | KeyCode::Char('m') if key.kind == KeyEventKind::Press => {
                if let Some(job) = rows.interactive_job(app) {
                    return if key.code == KeyCode::Enter {
                        job.view()
                    } else {
                        job.fetch()
                    };
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_job(rows, -1),
            KeyCode::Down | KeyCode::Char('j') => self.move_job(rows, 1),
            KeyCode::Left | KeyCode::Char('h') => self.move_job(rows, isize::MIN),
            KeyCode::Right | KeyCode::Char('l') if rows.index.is_none() => self.select_job(rows, 0),
            KeyCode::Home => self.select_job(rows, 0),
            KeyCode::End if rows.count > 0 => self.select_job(rows, rows.count - 1),
            _ => {}
        }
        Action::None
    }

    pub(super) fn click_view(
        &mut self,
        app: &App,
        layout: &Layout,
        point: Position,
        event: MouseEvent,
    ) -> bool {
        if event.kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }
        if let Some(tab) = tab_areas(&app.chat_strip.peers, layout.separator, self.device())
            .into_iter()
            .find(|tab| tab.area.contains(point))
        {
            self.switch_view(app, tab.device);
            return true;
        }
        false
    }

    pub(super) fn linked_mouse(
        &mut self,
        rows: &Rows<'_>,
        area: Rect,
        point: Position,
        event: MouseEvent,
    ) {
        if !area.contains(point) {
            return;
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.select_job(rows, rows.start(area) + usize::from(point.y - area.y))
            }
            MouseEventKind::ScrollUp => self.move_job(rows, -1),
            MouseEventKind::ScrollDown => self.move_job(rows, 1),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_tab_hit_regions_use_display_width_and_keep_every_peer_reachable() {
        let peers: Vec<_> = [
            "家のMac",
            "Remote build workstation",
            "公司",
            "Machine four",
            "🧪 Lab",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, name)| PairedDevice {
            id: format!("{i:032x}").parse().unwrap(),
            label: name.into(),
            work: i == 2,
            work_trusted: false,
            reachable: false,
            has_jobs: false,
        })
        .collect();
        for width in [16, 18, 26, 43, 100] {
            let bar = Rect::new(3, 2, width, 1);
            let mut visible = std::collections::HashSet::new();
            let mut active = None;
            loop {
                let tabs = tab_areas(&peers, bar, active);
                assert_eq!(tabs[0].label, "Local");
                assert_eq!(tabs[0].area.width, 5);
                assert!(tabs.windows(2).all(|t| t[0].area.right() < t[1].area.x));
                for tab in &tabs {
                    assert!(tab.area.width > 0 && tab.area.intersection(bar) == tab.area);
                    if width == 100 {
                        assert_eq!(usize::from(tab.area.width), tab.label.width());
                    }
                    if !matches!(tab.label, "‹" | "›") {
                        visible.insert(tab.device);
                    }
                }
                let Some(next) = tabs.iter().find(|tab| tab.label == "›") else {
                    break;
                };
                assert!(!visible.contains(&next.device));
                active = next.device;
            }
            assert_eq!(visible.len(), peers.len() + 1);
            for peer in &peers {
                let tabs = tab_areas(&peers, bar, Some(&peer.id));
                assert!(
                    tabs.iter()
                        .any(|tab| tab.label == peer.label && tab.device == Some(&peer.id))
                );
            }
        }
    }
}
