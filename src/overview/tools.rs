use super::{Action, Column, Selection, Sizes, Theme, layout::runtime_rail, rule, ui, write};
use crate::{
    app::{App, ServiceAction},
    checks::{Phase, View},
    compose::Service,
    intent::Command,
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Style,
};
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Group {
    #[default]
    Workspace,
    Services,
    Checks,
    Crit,
}

impl Group {
    const ALL: [Self; 4] = [Self::Workspace, Self::Services, Self::Checks, Self::Crit];

    fn label(self, small: bool) -> &'static str {
        match self {
            Self::Workspace if small => "Work",
            Self::Workspace => "Workspace",
            Self::Services => "Services",
            Self::Checks => "Checks",
            Self::Crit => "Crit",
        }
    }

    fn next(self, offset: isize) -> Self {
        Self::ALL[(self as isize + offset).rem_euclid(4) as usize]
    }
}

#[derive(Clone, Copy)]
enum Entry<'a> {
    Command(&'static str, Command),
    Clean,
    Rename,
    Close,
    All,
    Refresh,
    Service(&'a Service),
    Logs(&'a Service),
    Start(&'a Service),
    Stop(&'a Service),
    Endpoint(&'a str, std::net::SocketAddr),
    Back,
}

impl Entry<'_> {
    fn needs_current_inventory(self) -> bool {
        matches!(
            self,
            Self::Refresh | Self::Start(_) | Self::Stop(_) | Self::Endpoint(..)
        )
    }

    fn label(&self) -> Cow<'_, str> {
        Cow::Borrowed(match self {
            Self::Command(label, _) => label,
            Self::Clean => "Clean worktrees",
            Self::Rename => "Rename workspace",
            Self::Close => "Close workspace",
            Self::All => "All commands",
            Self::Refresh => "Refresh services",
            Self::Service(service) => &service.name,
            Self::Start(_) => "Start service",
            Self::Stop(_) => "Stop service",
            Self::Logs(_) => "View logs",
            Self::Back => "Back to services",
            Self::Endpoint(_, addr) if addr.ip() == std::net::Ipv4Addr::LOCALHOST => {
                return Cow::Owned(format!("Open :{}", addr.port()));
            }
            Self::Endpoint(_, addr) => return Cow::Owned(format!("Open {addr}")),
        })
    }
}

const WORKSPACE: &[Entry<'static>] = &[
    Entry::Command("New session", Command::NewSession),
    Entry::Command("Find in scrollback", Command::Find),
    Entry::Command("Tile panes", Command::Tile),
    Entry::Command("Split side by side", Command::SplitVertical),
    Entry::Command("Split top and bottom", Command::SplitHorizontal),
    Entry::Rename,
    Entry::Close,
];
const GIT: &[Entry<'static>] = &[
    Entry::Command("Open worktree", Command::OpenWorktree),
    Entry::Command("New worktree", Command::NewWorktree),
    Entry::Clean,
];
const CHECKS: &[Entry<'static>] = &[
    Entry::Command("Check status", Command::CheckStatus),
    #[cfg(target_os = "linux")]
    Entry::Command("Request environment", Command::RequestCheck),
    #[cfg(target_os = "linux")]
    Entry::Command("Environment logs", Command::CheckLogs),
    #[cfg(target_os = "linux")]
    Entry::Command("Open endpoint", Command::Preview),
    #[cfg(target_os = "linux")]
    Entry::Command("Rebuild environment", Command::RebuildCheck),
    #[cfg(target_os = "linux")]
    Entry::Command("Release environment", Command::ReleaseCheck),
];
const CRIT: &[Entry<'static>] = &[
    Entry::All,
    Entry::Command("Agent settings", Command::Settings),
    Entry::Command("Global resources", Command::Worktrees),
    Entry::Command("Ask Crit", Command::AskCrit),
    Entry::Command("Artifact locations", Command::Artifacts),
    Entry::Command(
        "Toggle background priority for new agents",
        Command::ToggleAgentPriority,
    ),
    Entry::Command("Open project folder", Command::OpenProject),
    Entry::Command("Next pane needing attention", Command::NextAttention),
];

enum Entries<'a> {
    Actions(&'static [Entry<'static>], &'static [Entry<'static>]),
    Services(&'a [Service]),
    Detail(&'a Service),
}

impl<'a> Entries<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Actions(first, second) => first.len() + second.len(),
            Self::Services(services) => services.len() + 1,
            Self::Detail(s) => {
                4 + s
                    .ports
                    .iter()
                    .filter_map(crate::compose::Port::tcp_endpoint)
                    .count()
            }
        }
    }

    fn get(&self, index: usize) -> Option<Entry<'a>> {
        match self {
            Self::Actions(first, second) => first.iter().chain(*second).nth(index).copied(),
            Self::Services(_) if index == 0 => Some(Entry::Refresh),
            Self::Services(rows) => rows.get(index - 1).map(Entry::Service),
            Self::Detail(s) => match index {
                0 => Some(Entry::Logs(s)),
                1 => Some(Entry::Start(s)),
                2 => Some(Entry::Stop(s)),
                3 => Some(Entry::Back),
                n => s
                    .ports
                    .iter()
                    .filter_map(crate::compose::Port::tcp_endpoint)
                    .nth(n - 4)
                    .map(|addr| Entry::Endpoint(&s.name, addr)),
            },
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Tools {
    group: Group,
    cursor: usize,
    // The worker can reorder the inventory between a key or a click and the next draw.
    selected_service: Option<(u64, String)>,
    detail: Option<(u64, String)>,
    /// The same cell can become Start or Stop when a pointer opens service details.
    detail_click: Option<(Position, Instant)>,
}

fn check_view<'a>(app: &'a App, selected: &Selection<'_>) -> Option<&'a View> {
    let repo = selected.project.repository.as_ref()?;
    app.checks
        .iter()
        .find(|view| view.project == repo.common_dir)
}

fn check_phase(view: Option<&View>) -> &'static str {
    match view.map(|v| &v.phase) {
        None if cfg!(target_os = "macos") => "Unavailable",
        None => "Unchecked",
        Some(Phase::Stopped) => "Stopped",
        Some(Phase::Starting) => "Starting",
        Some(Phase::Queued) => "Queued",
        Some(Phase::Active) => "Active",
        Some(Phase::Stopping) => "Stopping",
        Some(Phase::Blocked) => "Blocked",
    }
}

