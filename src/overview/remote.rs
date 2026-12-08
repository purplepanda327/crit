use super::*;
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

impl RemoteJob {
    pub(crate) fn status(&self) -> String {
        if self.reachable {
            format!("{} · {}", self.owner, self.state)
        } else {
            format!("Waiting for {}", self.owner)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum View {
    Personal,
    Work,
}

impl View {
    fn of(job: &RemoteJob) -> Self {
        if job.work { Self::Work } else { Self::Personal }
    }
}

#[derive(Clone)]
pub(super) enum Selection {
    View(View),
    Job(String),
}

fn tabs(jobs: &[RemoteJob]) -> impl DoubleEndedIterator<Item = Option<View>> + Clone {
    let personal = jobs.iter().any(|job| !job.work);
    let work = jobs.iter().any(|job| job.work);
    [
        (None, true),
        (Some(View::Personal), personal),
        (Some(View::Work), work),
    ]
    .into_iter()
    .filter_map(|(view, has_rows)| has_rows.then_some(view))
}

fn tab_areas(
    jobs: &[RemoteJob],
    separator: Rect,
) -> impl Iterator<Item = (Option<View>, Rect, &'static str)> {
    let mut x = separator.x;
    tabs(jobs).map(move |view| {
        let label = match view {
            None if separator.width < 19 => "L",
            None => "Local",
            Some(View::Personal) => "Personal",
            Some(View::Work) => "Work",
        };
        let area = Rect::new(x, separator.y, label.len() as u16, 1);
        x = area.right() + 1;
        (view, area, label)
    })
}

pub(super) fn draw_tabs(
    frame: &mut Frame,
    jobs: &[RemoteJob],
    area: Rect,
    active: Option<View>,
    theme: Theme,
) {
    if jobs.is_empty() {
        return;
    }
    for (view, area, label) in tab_areas(jobs, area) {
        let style = if view == active {
            theme.accent.bold().underlined()
        } else {
            theme.primary
        };
        write(frame, area, label, Style::reset().patch(style));
    }
}

/// Resolve by ID on every frame, so a reordered job or a job newly linked to work follows its own row.
pub(super) struct Rows<'a> {
    jobs: &'a [RemoteJob],
    view: View,
    index: Option<usize>,
    count: usize,
}

impl<'a> Rows<'a> {
    fn new(jobs: &'a [RemoteJob], selection: &Selection) -> Option<Self> {
        let (view, selected) = match selection {
            Selection::View(view) => (*view, None),
            Selection::Job(id) => (View::of(jobs.iter().find(|job| job.id == *id)?), Some(id)),
        };
        let mut count = 0;
        let mut index = None;
        for job in jobs.iter().filter(|job| View::of(job) == view) {
            if selected == Some(&job.id) {
                index = Some(count);
            }
            count += 1;
        }
        (count != 0).then_some(Self {
            jobs,
            view,
            index,
            count,
        })
    }

    fn jobs(&self) -> impl Iterator<Item = &'a RemoteJob> + '_ {
        self.jobs.iter().filter(|job| View::of(job) == self.view)
    }

    fn start(&self, area: Rect) -> usize {
        list_start(self.index.unwrap_or(0), self.count, area.height)
    }

    pub(super) fn layout(&self, app: &App, bounds: Rect, preview: bool) -> Layout {
        Layout::linked(bounds, preview, app.overview_sidebar, self.count)
    }

    pub(super) fn draw(&self, frame: &mut Frame, layout: &Layout, theme: Theme) {
        draw_tabs(frame, self.jobs, layout.separator, Some(self.view), theme);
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
            details(frame, layout.preview, job, theme);
        }
    }
}

fn details(frame: &mut Frame, area: Rect, job: &RemoteJob, theme: Theme) {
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
        Line::styled(
            if job.work {
                "Chat and terminal stay on the owner."
            } else {
                "Chat and terminal are on the owner. m moves the job here."
            },
            theme.muted,
        ),
    ]);
    frame.render_widget(
        Paragraph::new(lines)
            .style(theme.primary)
            .wrap(Wrap { trim: true }),
        area,
    );
}

impl Overview {
    pub(super) fn linked_rows<'a>(&self, app: &'a App) -> Option<Rows<'a>> {
        Rows::new(&app.remote_jobs, self.remote.as_ref()?)
    }

    pub(crate) fn reconcile_jobs(&mut self, jobs: &[RemoteJob], focus: (u64, u64, Option<u64>)) {
        if self
            .remote
            .as_ref()
            .is_some_and(|selection| match selection {
                Selection::View(view) => !jobs.iter().any(|job| View::of(job) == *view),
                Selection::Job(id) => !jobs.iter().any(|job| job.id == *id),
            })
        {
            self.remote = None;
            (self.project, self.workspace, self.session) = focus;
            self.column = Column::Project;
        }
    }

    fn switch_view(&mut self, app: &App, view: Option<View>) {
        self.remote = view.map(Selection::View);
        self.tools_focused = false;
        self.last_click = None;
        self.resizing = None;
        if self.dragging.take().is_some() {
            self.sizes = app.overview_sizes;
        }
        self.motion.stop();
    }

    pub(super) fn cycle_view(&mut self, app: &App, current: Option<View>, backwards: bool) {
        fn next(
            mut views: impl Iterator<Item = Option<View>> + Clone,
            current: Option<View>,
        ) -> Option<View> {
            let first = views.clone().next().flatten();
            views.find(|view| *view == current);
            views.next().unwrap_or(first)
        }
        let views = tabs(&app.remote_jobs);
        let view = if backwards {
            next(views.rev(), current)
        } else {
            next(views, current)
        };
        self.switch_view(app, view);
    }

    fn select_job(&mut self, rows: &Rows<'_>, index: usize) {
        if rows.index != Some(index)
            && let Some(job) = rows.jobs().nth(index)
        {
            self.remote = Some(Selection::Job(job.id.clone()));
        }
    }

    fn move_job(&mut self, rows: &Rows<'_>, delta: isize) {
        // The view itself sits one step above its first job.
        let index = rows.index.map_or(0, |index| index + 1);
        let next = index.saturating_add_signed(delta).min(rows.count);
        if next == 0 {
            self.remote = Some(Selection::View(rows.view));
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
            KeyCode::Char('[' | ']') => {
                self.cycle_view(app, Some(rows.view), key.code == KeyCode::Char('['))
            }
            KeyCode::Char('m') => {
                if let Some(job) = rows.index.and_then(|index| rows.jobs().nth(index)) {
                    return Action::Fetch(job.id.clone());
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_job(rows, -1),
            KeyCode::Down | KeyCode::Char('j') => self.move_job(rows, 1),
            KeyCode::Left | KeyCode::Char('h') => self.remote = Some(Selection::View(rows.view)),
            KeyCode::Right | KeyCode::Char('l') if rows.index.is_none() => self.select_job(rows, 0),
            KeyCode::Home => self.select_job(rows, 0),
            KeyCode::End => self.select_job(rows, rows.count - 1),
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
        if app.remote_jobs.is_empty() || event.kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }
        if let Some((view, _, _)) =
            tab_areas(&app.remote_jobs, layout.separator).find(|(_, area, _)| area.contains(point))
        {
            self.switch_view(app, view);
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
