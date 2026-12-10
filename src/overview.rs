mod all_jobs;
mod cleanup;
mod service_stop;
pub(crate) use service_stop::draw as draw_service_stop;
mod layout;
mod preview;
pub(crate) mod remote;
pub(crate) use remote::RemoteJob;
mod resize;
pub(crate) use resize::Sizes;
use resize::{Boundary, Rail};
mod tools;

pub(crate) use cleanup::draw as draw_cleanup;

use crate::{
    app::{App, Project, Workspace, project_slots},
    link,
    terminal::Session,
    ui,
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use layout::Layout;
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Style,
};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    Project,
    Workspace,
    Session,
}

impl Column {
    const ALL: [Self; 3] = [Self::Project, Self::Workspace, Self::Session];
    fn name(self) -> &'static str {
        match self {
            Self::Project => "Projects",
            Self::Workspace => "Workspaces",
            Self::Session => "Sessions",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub slot: Option<usize>,
    pub workspace: usize,
    pub session: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Dismiss,
    ToggleSidebar,
    Resize(Sizes),
    Open(Target),
    Create(Column, Target),
    Rename(Column, Target),
    Close(Column, Target),
    Clean(Target),
    Command(crate::intent::Command, Target),
    Commands(Target),
    Service(Target, crate::app::ServiceAction),
    /// Move a session of this window to a paired device.
    Move(Target),
    /// Focus the pane hosting a local job in this window.
    OpenJob(link::JobId),
    /// Ask the named paired device to move its job here.
    Fetch(link::DeviceId, String),
    /// Show the named paired device's job terminal in a pane here.
    View(link::DeviceId, String),
}

#[derive(Clone)]
pub struct Overview {
    // Use stable identities so asynchronous exits and reordered lists cannot change the selection.
    project: u64,
    workspace: u64,
    session: Option<u64>,
    column: Column,
    remote: Option<remote::Selection>,
    all_jobs: Option<all_jobs::Selection>,
    preview: bool,
    tools: tools::Tools,
    tools_focused: bool,
    help: Option<usize>,
    last_click: Option<(Column, usize, Instant)>,
    bounds: Cell<Rect>,
    sizes: Sizes,
    resizing: Option<Boundary>,
    dragging: Option<(Boundary, Rect, Sizes)>,
    motion: Motion,
}

struct Selection<'a> {
    target: Target,
    project_index: usize,
    project: &'a Project,
    workspace: &'a Workspace,
    session: Option<&'a Session>,
}

impl Overview {
    pub fn open(app: &App) -> Self {
        Self {
            project: app.project.order,
            workspace: app.focused().instance,
            session: app.focused_session().map(|session| session.id),
            column: Column::Project,
            remote: None,
            all_jobs: None,
            preview: true,
            tools: tools::Tools::default(),
            tools_focused: false,
            help: None,
            last_click: None,
            bounds: Cell::new(Rect::default()),
            motion: Motion::default(),
            sizes: app.overview_sizes,
            resizing: None,
            dragging: None,
        }
    }

    pub(crate) fn open_all(
        app: &App,
        selected: Option<(Option<&link::DeviceId>, &link::JobId)>,
    ) -> Self {
        let mut overview = Self::open(app);
        overview.all_jobs = Some(match selected {
            Some((device, id)) => all_jobs::Selection::for_job(device, id),
            None => all_jobs::Selection::first(app),
        });
        overview
    }

    pub(crate) fn invalidate_pointer(&mut self) {
        self.bounds.set(Rect::default());
        self.last_click = None;
        if let Some((_, _, prior)) = self.dragging.take() {
            self.sizes = prior;
        }
    }