fn running(service: &Service) -> bool {
    service.state.eq_ignore_ascii_case("running")
}

fn fit(frame: &mut Frame, area: Rect, label: &str, style: Style) {
    if label.width() > usize::from(area.width) {
        write(
            frame,
            area,
            &ui::middle_ellipsis(label, area.width.into()),
            style,
        );
    } else {
        write(frame, area, label, style);
    }
}

fn line(area: Rect, row: u16) -> Rect {
    Rect::new(area.x, row, area.width, 1)
}

struct Panel {
    header: Rect,
    groups: Rect,
    summary: Option<Rect>,
    actions: Rect,
    runtime: Option<Rect>,
    columns: usize,
}

impl Panel {
    fn new(area: Rect, group: Group, sizes: Sizes) -> Self {
        let runtime = runtime_rail(area, sizes).map(|rail| {
            let x = rail.at() + 2;
            Rect::new(x, area.y + 1, area.right() - x, area.height - 1)
        });
        let width = runtime.map_or(area.width, |r| r.x.saturating_sub(area.x + 4));
        let groups = Rect::new(area.x, area.y + 1, width, u16::from(area.height >= 2));
        let top = groups.bottom();
        let summary = (matches!(group, Group::Services | Group::Checks)
            && area.bottom().saturating_sub(top) >= 2)
            .then(|| Rect::new(area.x, top, width, 1));
        let y = summary.map_or(top, |s| s.bottom());
        let actions = Rect::new(area.x, y, width, area.bottom().saturating_sub(y));
        let columns =
            if matches!(group, Group::Workspace | Group::Crit | Group::Checks) && width >= 50 {
                2
            } else {
                1
            };
        Self {
            header: line(area, area.y),
            groups,
            summary,
            actions,
            runtime,
            columns,
        }
    }

    fn tabs(&self, mut visit: impl FnMut(Group, Rect)) {
        let small = self.groups.width < 36;
        let gap = if small { 1 } else { 3 };
        let mut x = self.groups.x;
        for group in Group::ALL {
            let width = group.label(small).len() as u16;
            if width > self.groups.right().saturating_sub(x) {
                break;
            }
            visit(
                group,
                Rect::new(x, self.groups.y, width, self.groups.height),
            );
            x += width + gap;
        }
    }

    fn page(&self) -> usize {
        self.columns * usize::from(self.actions.height)
    }