    fn selection<'a>(&self, app: &'a App) -> Selection<'a> {
        let projects = || project_slots(&app.project, &app.saved_projects).enumerate();
        let (project_index, (slot, project)) = projects()
            .find(|(_, (_, project))| project.order == self.project)
            .unwrap_or_else(|| projects().find(|(_, (slot, _))| slot.is_none()).unwrap());
        let workspace = project
            .workspaces
            .iter()
            .position(|w| w.instance == self.workspace)
            .unwrap_or_else(|| project.active.min(project.workspaces.len() - 1));
        let work = &project.workspaces[workspace];
        let session = work
            .sessions
            .iter()
            .position(|s| Some(s.id) == self.session)
            .or_else(|| {
                (!work.sessions.is_empty()).then(|| work.selected.min(work.sessions.len() - 1))
            });
        Selection {
            target: Target {
                slot,
                workspace,
                session,
            },
            project_index,
            project,
            workspace: work,
            session: session.map(|i| &work.sessions[i]),
        }
    }

    fn column(&self, selected: &Selection<'_>) -> Column {
        if self.column == Column::Session && selected.workspace.sessions.len() <= 1 {
            Column::Workspace
        } else {
            self.column
        }
    }

    fn enter(&mut self, selected: &Selection<'_>, activate: bool) -> Action {
        match self.column(selected) {
            Column::Project => self.column = Column::Workspace,
            Column::Workspace if selected.workspace.sessions.len() > 1 => {
                self.column = Column::Session
            }
            _ if activate => return Action::Open(selected.target),
            _ => {}
        }
        Action::None
    }

    fn choose_row(&mut self, app: &App, selected: &Selection<'_>, column: Column, index: usize) {
        let workspace = match column {
            Column::Project => {
                let Some((_, project)) =
                    project_slots(&app.project, &app.saved_projects).nth(index)
                else {
                    return;
                };
                self.project = project.order;
                if project.order == app.project.order {
                    self.workspace = app.focused().instance;
                    self.session = app.focused_session().map(|session| session.id);
                    return;
                }
                &project.workspaces[project.active]
            }
            Column::Workspace => {
                let Some(workspace) = selected.project.workspaces.get(index) else {
                    return;
                };
                workspace
            }
            Column::Session => {
                self.session = selected
                    .workspace
                    .sessions
                    .get(index)
                    .map(|session| session.id);
                return;
            }
        };
        self.workspace = workspace.instance;
        self.session = workspace
            .sessions
            .get(workspace.selected)
            .map(|session| session.id);
    }

    fn move_by(&mut self, app: &App, column: Column, delta: isize) {
        let selected = self.selection(app);
        let (index, count) = selected.range(app, column);
        if count > 0 {
            self.choose_row(
                app,
                &selected,
                column,
                index.saturating_add_signed(delta).min(count - 1),
            );
        }
    }

    pub fn key(&mut self, app: &App, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        self.last_click = None;
        if let Some(offset) = &mut self.help {
            let page = usize::from(self.bounds.get().height.saturating_sub(5).max(1));
            let max = help_entries(app).len().saturating_sub(page);
            *offset = (*offset).min(max);
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | '?') => self.help = None,
                KeyCode::Down | KeyCode::Char('j') => *offset = offset.saturating_add(1).min(max),
                KeyCode::Up | KeyCode::Char('k') => *offset = offset.saturating_sub(1),
                KeyCode::PageDown => *offset = offset.saturating_add(page).min(max),
                KeyCode::PageUp => *offset = offset.saturating_sub(page),
                KeyCode::End | KeyCode::Char('G') => *offset = max,
                KeyCode::Home | KeyCode::Char('g') => *offset = 0,
                _ => {}
            }
            return Action::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return if key.code == KeyCode::Char('c') {
                Action::Dismiss
            } else {
                Action::None
            };
        }
        if key.code == KeyCode::Char('a') && key.kind == KeyEventKind::Press {
            self.toggle_all_jobs(app);
            return Action::None;
        }
        if let Some(selection) = &self.all_jobs {
            let rows = all_jobs::Rows::new(app, selection);
            return self.all_jobs_key(app, &rows, key);
        }
        if let Some(rows) = self.linked_rows(app) {
            return self.linked_key(app, &rows, key);
        }
        let selected = self.selection(app);
        let column = self.column(&selected);
        if self.dragging.take().is_some() {
            self.sizes = app.overview_sizes;
        }
        if self.resizing.is_some() || key.code == KeyCode::Char('z') {
            let layout = self.layout(app, &selected, self.bounds.get());
            return self.resize_key(key, &layout);
        }
        match key.code {
            KeyCode::Char('[' | ']') if !app.chat_strip.peers.is_empty() => {
                self.cycle_view(app, key.code == KeyCode::Char('['));
            }
            KeyCode::Esc | KeyCode::Char('q') if self.tools_focused => {
                if !self.tools.back(&selected) {
                    self.tools_focused = false;
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => return Action::Dismiss,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('t')
                if key.kind == KeyEventKind::Press =>
            {
                self.tools_focused = !self.tools_focused;
                if self.tools_focused {
                    return self.tools.on_focus(&selected);
                }
            }
            KeyCode::Char('?') => self.help = Some(0),
            KeyCode::Char('p') => self.preview = !self.preview,
            KeyCode::Char('v')
                if key.kind == KeyEventKind::Press
                    && self.layout(app, &selected, self.bounds.get()).can_split =>
            {
                return Action::ToggleSidebar;
            }
            _ if self.tools_focused => {
                let layout = self.layout(app, &selected, self.bounds.get());
                return self.tools.key(key, &selected, self.sizes, layout.tools);
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_by(app, column, -1),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(app, column, 1),
            KeyCode::Home => self.move_by(app, column, isize::MIN),
            KeyCode::End => self.move_by(app, column, isize::MAX),
            KeyCode::Left | KeyCode::Char('h') => {
                self.column = match column {
                    Column::Project | Column::Workspace => Column::Project,
                    Column::Session => Column::Workspace,
                }
            }
            KeyCode::Right | KeyCode::Char('l') => return self.enter(&selected, false),
            KeyCode::Enter => return self.enter(&selected, true),
            KeyCode::Char('c') => return Action::Create(column, selected.target),
            KeyCode::Char('r') => return Action::Rename(column, selected.target),
            KeyCode::Char('x') => return Action::Close(column, selected.target),
            KeyCode::Char('m') => return Action::Move(selected.target),
            KeyCode::Char('d') => return Action::Clean(selected.target),
            _ => {}
        }
        Action::None
    }

    fn resize_key(&mut self, key: KeyEvent, layout: &Layout) -> Action {
        let mut rails = layout
            .rails
            .iter()
            .flatten()
            .copied()
            .filter(|r| r.movable());
        let first = rails.clone().next().map(|r| r.boundary);
        let Some(current) = self.resizing else {
            if key.kind == KeyEventKind::Press {
                self.resizing = first;
            }
            return Action::None;
        };
        if matches!(
            key.code,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q' | 'z')
        ) {
            if key.kind == KeyEventKind::Press {
                self.resizing = None;
            }
            return Action::None;
        }
        let Some(rail) = rails.clone().find(|r| r.boundary == current) else {
            self.resizing = first;
            return Action::None;
        };
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                let next = if key.code == KeyCode::BackTab
                    || key.modifiers.contains(KeyModifiers::SHIFT)
                {
                    rails
                        .clone()
                        .take_while(|r| r.boundary != current)
                        .last()
                        .or_else(|| rails.next_back())
                } else {
                    rails.find(|r| r.boundary == current);
                    rails.next()
                };
                self.resizing = next.map(|r| r.boundary).or(first);
            }
            KeyCode::Char('0') => {
                self.sizes.reset(current);
                return Action::Resize(self.sizes);
            }
            _ => {
                let horizontal = current.horizontal();
                let step: i16 = match key.code {
                    KeyCode::Up if horizontal => -1,
                    KeyCode::Down if horizontal => 1,
                    KeyCode::Left if !horizontal => -2,
                    KeyCode::Right if !horizontal => 2,
                    _ => return Action::None,
                };
                rail.move_to(&mut self.sizes, rail.at().saturating_add_signed(step));
                return Action::Resize(self.sizes);
            }
        }
        Action::None
    }

    pub fn mouse(&mut self, app: &App, event: MouseEvent) -> Action {
        let bounds = self.bounds.get();
        if !dashboard_fits(bounds) {
            return Action::None;
        }
        if let Some(offset) = &mut self.help {
            let max = help_entries(app)
                .len()
                .saturating_sub(usize::from(bounds.height.saturating_sub(5).max(1)));
            *offset = (*offset).min(max);
            match event.kind {
                MouseEventKind::ScrollDown => *offset = offset.saturating_add(3).min(max),
                MouseEventKind::ScrollUp => *offset = offset.saturating_sub(3),
                _ => {}
            }
            return Action::None;
        }
        let point = Position::new(event.column, event.row);
        if let Some(selection) = &self.all_jobs {
            let rows = all_jobs::Rows::new(app, selection);
            return self.all_jobs_mouse(app, &rows, point, event);
        }
        if let Some(rows) = self.linked_rows(app) {
            let layout = rows.layout(app, bounds, self.preview);
            if self.click_view(app, &layout, point, event) {
                return Action::None;
            }
            if layout.footer.contains(point)
                && event.kind == MouseEventKind::Down(MouseButton::Left)
            {
                let mut key = None;
                linked_shortcuts(
                    &layout,
                    rows.interactive_job(app).is_some(),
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
            self.linked_mouse(&rows, layout.linked_rows, point, event);
            return Action::None;
        }
        let selected = self.selection(app);
        let layout = self.layout(app, &selected, bounds);
        if self.click_view(app, &layout, point, event) {
            return Action::None;
        }
        if let Some((boundary, original_bounds, prior)) = self.dragging {
            if original_bounds == bounds
                && let Some(rail) = layout
                    .rails
                    .into_iter()
                    .flatten()
                    .find(|r| r.boundary == boundary)
                && matches!(
                    event.kind,
                    MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                )
            {
                rail.move_to(&mut self.sizes, rail.coordinate(point));
                if event.kind == MouseEventKind::Up(MouseButton::Left) {
                    self.dragging = None;
                    return Action::Resize(self.sizes);
                }
                return Action::None;
            }
            self.sizes = prior;
            self.dragging = None;
            if event.kind != MouseEventKind::Down(MouseButton::Left) {
                return Action::None;
            }
        }
        if event.kind == MouseEventKind::Down(MouseButton::Left) {
            let keyboard_resize = self.resizing.take().is_some();
            if let Some(rail) = layout
                .rails
                .into_iter()
                .flatten()
                .find(|r| r.movable() && r.rect.contains(point))
            {
                self.dragging = Some((rail.boundary, bounds, self.sizes));
                self.last_click = None;
                return Action::None;
            }
            if keyboard_resize {
                return Action::None;
            }
        } else if self.resizing.is_some() {
            return Action::None;
        }
        if layout.footer.contains(point) && event.kind == MouseEventKind::Down(MouseButton::Left) {
            let mut key = None;
            shortcuts(
                &layout,
                selected.project.repository.is_some(),
                self.tools_focused,
                !app.chat_strip.peers.is_empty(),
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
        if layout.tools.contains(point) {
            self.last_click = None;
            if matches!(
                event.kind,
                MouseEventKind::Down(MouseButton::Left)
                    | MouseEventKind::ScrollDown
                    | MouseEventKind::ScrollUp
            ) {
                let was_focused = self.tools_focused;
                self.tools_focused = true;
                let action = self.tools.mouse(event, layout.tools, &selected, self.sizes);
                if action == Action::None && !was_focused {
                    return self.tools.on_focus(&selected);
                }
                return action;
            }
            return Action::None;
        }
        for column in Column::ALL {
            let i = column as usize;
            if layout.heads[i].contains(point)
                && matches!(event.kind, MouseEventKind::Down(MouseButton::Left))
            {
                self.column = column;
                self.tools_focused = false;
                self.last_click = None;
                return Action::None;
            }
            let area = layout.rows[i];
            if !area.contains(point) {
                continue;
            }
            match event.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.last_click = None;
                    self.column = column;
                    self.tools_focused = false;
                    self.move_by(
                        app,
                        column,
                        if event.kind == MouseEventKind::ScrollUp {
                            -1
                        } else {
                            1
                        },
                    );
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    self.column = column;
                    self.tools_focused = false;
                    let (current, count) = selected.range(app, column);
                    let index =
                        list_start(current, count, area.height) + usize::from(point.y - area.y);
                    if index >= count {
                        break;
                    }
                    self.choose_row(app, &selected, column, index);
                    let now = Instant::now();
                    if self.last_click.is_some_and(|(prior, row, time)| {
                        prior == column
                            && row == index
                            && now.duration_since(time) <= Duration::from_millis(450)
                    }) {
                        self.last_click = None;
                        return self.enter(&self.selection(app), true);
                    }
                    self.last_click = Some((column, index, now));
                }
                _ => {}
            }
            break;
        }
        Action::None
    }

    fn layout(&self, app: &App, selected: &Selection<'_>, bounds: Rect) -> Layout {
        let counts = Column::ALL.map(|col| selected.range(app, col).1);
        Layout::new(
            bounds,
            self.preview,
            self.column(selected),
            counts,
            app.overview_sidebar,
            self.tools_focused,
            self.sizes,
        )
    }

    pub fn animating(&self) -> bool {
        self.motion.running.get()
    }

    pub fn preview_pane<'a>(&self, app: &'a App) -> Option<&'a Session> {
        if !self.preview || self.help.is_some() || self.remote.is_some() || self.all_jobs.is_some()
        {
            return None;
        }
        let selected = self.selection(app);
        let bounds = self.bounds.get();
        if !bounds.is_empty() && self.layout(app, &selected, bounds).preview.is_empty() {
            return None;
        }
        selected.session
    }

    pub fn preview_output(&self, app: &App, id: u64) -> bool {
        if self.preview_session(app) != Some(id) {
            return false;
        }
        if app.window_focused && app.alert.is_none() {
            self.motion.output.set(Some((id, Instant::now())));
        }
        true
    }

    pub fn preview_session(&self, app: &App) -> Option<u64> {
        self.preview_pane(app).map(|session| session.id)
    }
}