    /// Entries fill down each column, and keyboard and pointer addressing share that order.
    fn entries(&self, count: usize, cursor: usize, mut visit: impl FnMut(usize, Rect)) {
        let page = self.page();
        if page == 0 || count == 0 {
            return;
        }
        let first = cursor / page * page;
        let visible = (count - first.min(count)).min(page);
        let height = visible.div_ceil(self.columns).max(1);
        let width = self.actions.width / self.columns as u16;
        for n in 0..visible {
            let col = n / height;
            let x = self.actions.x + col as u16 * width;
            let w = if col + 1 < self.columns {
                width.saturating_sub(2)
            } else {
                self.actions.right() - x
            };
            visit(
                first + n,
                Rect::new(x, self.actions.y + (n % height) as u16, w, 1),
            );
        }
    }
}

impl Tools {
    fn detail<'a>(&self, selected: &Selection<'a>) -> Option<&'a Service> {
        let (id, name) = self.detail.as_ref()?;
        (selected.workspace.instance == *id)
            .then(|| {
                selected
                    .workspace
                    .services
                    .rows
                    .iter()
                    .find(|s| &s.name == name)
            })
            .flatten()
    }

    fn entries<'a>(&self, selected: &Selection<'a>) -> Entries<'a> {
        let git = selected.project.repository.is_some();
        match self.group {
            Group::Workspace => Entries::Actions(WORKSPACE, if git { GIT } else { &[] }),
            Group::Services => self.detail(selected).map_or_else(
                || Entries::Services(&selected.workspace.services.rows),
                Entries::Detail,
            ),
            Group::Checks => Entries::Actions(if git { CHECKS } else { &[] }, &[]),
            Group::Crit => Entries::Actions(CRIT, &[]),
        }
    }

    fn cursor(&self, selected: &Selection<'_>, entries: &Entries<'_>) -> usize {
        if let Entries::Services(services) = entries {
            return self
                .selected_service
                .as_ref()
                .filter(|(id, _)| *id == selected.workspace.instance)
                .and_then(|(_, name)| services.iter().position(|s| s.name == *name))
                .map_or(0, |i| i + 1);
        }
        self.cursor.min(entries.len().saturating_sub(1))
    }

    fn select(&mut self, index: usize, workspace: u64, entries: &Entries<'_>) {
        self.detail_click = None;
        self.cursor = index.min(entries.len().saturating_sub(1));
        if let Entries::Services(services) = entries {
            self.selected_service = self
                .cursor
                .checked_sub(1)
                .and_then(|i| services.get(i))
                .map(|s| (workspace, s.name.clone()));
        }
    }

    pub(super) fn back(&mut self, selected: &Selection<'_>) -> bool {
        let open = self.detail(selected).is_some();
        self.detail = None;
        open
    }

    pub(super) fn on_focus(&mut self, selected: &Selection<'_>) -> Action {
        let services = &selected.workspace.services;
        if self.group == Group::Services
            && !services.loaded
            && services.pending.is_none()
            && services.error.is_none()
        {
            Action::Service(selected.target, ServiceAction::Refresh)
        } else {
            Action::None
        }
    }

    fn switch(&mut self, group: Group, selected: &Selection<'_>) -> Action {
        self.group = group;
        self.detail = None;
        self.cursor = 0;
        self.selected_service = None;
        self.on_focus(selected)
    }

    fn activate(&mut self, entry: Entry<'_>, selected: &Selection<'_>) -> Action {
        let target = selected.target;
        if selected.workspace.services.pending.is_some() && entry.needs_current_inventory() {
            return Action::None;
        }
        match entry {
            Entry::Command(_, command) => Action::Command(command, target),
            Entry::Clean => Action::Clean(target),
            Entry::Rename => Action::Rename(Column::Workspace, target),
            Entry::Close => Action::Close(Column::Workspace, target),
            Entry::All => Action::Commands(target),
            Entry::Refresh => Action::Service(target, ServiceAction::Refresh),
            Entry::Service(s) => {
                self.detail = Some((selected.workspace.instance, s.name.clone()));
                self.selected_service = self.detail.clone();
                self.cursor = 0;
                Action::None
            }
            Entry::Start(s) => Action::Service(target, ServiceAction::Start(s.name.clone())),
            Entry::Stop(s) => Action::Service(target, ServiceAction::Stop(s.name.clone())),
            Entry::Logs(s) => Action::Service(target, ServiceAction::Logs(s.name.clone())),
            Entry::Endpoint(name, addr) => {
                Action::Service(target, ServiceAction::OpenPort(name.to_owned(), addr))
            }
            Entry::Back => {
                self.detail = None;
                Action::None
            }
        }
    }

    pub(super) fn key(
        &mut self,
        key: KeyEvent,
        selected: &Selection<'_>,
        sizes: Sizes,
        area: Rect,
    ) -> Action {
        self.detail_click = None;
        if key.kind == KeyEventKind::Release
            || key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Action::None;
        }
        let entries = self.entries(selected);
        let cursor = self.cursor(selected, &entries);
        let page = Panel::new(area, self.group, sizes).page().max(1);
        let next = match key.code {
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h')
                if self.detail(selected).is_some() =>
            {
                self.detail = None;
                return Action::None;
            }
            KeyCode::Left | KeyCode::Char('h') => {
                return self.switch(self.group.next(-1), selected);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                return self.switch(self.group.next(1), selected);
            }
            KeyCode::Up | KeyCode::Char('k') => cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => cursor.saturating_add(1),
            KeyCode::PageDown => cursor.saturating_add(page),
            KeyCode::PageUp => cursor.saturating_sub(page),
            KeyCode::Home => 0,
            KeyCode::End => entries.len().saturating_sub(1),
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                return entries
                    .get(cursor)
                    .map_or(Action::None, |e| self.activate(e, selected));
            }
            _ => return Action::None,
        };
        self.select(next, selected.workspace.instance, &entries);
        Action::None
    }

    pub(super) fn mouse(
        &mut self,
        event: MouseEvent,
        area: Rect,
        selected: &Selection<'_>,
        sizes: Sizes,
    ) -> Action {
        let panel = Panel::new(area, self.group, sizes);
        let point = (event.column, event.row).into();
        if !area.contains(point) {
            return Action::None;
        }
        let entries = self.entries(selected);
        let cursor = self.cursor(selected, &entries);
        match event.kind {
            MouseEventKind::ScrollUp => self.select(
                cursor.saturating_sub(1),
                selected.workspace.instance,
                &entries,
            ),
            MouseEventKind::ScrollDown => self.select(
                cursor.saturating_add(1),
                selected.workspace.instance,
                &entries,
            ),
            MouseEventKind::Down(MouseButton::Left) => {
                if self.detail_click.take().is_some_and(|(prior, at)| {
                    prior == point && at.elapsed() <= Duration::from_millis(450)
                }) {
                    return Action::None;
                }
                let mut group_hit = None;
                panel.tabs(|group, r| {
                    if r.contains(point) {
                        group_hit = Some(group);
                    }
                });
                if let Some(r) = panel.runtime
                    && r.contains(point)
                {
                    if event.row == r.y + 1 {
                        group_hit = Some(Group::Services);
                    }
                    if event.row == r.y + 2 && selected.project.repository.is_some() {
                        group_hit = Some(Group::Checks);
                    }
                }
                if let Some(group) = group_hit {
                    return self.switch(group, selected);
                }
                let mut hit = None;
                panel.entries(entries.len(), cursor, |i, r| {
                    if r.contains(point) {
                        hit = Some(i);
                    }
                });
                if let Some(i) = hit {
                    self.select(i, selected.workspace.instance, &entries);
                    if let Some(e) = entries.get(i) {
                        if matches!(e, Entry::Service(_) | Entry::Back) {
                            self.detail_click = Some((point, Instant::now()));
                        }
                        return self.activate(e, selected);
                    }
                }
            }
            _ => {}
        }
        Action::None
    }

    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        area: Rect,
        selected: &Selection<'_>,
        app: &App,
        theme: Theme,
        overview: &super::Overview,
    ) {
        if area.is_empty() {
            return;
        }
        let focused = overview.tools_focused;
        let panel = Panel::new(area, self.group, overview.sizes);
        let entries = self.entries(selected);
        let count = entries.len();
        let cursor = self.cursor(selected, &entries);
        let page = panel.page().max(1);
        let page_info = (count > page).then(|| {
            format!(
                "{}–{} / {}",
                cursor / page * page + 1,
                ((cursor / page + 1) * page).min(count),
                count
            )
        });
        let header = panel.header;
        let right = page_info.as_ref().map_or(header.right(), |text| {
            header.right().saturating_sub(text.width() as u16 + 1)
        });
        let scope = if selected.project.name == selected.workspace.label() {
            Cow::Borrowed(selected.workspace.label())
        } else {
            Cow::Owned(format!(
                "{} / {}",
                selected.project.name,
                selected.workspace.label()
            ))
        };
        write(
            frame,
            header,
            "Tools",
            if focused {
                theme.accent.bold()
            } else {
                theme.primary.bold()
            },
        );
        let scope_x = header.x + 8;
        let scope_width = right
            .saturating_sub(scope_x)
            .min(scope.width().min(u16::MAX as usize) as u16);
        if scope_width > 0 {
            write(
                frame,
                Rect::new(header.x + 6, header.y, 1, 1),
                "·",
                theme.rule,
            );
            fit(
                frame,
                Rect::new(scope_x, header.y, scope_width, 1),
                &scope,
                theme.muted,
            );
        }
        let rule_x = scope_x + scope_width + 1;
        rule(
            frame,
            Rect::new(rule_x, header.y, right.saturating_sub(rule_x), 1),
            theme.rule,
        );
        if let Some(text) = page_info {
            let width = text.width() as u16;
            write(
                frame,
                Rect::new(header.right() - width, header.y, width, 1),
                &text,
                theme.muted,
            );
        }
        panel.tabs(|group, r| {
            let style = if self.group == group {
                theme.accent.bold()
            } else {
                theme.muted
            };
            write(frame, r, group.label(panel.groups.width < 36), style);
        });

        let inventory = &selected.workspace.services;
        let view = check_view(app, selected);
        if let Some(r) = panel.summary {
            let summary = match self.group {
                Group::Services => {
                    if let Some(pending) = &inventory.pending {
                        Cow::Borrowed(pending.as_str())
                    } else if let Some(error) = &inventory.error {
                        Cow::Borrowed(error.as_str())
                    } else if let Some(s) = self.detail(selected) {
                        Cow::Owned(service_summary(s))
                    } else if !inventory.loaded {
                        Cow::Borrowed("Discover Compose services for this workspace.")
                    } else if inventory.rows.is_empty() {
                        Cow::Borrowed("No Compose services found.")
                    } else {
                        Cow::Owned(format!("Docker Compose · {}", service_count(selected)))
                    }
                }
                #[cfg(target_os = "macos")]
                Group::Checks => Cow::Borrowed(crate::checks::UNAVAILABLE),
                #[cfg(not(target_os = "macos"))]
                Group::Checks if selected.project.repository.is_none() => {
                    Cow::Borrowed("Checks require a Git worktree.")
                }
                #[cfg(not(target_os = "macos"))]
                Group::Checks => {
                    let mut info = check_phase(view).to_owned();
                    if let Some(view) = view {
                        if let Some(active) = &view.active {
                            info.push_str(" · ");
                            info.push_str(&active.branch);
                        }
                        if !view.queue.is_empty() {
                            info.push_str(&format!(" · {} queued", view.queue.len()));
                        }
                    }
                    Cow::Owned(info)
                }
                _ => Cow::Borrowed(""),
            };
            let first = summary.lines().find(|line| !line.is_empty()).unwrap_or("");
            fit(frame, r, first, theme.muted);
        }

        panel.entries(count, cursor, |i, r| {
            let Some(entry) = entries.get(i) else { return };
            let highlight = focused && i == cursor;
            let disabled = inventory.pending.is_some() && entry.needs_current_inventory();
            let style = if disabled {
                theme.muted
            } else if highlight {
                theme.primary.bold()
            } else {
                theme.primary
            };
            let mut content = Rect::new(r.x + 2, r.y, r.width.saturating_sub(2), 1);
            if let Entry::Service(s) = entry {
                let mut note = s.state.clone();
                if !s.health.is_empty() {
                    if !note.is_empty() {
                        note.push_str(" · ");
                    }
                    note.push_str(&s.health);
                }
                if let Some(p) = s.ports.iter().find(|p| p.protocol == "tcp" && p.host != 0) {
                    note.push_str(&format!("  :{}", p.host));
                }
                let note_width = (note.width() as u16).min(content.width / 2);
                if note_width > 0 {
                    fit(
                        frame,
                        Rect::new(content.right() - note_width, content.y, note_width, 1),
                        &note,
                        if running(s) {
                            theme.accent
                        } else {
                            theme.muted
                        },
                    );
                    content.width = content.width.saturating_sub(note_width + 1);
                }
            }
            fit(frame, content, &entry.label(), style);
            if highlight {
                write(frame, r, "▎", theme.accent);
                ui::paint_tab_reveal(frame.buffer_mut(), r, theme.palette, ui::TAB_REVEAL);
            }
        });
        if let Some(runtime) = panel.runtime {
            write(
                frame,
                line(runtime, runtime.y),
                "Runtime",
                theme.primary.bold(),
            );
            let information: Cow<'_, str> = if inventory.pending.is_some() {
                Cow::Borrowed("Updating…")
            } else if inventory.error.is_some() {
                Cow::Borrowed("Review error ›")
            } else if !inventory.loaded {
                Cow::Borrowed("Discover ›")
            } else {
                Cow::Owned(service_count(selected))
            };
            runtime_row(
                frame,
                line(runtime, runtime.y + 1),
                "Services",
                &information,
                theme,
            );
            if selected.project.repository.is_some() {
                runtime_row(
                    frame,
                    line(runtime, runtime.y + 2),
                    "Checks",
                    check_phase(view),
                    theme,
                );
            }
            runtime_row(
                frame,
                line(runtime, runtime.y + 3),
                "New agents",
                if app.background_agents {
                    "Background priority"
                } else {
                    "Normal priority"
                },
                theme,
            );
        }
    }
}

fn service_count(selected: &Selection<'_>) -> String {
    let services = &selected.workspace.services.rows;
    let active = services.iter().filter(|s| running(s)).count();
    format!("{active}/{} running", services.len())
}

fn service_summary(service: &Service) -> String {
    let mut name = service.name.clone();
    for suffix in [&service.state, &service.health] {
        if !suffix.is_empty() {
            name.push_str(" · ");
            name.push_str(suffix);
        }
    }
    name
}

fn runtime_row(frame: &mut Frame, area: Rect, field: &str, value: &str, theme: Theme) {
    let width = (value.width() as u16).min(area.width.saturating_sub(field.len() as u16 + 1));
    write(frame, area, field, theme.muted);
    fit(
        frame,
        Rect::new(area.right() - width, area.y, width, 1),
        value,
        theme.primary,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::Port;

    #[test]
    fn dashboard_rows_and_tabs_have_distinct_hit_targets_on_each_page() {
        for (width, height) in [(28, 5), (50, 6), (80, 10), (102, 6), (154, 13)] {
            let area = Rect::new(3, 5, width, height);
            for group in Group::ALL {
                let panel = Panel::new(area, group, Sizes::default());
                let mut groups = Vec::new();
                panel.tabs(|group, r| {
                    assert_eq!(area.intersection(r), r);
                    assert!(!r.is_empty());
                    groups.push(group);
                });
                assert_eq!(groups, Group::ALL);
                let count = 32;
                for current in [0, 15, 31] {
                    let mut hits = Vec::new();
                    panel.entries(count, current, |index, r| {
                        assert_eq!(area.intersection(r), r);
                        assert!(r.intersection(panel.groups).is_empty());
                        assert!(
                            hits.iter()
                                .all(|(_, prior)| r.intersection(*prior).is_empty())
                        );
                        hits.push((index, r));
                    });
                    assert!(hits.iter().any(|(i, _)| *i == current));
                }
            }
        }
    }

    #[test]
    fn paging_past_the_last_service_preserves_its_identity() {
        let services = [Service {
            name: "api".into(),
            ..Default::default()
        }];
        let entries = Entries::Services(&services);
        let mut tools = Tools::default();
        tools.select(usize::MAX, 7, &entries);
        assert_eq!(tools.selected_service, Some((7, "api".to_owned())));
        tools.select(0, 7, &entries);
        assert!(tools.selected_service.is_none());
    }

    #[test]
    fn service_details_offer_only_published_tcp_endpoints() {
        let service = Service {
            ports: vec![
                Port {
                    address: None,
                    host: 0,
                    container: 8080,
                    protocol: "tcp".into(),
                },
                Port {
                    address: None,
                    host: 5353,
                    container: 53,
                    protocol: "udp".into(),
                },
                Port {
                    address: None,
                    host: 8300,
                    container: 3000,
                    protocol: "tcp".into(),
                },
            ],
            ..Service::default()
        };
        let items = Entries::Detail(&service);
        assert_eq!(items.len(), 5);
        assert!(
            matches!(items.get(4), Some(Entry::Endpoint(_,addr)) if addr.to_string() == "127.0.0.1:8300")
        );
        assert!(items.get(5).is_none());
    }
}