impl Selection<'_> {
    fn range(&self, app: &App, column: Column) -> (usize, usize) {
        match column {
            Column::Project => (self.project_index, app.saved_projects.len() + 1),
            Column::Workspace => (self.target.workspace, self.project.workspaces.len()),
            Column::Session => (
                self.target.session.unwrap_or(0),
                self.workspace.sessions.len(),
            ),
        }
    }
}

fn list_start(selected: usize, count: usize, visible: u16) -> usize {
    let visible = usize::from(visible);
    selected
        .saturating_sub(visible / 2)
        .min(count.saturating_sub(visible))
}

#[derive(Clone, Copy)]
struct Theme {
    primary: Style,
    muted: Style,
    accent: Style,
    rule: Style,
    palette: Option<crate::kitty::WindowColors>,
}

impl Theme {
    fn for_window(app: &App) -> Self {
        let palette = app
            .window_colors
            .filter(|_| !crossterm::style::Colored::ansi_color_disabled_memoized());
        let primary = Style::default();
        let Some(colors) = palette else {
            return Self {
                primary,
                muted: primary.dim(),
                accent: primary.bold(),
                rule: primary.dim(),
                palette,
            };
        };
        let [r, g, b] = colors.background.map(u32::from);
        let light = 299 * r + 587 * g + 114 * b >= 128_000;
        let phosphor = crate::kitty::WindowColors {
            foreground: if light { [25, 98, 77] } else { [137, 221, 182] },
            background: colors.foreground,
        };
        Self {
            primary,
            muted: primary.fg(ui::tab_color(colors, 165)),
            accent: primary.fg(ui::tab_color(phosphor, 204)),
            rule: primary.fg(ui::tab_color(colors, 58)),
            palette,
        }
    }
}

fn write(frame: &mut Frame, area: Rect, text: &str, style: Style) {
    if !area.is_empty() {
        frame
            .buffer_mut()
            .set_stringn(area.x, area.y, text, usize::from(area.width), style);
    }
}

fn rule(frame: &mut Frame, area: Rect, style: Style) {
    for x in area.x..area.right() {
        frame.buffer_mut()[(x, area.y)]
            .set_symbol("─")
            .set_style(style);
    }
}

#[derive(Clone, Default)]
struct Motion {
    focus: Cell<Option<(Target, Column, bool)>>,
    moved: Cell<Option<Instant>>,
    running: Cell<bool>,
    output: Cell<Option<(u64, Instant)>>,
}

impl Motion {
    fn stop(&self) {
        self.moved.set(None);
        self.output.set(None);
        self.running.set(false);
    }

    /// A short afterglow follows actual PTY output. When the stream goes quiet, it sleeps.
    fn activity(&self, selected: Option<u64>, now: Instant) -> (Option<usize>, Option<Duration>) {
        let Some((id, last)) = self.output.get() else {
            return (None, None);
        };
        if Some(id) != selected {
            self.output.set(None);
            return (None, None);
        }
        const STEP: Duration = Duration::from_millis(80);
        let elapsed = now.saturating_duration_since(last);
        let phase = (elapsed.as_millis() / STEP.as_millis()) as usize;
        if phase >= 4 {
            self.output.set(None);
            return (None, None);
        }
        (Some(phase), Some(STEP * (phase as u32 + 1) - elapsed))
    }

    fn selection_elapsed(
        &self,
        focus: (Target, Column, bool),
        now: Instant,
        animate: bool,
    ) -> Duration {
        let previous = self.focus.replace(Some(focus));
        if !animate {
            self.stop();
        } else if previous != Some(focus) {
            self.moved.set(Some(now));
        }
        self.moved.get().map_or(ui::TAB_REVEAL, |at| {
            now.saturating_duration_since(at).min(ui::TAB_REVEAL)
        })
    }
}

fn header(frame: &mut Frame, app: &App, layout: &Layout, theme: Theme) {
    let area = layout.header;
    write(frame, area, "▎", theme.accent);
    write(
        frame,
        Rect::new(area.x + 2, area.y, area.width.saturating_sub(2), 1),
        "Workspace overview",
        theme.primary.bold(),
    );
    if area.width >= 59 {
        let terminal = app
            .focused_session()
            .map(session_label)
            .unwrap_or_else(|| "Terminal".into());
        let context = format!("{} · {terminal}", app.project.name);
        let limit = usize::from(area.width.saturating_sub(37));
        let title = if context.width() > limit {
            ui::middle_ellipsis(&context, limit)
        } else {
            context
        };
        let pos = area.right() - title.width() as u16;
        write(
            frame,
            Rect::new(pos - 10, area.y, 9, 1),
            "Terminal",
            theme.muted,
        );
        write(
            frame,
            Rect::new(pos, area.y, area.right() - pos, 1),
            &title,
            theme.primary,
        );
    }
    rule(frame, layout.separator, theme.rule);
}

/// Render and hit-test the same footer spans, including after a terminal resize.
fn shortcuts(
    layout: &Layout,
    git: bool,
    tools_focused: bool,
    linked_views: bool,
    mut visit: impl FnMut(Rect, &str, &str),
) {
    let area = layout.footer;
    let show_back = area.width >= 26;
    let end = area.right().saturating_sub(if show_back { 16 } else { 6 });
    let mut x = area.x;
    let mut add = |key: &str, label: &str| {
        let width = (key.width() + 1 + label.width()) as u16;
        if width <= end.saturating_sub(x) {
            visit(Rect::new(x, area.y, width, 1), key, label);
            x = x.saturating_add(width + 2);
        }
    };
    add("a", "All jobs");
    if linked_views {
        add("]", "device");
    }
    if tools_focused {
        if area.width >= 59 {
            add("←→", "category");
            add("↑↓", "select");
        }
        add("Enter", "run");
        if area.width >= 48 {
            add("t", "browse");
        }
    } else {
        if area.width >= 67 {
            add("↑↓", "browse");
            add("←→", "level");
        }
        if area.width >= 38 {
            add("Enter", "open");
        }
        add("t", "tools");
        if area.width >= 105 {
            add("c", "create");
            add("r", "rename");
            add("m", "move");
        }
        if area.width >= 54 {
            add("x", "close");
        }
        if git {
            add("d", "clean");
        }
        if layout.can_split {
            add("v", "layout");
        }
        if area.width >= 58 {
            add("p", "preview");
        }
    }
    if layout.rails.iter().flatten().any(|r| r.movable()) {
        add("z", "resize");
    }
    visit(Rect::new(end, area.y, 6, 1), "?", "keys");
    if show_back {
        visit(Rect::new(end + 8, area.y, 8, 1), "Esc", "back");
    }
}

fn linked_shortcuts(layout: &Layout, interactive: bool, mut visit: impl FnMut(Rect, &str, &str)) {
    let area = layout.footer;
    let mut x = area.x;
    for (key, label) in [
        ("m", "Offload here"),
        ("a", "All jobs"),
        ("]", "device"),
        ("↑↓", "browse"),
        ("Enter", "open"),
        ("p", "preview"),
        ("v", "layout"),
        ("?", "keys"),
        ("Esc", "back"),
    ] {
        if (key == "v" && !layout.can_split) || (!interactive && matches!(key, "Enter" | "m")) {
            continue;
        }
        let width = (key.width() + 1 + label.width()) as u16;
        if width <= area.right().saturating_sub(x) {
            visit(Rect::new(x, area.y, width, 1), key, label);
            x = x.saturating_add(width + 2);
        }
    }
}

fn draw_shortcut(frame: &mut Frame, area: Rect, key: &str, action: &str, theme: Theme) {
    if key == "m" {
        write(
            frame,
            area,
            &format!("{key} {action}"),
            theme.accent.bold().reversed(),
        );
        return;
    }
    let width = key.width() as u16;
    write(frame, Rect { width, ..area }, key, theme.primary.bold());
    write(
        frame,
        Rect::new(area.x + width + 1, area.y, area.width - width - 1, 1),
        action,
        theme.muted,
    );
}

fn shortcut_key(key: &str) -> Option<KeyCode> {
    match key {
        "Enter" => Some(KeyCode::Enter),
        "Esc" => Some(KeyCode::Esc),
        _ if key.len() == 1 => Some(KeyCode::Char(key.as_bytes()[0] as char)),
        _ => None,
    }
}

fn navigation(
    frame: &mut Frame,
    app: &App,
    selected: &Selection<'_>,
    layout: &Layout,
    focus: Option<Column>,
    theme: Theme,
    elapsed: Duration,
) -> Option<Duration> {
    let mut tick = None;
    for column in Column::ALL {
        let i = column as usize;
        let heading = layout.heads[i];
        if heading.is_empty() {
            continue;
        }
        let rows = layout.rows[i];
        let active = focus == Some(column);
        let (index, count) = selected.range(app, column);
        let name = column.name();
        let heading_style = if active {
            theme.accent.bold()
        } else {
            theme.muted
        };
        if layout.compact {
            write(frame, heading, name, heading_style);
            // Keep the active level distinct even when the terminal has a single text color.
            if active && heading.width > name.width() as u16 {
                write(
                    frame,
                    Rect::new(heading.x + name.width() as u16, heading.y, 1, 1),
                    "▾",
                    heading_style,
                );
            }
        } else {
            let count = if count > usize::from(rows.height) {
                format!("{} / {count}", index + 1)
            } else {
                count.to_string()
            };
            let space = heading
                .width
                .saturating_sub((name.width() + count.width() + 2) as u16);
            write(frame, heading, name, heading_style.bold());
            let line = Rect::new(heading.x + name.width() as u16 + 1, heading.y, space, 1);
            rule(frame, line, theme.rule);
            write(
                frame,
                Rect::new(
                    heading.right() - count.width() as u16,
                    heading.y,
                    count.width() as u16,
                    1,
                ),
                &count,
                theme.muted,
            );
        }
        if rows.is_empty() {
            continue;
        }
        let start = list_start(index, count, rows.height);
        let mut projects = project_slots(&app.project, &app.saved_projects).skip(start);
        for (row, y) in (start..count).zip(rows.y..rows.bottom()) {
            use std::borrow::Cow;
            let label: Cow<'_, str> = match column {
                Column::Project => {
                    let Some((_, project)) = projects.next() else {
                        break;
                    };
                    Cow::Borrowed(&project.name)
                }
                Column::Workspace => Cow::Borrowed(selected.project.workspaces[row].label()),
                Column::Session => Cow::Owned(session_label(&selected.workspace.sessions[row])),
            };
            let chosen = row == index;
            let region = Rect::new(rows.x, y, rows.width, 1);
            let mut max = rows.width.saturating_sub(3);
            let note = match column {
                Column::Workspace if max >= 18 => {
                    let work = &selected.project.workspaces[row];
                    if work.removing {
                        Some(Cow::Borrowed("removing"))
                    } else if work.sessions.len() > 1 {
                        Some(Cow::Owned(format!("{} sessions", work.sessions.len())))
                    } else {
                        None
                    }
                }
                Column::Session
                    if layout.rails[0].is_some_and(|r| r.boundary == Boundary::Projects) =>
                {
                    let state = ui::state_name(&selected.workspace.sessions[row]);
                    (state != "unknown").then_some(Cow::Borrowed(state))
                }
                _ => None,
            };
            if let Some(note) = note {
                let width = note.width() as u16;
                max = max.saturating_sub(width + 1);
                write(
                    frame,
                    Rect::new(rows.right() - width - 1, y, width, 1),
                    &note,
                    theme.muted,
                );
            }
            let label = if label.width() > usize::from(max) {
                Cow::Owned(ui::middle_ellipsis(&label, usize::from(max)))
            } else {
                label
            };
            write(
                frame,
                Rect::new(rows.x + 2, y, max, 1),
                &label,
                if chosen {
                    theme.primary.bold()
                } else {
                    theme.primary
                },
            );
            if chosen {
                write(
                    frame,
                    region,
                    if active { "▎" } else { "›" },
                    if active { theme.primary } else { theme.muted },
                );
                if active {
                    tick = ui::paint_tab_reveal(frame.buffer_mut(), region, theme.palette, elapsed);
                }
            }
        }
    }
    tick
}

fn dashboard_fits(bounds: Rect) -> bool {
    bounds.height >= 3 && bounds.width >= 18
}

pub fn draw(frame: &mut Frame, app: &App, overview: &Overview) -> Option<Duration> {
    let bounds = frame.area();
    overview.bounds.set(bounds);
    if bounds.is_empty() {
        overview.motion.stop();
        return None;
    }
    let theme = Theme::for_window(app);
    if !dashboard_fits(bounds) {
        overview.motion.stop();
        write(frame, bounds, "Workspace overview", theme.primary.bold());
        return None;
    }
    if let Some(offset) = overview.help {
        overview.motion.stop();
        preview::help(frame, bounds, offset, theme, help_entries(app));
        return None;
    }
    if let Some(selection) = &overview.all_jobs {
        overview.motion.stop();
        let rows = all_jobs::Rows::new(app, selection);
        rows.draw(frame, app, overview, bounds, theme);
        return None;
    }
    if let Some(rows) = overview.linked_rows(app) {
        overview.motion.stop();
        let layout = rows.layout(app, bounds, overview.preview);
        header(frame, app, &layout, theme);
        overview.draw_tabs(frame, app, layout.separator, theme);
        rows.draw(frame, app, &layout, theme);
        linked_shortcuts(
            &layout,
            rows.interactive_job(app).is_some(),
            |area, key, action| draw_shortcut(frame, area, key, action, theme),
        );
        return None;
    }
    let selected = overview.selection(app);
    let focus = overview.column(&selected);
    let layout = overview.layout(app, &selected, bounds);
    let now = Instant::now();
    let moved = overview.motion.selection_elapsed(
        (selected.target, focus, overview.preview),
        now,
        app.window_focused && app.alert.is_none(),
    );
    header(frame, app, &layout, theme);
    overview.draw_tabs(frame, app, layout.separator, theme);
    let selection_tick = navigation(
        frame,
        app,
        &selected,
        &layout,
        (!overview.tools_focused).then_some(focus),
        theme,
        moved,
    );
    let (activity, activity_tick) = overview.motion.activity(
        selected
            .session
            .filter(|_| !layout.preview.is_empty())
            .map(|s| s.id),
        now,
    );
    preview::draw(frame, layout.preview, &selected, theme, activity);
    if !layout.tools.is_empty() {
        overview
            .tools
            .draw(frame, layout.tools, &selected, app, theme, overview);
    }
    let active = overview.dragging.map(|d| d.0).or(overview.resizing);
    for rail in layout.rails.into_iter().flatten() {
        draw_rail(frame, rail, active == Some(rail.boundary), theme);
    }
    if let Some(boundary) = overview.resizing {
        let text = if layout.footer.width >= 76 {
            format!(
                "Resize {}   ←↑↓→ adjust   Tab next divider   0 reset   Esc done",
                boundary.label()
            )
        } else {
            format!("{}  ↔↕ move  Tab next  Esc done", boundary.label())
        };
        write(frame, layout.footer, &text, theme.accent);
    } else {
        shortcuts(
            &layout,
            selected.project.repository.is_some(),
            overview.tools_focused,
            !app.chat_strip.peers.is_empty(),
            |area, key, action| draw_shortcut(frame, area, key, action, theme),
        );
    }
    overview.motion.running.set(selection_tick.is_some());
    selection_tick.into_iter().chain(activity_tick).min()
}

fn draw_rail(frame: &mut Frame, rail: Rail, active: bool, theme: Theme) {
    let rect = rail.rect;
    let horizontal = rail.boundary.horizontal();
    let length = if horizontal { rect.width } else { rect.height };
    let ink = if active { theme.accent } else { theme.muted };
    for n in 0..length {
        let (x, y) = if horizontal {
            (rect.x + n, rect.y)
        } else {
            (rect.x, rect.y + n)
        };
        let cell = &mut frame.buffer_mut()[(x, y)];
        // The Tools title, workspace name and pagination already share this rule.
        if rail.boundary == Boundary::Tools && cell.symbol() != "─" {
            continue;
        }
        let grip =
            rail.movable() && n >= length / 2 && n < length / 2 + if horizontal { 3 } else { 1 };
        if matches!(
            rail.boundary,
            Boundary::ProjectRows | Boundary::WorkspaceRows | Boundary::SidebarWorkspaceRows
        ) && !active
            && !grip
        {
            continue;
        }
        let glyph = match (horizontal, grip) {
            (true, true) => "━",
            (true, false) => "─",
            (false, true) => "┃",
            (false, false) => "│",
        };
        cell.set_symbol(glyph)
            .set_style(if active || grip { ink } else { theme.rule });
    }
}

fn session_label(session: &Session) -> String {
    format!(
        "{} #{}",
        session.label.as_deref().unwrap_or(&session.kind),
        session.id
    )
}

const HELP: &[(&str, &str)] = &[
    ("↑ / k", "Previous entry"),
    ("↓ / j", "Next entry"),
    ("← / h", "Parent column"),
    ("→ / l", "Child column"),
    ("Enter", "Enter or open"),
    ("Home / End", "First / last entry"),
    ("c", "Create"),
    ("r", "Rename"),
    ("x", "Close the selected item in Crit"),
    (
        "m",
        "Offload this chat to a paired device, or bring a paired device's chat here",
    ),
    ("d", "Clean worktrees in the selected project"),
    ("v", "Switch sidebar layout in wide windows"),
    ("p", "Toggle preview"),
    ("t / Tab", "Switch between workspace browsing and tools"),
    ("← → / ↑ ↓", "Choose a tool category or action"),
    ("Drag divider", "Resize adjacent panels"),
    ("z", "Resize panels with arrows, Tab selects a divider"),
    ("0 / Esc", "Reset selected divider / finish resizing"),
    ("?", "Keyboard help"),
    ("q / Esc", "Return to terminal"),
    ("Click", "Select entry"),
    ("Double-click", "Enter or open"),
    ("Scroll", "Move selection"),
    ("a", "Toggle All jobs"),
    ("[ / ]", "Switch devices"),
];

fn help_entries(app: &App) -> &'static [(&'static str, &'static str)] {
    &HELP[..HELP.len() - usize::from(app.chat_strip.peers.is_empty())]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_layout_keeps_all_visible_hit_targets_inside_the_window() {
        for (width, height) in [(30, 10), (38, 16), (80, 24), (96, 10), (120, 24), (160, 40)] {
            for preview in [true, false] {
                for counts in [[1, 1, 1], [65536, 21, 14]] {
                    for active in Column::ALL {
                        if active == Column::Session && counts[2] < 2 {
                            continue;
                        }
                        let bounds = Rect::new(0, 0, width, height);
                        let layout = Layout::new(
                            bounds,
                            preview,
                            active,
                            counts,
                            false,
                            false,
                            Sizes::default(),
                        );
                        assert!(!layout.rows[active as usize].is_empty());
                        assert_eq!(layout.preview.is_empty(), !preview);
                        for area in layout.heads.into_iter().chain(layout.rows).chain([
                            layout.preview,
                            layout.footer,
                            layout.header,
                        ]) {
                            assert_eq!(area.intersection(bounds), area);
                            if !area.is_empty() && area != layout.preview {
                                assert!(area.intersection(layout.preview).is_empty());
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tools_share_large_windows_without_moving_click_targets_and_fit_small_ones() {
        let large = Rect::new(0, 0, 160, 38);
        let normal = Layout::new(
            large,
            true,
            Column::Project,
            [20, 8, 3],
            false,
            false,
            Sizes::default(),
        );
        let focused = Layout::new(
            large,
            true,
            Column::Project,
            [20, 8, 3],
            false,
            true,
            Sizes::default(),
        );
        assert_eq!(normal.tools, focused.tools);
        assert!(normal.tools.height >= 10 && normal.preview.height >= 10);
        assert!(normal.tools.intersection(normal.preview).is_empty());
        for area in normal
            .heads
            .into_iter()
            .chain(normal.rows)
            .chain(normal.rails[..2].iter().flatten().map(|r| r.rect))
        {
            assert!(area.intersection(normal.tools).is_empty());
        }
        let small = Rect::new(0, 0, 30, 10);
        let browsing = Layout::new(
            small,
            true,
            Column::Workspace,
            [20, 8, 3],
            false,
            false,
            Sizes::default(),
        );
        let tools = Layout::new(
            small,
            true,
            Column::Workspace,
            [20, 8, 3],
            false,
            true,
            Sizes::default(),
        );
        assert!(browsing.tools.is_empty());
        assert!(tools.preview.is_empty() && tools.rows.iter().all(|r| r.is_empty()));
        assert!(tools.tools.height >= 5);
    }

    #[test]
    fn wide_layout_can_keep_the_sidebar_and_retains_a_readable_preview() {
        let bounds = Rect::new(0, 0, 140, 28);
        let columns = Layout::new(
            bounds,
            true,
            Column::Project,
            [30, 8, 5],
            false,
            false,
            Sizes::default(),
        );
        let sidebar = Layout::new(
            bounds,
            true,
            Column::Project,
            [30, 8, 5],
            true,
            false,
            Sizes::default(),
        );
        assert!(columns.can_split && sidebar.can_split);
        assert!(columns.preview.width >= 70);
        assert_eq!(columns.heads[0].y, columns.heads[1].y);
        assert!(columns.rows[0].right() < columns.heads[1].x);
        assert!(columns.rows[0].height > sidebar.rows[0].height);
        assert_eq!(columns.heads[1].x, columns.heads[2].x);
        assert_eq!(sidebar.heads[0].x, sidebar.heads[1].x);
        assert!(columns.preview.width < sidebar.preview.width);
        for bounds in [Rect::new(0, 0, 139, 28), Rect::new(0, 0, 160, 10)] {
            let layout = Layout::new(
                bounds,
                true,
                Column::Project,
                [30, 8, 5],
                false,
                false,
                Sizes::default(),
            );
            assert!(!layout.can_split);
            assert!(
                !layout.rails[..2]
                    .iter()
                    .flatten()
                    .any(|r| r.boundary == Boundary::Projects)
            );
        }
    }

    #[test]
    fn compact_levels_share_a_preview_origin_and_lists_keep_neighbors_in_view() {
        let bounds = Rect::new(0, 0, 80, 30);
        let layouts = Column::ALL
            .map(|col| Layout::new(bounds, true, col, [4, 3, 2], false, false, Sizes::default()));
        assert!(layouts.iter().all(|l| l.preview == layouts[0].preview));
        assert_eq!(list_start(0, 31, 5), 0);
        assert_eq!(list_start(9, 31, 5), 7);
        assert_eq!(list_start(30, 31, 5), 26);
        assert_eq!(list_start(3, 4, 8), 0);
    }

    #[test]
    fn preview_activity_expires_and_cannot_leak_to_another_session() {
        let motion = Motion::default();
        let now = Instant::now();
        motion.output.set(Some((3, now)));
        assert_eq!(
            motion.activity(Some(3), now),
            (Some(0), Some(Duration::from_millis(80)))
        );
        assert_eq!(
            motion.activity(Some(3), now + Duration::from_millis(170)),
            (Some(2), Some(Duration::from_millis(70)))
        );
        assert_eq!(
            motion.activity(Some(3), now + Duration::from_millis(320)),
            (None, None)
        );
        motion.output.set(Some((3, now)));
        assert_eq!(motion.activity(Some(4), now), (None, None));
        assert_eq!(motion.activity(Some(3), now), (None, None));
    }
}
