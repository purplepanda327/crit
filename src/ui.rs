mod chat_menu;
mod new_tab;
pub(crate) mod picker;
mod quit;

use picker::{Ink, Panel, footer, line, option, write};

use crate::dialog_size::{DialogSizes, Layer as DialogLayer};
use crate::tiles::{Axis, Cut};
use crate::{
    app::{
        App, ChatStrip, Confirm, IntentDialog, LayoutMode, Modal, Pane, Project, ProjectPicker,
        Scrollbar, SettingsDialog, SplitDivider, TabHit, ViewerControls, Workspace, WorkspaceView,
        WorktreeHit, WorktreeHitAction, project_slots,
    },
    checks::{Phase, View},
    integration::AgentState,
    intent::Agent,
    keys::Action,
};
use anyhow::Result;
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Rect, Size},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Wrap},
};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const FG: Color = Color::Reset;
const BG: Color = Color::Reset;
const MUTED: Color = Color::Rgb(154, 165, 180);
const BORDER: Color = Color::Rgb(51, 62, 77);
const TOOLBAR: Color = Color::Reset;
const CHROME_MUTED: Color = Color::Rgb(176, 169, 178);
const PANE_EDGE_DIM: Color = Color::Rgb(53, 48, 53);
const SURFACE: Color = Color::Rgb(32, 44, 56);
const ACCENT: Color = Color::Rgb(144, 191, 255);
const GREEN: Color = Color::Rgb(165, 214, 179);
const AMBER: Color = Color::Rgb(232, 188, 128);
const FAILURE: Color = Color::Rgb(237, 145, 145);

/// UI accents sit directly on the terminal background. Use darker inks on
/// light surfaces and leave every application-authored terminal cell alone.
#[derive(Clone, Copy, Default)]
struct Chrome(Option<crate::kitty::WindowColors>);

impl Chrome {
    fn new(palette: Option<crate::kitty::WindowColors>) -> Self {
        Self(palette.filter(|colors| {
            let [r, g, b] = colors.background.map(u32::from);
            299 * r + 587 * g + 114 * b >= 128_000
        }))
    }

    fn color(self, color: Color) -> Color {
        let Some(colors) = self.0 else { return color };
        match color {
            MUTED | CHROME_MUTED => tab_color(colors, 192),
            BORDER | PANE_EDGE_DIM => tab_color(colors, 110),
            ACCENT => Color::Rgb(27, 70, 132),
            GREEN => Color::Rgb(26, 91, 57),
            AMBER => Color::Rgb(110, 67, 15),
            FAILURE => Color::Rgb(144, 42, 49),
            other => other,
        }
    }

    fn fg(self, color: Color) -> Style {
        Style::default().fg(self.color(color))
    }
}

/// Maximum columns for a worktree label. Short names take only the room they need; longer
/// names scroll through a bounded slot.
const LABEL_WIDTH: usize = 18;
/// The original six-dot ring in the bottom three braille rows, aligned with the label's baseline.
const SPINNER: [&str; 10] = ["⠖", "⠲", "⢲", "⢰", "⣰", "⣠", "⣄", "⣆", "⡆", "⡖"];
const SPINNER_STEP: Duration = Duration::from_millis(125);
/// The decision mark blinks at this pace.
const BLINK_STEP: Duration = Duration::from_millis(500);
/// A long label rests at its start for this long before it scrolls, like a departures board,
/// so that its beginning can be read, then moves one column per `TICKER_STEP` until it has
/// come round to the start again.
const TICKER_DWELL: Duration = Duration::from_millis(2500);
const TICKER_STEP: Duration = Duration::from_millis(200);
/// Separates the end of a scrolling label from its next beginning.
const TICKER_GAP: &str = "  ·  ";

/// The clock behind the tab bar's animations: one for all of them, so every spinner and
/// scrolling label moves in step.
static ANIMATION: LazyLock<Instant> = LazyLock::new(Instant::now);

fn areas(app: &App, size: Size) -> ([Rect; 2], usize) {
    // The worktree pane takes columns from the content, so a split that no longer
    // fits beside it collapses.
    let pane = app.resource_columns(size.width);
    pane_areas(
        app.project.layout,
        app.project.secondary.is_some() && !app.zoomed,
        match app.project.layout {
            LayoutMode::Horizontal => app.project.height_ratio,
            _ => app.project.split_ratio,
        },
        Size::new(size.width - pane, size.height),
    )
}

/// Narrowest window that draws the worktree pane; it leaves the terminal at least 34 columns.
const WORKTREE_PANE_MIN_WINDOW: u16 = 60;
/// Columns of a worktree pane cell (🗑 or ×): the glyph and a space on each side.
const WORKTREE_CELL: u16 = 3;

/// Clamp the sidebar to two thirds of the window and leave at least 34 terminal columns.
pub(crate) fn resource_columns(width: u16, preferred: Option<u16>) -> u16 {
    if width < WORKTREE_PANE_MIN_WINDOW {
        return 0;
    }
    let max = (width - 34).min((u32::from(width) * 2 / 3) as u16);
    preferred
        .unwrap_or_else(|| (width / 3).clamp(26, 40))
        .clamp(26, max)
}

/// Space available for panes below the tab strip and beside the optional sidebar.
pub(crate) fn terminal_area(size: Size, sidebar: u16) -> Rect {
    // Short terminals fit the divider on the tab baseline instead of spending a PTY row.
    let top = 1 + u16::from(size.height >= 24);
    Rect::new(
        0,
        top,
        size.width - sidebar,
        size.height.saturating_sub(top),
    )
}

fn pane_areas(layout: LayoutMode, split: bool, split_ratio: u16, size: Size) -> ([Rect; 2], usize) {
    let main = terminal_area(size, 0);
    if !split || layout == LayoutMode::Full || size.width < 60 || size.height < 16 {
        return ([main, Rect::default()], 1);
    }
    match layout {
        LayoutMode::Vertical => {
            let width =
                Cut::pair(Axis::Columns).position(main.width, split_ratio, &Default::default());
            (
                [
                    Rect::new(main.x, main.y, width, main.height),
                    Rect::new(main.x + width, main.y, main.width - width, main.height),
                ],
                2,
            )
        }
        LayoutMode::Horizontal => {
            let height =
                Cut::pair(Axis::Rows).position(main.height, split_ratio, &Default::default());
            (
                [
                    Rect::new(main.x, main.y, main.width, height),
                    Rect::new(
                        main.x,
                        main.y + height + 1,
                        main.width,
                        main.height - height - 1,
                    ),
                ],
                2,
            )
        }
        LayoutMode::Full => ([main, Rect::default()], 1),
    }
}
// Split panes use the side gutters for the scrollbar and draggable divider.
const MARGIN: u16 = 1;

fn split_body(area: Rect) -> Rect {
    Rect::new(
        area.x + MARGIN,
        area.y + area.height.min(1),
        area.width.saturating_sub(2 * MARGIN),
        area.height.saturating_sub(1),
    )
}

/// Give shell prompts and linked views a gutter at the window edge. The same
/// rectangle sets the wrap width and maps pointer input.
pub(crate) fn single_pane_body(area: Rect, kind: &str) -> Rect {
    if !matches!(kind, "shell" | "remote") {
        return area;
    }
    let inset = match area.width {
        0..40 => 0,
        40..80 => 1,
        _ => 2,
    };
    Rect::new(area.x + inset, area.y, area.width - 2 * inset, area.height)
}

fn pane_body(area: Rect, count: usize, session: Option<&crate::terminal::Session>) -> Rect {
    let mut body = if count > 1 {
        split_body(area)
    } else if let Some(session) = session {
        let mut body = single_pane_body(area, &session.kind);
        if session.state == AgentState::Exited || session.remote_host.is_some() {
            // Keep execution provenance outside the mirrored screen.
            body.y += body.height.min(1);
            body.height = body.height.saturating_sub(1);
        }
        body
    } else {
        area
    };
    if body.height > 1
        && session
            .is_some_and(|pane| pane.state == AgentState::Exited && pane.remote_host.is_some())
    {
        body.y += 1;
        body.height -= 1;
    }
    body
}

fn divider(cut: Cut, body: Rect, before: Rect) -> SplitDivider {
    let (track, handle) = match cut.axis {
        Axis::Columns => {
            let body = split_body(before);
            let track = Rect::new(before.right(), body.y, 1, body.height);
            let size = (2 + track.height % 2).min(track.height);
            (
                track,
                Rect::new(
                    track.x - MARGIN,
                    track.y + (track.height - size) / 2,
                    2 * MARGIN,
                    size,
                ),
            )
        }
        Axis::Rows => {
            let track = Rect::new(before.x, before.bottom(), before.width, 1);
            let size = (4 + track.width % 2).min(track.width);
            (
                track,
                Rect::new(track.x + (track.width - size) / 2, track.y, size, 1),
            )
        }
    };
    SplitDivider {
        cut,
        track,
        handle,
        origin: cut.axis.coordinate(body.x, body.y),
        span: cut.axis.coordinate(body.width, body.height),
    }
}

fn split_dividers(out: &mut Vec<SplitDivider>, body: Rect, panes: &[crate::tiles::Tile]) {
    if panes.len() < 2 {
        return;
    }
    if let [top, bottom, right] = panes
        && top.area.x == bottom.area.x
        && right.area.y == top.area.y
        && right.area.height == body.height
    {
        let left = Rect::new(top.area.x, body.y, top.area.width, body.height);
        out.push(divider(Cut::pair(Axis::Columns), body, left));
        out.push(divider(Cut::pair(Axis::Rows), body, top.area));
        return;
    }
    // Each grid row spans the available width, including a shorter final row. Rows
    // with equal track counts share their column boundaries.
    let rows = panes.chunk_by(|a, b| a.area.y == b.area.y);
    let total_rows = rows.clone().count() as u16;
    for (y, row) in rows.enumerate() {
        for (x, pane) in row.iter().take(row.len() - 1).enumerate() {
            let cut = Cut {
                axis: Axis::Columns,
                tracks: row.len() as u16,
                edge: x as u16 + 1,
            };
            out.push(divider(cut, body, pane.area));
        }
        if y + 1 < usize::from(total_rows) {
            let cut = Cut {
                axis: Axis::Rows,
                tracks: total_rows,
                edge: y as u16 + 1,
            };
            let whole_row = Rect::new(body.x, row[0].area.y, body.width, row[0].area.height);
            out.push(divider(cut, body, whole_row));
        }
    }
}

fn draw_split_divider(buffer: &mut Buffer, d: SplitDivider, dragging: bool, chrome: Chrome) {
    let grip = if dragging { ACCENT } else { MUTED };
    match d.cut.axis {
        Axis::Columns => {
            for y in d.track.y..d.track.bottom() {
                let color = if (d.handle.y..d.handle.bottom()).contains(&y) {
                    grip
                } else {
                    PANE_EDGE_DIM
                };
                buffer[(d.track.x, y)]
                    .set_symbol("│")
                    .set_fg(chrome.color(color));
            }
        }
        Axis::Rows => {
            line_horizontal(
                buffer,
                d.track.x,
                d.track.y,
                d.track.width,
                chrome.color(PANE_EDGE_DIM),
            );
            line_horizontal(
                buffer,
                d.handle.x,
                d.track.y,
                d.handle.width,
                chrome.color(grip),
            );
        }
    }
}

fn pane_target(project: &Project, pane: usize, count: usize) -> (usize, usize, bool) {
    let secondary = if count == 1 {
        project.layout != LayoutMode::Full && project.secondary.is_some() && project.focus_secondary
    } else {
        pane == 1
    };
    let workspace = if secondary {
        project.secondary.unwrap_or(project.active)
    } else {
        project.active
    };
    (workspace, project.pane_session(secondary), secondary)
}

// Preserve the allocation-free single/split path while drawing arbitrary tiled layouts.
enum VisiblePanes {
    Standard {
        panes: [crate::tiles::Tile; 2],
        count: usize,
    },
    Tiled(Vec<crate::tiles::Tile>),
}

impl VisiblePanes {
    fn new(app: &App, size: Size) -> Self {
        use crate::tiles::Tile;
        if app.project.tiled {
            let area = terminal_area(size, app.resource_columns(size.width));
            let focus = (app.focused_index(), app.focused_session_index());
            if !app.zoomed {
                return Self::Tiled(crate::tiles::visible(
                    &app.project,
                    &app.chat_strip,
                    focus,
                    area,
                ));
            }
            return Self::Standard {
                panes: [
                    Tile {
                        area,
                        workspace: focus.0,
                        session: focus.1,
                        secondary: app.project.focus_secondary,
                    },
                    Tile::default(),
                ],
                count: 1,
            };
        }
        let (regions, count) = areas(app, size);
        let mut panes = [Tile::default(); 2];
        for i in 0..count {
            let (workspace, session, secondary) = pane_target(&app.project, i, count);
            panes[i] = Tile {
                workspace,
                session,
                secondary,
                area: regions[i],
            };
        }
        if count == 2 {
            let online = panes.map(|p| {
                app.project.workspaces[p.workspace]
                    .sessions
                    .get(p.session)
                    .is_none_or(|s| app.chat_strip.shows_session(s))
            });
            if online[0] != online[1] {
                panes[0] = panes[usize::from(online[1])];
                panes[0].area = terminal_area(size, app.resource_columns(size.width));
                return Self::Standard { panes, count: 1 };
            }
        }
        Self::Standard { panes, count }
    }

    fn panes(&self) -> &[crate::tiles::Tile] {
        match self {
            Self::Standard { panes, count } => &panes[..*count],
            Self::Tiled(panes) => panes,
        }
    }
}

/// Sizes the sessions the next frame draws and lists them in `app.next_panes`, so that the frame
/// can be held before painting. Returns whether the last frame drew these same pane bodies.
pub fn resize_sessions(app: &mut App, size: Size) -> Result<bool> {
    app.next_panes.clear();
    // Nothing is drawn below the minimum; keep the last usable PTY size.
    if size.width < 30 || size.height < 10 {
        app.update_visible_sessions(&[])?;
        return Ok(false);
    }
    let placements = VisiblePanes::new(app, size);
    let panes = placements.panes();
    app.update_visible_sessions(panes)?;
    let mut already_drawn = !panes.is_empty() && app.panes.len() == panes.len();
    for (slot, tile) in panes.iter().enumerate() {
        let (index, selected) = (tile.workspace, tile.session);
        let workspace = &mut app.project.workspaces[index];
        let rect = pane_body(tile.area, panes.len(), workspace.sessions.get(selected));
        already_drawn = already_drawn
            && app.panes.get(slot).is_some_and(|last| {
                last.workspace == index && last.session == selected && last.body == rect
            });
        if let Some(session) = workspace.sessions.get_mut(selected) {
            let keep = match &mut app.selection {
                Some(selection) if selection.session == session.id && selection.body != rect => {
                    let same = (selection.body.x, selection.body.y, selection.body.width)
                        == (rect.x, rect.y, rect.width);
                    if same {
                        selection.body = rect;
                    }
                    same
                }
                _ => true,
            };
            if !keep {
                app.selection = None;
            }
            session.resize(rect.height, rect.width)?;
            if !matches!(&app.modal, Some(Modal::Find(find)) if find.session == session.id) {
                app.next_panes.push((index, selected));
            }
        }
    }
    Ok(already_drawn)
}

/// Draws the whole window and returns the next animation deadline, if anything is moving.
pub fn draw(frame: &mut Frame, app: &mut App) -> Option<Duration> {
    draw_window(frame, app, false)
}

pub fn draw_window(frame: &mut Frame, app: &mut App, native_palette: bool) -> Option<Duration> {
    let chrome = Chrome::new(app.window_colors);
    app.dialogs.begin(DialogLayer::current(
        app.alert.is_some(),
        app.modal.as_ref(),
    ));
    app.tab_motion.revealing = false;
    app.split_dividers.clear();
    let bounds = frame.area();
    app.interaction_visible = bounds.width >= 30 && bounds.height >= 10;
    app.tab_hits.clear();
    app.chat_strip.hits.clear();
    app.chat_strip.filter_hit = None;
    if let Some(Modal::ChatMenu(menu)) = &app.modal {
        menu.list.set(Rect::default());
        menu.bounds.set(Rect::default());
        menu.actions.set(Default::default());
    }
    app.chrome_hits.clear();
    app.worktree_hits.clear();
    app.worktree_area = None;
    app.panes.clear();
    if bounds.width < 30 || bounds.height < 10 {
        app.finish_split_drag();
        frame.render_widget(
            Paragraph::new("crit — enlarge terminal to at least 30×10. F12 toggles pane keys.")
                .wrap(Wrap { trim: false }),
            bounds,
        );
        return None;
    }
    if let Some(modal) = &app.modal
        && !matches!(modal, Modal::Find(_) | Modal::Overview(_))
        && (modal.dashboard_background().is_some()
            || app.tool_dialog.is_some()
            || matches!(modal, Modal::Cleanup(_) | Modal::StopService(_)))
    {
        if let Some(browser) = modal.dashboard_background().or(app.tool_dialog.as_deref()) {
            crate::overview::draw(frame, app, browser);
        }
        match modal {
            Modal::Cleanup(cleanup) => crate::overview::draw_cleanup(frame, app, cleanup),
            Modal::StopService(dialog) => crate::overview::draw_service_stop(frame, app, dialog),
            _ => draw_modal(frame, app, modal),
        }
        if let Some(alert) = &app.alert {
            alert_dialog(
                frame,
                &app.dialogs,
                alert.title,
                &alert.text,
                &Ink::for_window(app),
            );
        }
        return None;
    }
    if let Some(Modal::Overview(browser)) = &app.modal {
        let tick = crate::overview::draw(frame, app, browser);
        if let Some(alert) = &app.alert {
            alert_dialog(
                frame,
                &app.dialogs,
                alert.title,
                &alert.text,
                &Ink::for_window(app),
            );
            return None;
        }
        return tick;
    }
    let placements = VisiblePanes::new(app, Size::new(bounds.width, bounds.height));
    let panes = placements.panes();
    for tile in panes {
        app.acknowledge_viewed(tile.workspace, tile.session);
    }
    let tick = draw_tabs(frame, app, native_palette);
    let content = terminal_area(bounds.as_size(), app.resource_columns(bounds.width));
    let pane_width = bounds.width - content.width;
    split_dividers(&mut app.split_dividers, content, panes);
    if let Some(drag) = app.split_drag
        && !app.split_dividers.iter().any(|d| d.cut == drag.cut)
    {
        app.finish_split_drag();
    }
    let active = (app.focused_index(), app.focused_session_index());
    let find_pane = match (&app.alert, &app.modal) {
        (None, Some(Modal::Find(find))) => panes.iter().position(|tile| {
            app.project.workspaces[tile.workspace]
                .sessions
                .get(tile.session)
                .is_some_and(|session| session.id == find.session)
        }),
        _ => None,
    };
    for (slot, tile) in panes.iter().enumerate() {
        let (index, selected, secondary, area) =
            (tile.workspace, tile.session, tile.secondary, tile.area);
        let focused = if app.project.tiled {
            (index, selected) == active
        } else {
            panes.len() == 1 || secondary == app.project.focus_secondary
        };
        let paint = if find_pane == Some(slot) {
            PanePaint::Find
        } else if app.modal.is_none() && app.alert.is_none() {
            PanePaint::WithCursor
        } else {
            PanePaint::WithoutCursor
        };
        let (body, scrollbar) = draw_workspace(
            frame,
            &app.project.workspaces[index],
            selected,
            area,
            panes.len(),
            focused,
            paint,
            app.selection.as_ref(),
            chrome,
        );
        let viewer_controls = if body.y > area.y.saturating_add(1) {
            app.project.workspaces[index]
                .sessions
                .get(selected)
                .and_then(|pane| {
                    let host = pane.remote_host.as_ref()?;
                    let unavailable = app.viewer_job(&host.device, &host.job).err();
                    let status = unavailable.map_or_else(
                        || host.reconnect_error.as_deref().unwrap_or("Disconnected"),
                        |why| why.label(),
                    );
                    let bar = Rect::new(body.x, body.y - 1, body.width, 1);
                    Some(draw_viewer_controls(
                        frame,
                        bar,
                        pane.id,
                        status,
                        unavailable.is_none(),
                        &Ink::for_window(app),
                    ))
                })
        } else {
            None
        };
        app.panes.push(Pane {
            workspace: index,
            session: selected,
            secondary,
            area,
            body,
            scrollbar,
            viewer_controls,
        });
    }
    for &d in &app.split_dividers {
        draw_split_divider(
            frame.buffer_mut(),
            d,
            app.split_drag.is_some_and(|drag| drag.cut == d.cut),
            chrome,
        );
    }
    if pane_width > 0 {
        draw_worktree_pane(
            frame,
            app,
            Rect::new(content.right(), content.y, pane_width, content.height),
        );
    }
    if let Some(alert) = &app.alert {
        alert_dialog(
            frame,
            &app.dialogs,
            alert.title,
            &alert.text,
            &Ink::for_window(app),
        );
    } else if let Some(Modal::Find(find)) = &app.modal {
        if let Some(slot) = find_pane {
            let first_visible = if native_palette { content.y } else { bounds.y };
            draw_find(frame, find, app.panes[slot].body, first_visible, chrome);
        }
    } else if let Some(modal) = &app.modal
        && !(native_palette && !app.native_keys && matches!(modal, Modal::Commands(_)))
    {
        draw_modal(frame, app, modal);
    }
    tick
}

pub(crate) const TAB_REVEAL: Duration = Duration::from_millis(200);
const MARKER_FADE: Duration = Duration::from_millis(120);

#[derive(Default)]
pub struct TabMotion {
    view: Option<(u64, usize, Option<usize>)>,
    started: Option<Duration>,
    // Whether the last frame painted an unfinished RGB reveal.
    revealing: bool,
}

impl TabMotion {
    pub fn revealing(&self) -> bool {
        self.revealing
    }

    fn elapsed(&mut self, view: (u64, usize, Option<usize>), now: Duration) -> Duration {
        if self.view != Some(view) {
            self.started = self.view.is_some().then_some(now);
            self.view = Some(view);
        }
        if let Some(start) = self.started {
            let elapsed = now.saturating_sub(start);
            if elapsed < TAB_REVEAL {
                return elapsed;
            }
        }
        self.started = None;
        TAB_REVEAL
    }
}

fn ease_out(elapsed: Duration, duration: Duration) -> f32 {
    let remaining = 1.0 - (elapsed.as_secs_f32() / duration.as_secs_f32()).min(1.0);
    1.0 - remaining * remaining
}

pub(crate) fn tab_color(colors: crate::kitty::WindowColors, foreground_weight: u16) -> Color {
    let [r, g, b] = std::array::from_fn(|i| {
        (((256 - foreground_weight) * u16::from(colors.background[i])
            + foreground_weight * u16::from(colors.foreground[i])
            + 128)
            / 256) as u8
    });
    Color::Rgb(r, g, b)
}

/// Paint selection over the finished text so the advancing edge never clips its label.
pub(crate) fn paint_tab_reveal(
    buffer: &mut Buffer,
    area: Rect,
    colors: Option<crate::kitty::WindowColors>,
    elapsed: Duration,
) -> Option<Duration> {
    if area.is_empty() {
        return None;
    }
    let origin = (area.x, area.y);
    let Some(colors) = colors else {
        // Terminals without RGB can still fade the marker from faint to normal.
        let faint = Duration::from_millis(65);
        if elapsed < faint {
            buffer[origin].set_style(Style::default().dim());
            return Some(faint - elapsed);
        }
        return None;
    };
    let mut full = area.width;
    let mut marker_ink = 256;
    if elapsed < TAB_REVEAL {
        // The ▎ marker occupies the first quarter of its cell. Start the fill there:
        // at time zero the marker is the only visible part of the highlight.
        const RAIL_WIDTH: f32 = 0.25;
        let t = elapsed.as_secs_f32() / TAB_REVEAL.as_secs_f32();
        let progress = t * t * (3.0 - 2.0 * t);
        let extent = RAIL_WIDTH + (f32::from(area.width) - RAIL_WIDTH) * progress;
        full = 0;
        while full < area.width {
            let x = area.x + full;
            let glyph_width = buffer[(x, area.y)]
                .symbol()
                .width()
                .max(1)
                .min(usize::from(area.width - full)) as u16;
            let start = if full == 0 {
                RAIL_WIDTH
            } else {
                f32::from(full)
            };
            let end = f32::from(full + glyph_width);
            if extent < end {
                // Tint the fractional leading cell (or the entire wide grapheme) in
                // proportion to its covered width. Its existing text stays readable.
                let tint = (32.0 * (extent - start) / (end - start)).round() as u16;
                if tint > 0 {
                    let edge = Rect::new(x, area.y, glyph_width, area.height);
                    buffer.set_style(edge, Style::default().bg(tab_color(colors, tint)));
                }
                break;
            }
            full += glyph_width;
        }
        marker_ink = 64 + (192.0 * ease_out(elapsed, MARKER_FADE)).round() as u16;
    }
    if full > 0 {
        buffer.set_style(
            Rect {
                width: full,
                ..area
            },
            Style::default().bg(tab_color(colors, 32)),
        );
    }
    buffer[origin].set_fg(tab_color(colors, marker_ink));
    (elapsed < TAB_REVEAL).then(|| (TAB_REVEAL - elapsed).min(Duration::from_millis(16)))
}

/// Walk out from the focused workspace so offscreen tabs have no hit areas.
fn draw_tabs(frame: &mut Frame, app: &mut App, desktop: bool) -> Option<Duration> {
    let cols = frame.area().width;
    let chrome = Chrome::new(app.window_colors);
    let controls = draw_toolbar(
        frame,
        app.native_keys,
        app.unsaved_window,
        Some(&mut app.chrome_hits),
        chrome,
    );
    let width = cols - controls;
    let layout = place_tabs(app, width);
    if desktop {
        return None;
    }
    // Crossterm's empty SGR color sequence under NO_COLOR would reset text weight.
    let monochrome = crossterm::style::Colored::ansi_color_disabled_memoized();
    let palette = app.window_colors.filter(|_| !monochrome);
    let line = palette.map(|colors| tab_color(colors, 59));
    let ink = |color| {
        if monochrome {
            Style::default()
        } else {
            chrome.fg(color)
        }
    };
    let active = app.focused_session().map(|s| s.id);
    app.chat_strip.paint(frame.buffer_mut(), width, active, ink);
    let tick = layout.and_then(|layout| paint_workspace_tabs(frame, app, layout, palette, ink));
    let buffer = frame.buffer_mut();
    if terminal_area(buffer.area.as_size(), 0).y > 1 {
        let style = line.map_or_else(
            || Style::default().dim(),
            |color| Style::default().fg(color),
        );
        for x in 0..cols {
            buffer[(x, 1)].set_symbol("─").set_style(style);
        }
    } else {
        let mut style = Style::default().underlined();
        if let Some(color) = line {
            style = style.underline_color(color);
        }
        buffer.set_style(Rect::new(0, 0, cols, 1), style);
    }
    tick
}

fn place_tabs(app: &mut App, right: u16) -> Option<TabWindow> {
    if app.tab_views.is_empty() {
        app.tab_views = workspace_views(&app.project, &app.saved_projects, &app.chat_strip);
        app.rebuild_chat_strip();
    }
    let left = app.chat_strip.place_filter(right);
    let layout = if app.chat_strip.is_filtered() {
        None
    } else {
        place_workspace_tabs(app, left, right)
    };
    let x = app.tab_hits.last().map_or(left, |hit| hit.area.right());
    app.chat_strip.place(x, right);
    layout
}

fn place_workspace_tabs(app: &mut App, left: u16, right: u16) -> Option<TabWindow> {
    let focused = app.focused_index();
    let focused_session = app.focused_session_index();
    let App {
        project,
        saved_projects,
        tab_hits,
        tab_views,
        chat_strip,
        ..
    } = app;
    let project = &*project;
    let saved_projects = saved_projects.as_slice();
    let first =
        tab_views.partition_point(|view| (view.order, view.workspace) < (project.order, focused));
    let active = tab_views[first..]
        .iter()
        .take_while(|view| view.order == project.order && view.workspace == focused)
        .position(|view| {
            view.contains(focused_session)
                && project.workspaces[focused]
                    .sessions
                    .get(focused_session)
                    .is_none_or(|s| chat_strip.shows_session(s))
        })
        .map(|offset| first + offset);
    let focus = active.unwrap_or(first.min(tab_views.len().checked_sub(1)?));
    let local_width = chat_strip.local_budget(right - left, tab_views, focus);
    let layout = TabWindow::new(tab_views, focus, local_width);
    let mut x = left;
    let mut add = |index: usize, span: u16, overflow| {
        let view = &tab_views[index];
        let open = view.project.map_or(project, |slot| &saved_projects[slot]);
        let secondary = open.layout != LayoutMode::Full && open.focus_secondary;
        let remembered = if secondary {
            open.secondary.unwrap_or(open.active)
        } else {
            open.active
        };
        let work = &open.workspaces[view.workspace];
        let remembered_session = if remembered == view.workspace {
            open.pane_session(secondary)
        } else {
            work.selected
        };
        let session = if work
            .sessions
            .get(remembered_session)
            .is_some_and(|s| !chat_strip.shows_session(s))
        {
            view.session.or_else(|| {
                work.sessions
                    .iter()
                    .position(|s| chat_strip.shows_session(s))
            })
        } else if remembered == view.workspace && view.contains(remembered_session) {
            None
        } else {
            view.session
        };
        tab_hits.push(TabHit {
            area: Rect::new(x, 0, span, 1),
            view: index,
            compact: layout.compact,
            abbreviated: layout.abbreviates(view, index == focus),
            active: Some(index) == active,
            project: view.project,
            workspace: view.workspace,
            session,
            overflow,
        });
        x += span;
    };
    if layout.edge(layout.start) > 0 {
        add(
            layout.start - 1,
            layout.edge(layout.start),
            Some((true, layout.start)),
        );
    }
    for (offset, view) in tab_views[layout.start..layout.end].iter().enumerate() {
        let index = layout.start + offset;
        add(index, layout.tab_width(view, index == focus), None);
    }
    let after = tab_views.len() - layout.end;
    if layout.edge(after) > 0 {
        add(layout.end, layout.edge(after), Some((false, after)));
    }
    Some(layout)
}

fn paint_workspace_tabs(
    frame: &mut Frame,
    app: &mut App,
    layout: TabWindow,
    palette: Option<crate::kitty::WindowColors>,
    ink: impl Fn(Color) -> Style,
) -> Option<Duration> {
    let project = &app.project;
    let saved_projects = &app.saved_projects;
    let tab_views = &app.tab_views;
    let tab_motion = &mut app.tab_motion;
    let padding = if layout.spacious { 2 } else { 1 };
    let clock = ANIMATION.elapsed();
    let mut tick = None;
    for hit in &app.tab_hits {
        if let Some((before, count)) = hit.overflow {
            let text = if layout.counts {
                if before {
                    format!("‹{count} ")
                } else {
                    format!(" {count}›")
                }
            } else if hit.area.width == 1 {
                (if before { "‹" } else { "›" }).into()
            } else if before {
                "‹ ".into()
            } else {
                " ›".into()
            };
            frame.render_widget(Paragraph::new(text).style(ink(MUTED)), hit.area);
            continue;
        }
        let open = hit.project.map_or(project, |slot| &saved_projects[slot]);
        let workspace = &open.workspaces[hit.workspace];
        let view = &tab_views[hit.view];
        let label_width = usize::from(hit.area.width.saturating_sub(layout.chrome()));
        let (label, label_tick) = view_label(
            view,
            label_width,
            hit.abbreviated,
            clock,
            hit.active && !layout.compact,
        );
        let (mark, color, mark_tick) = workspace_mark(workspace, view, &app.chat_strip, clock);
        tick = [tick, label_tick, mark_tick].into_iter().flatten().min();
        let selected = hit.active;
        let label_style = if selected {
            Style::default().bold()
        } else if let Some(colors) = palette {
            Style::default().fg(tab_color(colors, 205))
        } else {
            Style::default()
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(if selected { "▎" } else { " " }),
                Span::raw(if padding == 2 { " " } else { "" }),
                Span::styled(label, label_style),
                Span::raw(if layout.chrome() == 2 { "" } else { " " }),
                Span::styled(mark, ink(color)),
            ])),
            hit.area,
        );
        if selected {
            let elapsed = tab_motion.elapsed((view.order, view.workspace, view.session), clock);
            let focus_tick = paint_tab_reveal(frame.buffer_mut(), hit.area, palette, elapsed);
            tab_motion.revealing = palette.is_some() && focus_tick.is_some();
            tick = [tick, focus_tick].into_iter().flatten().min();
        }
    }
    tick
}

// The local window gets at least half the strip under contention; either side can
// reclaim the other's unused cells. The status mark and its spacing take three cells.
const CHIP_CHROME: u16 = 3;

fn more_width(count: usize) -> u16 {
    if count == 0 {
        0
    } else {
        3 + count.ilog10() as u16
    }
}

const NO_LIVE_CHATS: &str = "No live chats";

impl ChatStrip {
    // Only paired windows reserve a gutter. Compact controls can drop their
    // internal padding, not the gap from the window edge or the overflow count.
    fn place_filter(&mut self, right: u16) -> u16 {
        let Some(label) = self.filter_label() else {
            return 0;
        };
        let gutter = if right < 40 { 1 } else { 2 };
        let available = right - gutter;
        // Reserve content before sizing long host names. At the minimum window the All
        // selector, a focused tab, overflow, and the mode/unsaved controls must coexist.
        let reserve = if self.is_filtered() {
            if let Some(first) = self.chips.first() {
                Self::chip_min(first.title_width, right) + more_width(self.chips.len() - 1)
            } else {
                NO_LIVE_CHATS.len() as u16
            }
        } else {
            more_width(self.chips.len()) + 3
        };
        let width = (label.width().min(LABEL_WIDTH) as u16 + 3)
            .min(available.saturating_sub(reserve).max(4));
        self.filter_hit = Some(Rect::new(gutter, 0, width, 1));
        gutter + width
    }

    fn local_budget(&self, width: u16, views: &[WorkspaceView], focus: usize) -> u16 {
        let Some(first) = self.chips.first() else {
            return width;
        };
        let more = more_width(self.chips.len());
        // Don't trade the focused name for another small chip. When there isn't
        // enough room for both, disclose the jobs with their count instead.
        let edges = 2 * (u16::from(focus > 0) + u16::from(focus + 1 < views.len()));
        let (_, focus_title) = tab_caption(&views[focus], LABEL_WIDTH, false);
        let focus_cells = focus_title.min(LABEL_WIDTH) as u16 + 2 + edges;
        let share = (width / 2)
            .min(width.saturating_sub(focus_cells))
            .max(more)
            .min(width.saturating_sub(3));
        if Self::chip_min(first.title_width, width) + more_width(self.chips.len() - 1) > share {
            // Only the counter fits. Return the rest to the local tabs.
            return width - more.min(share);
        }
        let mut wanted = 0;
        for chip in &self.chips {
            wanted += (chip.title_width + usize::from(CHIP_CHROME)).min(usize::from(share));
            if wanted >= usize::from(share) {
                return width - share;
            }
        }
        width - wanted as u16
    }

    fn chip_min(title_width: usize, strip_width: u16) -> u16 {
        title_width.min(if strip_width < 40 { 6 } else { 12 }) as u16 + CHIP_CHROME
    }

    fn place(&mut self, mut x: u16, right: u16) {
        let width = right - x;
        let strip_width = right - self.filter_hit.map_or(0, |area| area.right());
        let mut used = 0;
        let mut missing = 0u32;
        // Admit a readable prefix, always accounting for the *remaining* hidden jobs.
        // Stop at the first hidden chip, regardless of the size of the inventory.
        for (index, chip) in self.chips.iter().enumerate() {
            let min = Self::chip_min(chip.title_width, strip_width);
            let more = more_width(self.chips.len() - index - 1);
            if min + more > width - used {
                break;
            }
            self.hits.push((Rect::new(0, 0, min, 1), Some(index)));
            used += min;
            missing +=
                chip.title_width.min(u16::MAX as usize) as u32 - u32::from(min - CHIP_CHROME);
        }
        let hidden = self.chips.len() - self.hits.len();
        let more = more_width(hidden).min(width - used);
        let mut spare = u32::from(width - used - more).min(missing);
        // Share room for descriptions in proportion to the text each chip still lacks.
        for ((area, _), chip) in self.hits.iter_mut().zip(&self.chips) {
            let need = chip.title_width.min(u16::MAX as usize) as u32
                - u32::from(area.width - CHIP_CHROME);
            let extra = (spare * need).checked_div(missing).unwrap_or(0);
            spare -= extra;
            missing -= need;
            area.x = x;
            area.width += extra as u16;
            x += area.width;
        }
        if more > 0 {
            self.hits.push((Rect::new(x, 0, more, 1), None));
        }
    }

    fn paint(
        &self,
        buffer: &mut Buffer,
        right: u16,
        active: Option<u64>,
        ink: impl Fn(Color) -> Style,
    ) {
        use crate::link::JobState;
        let filtered = self.is_filtered();
        if let (Some(area), Some(label)) = (self.filter_hit, self.filter_label()) {
            let style = ink(ACCENT).bold();
            let chevron = area.right() - 1 - u16::from(filtered || area.width > 4);
            let label_width = chevron - area.x - u16::from(area.width > 5);
            put_clipped(buffer, area.x, 0, label, label_width, style);
            buffer[(chevron, 0)].set_symbol("▾").set_style(style);
            if filtered && self.chips.is_empty() {
                let width = right - area.right();
                put_clipped(buffer, area.right(), 0, NO_LIVE_CHATS, width, ink(MUTED));
            }
        }
        for (visible, &(area, index)) in self.hits.iter().enumerate() {
            let x = area.x;
            if let Some(index) = index {
                let chip = &self.chips[index];
                let selected = filtered && active.is_some() && chip.session == active;
                if selected {
                    buffer[(x, 0)].set_symbol("▎").set_style(ink(ACCENT));
                }
                let indicator = match chip.state {
                    JobState::Running => Some(("●", ACCENT)),
                    JobState::Waiting => Some(("◆", AMBER)),
                    JobState::Idle => None,
                    JobState::Stopped => Some(("×", MUTED)),
                };
                if let Some((mark, color)) = indicator {
                    buffer[(x + 1, 0)].set_symbol(mark).set_style(ink(color));
                }
                let label = x + CHIP_CHROME;
                put_clipped(
                    buffer,
                    label,
                    0,
                    chip.label(),
                    area.right() - label,
                    if selected {
                        Style::default().bold()
                    } else {
                        Style::default()
                    },
                );
            } else {
                let hidden = self.chips.len() - visible;
                let label = format!("+{hidden}");
                let offset = u16::from(usize::from(area.width) > label.len());
                let text = if label.len() <= usize::from(area.width) {
                    &label
                } else {
                    "+"
                };
                buffer.set_string(x + offset, 0, text, ink(MUTED));
            }
        }
    }
}

/// Center a contiguous range on the active view. Locally bounded scans keep a
/// large catalog cheap to paint. Each overflow control targets its nearest hidden view.
struct TabWindow {
    start: usize,
    end: usize,
    width: u16,
    spacious: bool,
    compact: bool,
    crowded: bool,
    workspace: (u64, usize),
    counts: bool,
    focus_limit: u16,
    focus_width: u16,
}

impl TabWindow {
    fn new(views: &[WorkspaceView], focus: usize, width: u16) -> Self {
        let fits = |padding: usize| {
            let mut occupied = 0;
            views.iter().all(|view| {
                let (_, columns) = tab_caption(view, 32, false);
                occupied += columns.min(32) + padding;
                occupied <= usize::from(width)
            })
        };
        let spacious = width >= 110 && fits(5);
        let crowded = !spacious && !fits(3);
        let mut layout = Self {
            start: focus,
            end: focus + 1,
            width,
            spacious,
            compact: !spacious && (width < 85 || crowded),
            crowded,
            workspace: (views[focus].order, views[focus].workspace),
            counts: width >= 44,
            focus_limit: 32,
            focus_width: 0,
        };
        let edges = |layout: &Self, start, end| layout.edge(start) + layout.edge(views.len() - end);
        layout.focus_limit = width
            .saturating_sub(edges(&layout, focus, focus + 1) + layout.chrome())
            .clamp(1, 32);
        layout.focus_width = layout.tab_width(&views[focus], true);
        let mut used = layout.focus_width;
        loop {
            let left = layout.start.checked_sub(1);
            let right = (layout.end < views.len()).then_some(layout.end);
            // The other agent in this checkout is the most useful immediate neighbor.
            let sibling = |i: usize| layout.workspace == (views[i].order, views[i].workspace);
            let first_step_prefers_left = layout.end - layout.start == 1
                && left.is_some_and(sibling)
                && !right.is_some_and(sibling);
            let candidates =
                if first_step_prefers_left || focus - layout.start < layout.end - focus - 1 {
                    [left, right]
                } else {
                    [right, left]
                };
            let Some((next_start, next_end, tab)) =
                candidates.into_iter().flatten().find_map(|index| {
                    let start = layout.start.min(index);
                    let end = layout.end.max(index + 1);
                    let tab = layout.tab_width(&views[index], false);
                    (u32::from(used) + u32::from(tab) + u32::from(edges(&layout, start, end))
                        <= u32::from(width))
                    .then_some((start, end, tab))
                })
            else {
                break;
            };
            layout.start = next_start;
            layout.end = next_end;
            used += tab;
        }
        layout
    }

    fn chrome(&self) -> u16 {
        if self.spacious {
            5
        } else if self.width < 40 {
            2
        } else {
            3
        }
    }

    fn abbreviates(&self, view: &WorkspaceView, focused: bool) -> bool {
        self.crowded
            && self.width < 40
            && usize::from(self.focus_width + self.chrome()) + view.title_width
                > usize::from(self.width)
            && !focused
            && self.workspace == (view.order, view.workspace)
            && view.suffix_start.is_some()
    }

    fn tab_width(&self, view: &WorkspaceView, focused: bool) -> u16 {
        let limit = if focused {
            self.focus_limit
        } else if !self.compact
            || (self.width >= 40 && self.workspace == (view.order, view.workspace))
        {
            32
        } else if self.width < 65 {
            12
        } else {
            LABEL_WIDTH as u16
        };
        let limit = usize::from(limit);
        let (_, columns) = tab_caption(view, limit, self.abbreviates(view, focused));
        columns.min(limit) as u16 + self.chrome()
    }

    fn edge(&self, count: usize) -> u16 {
        if count == 0 {
            return 0;
        }
        // Only reached with a counter, unsaved label and pane-key control competing
        // in a minimum-size frame. Keep the focused tab even here.
        if self.width < 7 {
            return u16::from(self.width >= 5);
        }
        if self.counts {
            3 + count.ilog10() as u16
        } else {
            2
        }
    }
}

/// Choose the same caption for layout, pointer hits and painting. The full title's
/// column count is cached, and only short alternate captions need measuring.
fn tab_caption(view: &WorkspaceView, limit: usize, abbreviated: bool) -> (&str, usize) {
    if abbreviated && let Some(suffix) = view.suffix() {
        return (suffix, suffix.width());
    }
    if view.title_width > limit
        && let Some(short) = &view.short_title
    {
        return (short, short.width());
    }
    (view.caption(), view.title_width)
}

fn view_label(
    view: &WorkspaceView,
    width: usize,
    abbreviated: bool,
    clock: Duration,
    scroll: bool,
) -> (Cow<'_, str>, Option<Duration>) {
    let (label, columns) = tab_caption(view, width, abbreviated);
    if columns <= width {
        return (Cow::Borrowed(label), None);
    }
    if scroll
        && view.short_title.is_none()
        && (view.suffix_start.is_none() || view.show_suffix_only)
    {
        return ticker(view.caption(), width, clock);
    }
    (Cow::Owned(middle_ellipsis(label, width)), None)
}

fn uses_project_name(work: &Workspace) -> bool {
    work.custom_name.is_none() && matches!(work.tree.label(), "main" | "master" | "terminal")
}

/// Only ambiguous names need additional context. Cache the catalog across PTY redraws.
fn workspace_titles(project: &Project, saved: &[Project]) -> HashMap<(u64, usize), String> {
    fn name<'a>(project: &'a Project, workspace: &'a Workspace) -> &'a str {
        if uses_project_name(workspace) {
            &project.name
        } else {
            workspace.label()
        }
    }
    let mut first_project = HashMap::new();
    for (_, open) in project_slots(project, saved) {
        for workspace in &open.workspaces {
            first_project
                .entry(name(open, workspace))
                .and_modify(|order| {
                    if *order != Some(open.order) {
                        *order = None;
                    }
                })
                .or_insert(Some(open.order));
        }
    }
    let mut titles = HashMap::new();
    let mut counts = HashMap::new();
    for (_, open) in project_slots(project, saved) {
        for (index, workspace) in open.workspaces.iter().enumerate() {
            let label = name(open, workspace);
            let base = if first_project[label].is_none() && label != open.name {
                format!("{label} · {}", open.name)
            } else if first_project[label].is_none()
                && let Some(parent) = workspace.tree.path.parent().and_then(Path::file_name)
            {
                format!("{label} · {}", parent.to_string_lossy())
            } else {
                label.to_owned()
            };
            let count = counts.entry(base.clone()).or_insert(0);
            *count += 1;
            let title = if *count == 1 {
                base
            } else {
                format!("{base} · {count}")
            };
            titles.insert((open.order, index), title);
        }
    }
    titles
}

/// Single-view worktrees have no session labels in their tabs. Keep their actual
/// viewer hosts visible even after a pane is renamed or tiled with another viewer.
fn viewer_hosts(work: &Workspace, visible: &[usize]) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    let mut hosts = String::new();
    for host in visible
        .iter()
        .filter_map(|&i| work.sessions[i].remote_host.as_ref())
    {
        if seen.insert(host.label.as_str()) {
            if !hosts.is_empty() {
                hosts.push_str(" + ");
            }
            hosts.push('@');
            hosts.push_str(&host.label);
        }
    }
    (!hosts.is_empty()).then_some(hosts)
}

fn session_tab_name(session: &crate::terminal::Session) -> Cow<'_, str> {
    let name = session.label.as_deref().unwrap_or(&session.kind);
    if let Some(host) = &session.remote_host
        && !name
            .strip_suffix(host.label.as_str())
            .is_some_and(|s| s.ends_with(" @ "))
    {
        return Cow::Owned(format!("{name} @ {}", host.label));
    }
    Cow::Borrowed(name)
}

/// A paired split is a single view even when it is parked behind another session.
fn workspace_views(project: &Project, saved: &[Project], strip: &ChatStrip) -> Vec<WorkspaceView> {
    let names = workspace_titles(project, saved);
    let mut views = Vec::new();
    for (slot, open) in project_slots(project, saved) {
        for (index, work) in open.workspaces.iter().enumerate() {
            let available: Vec<_> = work
                .sessions
                .iter()
                .enumerate()
                .filter_map(|(i, session)| strip.shows_session(session).then_some(i))
                .collect();
            if !work.sessions.is_empty() && available.is_empty() {
                continue;
            }
            let base = &names[&(open.order, index)];
            let mut add = |session, peer, suffix: Option<String>, show_suffix_only| {
                let mut title = base.clone();
                let suffix_start = suffix.map(|suffix| {
                    title.push_str(" · ");
                    let start = title.len();
                    title.push_str(&suffix);
                    start
                });
                views.push(WorkspaceView {
                    project: slot,
                    order: open.order,
                    workspace: index,
                    session,
                    peer,
                    title_width: 0,
                    title,
                    short_title: None,
                    suffix_start,
                    show_suffix_only,
                });
            };
            if open.tiled || work.sessions.len() < 2 {
                if let [at] = available.as_slice()
                    && work.custom_name.is_none()
                    && work.sessions[*at].remote_host.is_some()
                {
                    add(
                        None,
                        None,
                        Some(session_tab_name(&work.sessions[*at]).into_owned()),
                        true,
                    );
                } else {
                    add(None, None, viewer_hosts(work, &available), false);
                }
                continue;
            }
            let positions: HashMap<_, _> = available
                .iter()
                .map(|&i| (work.sessions[i].id, i))
                .collect();
            let mut peers = vec![None; work.sessions.len()];
            let mut pairs = 0;
            let visible = (open.active == index)
                .then(|| open.terminal_split())
                .flatten();
            for split in visible.iter().chain(&work.terminal_splits) {
                if let (Some(&a), Some(&b)) = (
                    positions.get(&split.primary),
                    positions.get(&split.secondary),
                ) && a != b
                    && peers[a].is_none()
                    && peers[b].is_none()
                {
                    peers[a] = Some(b);
                    peers[b] = Some(a);
                    pairs += 1;
                }
            }
            if work.sessions.len() - pairs == 1 {
                add(None, None, viewer_hosts(work, &available), false);
                continue;
            }
            let session_names: Vec<_> = work.sessions.iter().map(session_tab_name).collect();
            let mut local = available
                .iter()
                .copied()
                .filter(|&i| work.sessions[i].remote_host.is_none());
            let only_local = local.next().filter(|_| local.next().is_none());
            let mut occurrences = HashMap::new();
            for &at in &available {
                *occurrences.entry(session_names[at].as_ref()).or_insert(0) += 1;
            }
            let display = |at: usize| {
                let label = session_names[at].as_ref();
                if occurrences[label] > 1 {
                    format!("{label} #{}", work.sessions[at].id)
                } else {
                    label.to_owned()
                }
            };
            for at in available {
                let peer = peers[at];
                if peer.is_some_and(|p| p < at) {
                    continue;
                }
                if peer.is_none() && only_local == Some(at) && work.sessions[at].label.is_none() {
                    add(Some(at), None, None, false);
                    continue;
                }
                let mut suffix = display(at);
                if let Some(p) = peer {
                    suffix.push_str(" + ");
                    suffix.push_str(&display(p));
                }
                let viewer = work.sessions[at].remote_host.is_some()
                    && peer.is_none_or(|p| work.sessions[p].remote_host.is_some());
                add(
                    Some(at),
                    peer,
                    Some(suffix),
                    uses_project_name(work) || (viewer && work.custom_name.is_none()),
                );
            }
        }
    }
    // A session name usually identifies the tab by itself. Include its checkout
    // when another visible tab would otherwise have the same caption.
    let mut captions = HashMap::new();
    for view in &views {
        *captions.entry(view.caption().to_owned()).or_insert(0) += 1;
    }
    for view in &mut views {
        if captions[view.caption()] > 1 {
            view.show_suffix_only = false;
        }
        view.title_width = view.caption().width();
    }
    // Long siblings can have exactly the same first 18 cells. Keep their
    // distinguishing end in sight as soon as the terminal opens or loses focus.
    let mut prefixes = HashMap::new();
    for view in views.iter().filter(|v| v.title_width > LABEL_WIDTH) {
        let (prefix, _) = ticker(view.caption(), LABEL_WIDTH, Duration::ZERO);
        *prefixes.entry(prefix.into_owned()).or_insert(0) += 1;
    }
    let mut compact_counts = HashMap::new();
    for view in views.iter_mut().filter(|v| v.title_width > LABEL_WIDTH) {
        let (prefix, _) = ticker(view.caption(), LABEL_WIDTH, Duration::ZERO);
        if prefixes[prefix.as_ref()] > 1 {
            let short = middle_ellipsis(view.caption(), LABEL_WIDTH);
            *compact_counts.entry(short.clone()).or_insert(0) += 1;
            view.short_title = Some(short);
        }
    }
    for (index, view) in views.iter_mut().enumerate() {
        if let Some(short) = &view.short_title
            && compact_counts[short] > 1
        {
            let number = format!(" · {}", index + 1);
            view.short_title =
                Some(middle_ellipsis(view.caption(), LABEL_WIDTH - number.width()) + &number);
        }
    }
    views
}

pub(crate) fn middle_ellipsis(label: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if label.width() <= width {
        return label.to_owned();
    }
    let head = (width - 1) / 2;
    let mut prefix = String::new();
    let mut used = 0;
    for c in label.graphemes(true) {
        if used + c.width() > head {
            break;
        }
        prefix.push_str(c);
        used += c.width();
    }
    prefix.push('…');
    let mut start = label.len();
    for (index, c) in label.grapheme_indices(true).rev() {
        if used + 1 + c.width() > width {
            break;
        }
        used += c.width();
        start = index;
    }
    prefix.push_str(&label[start..]);
    prefix
}

/// One indicator per visible tab, including a pair of terminals sharing one tab.
#[derive(Clone, Copy, Hash)]
pub(crate) enum TabIndicator {
    Working,
    Blocked,
    Done,
    Error { unread: bool },
}

impl TabIndicator {
    fn for_session(session: &crate::terminal::Session) -> Option<Self> {
        use crate::program_status::State;
        if let Some(report) = &session.program_status {
            return match report.state {
                State::Working => Some(Self::Working),
                State::Blocked => Some(Self::Blocked),
                State::Done if session.program_unread => Some(Self::Done),
                State::Error => Some(Self::Error {
                    unread: session.program_unread,
                }),
                _ => None,
            };
        }
        match session.state {
            AgentState::Working => Some(Self::Working),
            AgentState::Blocked => Some(Self::Blocked),
            AgentState::Idle if session.completed => Some(Self::Done),
            _ => None,
        }
    }

    fn priority(self) -> u8 {
        match self {
            Self::Blocked | Self::Error { .. } => 3,
            Self::Done => 2,
            Self::Working => 1,
        }
    }

    fn appearance(self) -> (&'static str, &'static [&'static str], Duration, Color) {
        match self {
            Self::Working => ("working", &SPINNER, SPINNER_STEP, ACCENT),
            Self::Blocked => ("blocked", &["◆", "◇"], BLINK_STEP, AMBER),
            Self::Done => ("done", &["✓"], Duration::ZERO, GREEN),
            Self::Error { unread } => (
                "error",
                if unread { &["!"] } else { &["×"] },
                Duration::ZERO,
                FAILURE,
            ),
        }
    }
}

// The desktop clock plays the same glyphs at the same pace without an IPC message per frame.
impl serde::Serialize for TabIndicator {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let (state, frames, step, _) = self.appearance();
        let mut mark = serializer.serialize_struct("TabIndicator", 3)?;
        mark.serialize_field("state", state)?;
        mark.serialize_field("frames", frames)?;
        mark.serialize_field("step_ms", &(step.as_millis() as u64))?;
        mark.end()
    }
}

pub(crate) fn tab_indicator(
    workspace: &Workspace,
    view: &WorkspaceView,
    strip: &ChatStrip,
) -> Option<TabIndicator> {
    match view.session {
        Some(first) => workspace
            .sessions
            .get(first)
            .into_iter()
            .chain(view.peer.and_then(|i| workspace.sessions.get(i)))
            .filter_map(TabIndicator::for_session)
            .max_by_key(|mark| mark.priority()),
        None => workspace
            .sessions
            .iter()
            .filter(|s| strip.shows_session(s))
            .filter_map(TabIndicator::for_session)
            .max_by_key(|mark| mark.priority()),
    }
}

fn workspace_mark(
    workspace: &Workspace,
    view: &WorkspaceView,
    strip: &ChatStrip,
    clock: Duration,
) -> (&'static str, Color, Option<Duration>) {
    let Some(indicator) = tab_indicator(workspace, view, strip) else {
        return ("", MUTED, None);
    };
    let (_, frames, step, ink) = indicator.appearance();
    if step.is_zero() {
        (frames[0], ink, None)
    } else {
        let (index, next) = phase(clock, step);
        (frames[index % frames.len()], ink, Some(next))
    }
}

/// Which `step` of an animation `clock` falls in, and how long until the next one begins.
fn phase(clock: Duration, step: Duration) -> (usize, Duration) {
    let steps = clock.as_millis() / step.as_millis();
    let next = step - Duration::from_millis((clock.as_millis() % step.as_millis()) as u64);
    (steps as usize, next)
}

/// `label` as a worktree tab shows it in up to `width` columns at `clock`: unchanged when it
/// fits, else scrolled like a departures board, resting at its start for `TICKER_DWELL` and
/// moving one column per `TICKER_STEP`, `TICKER_GAP` apart from its next beginning, until it
/// has come round. The second value is how long until the text changes; `None` when it fits.
fn ticker(label: &str, width: usize, clock: Duration) -> (Cow<'_, str>, Option<Duration>) {
    let length = label.width();
    if length <= width {
        return (Cow::Borrowed(label), None);
    }
    let loop_width = length + TICKER_GAP.width();
    let scroll = TICKER_STEP * loop_width as u32;
    let cycle = (TICKER_DWELL + scroll).as_millis();
    let at = Duration::from_millis((clock.as_millis() % cycle) as u64);
    let (offset, next) = if at < TICKER_DWELL {
        (0, TICKER_DWELL - at)
    } else {
        phase(at - TICKER_DWELL, TICKER_STEP)
    };
    // During the initial dwell the slot is a prefix.
    // Borrow its graphemes directly unless a wide character leaves a blank at the right edge.
    if offset == 0 {
        let mut remaining = width;
        for (end, grapheme) in label.grapheme_indices(true) {
            let columns = grapheme.width();
            if columns > remaining {
                let mut prefix = Cow::Borrowed(&label[..end]);
                if remaining > 0 {
                    prefix.to_mut().extend(std::iter::repeat_n(' ', remaining));
                }
                return (prefix, Some(next));
            }
            remaining -= columns;
        }
    }
    // The text that goes round: the label, the gap, and the label again for the wrap.
    let band = format!("{label}{TICKER_GAP}{label}");
    let mut shown = String::with_capacity(width * 4);
    let mut skipped = 0;
    let mut filled = 0;
    for grapheme in band.graphemes(true) {
        let columns = grapheme.width();
        if skipped < offset {
            // A wide character cut by the window's left edge shows as a blank.
            skipped += columns;
            if skipped > offset {
                shown.push(' ');
                filled += skipped - offset;
            }
            continue;
        }
        if filled + columns > width {
            break;
        }
        shown.push_str(grapheme);
        filled += columns;
    }
    for _ in filled..width {
        shown.push(' ');
    }
    (Cow::Owned(shown), Some(next))
}

/// The longest prefix of `text`, in whole grapheme clusters, that fits `width` columns, and
/// whether text was cut. A cut prefix leaves its last column free for `…`.
fn clip_width(text: &str, width: usize) -> (&str, bool) {
    if text.width() <= width {
        return (text, false);
    }
    let mut used = 0;
    for (offset, grapheme) in text.grapheme_indices(true) {
        used += grapheme.width();
        if used >= width {
            return (&text[..offset], true);
        }
    }
    (text, false)
}

/// Draws `text` within `width` columns, ending in `…` where it was cut; returns the next column.
fn put_clipped(buffer: &mut Buffer, x: u16, y: u16, text: &str, width: u16, style: Style) -> u16 {
    let (shown, cut) = clip_width(text, usize::from(width));
    let (end, _) = buffer.set_stringn(x, y, shown, usize::from(width), style);
    if cut {
        let left = usize::from(width - (end - x));
        return buffer.set_stringn(end, y, "…", left, style).0;
    }
    end
}

/// Which of `total` resource rows show in `capacity` lines when scrolled to `scroll`: the first
/// row, how many follow it, and whether `↑ n more` / `↓ n more` take a line at the top / bottom.
/// The offset is clamped so the last row can still be reached.
fn worktree_window(total: usize, capacity: usize, scroll: usize) -> (usize, usize, bool, bool) {
    if total <= capacity {
        return (0, total, false, false);
    }
    if capacity < 3 {
        // No room for an indicator line beside a row.
        return (scroll.min(total - capacity), capacity, false, false);
    }
    // Scrolled to the end, only the `↑` line shares the list with rows.
    let first = scroll.min(total - (capacity - 1));
    let above = first > 0;
    let room = capacity - usize::from(above);
    let below = first + room < total;
    (first, room - usize::from(below), above, below)
}

fn check_phase(phase: &Phase) -> (&'static str, Color) {
    match phase {
        Phase::Stopped => ("stopped", MUTED),
        Phase::Queued => ("queued", AMBER),
        Phase::Starting => ("starting", AMBER),
        Phase::Active => ("active", GREEN),
        Phase::Stopping => ("stopping", AMBER),
        Phase::Blocked => ("blocked", AMBER),
    }
}

type TreeCheck<'a> = (Option<&'a Phase>, Option<usize>);

/// Multiple requests from the same checkout share its first FIFO position on the tree row.
fn tree_checks(view: Option<&View>) -> HashMap<&Path, TreeCheck<'_>> {
    let mut positions: HashMap<&Path, TreeCheck<'_>> = HashMap::new();
    if let Some(view) = view {
        if let Some(owner) = &view.active {
            positions.entry(&owner.worktree).or_default().0 = Some(&view.phase);
        }
        for (index, entry) in view.queue.iter().enumerate() {
            positions
                .entry(&entry.worktree)
                .or_default()
                .1
                .get_or_insert(index + 1);
        }
    }
    positions
}

enum ResourceRow<'a> {
    Project(&'a Project),
    External(&'a View),
    Check(Option<&'a View>),
    Owner(&'a crate::checks::Entry),
    Queue(usize, &'a crate::checks::Entry),
    Blocked(&'a View),
    Tree(&'a Project, usize, bool, TreeCheck<'a>),
    Workspace(&'a Project, &'a Workspace, u64),
    Session(&'a crate::terminal::Session),
}

fn visit_check_rows<'a>(view: Option<&'a View>, visit: &mut impl FnMut(ResourceRow<'a>)) {
    visit(ResourceRow::Check(view));
    if let Some(view) = view {
        if let Some(owner) = &view.active {
            visit(ResourceRow::Owner(owner));
        }
        for (index, entry) in view.queue.iter().enumerate() {
            visit(ResourceRow::Queue(index + 1, entry));
        }
        if view.phase == Phase::Blocked {
            visit(ResourceRow::Blocked(view));
        }
    }
}

fn visit_resource_rows<'a>(
    current: &'a Project,
    saved: &'a [Project],
    checks: &'a [View],
    mut visit: impl FnMut(ResourceRow<'a>),
) {
    let mut checks_by_project = HashMap::new();
    for view in checks {
        checks_by_project
            .entry(view.project.as_path())
            .or_insert((view, false));
    }
    for (_, project) in project_slots(current, saved) {
        let check = project.repository.as_ref().and_then(|repository| {
            checks_by_project
                .get_mut(repository.common_dir.as_path())
                .map(|(view, local)| {
                    *local = true;
                    *view
                })
        });
        visit(ResourceRow::Project(project));
        if project.repository.is_some() {
            visit_check_rows(check, &mut visit);
        }
        let positions = tree_checks(check);
        let mut workspaces: HashMap<&str, Vec<&Workspace>> = HashMap::new();
        for workspace in &project.workspaces {
            workspaces
                .entry(&workspace.tree.id)
                .or_default()
                .push(workspace);
        }
        for (index, tree) in project.trees.iter().enumerate() {
            let group = workspaces.remove(tree.id.as_str());
            let mut sessions = group
                .iter()
                .flatten()
                .flat_map(|workspace| &workspace.sessions)
                .filter(|session| session.alive.load(Ordering::Acquire))
                .peekable();
            let check = positions
                .get(tree.path.as_path())
                .copied()
                .unwrap_or_default();
            if sessions.peek().is_none() && check == (None, None) {
                continue;
            }
            visit(ResourceRow::Tree(project, index, group.is_some(), check));
            for session in sessions {
                visit(ResourceRow::Session(session));
            }
        }
        // Non-Git folders and workspaces missing from refreshed checkout metadata still own PTYs.
        if workspaces.is_empty() {
            continue;
        }
        for workspace in project
            .workspaces
            .iter()
            .filter(|workspace| workspaces.contains_key(workspace.tree.id.as_str()))
        {
            let mut live = workspace
                .sessions
                .iter()
                .filter(|session| session.alive.load(Ordering::Acquire))
                .peekable();
            let Some(first) = live.peek() else { continue };
            let target = workspace
                .sessions
                .get(workspace.selected)
                .filter(|session| session.alive.load(Ordering::Acquire))
                .map_or(first.id, |session| session.id);
            visit(ResourceRow::Workspace(project, workspace, target));
            for session in live {
                visit(ResourceRow::Session(session));
            }
        }
    }
    for view in checks.iter().filter(|view| {
        (view.phase != Phase::Stopped || view.active.is_some() || !view.queue.is_empty())
            && !checks_by_project[view.project.as_path()].1
    }) {
        visit(ResourceRow::External(view));
        visit_check_rows(Some(view), &mut visit);
    }
}

/// F2's workspace-wide inventory. Every group, check and session shares the same scroll window.
fn draw_worktree_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let chrome = Chrome::new(app.window_colors);
    let focused = app.focused_index();
    let App {
        project,
        saved_projects,
        checks,
        worktree_pane,
        worktree_hits,
        worktree_area,
        ..
    } = app;
    let Some(pane) = worktree_pane else { return };
    let focused_path = project
        .workspaces
        .get(focused)
        .map(|workspace| workspace.tree.path.as_path());
    *worktree_area = Some(area);
    let grip_start = area.y + area.height.saturating_sub(3) / 2;
    let grip_color = if app.resources_drag { ACCENT } else { MUTED };
    let inner = Rect::new(area.x + 1, area.y, area.width - 1, area.height);
    let buffer = frame.buffer_mut();
    for y in area.y..area.bottom() {
        let color = if (grip_start..grip_start.saturating_add(3)).contains(&y) {
            grip_color
        } else {
            BORDER
        };
        buffer[(area.x, y)]
            .set_symbol("│")
            .set_fg(chrome.color(color));
    }
    if inner.is_empty() {
        return;
    }
    let muted = chrome.fg(MUTED);
    let close = Rect::new(inner.right() - WORKTREE_CELL, inner.y, WORKTREE_CELL, 1);
    worktree_hits.push(WorktreeHit {
        area: close,
        action: WorktreeHitAction::Close,
    });
    let mut total = 0;
    let mut projects = 0;
    let mut sessions = 0;
    let list = Rect::new(
        inner.x,
        inner.y + 1,
        inner.width,
        inner.height.saturating_sub(1),
    );
    let capacity = usize::from(list.height);
    let mut rows = VecDeque::new();
    let mut buffered_start = 0;
    visit_resource_rows(project, saved_projects, checks, |row| {
        match row {
            ResourceRow::Project(_) | ResourceRow::External(_) => projects += 1,
            ResourceRow::Session(_) => sessions += 1,
            _ => {}
        }
        // Keep a single viewport, including the last page if rows have disappeared
        // since the previous frame. Later rows contribute only to the header and overflow count.
        if capacity > 0 && total < pane.scroll.saturating_add(capacity) {
            if rows.len() == capacity {
                rows.pop_front();
                buffered_start += 1;
            }
            rows.push_back(row);
        }
        total += 1;
    });
    let room = close.x - inner.x;
    let summary = format!(" Resources · {projects}P {sessions}S");
    let summary = if summary.width() <= usize::from(room) {
        summary
    } else {
        " Resources".to_owned()
    };
    put_clipped(
        buffer,
        inner.x,
        inner.y,
        &summary,
        close.x - inner.x,
        chrome.fg(FG).bold(),
    );
    buffer.set_string(close.x, inner.y, " × ", muted);
    let (first, count, above, below) = worktree_window(total, capacity, pane.scroll);
    pane.scroll = first;
    let max_scroll = worktree_window(total, capacity, usize::MAX).0;
    pane.max_scroll = Some(max_scroll);
    let mut y = list.y;
    if above {
        buffer.set_stringn(
            list.x + 1,
            y,
            format!("↑ Previous · {first} more"),
            usize::from(list.width - 1),
            chrome.fg(ACCENT),
        );
        // The first page holds an extra resource because it has no previous-page control.
        let previous = if first < capacity {
            0
        } else {
            first - (capacity - 2)
        };
        worktree_hits.push(WorktreeHit {
            area: Rect::new(list.x, y, list.width, 1),
            action: WorktreeHitAction::ScrollTo(previous),
        });
        y += 1;
    }
    for row in rows.into_iter().skip(first - buffered_start).take(count) {
        draw_resource_row(
            buffer,
            Rect::new(list.x, y, list.width, 1),
            row,
            focused_path,
            worktree_hits,
            chrome,
        );
        y += 1;
    }
    if below {
        buffer.set_stringn(
            list.x + 1,
            y,
            format!("↓ Next · {} more", total - first - count),
            usize::from(list.width - 1),
            chrome.fg(ACCENT),
        );
        worktree_hits.push(WorktreeHit {
            area: Rect::new(list.x, y, list.width, 1),
            action: WorktreeHitAction::ScrollTo((first + count).min(max_scroll)),
        });
    }
}

fn draw_resource_row(
    buffer: &mut Buffer,
    area: Rect,
    row: ResourceRow<'_>,
    focused_path: Option<&Path>,
    hits: &mut Vec<WorktreeHit>,
    chrome: Chrome,
) {
    let (text, color, action) = match row {
        ResourceRow::Project(project) => (
            format!(" {}", project.name),
            ACCENT,
            Some(WorktreeHitAction::Project(project.order)),
        ),
        ResourceRow::External(view) => {
            let directory = if view.project.ends_with(".git") {
                view.project.parent().unwrap_or(&view.project)
            } else {
                &view.project
            };
            let name = directory
                .file_name()
                .unwrap_or(directory.as_os_str())
                .to_string_lossy();
            (format!(" {name} · no local tab"), ACCENT, None)
        }
        ResourceRow::Check(view) => {
            if let Some(view) = view {
                let (phase, color) = check_phase(&view.phase);
                (
                    format!(" Check {phase} · Q{}", view.queue.len()),
                    color,
                    None,
                )
            } else {
                (" Check not requested".into(), MUTED, None)
            }
        }
        ResourceRow::Owner(entry) => (
            format!(" Owner {} · session {}", entry.branch, entry.owner.session),
            MUTED,
            None,
        ),
        ResourceRow::Queue(position, entry) => (
            format!(" Queued Q{position} {} · no container", entry.branch),
            AMBER,
            None,
        ),
        ResourceRow::Blocked(view) => (
            format!(
                " {}",
                view.error
                    .as_deref()
                    .and_then(|error| error.lines().next())
                    .unwrap_or("Cleanup unresolved")
            ),
            AMBER,
            None,
        ),
        ResourceRow::Workspace(project, workspace, target) => (
            format!(
                "  {}",
                if project.repository.is_none() {
                    workspace.tree.path.to_str().unwrap_or(workspace.label())
                } else {
                    workspace.label()
                }
            ),
            FG,
            Some(WorktreeHitAction::Session(target)),
        ),
        ResourceRow::Session(session) => {
            let state = state_name(session);
            (
                format!("   {} #{} · {state}", session.kind, session.id),
                display_color(session),
                Some(WorktreeHitAction::Session(session.id)),
            )
        }
        ResourceRow::Tree(project, index, open, (owner, queued)) => {
            let tree = &project.trees[index];
            let text = Rect::new(area.x, area.y, area.width - WORKTREE_CELL, 1);
            let trash = Rect::new(text.right(), area.y, WORKTREE_CELL, 1);
            let markers = [
                (open, " ●", GREEN),
                (tree.is_main, " main", MUTED),
                (tree.locked, " locked", AMBER),
                (tree.prunable, " missing", AMBER),
            ];
            let owner_marker = owner.map(check_phase);
            let queue_marker = queued.map(|position| format!(" Q{position}"));
            let marker_width: u16 = markers
                .iter()
                .filter(|marker| marker.0)
                .map(|marker| marker.1.width() as u16)
                .sum();
            let check_width = owner_marker.map_or(0, |(name, _)| name.width() as u16 + 1)
                + queue_marker
                    .as_ref()
                    .map_or(0, |marker| marker.width() as u16);
            let room = text.width.saturating_sub(1);
            let mut x = put_clipped(
                buffer,
                text.x + 1,
                area.y,
                if tree.bare {
                    "bare repository"
                } else {
                    tree.label()
                },
                room.saturating_sub(check_width)
                    .saturating_sub(marker_width.min(room.saturating_sub(check_width + 4))),
                chrome.fg(if focused_path == Some(tree.path.as_path()) {
                    ACCENT
                } else {
                    FG
                }),
            );
            if let Some((name, color)) = owner_marker {
                x = buffer
                    .set_stringn(
                        x,
                        area.y,
                        format!(" {name}"),
                        usize::from(text.right().saturating_sub(x)),
                        chrome.fg(color),
                    )
                    .0;
            }
            if let Some(marker) = &queue_marker {
                x = buffer
                    .set_stringn(
                        x,
                        area.y,
                        marker,
                        usize::from(text.right().saturating_sub(x)),
                        chrome.fg(AMBER),
                    )
                    .0;
            }
            for (_, marker, color) in markers.iter().filter(|marker| marker.0) {
                x = buffer
                    .set_stringn(
                        x,
                        area.y,
                        marker,
                        usize::from(text.right().saturating_sub(x)),
                        chrome.fg(*color),
                    )
                    .0;
            }
            let removable = !(tree.is_main || tree.locked || tree.bare);
            buffer.set_string(
                trash.x,
                area.y,
                " 🗑 ",
                chrome.fg(if removable { MUTED } else { BORDER }),
            );
            hits.push(WorktreeHit {
                area: text,
                action: WorktreeHitAction::Open {
                    project: project.order,
                    tree: index,
                },
            });
            hits.push(WorktreeHit {
                area: trash,
                action: WorktreeHitAction::Remove {
                    project: project.order,
                    tree: index,
                },
            });
            return;
        }
    };
    put_clipped(buffer, area.x, area.y, &text, area.width, chrome.fg(color));
    if let Some(action) = action {
        hits.push(WorktreeHit { area, action });
    }
}

#[derive(PartialEq, Eq)]
enum PanePaint {
    WithCursor,
    WithoutCursor,
    Find,
}

// One pane's frame, header and body: each parameter is one thing the frame decided about it.
#[expect(clippy::too_many_arguments)]
fn draw_workspace(
    frame: &mut Frame,
    workspace: &Workspace,
    selected: usize,
    area: Rect,
    pane_count: usize,
    focused: bool,
    paint: PanePaint,
    selection: Option<&crate::selection::Selection>,
    chrome: Chrome,
) -> (Rect, Option<Scrollbar>) {
    let session = workspace.sessions.get(selected);
    let body = pane_body(area, pane_count, session);
    if area.is_empty() {
        return (body, None);
    }
    if area.y < body.y {
        if session.is_none() && pane_count > 1 {
            draw_pane_header(frame, None, area, focused, chrome);
        } else if let Some(session) = session.filter(|s| pane_count == 1 && s.remote_host.is_none())
        {
            frame.render_widget(
                Paragraph::new(format!(
                    " Exited ({}) · Ctrl+Shift+P → New agent / shell session",
                    session.message.as_deref().unwrap_or("finished")
                ))
                .style(chrome.fg(AMBER)),
                Rect::new(area.x, area.y, area.width, 1),
            );
        }
    }
    if let Some(session) = session {
        let selection =
            selection.filter(|selection| selection.session == session.id && selection.body == body);
        let paint_body = !body.is_empty() && paint != PanePaint::Find;
        let scrollbar = {
            let mut parser = session.parser.lock();
            // Clear under the lock so output parsed after this snapshot wakes us again.
            session.dirty.store(false, Ordering::Release);
            if selection.is_none() {
                session.fit_screen(&mut parser, body);
            }
            let screen = parser.screen();
            if selection.is_none() && paint_body {
                session.with_view_screen(screen, |displayed| {
                    for (row, y) in displayed.visible_rows().zip(body.y..body.bottom()) {
                        copy_row(frame.buffer_mut(), body, y, row.cells(), 0..0);
                    }
                    if focused
                        && paint == PanePaint::WithCursor
                        && session.state != AgentState::Exited
                        && !displayed.hide_cursor()
                        && displayed.scrollback() == 0
                    {
                        let (row, col) = displayed.cursor_position();
                        // Pending wrap parks the cursor one past the last column.
                        let col = col.min(displayed.size().1.saturating_sub(1));
                        if row < body.height && col < body.width {
                            frame.set_cursor_position((body.x + col, body.y + row));
                        }
                    }
                });
            }
            let track_x = body.right().min(area.right() - 1);
            let bar = scrollbar(screen, body, track_x, session.scroll_range(screen));
            if let Some(bar) = bar
                && (track_x >= body.right() || (paint_body && selection.is_none()))
            {
                for y in bar.thumb.y..bar.thumb.bottom() {
                    if bar.has_space(screen, body, y, session) {
                        frame.buffer_mut()[(track_x, y)]
                            .set_symbol("┃")
                            .set_fg(chrome.color(MUTED));
                    }
                }
            }
            bar
        };
        if area.y < body.y && (pane_count > 1 || session.remote_host.is_some()) {
            draw_pane_header(frame, Some(session), area, focused, chrome);
        }
        // A frozen selection owns its cells. New output can be parsed as we paint them.
        if let Some(selection) = selection.filter(|_| paint_body) {
            for ((cells, highlight), y) in selection.rows().zip(body.y..body.bottom()) {
                copy_row(frame.buffer_mut(), body, y, cells.iter(), highlight);
            }
        }
        // The copy loop blanked the body; until the program paints, say what it is waiting for.
        if paint_body && session.alive.load(Ordering::Acquire) && !session.has_output() {
            put_clipped(
                frame.buffer_mut(),
                body.x,
                body.y,
                &starting_line(&session.kind, session.resume.is_some()),
                body.width,
                chrome.fg(MUTED),
            );
        }
        return (body, scrollbar);
    } else {
        frame.render_widget(
            Paragraph::new("No session open. Choose “New agent / shell session” from the ⋯ menu.")
                .style(chrome.fg(MUTED))
                .wrap(Wrap { trim: false }),
            body,
        );
    }
    (body, None)
}

fn draw_pane_header(
    frame: &mut Frame,
    session: Option<&crate::terminal::Session>,
    area: Rect,
    focused: bool,
    chrome: Chrome,
) {
    let mut title = Vec::new();
    let color = if focused { Color::Reset } else { CHROME_MUTED };
    title.push(Span::styled(
        if focused { " › " } else { "   " },
        chrome.fg(color),
    ));
    if let Some(session) = session {
        if let Some(host) = &session.remote_host {
            title.extend([
                Span::styled("Host: ", chrome.fg(MUTED)),
                Span::styled(host.label.as_str(), Style::default().bold()),
                Span::styled("  ·  UI: ", chrome.fg(MUTED)),
                Span::raw(crate::link::local_host_name()),
                Span::raw("  ·  "),
            ]);
        }
        let label = session.label.as_deref().unwrap_or(&session.kind);
        title.push(Span::styled(label, chrome.fg(color)));
        if session.label.is_none() {
            title.push(Span::styled(format!(" #{}", session.id), chrome.fg(MUTED)));
        }
        if session.state == AgentState::Exited && session.remote_host.is_none() {
            title.push(Span::styled(
                format!(
                    "  Exited ({}) · Ctrl+Shift+P → New agent / shell session",
                    session.message.as_deref().unwrap_or("finished")
                ),
                chrome.fg(AMBER),
            ));
        } else if session.state != AgentState::Exited {
            let status = state_name(session);
            if !matches!(status, "idle" | "running" | "unknown" | "starting") {
                title.push(Span::styled(
                    format!("  {status}"),
                    chrome.fg(display_color(session)),
                ));
            }
            let mut detail = String::new();
            append_program_detail(&mut detail, session);
            if !detail.is_empty() {
                title.push(Span::raw(detail));
            }
        }
    } else {
        title.push(Span::styled("Terminal", chrome.fg(color)));
    }
    let mut header = Rect::new(area.x, area.y, area.width, 1);
    if focused
        && session.is_some_and(|s| s.remote_host.is_some() && s.can_pan_view())
        && area.width >= 32
    {
        let hint = " Alt+Shift+arrows pan";
        let width = hint.len() as u16;
        header.width -= width;
        frame.render_widget(
            Paragraph::new(hint).style(chrome.fg(MUTED)),
            Rect::new(header.right(), area.y, width, 1),
        );
    }
    frame.render_widget(Paragraph::new(Line::from(title)), header);
}

fn draw_viewer_controls(
    frame: &mut Frame,
    area: Rect,
    session: u64,
    status: &str,
    can_reconnect: bool,
    ink: &Ink,
) -> ViewerControls {
    let row = picker::indented(area, if area.width >= 40 { 2 } else { 0 });
    let full_width = status.width().min(21)
        + "  x Close view".width()
        + if can_reconnect {
            "  r Reconnect".width()
        } else {
            0
        };
    let (retry, close) = if usize::from(row.width) >= full_width {
        ("r Reconnect", "x Close view")
    } else if row.width >= 23 {
        ("r Retry", "x Close")
    } else {
        ("r", "x")
    };
    let retry = if can_reconnect { retry } else { "" };
    let controls_width = close.width()
        + 2
        + if retry.is_empty() {
            0
        } else {
            retry.width() + 2
        };
    let width = (status.width() + controls_width).min(usize::from(row.width)) as u16;
    frame.buffer_mut().set_style(area, ink.surface);
    let actions = footer(frame, Rect { width, ..row }, status, retry, close, ink);
    // Make keyboard shortcuts distinguishable in monochrome as well as in the window palette.
    for hit in [actions.accept, actions.back] {
        if !hit.is_empty() {
            frame.buffer_mut().set_style(
                Rect { width: 1, ..hit },
                Style::default().bold().underlined(),
            );
        }
    }
    ViewerControls {
        session,
        reconnect: actions.accept,
        close: actions.back,
    }
}

pub(crate) fn append_program_detail(line: &mut String, session: &crate::terminal::Session) {
    use std::fmt::Write;
    let Some(report) = &session.program_status else {
        return;
    };
    let detail = &report.detail;
    let label = session.label.as_deref().unwrap_or(&session.kind);
    if let Some(kind) = detail.kind {
        line.push_str("  ");
        line.push_str(kind);
    }
    if let Some(progress) = detail.progress {
        let _ = write!(line, "  {progress}%");
    }
    for text in [
        detail
            .title
            .as_deref()
            .or(detail.app.as_deref())
            .filter(|text| !text.eq_ignore_ascii_case(label)),
        detail.message.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        line.push_str("  ");
        line.push_str(text);
    }
}

/// Copies one row of a pane's terminal cells into row `y` of `body`, as far as the body is
/// wide, giving the `highlight` columns the selection's colours.
///
/// The cells must still be as the frame starts them, blank and without modifiers: nothing
/// draws under a pane's body before this. So a blank is left alone, as setting a symbol is the
/// costliest step here and most cells of a screen are usually blank, and the colours and
/// modifiers are assigned outright rather than merged in from a `Style`.
pub(crate) fn copy_row<'a>(
    buffer: &mut Buffer,
    body: Rect,
    y: u16,
    cells: impl Iterator<Item = &'a vt100::Cell>,
    highlight: Range<u16>,
) {
    // One bounds check for the row instead of one per cell.
    let start = buffer.index_of(body.x, y);
    let end = buffer.index_of(body.right() - 1, y) + 1;
    let targets = &mut buffer.content[start..end];
    for ((col, cell), target) in (0..body.width).zip(cells).zip(targets) {
        if cell.is_wide_continuation() {
            if col > 0 {
                target.set_diff_option(ratatui::buffer::CellDiffOption::Skip);
            }
            continue;
        }
        // History keeps wider rows across a resize. Half a wide glyph at the
        // pane's right edge must not paint over its scrollbar or divider.
        let symbol = if cell.is_wide() && col == body.width - 1 {
            ""
        } else {
            cell.contents()
        };
        // Most nonblank cells contain a single ASCII byte. With its length known
        // here the terminal buffer can copy that byte directly into its inline string.
        if let [byte] = symbol.as_bytes() {
            if *byte != b' ' {
                target.set_symbol(symbol);
            }
        } else if symbol.len() > 3 && !cell.is_wide() && symbol.contains('\u{fe0f}') {
            set_symbol_without_vs16(target, symbol);
        } else if !symbol.is_empty() {
            target.set_symbol(symbol);
        }
        let mut modifier = Modifier::empty();
        if cell.bold() {
            modifier |= Modifier::BOLD;
        }
        if cell.dim() {
            modifier |= Modifier::DIM;
        }
        if cell.italic() {
            modifier |= Modifier::ITALIC;
        }
        if cell.underline() || cell.hyperlink().is_some() {
            modifier |= Modifier::UNDERLINED;
        }
        if highlight.contains(&col) {
            target.fg = SURFACE;
            target.bg = ACCENT;
        } else {
            target.fg = vt_color(cell.fgcolor());
            target.bg = vt_color(cell.bgcolor());
            if cell.inverse() {
                modifier |= Modifier::REVERSED;
            }
        }
        target.modifier = modifier;
    }
}

/// vt100 gave this emoji presentation sequence one column; drop VS16 so the outer terminal
/// uses one column too. Out of `copy_row`, whose loop this rare case slowed down twice over.
#[cold]
fn set_symbol_without_vs16(target: &mut ratatui::buffer::Cell, symbol: &str) {
    // Cells hold at most 22 bytes.
    let mut text = [0_u8; 32];
    let mut len = 0;
    for ch in symbol.chars().filter(|&ch| ch != '\u{fe0f}') {
        len += ch.encode_utf8(&mut text[len..]).len();
    }
    target.set_symbol(std::str::from_utf8(&text[..len]).unwrap_or(" "));
}

fn scrollbar(
    screen: &vt100::Screen,
    body: Rect,
    track_x: u16,
    (offset, max_offset): (usize, usize),
) -> Option<Scrollbar> {
    if body.is_empty()
        || (track_x < body.right()
            && screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None)
    {
        return None;
    }
    if max_offset == 0 {
        return None;
    }
    let visible = usize::from(body.height);
    let height = (visible * visible / (visible + max_offset)).max(1) as u16;
    let travel = body.height - height;
    let top = ((max_offset - offset) * usize::from(travel) / max_offset) as u16;
    Some(Scrollbar {
        track: Rect::new(track_x, body.y, 1, body.height),
        thumb: Rect::new(track_x, body.y + top, 1, height),
        max_offset,
    })
}

/// The colour of a session's state in a workspace header: the colours of its tab indicator, except
/// that a ready session is muted here, where every idle shell would otherwise stand out.
fn display_color(session: &crate::terminal::Session) -> Color {
    use crate::program_status::State;
    match session.program_status.as_ref().map(|r| r.state) {
        Some(State::Done) => GREEN,
        Some(State::Error) => FAILURE,
        Some(State::Working) => ACCENT,
        Some(State::Blocked) => AMBER,
        Some(State::Idle) => MUTED,
        None => state_color(session.state),
    }
}

fn state_color(state: AgentState) -> Color {
    match state {
        AgentState::Working => ACCENT,
        AgentState::Blocked => AMBER,
        AgentState::Idle | AgentState::Unknown | AgentState::Exited => MUTED,
    }
}
pub(crate) fn state_name(session: &crate::terminal::Session) -> &'static str {
    use crate::program_status::State;
    if let Some(report) = &session.program_status {
        return match report.state {
            State::Idle => "idle",
            State::Working => "working",
            State::Blocked => "blocked",
            State::Done => "done",
            State::Error => "error",
        };
    }
    match session.state {
        AgentState::Unknown if !session.has_output() => "starting",
        AgentState::Unknown if matches!(session.kind.as_str(), "codex" | "claude" | "gemini") => {
            "running"
        }
        AgentState::Working => "working",
        AgentState::Blocked => "input",
        AgentState::Idle => "idle",
        AgentState::Unknown => "unknown",
        AgentState::Exited => "exited",
    }
}

/// What a pane shows until its program paints: the program it started, and for an agent
/// reopening a saved chat, that the chat has to load before anything is drawn.
fn starting_line(kind: &str, saved_chat: bool) -> String {
    match (kind, saved_chat) {
        ("omp", true) => "Starting omp — loading its saved chat…".into(),
        ("opencode", true) => "Starting opencode — opening its saved chat…".into(),
        _ => format!("Starting {kind}…"),
    }
}
fn vt_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(index) => Color::Indexed(index),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}
fn line_horizontal(buffer: &mut Buffer, x: u16, y: u16, width: u16, color: Color) {
    for column in x..x + width {
        buffer[(column, y)].set_symbol("─").set_fg(color);
    }
}

fn draw_toolbar(
    frame: &mut Frame,
    native_keys: bool,
    unsaved_window: bool,
    hits: Option<&mut Vec<(Rect, Action)>>,
    chrome: Chrome,
) -> u16 {
    let controls = draw_toolbar_controls(frame, native_keys, hits, chrome);
    if !unsaved_window {
        return controls;
    }
    let bounds = frame.area();
    let label = " Unsaved ";
    let width = (label.len() as u16).min(bounds.width - controls);
    frame.buffer_mut().set_stringn(
        bounds.right() - controls - width,
        bounds.y,
        label,
        usize::from(width),
        chrome.fg(AMBER),
    );
    controls + width
}

fn draw_toolbar_controls(
    frame: &mut Frame,
    native_keys: bool,
    hits: Option<&mut Vec<(Rect, Action)>>,
    chrome: Chrome,
) -> u16 {
    let bounds = frame.area();
    if native_keys {
        let hint = " Pane keys ";
        let width = (hint.len() as u16).min(bounds.width);
        frame.buffer_mut().set_stringn(
            bounds.right() - width,
            bounds.y,
            hint,
            usize::from(width),
            chrome.fg(AMBER),
        );
        if let Some(hits) = hits {
            hits.push((
                Rect::new(bounds.right() - width, bounds.y, width, 1),
                Action::ToggleNative,
            ));
        }
        return width;
    }
    let Some(hits) = hits else { return 0 };
    let mut right = bounds.right();
    for (label, action) in [(" + ", Action::NewTab), (" ⋯ ", Action::Palette)] {
        let width = (label.width() as u16).min(right - bounds.x);
        if width == 0 {
            break;
        }
        right -= width;
        let rect = Rect::new(right, bounds.y, width, 1);
        frame.buffer_mut().set_stringn(
            right,
            bounds.y,
            label,
            usize::from(width),
            chrome.fg(CHROME_MUTED),
        );
        hits.push((rect, action));
    }
    bounds.right() - right
}

/// Draws a centered message without changing the terminal layout.
pub fn draw_alert(frame: &mut Frame, dialogs: &DialogSizes, title: &'static str, text: &str) {
    alert_dialog(frame, dialogs, title, text, &standalone_ink());
}

fn alert_dialog(
    frame: &mut Frame,
    dialogs: &DialogSizes,
    title: &'static str,
    text: &str,
    ink: &Ink,
) {
    let bounds = frame.area();
    let rows = message_rows(text, bounds.width.saturating_sub(10).min(70));
    let panel = ink.dialog(
        frame,
        dialogs,
        bounds,
        title,
        Size::new(76, rows.saturating_add(7)),
        rows,
    );
    draw_message(frame, text, panel.content, ink);
    footer(frame, panel.footer, "", "Enter dismiss", "Esc", ink);
}

/// Startup progress is a borderless status line, not a picker.
pub fn draw_startup_updates(frame: &mut Frame, tick: usize) {
    const LABEL: &str = "Checking for updates...";
    const WAVE: u16 = 12;
    const GAP: u16 = 2;
    let bounds = frame.area();
    if bounds.is_empty() {
        return;
    }

    let label_width = LABEL.len() as u16;
    let wave_width =
        if bounds.width >= 30 && (bounds.height > 1 || bounds.width >= label_width + GAP + WAVE) {
            WAVE
        } else {
            1
        };
    let combined = label_width + GAP + wave_width;
    let (x, y) = if combined <= bounds.width {
        let x = bounds.x + (bounds.width - combined) / 2;
        let y = bounds.y + bounds.height / 2;
        frame.buffer_mut().set_string(x, y, LABEL, Style::default());
        (x + label_width + GAP, y)
    } else {
        let y = bounds.y + bounds.height.saturating_sub(2) / 2;
        frame.render_widget(
            Paragraph::new(LABEL).centered(),
            Rect::new(bounds.x, y, bounds.width, 1),
        );
        if bounds.height == 1 {
            return;
        }
        (bounds.x + (bounds.width - wave_width) / 2, y + 1)
    };

    let buffer = frame.buffer_mut();
    let chrome = Chrome::new(standalone_palette());
    let shade = |dark, weight| chrome.0.map_or(dark, |colors| tab_color(colors, weight));
    if wave_width == 1 {
        const FRAMES: [&str; 4] = ["⣀", "⣤", "⣶", "⣿"];
        buffer[(x, y)]
            .set_symbol(FRAMES[tick % 4])
            .set_fg(chrome.color(ACCENT));
    } else {
        let step = tick % 24;
        let head = if step < 12 { step } else { 23 - step };
        for column in 0..WAVE {
            let (glyph, fg) = match usize::from(column).abs_diff(head) {
                0 => ("⣿", chrome.color(ACCENT)),
                1 => ("⣶", shade(Color::Rgb(120, 162, 220), 160)),
                2 => ("⣤", shade(Color::Rgb(85, 118, 164), 128)),
                3 => ("⣀", shade(Color::Rgb(60, 80, 110), 96)),
                _ => ("·", shade(BORDER, 64)),
            };
            buffer[(x + column, y)].set_symbol(glyph).set_fg(fg);
        }
    }
}

pub fn draw_project_chooser(
    frame: &mut Frame,
    dialogs: &DialogSizes,
    picker: &ProjectPicker,
    error: Option<&str>,
    native_keys: bool,
    unsaved_window: bool,
) {
    let bounds = frame.area();
    if bounds.width < 30 || bounds.height < 10 {
        frame.render_widget(
            Paragraph::new("crit — enlarge terminal to at least 30×10. Esc quits.")
                .wrap(Wrap { trim: false }),
            bounds,
        );
        return;
    }
    let mode_width = draw_toolbar(
        frame,
        native_keys,
        unsaved_window,
        None,
        Chrome::new(standalone_palette()),
    );
    frame.render_widget(
        Paragraph::new(" crit · start").style(Style::default().bold()),
        Rect::new(0, 0, bounds.width.saturating_sub(mode_width), 1),
    );
    if let Some(error) = error {
        draw_alert(frame, dialogs, "Error", error);
    } else {
        let ink = standalone_ink();
        let panel = ink.dialog(frame, dialogs, bounds, "Open project", Size::new(76, 22), 4);
        project_folder(frame, panel, picker, &ink);
    }
}

fn project_folder(frame: &mut Frame, panel: Panel, picker: &ProjectPicker, ink: &Ink) {
    picker.pointer.begin();
    let mut body = panel.content;
    if body.height >= 7 {
        write(
            frame,
            take_top(&mut body, 1),
            "Type to filter projects, or enter any folder path:",
            ink.secondary,
        );
    }
    let input = take_top(&mut body, 1);
    input_line(frame, input, &picker.input, !picker.pending);
    if picker.input.is_empty() {
        write(
            frame,
            picker::indented(input, 2),
            if input.width < 24 {
                "Filter or type path"
            } else {
                "Filter or enter a path"
            },
            ink.secondary,
        );
    }
    let status = if picker.pending {
        "Opening project..."
    } else if picker.searching {
        "Finding projects…"
    } else if picker.shows_terminal() {
        "New terminal or detected Git projects"
    } else if picker.projects.is_empty() {
        "No nearby projects. Enter a folder path."
    } else if picker.row_count() == 0 {
        "No matches. Enter a folder path."
    } else {
        "Detected projects"
    };
    if body.height >= 5 || picker.pending || picker.row_count() == 0 {
        let row = take_top(&mut body, 1);
        frame.render_widget(Paragraph::new(status).style(ink.secondary), row);
    }
    if body.height >= 8 {
        let base = picker.base.to_string_lossy().replace(char::is_control, "�");
        let row = line(body, body.bottom() - 1);
        write(
            frame,
            row,
            &format!("Paths: absolute, ~/ or relative to {base}"),
            ink.secondary,
        );
        body.height -= 1;
    }
    let rows = picker.visible_rows(usize::from(body.height));
    let terminal = usize::from(picker.shows_terminal());
    let label_width = usize::from(body.width.saturating_sub(2));
    let mut y = body.y;
    if rows.start == 0
        && !rows.is_empty()
        && let Some(path) = picker.terminal_path.as_deref().filter(|_| terminal == 1)
    {
        let label = project_row_label("New terminal", Some(path), label_width);
        option(frame, line(body, y), &label, "", picker.selected == 0, ink);
        picker
            .pointer
            .add(line(body, y), crate::app::NewTabHit::Row(0));
        y += 1;
    }
    for (index, path) in (rows.start.max(terminal)..rows.end)
        .zip(picker.visible_projects(rows.start.saturating_sub(terminal)))
    {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let label = project_row_label(&name, path.parent(), label_width);
        picker
            .pointer
            .add(line(body, y), crate::app::NewTabHit::Row(index));
        option(
            frame,
            line(body, y),
            &label,
            "",
            picker.selected == index,
            ink,
        );
        y += 1;
    }
    let hint = if rows.len() < picker.row_count() {
        Cow::Owned(format!(
            "{}/{}  ↑↓  PgUp/PgDn",
            picker.selected + 1,
            picker.row_count()
        ))
    } else {
        Cow::Borrowed("↑↓ choose  PgUp/PgDn  Ctrl+U clear")
    };
    let actions = picker_footer(
        frame,
        panel.footer,
        &hint,
        if picker.pending { "" } else { "Enter open" },
        "Esc cancel",
        ink,
    );
    picker
        .pointer
        .add(actions.accept, crate::app::NewTabHit::Accept);
    picker
        .pointer
        .add(actions.back, crate::app::NewTabHit::Back);
}

/// Keep the nearest parent directories visible when several projects share a basename.
fn project_row_label(name: &str, location: Option<&Path>, width: usize) -> String {
    let mut label = name.replace(char::is_control, "�");
    let (shown, cut) = clip_width(&label, width);
    if cut {
        label.truncate(shown.len());
        if width > 0 {
            label.push('…');
        }
        return label;
    }
    let available = width.saturating_sub(label.width() + 2);
    let Some(location) = location.filter(|_| available > 0) else {
        return label;
    };
    let mut location = location.to_string_lossy();
    if location.contains(char::is_control) {
        location = Cow::Owned(location.replace(char::is_control, "�"));
    }
    label.push_str("  ");
    if location.width() <= available {
        label.push_str(&location);
    } else {
        label.push('…');
        let mut remaining = available - 1;
        let mut start = location.len();
        for (offset, grapheme) in location.grapheme_indices(true).rev() {
            let Some(next) = remaining.checked_sub(grapheme.width()) else {
                break;
            };
            remaining = next;
            start = offset;
        }
        label.push_str(&location[start..]);
    }
    label
}

fn intent_dialog(frame: &mut Frame, panel: Panel, dialog: &IntentDialog, ink: &Ink) {
    let mut body = panel.content;
    let roomy = body.height >= 10 && body.width >= 40;
    if roomy {
        write(
            frame,
            take_top(&mut body, 1),
            if dialog.ask_enabled {
                "Describe a workspace action or type /setting."
            } else {
                "Crit commands"
            },
            Style::default().bold(),
        );
        write(
            frame,
            take_top(&mut body, 2),
            if dialog.ask_enabled {
                "Ask Crit · Haiku 5.5 through OMP"
            } else {
                "Natural-language requests require OMP."
            },
            ink.secondary,
        );
    }
    let question = dialog.question();
    let prompt = question.unwrap_or(match (dialog.ask_enabled, roomy) {
        (true, true) => {
            "Start a branch for login fixes in a separate worktree.\nShow this workspace’s logs."
        }
        (false, true) => {
            "Type /setting to choose this profile’s agents. Ctrl+Shift+P opens commands."
        }
        (true, false) => "Ask Crit or type /setting",
        (false, false) => "/setting for agents",
    });
    // Reserve the input and at least one status row before allocating prompt rows.
    let rows = body
        .height
        .saturating_sub(2)
        .min(if question.is_some() || roomy { 4 } else { 1 });
    frame.render_widget(
        Paragraph::new(prompt)
            .style(if question.is_some() {
                Style::default().bold()
            } else {
                ink.secondary
            })
            .wrap(Wrap { trim: false }),
        take_top(&mut body, rows),
    );
    input_line(
        frame,
        take_top(&mut body, 1),
        &dialog.input,
        dialog.editable(),
    );
    if let Some(error) = &dialog.error {
        draw_message(frame, error, body, ink);
    } else {
        let status = if dialog.loading && !dialog.editable() {
            "Waiting for projects before sending…"
        } else if dialog.loading {
            "Finding projects and worktrees…"
        } else if dialog.pending {
            "Interpreting with Haiku 5.5... Esc cancels."
        } else if roomy && dialog.ask_enabled {
            "Enter to act · destructive actions still require confirmation."
        } else {
            ""
        };
        frame.render_widget(
            Paragraph::new(status)
                .style(ink.secondary)
                .wrap(Wrap { trim: false }),
            body,
        );
    }
    footer(
        frame,
        panel.footer,
        if panel.footer.width >= 40 && dialog.editable() {
            "Ctrl+U clear"
        } else {
            ""
        },
        if dialog.editable() { "Enter send" } else { "" },
        "Esc close",
        ink,
    );
}

fn draw_split_picker(
    frame: &mut Frame,
    dialogs: &DialogSizes,
    bounds: Rect,
    selected: usize,
    ink: &Ink,
    pointer: &crate::app::NewTabPointer,
) {
    let panel = ink.dialog(frame, dialogs, bounds, "Split", Size::new(48, 10), 2);
    let (visible, actions) = menu_list(
        frame,
        panel,
        &["New worktree", "Split terminal"],
        selected,
        |&choice| (choice, ""),
        ink,
    );
    register_choices(pointer, panel.content, visible, actions);
}

pub fn draw_settings(frame: &mut Frame, dialogs: &DialogSizes, dialog: &SettingsDialog) {
    settings_dialog(frame, dialogs, dialog, &standalone_ink());
}

fn standalone_ink() -> Ink {
    Ink::new(standalone_palette())
}

fn standalone_palette() -> Option<crate::kitty::WindowColors> {
    #[cfg(target_os = "macos")]
    if !crossterm::style::Colored::ansi_color_disabled_memoized() {
        return crate::ghostty::cached_colors();
    }
    None
}

fn settings_dialog(frame: &mut Frame, dialogs: &DialogSizes, dialog: &SettingsDialog, ink: &Ink) {
    dialog.pointer.begin();
    let bounds = frame.area();
    if bounds.width < 30 || bounds.height < 10 {
        frame.render_widget(Paragraph::new("Enlarge to 30×10 or press Esc"), bounds);
        return;
    }
    let panel = ink.dialog(
        frame,
        dialogs,
        bounds,
        "Crit settings · agents",
        Size::new(68, 17),
        8,
    );
    let mut body = panel.content;
    if body.height >= 8 {
        let path = dialog.path.to_string_lossy().replace(char::is_control, "�");
        write(frame, take_top(&mut body, 1), &path, ink.secondary);
    }
    let narrow = body.width < 48;
    let status_rows = if dialog.error.is_some() {
        1 + u16::from(body.height >= 7)
    } else {
        u16::from(body.height >= Agent::ALL_AGENTS.len() as u16 + 2)
    };
    let rows = body.height.saturating_sub(status_rows + u16::from(narrow));
    let list = take_top(&mut body, rows);
    let visible = choice_list(
        frame,
        list,
        &Agent::ALL_AGENTS,
        dialog.selected,
        |&agent| {
            (
                format!(
                    "[{}] {}",
                    if dialog.draft.allows(agent) { 'x' } else { ' ' },
                    agent.label()
                ),
                if dialog.draft.default_agent() != agent {
                    ""
                } else if narrow {
                    "★"
                } else {
                    "default"
                },
            )
        },
        ink,
    );
    let status = take_top(&mut body, status_rows);
    if let Some(error) = &dialog.error {
        draw_message(frame, error, status, ink);
    } else {
        write(
            frame,
            status,
            if dialog.draft.enabled.is_empty() {
                "Terminal is the default."
            } else {
                "Terminal is always available."
            },
            ink.secondary,
        );
    }
    let hint = if narrow {
        write(frame, body, "Space toggle D default", ink.secondary);
        "↑↓"
    } else {
        "↑↓ choose  Space toggle  D default"
    };
    let actions = footer(
        frame,
        panel.footer,
        hint,
        "Enter save",
        if narrow { "Esc" } else { "Esc cancel" },
        ink,
    );
    register_choices(&dialog.pointer, list, visible, actions);
}

fn draw_modal(frame: &mut Frame, app: &App, modal: &Modal) {
    let available = frame.area();
    let ink = Ink::for_window(app);
    let dialog = |frame: &mut Frame, title, width, height, minimum| {
        ink.dialog(
            frame,
            &app.dialogs,
            available,
            title,
            Size::new(width, height),
            minimum,
        )
    };
    match modal {
        Modal::Overview(_) | Modal::Cleanup(_) | Modal::StopService(_) | Modal::Find(_) => {
            unreachable!("drawn over their own workspace")
        }
        Modal::ChatMenu(menu) => chat_menu::draw(frame, app, menu),
        Modal::NewTab(picker) => new_tab::draw(frame, app, picker),
        Modal::Settings(settings) => settings_dialog(frame, &app.dialogs, settings, &ink),
        Modal::Split {
            selected, pointer, ..
        } => draw_split_picker(frame, &app.dialogs, available, *selected, &ink, pointer),
        Modal::Rename { input, .. } => {
            let panel = dialog(frame, "Rename", 56, 9, 1);
            input_line(frame, panel.content, input, true);
            picker_footer(
                frame,
                panel.footer,
                "Ctrl+U clear",
                "Enter save",
                "Esc cancel",
                &ink,
            );
        }
        Modal::Intent(intent) => {
            let panel = dialog(frame, "Ask Crit", 76, 22, 4);
            intent_dialog(frame, panel, intent, &ink);
        }
        Modal::CloseGroup {
            name,
            sessions,
            viewers,
            ..
        } => {
            let panel = dialog(frame, "Close", 68, 11, 4);
            let width = usize::from(panel.content.width);
            let name = middle_ellipsis(name, width.saturating_sub("Close ?".len()));
            let mut message = if let [target] = viewers.as_slice()
                && sessions.len() == 1
            {
                let owner = middle_ellipsis(
                    &target.owner,
                    width.saturating_sub("End this chat on ?".len()),
                );
                if target.view.is_some() {
                    format!("End this chat on {owner}?\n{name}\nIts tab closes on both devices.")
                } else {
                    format!("Close this view here?\n{name}\nOnly the local tab closes.")
                }
            } else if sessions.is_empty() {
                format!("Close {name}?\nFiles and Git worktrees stay on disk.")
            } else {
                format!(
                    "Close {name}?\n{} {} will end.\nFiles and Git worktrees stay on disk.",
                    sessions.len(),
                    if sessions.len() == 1 {
                        "process"
                    } else {
                        "processes"
                    }
                )
            };
            if sessions.len() > 1 && viewers.iter().any(|target| target.view.is_some()) {
                message.push_str("\nLive linked chats also end on their hosts.");
            }
            draw_confirmation(frame, panel, &message, &ink);
        }
        Modal::ClosingView { owner, .. } => {
            let panel = dialog(frame, "Close", 56, 9, 2);
            draw_message(
                frame,
                &format!("Waiting for {owner} to end the chat…"),
                panel.content,
                &ink,
            );
            footer(frame, panel.footer, "", "", "Esc hide", &ink);
        }
        Modal::Confirm(Confirm::CloseWorktree { selected }) => {
            let panel = dialog(frame, "Close tab", 48, 11, 4);
            let mut body = panel.content;
            write(
                frame,
                take_top(&mut body, 1),
                "End this session?",
                Style::default(),
            );
            menu_list(
                frame,
                Panel {
                    content: body,
                    ..panel
                },
                &["Yes", "Yes, delete worktree", "No"],
                *selected,
                |&choice| (choice, ""),
                &ink,
            );
        }
        Modal::Confirm(Confirm::Quit(pointer)) => {
            quit::draw(
                frame,
                &app.dialogs,
                pointer,
                app.offers_shutdown_handoff(),
                &ink,
            );
        }
        Modal::Confirm(confirm) => {
            let panel = dialog(frame, "Confirm", 76, 14, 6);
            let message = confirmation_message(confirm, panel.content);
            let actions = draw_confirmation(frame, panel, &message, &ink);
            if let Confirm::Fetch { pointer, .. } = confirm {
                register_choices(pointer, Rect::default(), 0..0, actions);
            }
        }
        Modal::Removal { tree, error, .. } => {
            let tab = app
                .project
                .workspaces
                .iter()
                .any(|workspace| workspace.tree.id == *tree);
            let message = error.as_deref().unwrap_or(if tab {
                "Checking and removing worktree…\nThe tab will close on success."
            } else {
                "Checking and removing worktree…"
            });
            let rows = message_rows(message, available.width.saturating_sub(10).min(70));
            let rows = rows.saturating_add(u16::from(error.is_some()));
            let panel = dialog(
                frame,
                if error.is_some() {
                    "Deletion blocked"
                } else {
                    "Deleting worktree"
                },
                76,
                rows.saturating_add(7),
                rows,
            );
            let mut body = panel.content;
            if error.is_some() {
                let rows = body.height.saturating_sub(1);
                draw_message(frame, message, take_top(&mut body, rows), &ink);
                write(
                    frame,
                    body,
                    if tab {
                        "Tab and checkout kept."
                    } else {
                        "Checkout kept."
                    },
                    Style::default().bold(),
                );
                let dismiss = if panel.footer.width < 23 {
                    "Esc"
                } else {
                    "Esc dismiss"
                };
                footer(frame, panel.footer, "", "Enter back", dismiss, &ink);
            } else {
                draw_message(frame, message, body, &ink);
                footer(
                    frame,
                    panel.footer,
                    "Removal continues",
                    "",
                    "Esc hide",
                    &ink,
                );
            }
        }
        Modal::Loading { message, .. } => {
            let panel = dialog(frame, "Opening", 56, 10, 2);
            frame.render_widget(
                Paragraph::new(*message).wrap(Wrap { trim: false }),
                panel.content,
            );
            footer(frame, panel.footer, "", "", "Esc cancel", &ink);
        }
        Modal::Commands(palette) => {
            let panel = dialog(frame, "Command palette · manual controls", 76, 24, 4);
            let mut body = panel.content;
            let input = take_top(&mut body, 1);
            input_line(frame, input, &palette.query, true);
            if palette.query.is_empty() {
                write(
                    frame,
                    picker::indented(input, 2),
                    "Search commands…",
                    ink.secondary,
                );
            }
            let (visible, actions) = if palette.matches.is_empty() {
                write(frame, body, "No matching commands", ink.secondary);
                (
                    0..0,
                    footer(frame, panel.footer, "Ctrl+U clear", "", "Esc close", &ink),
                )
            } else {
                menu_list(
                    frame,
                    Panel {
                        content: body,
                        ..panel
                    },
                    &palette.matches,
                    palette.selected,
                    |(label, _)| (*label, ""),
                    &ink,
                )
            };
            register_choices(&palette.pointer, body, visible, actions);
        }
        Modal::OpenProject(picker) => {
            let panel = dialog(frame, "Open project", 76, 22, 4);
            project_folder(frame, panel, picker, &ink);
        }
        Modal::SwitchProject { selected } => {
            let rows = app.saved_projects.len().min(16) as u16;
            let panel = dialog(frame, "Switch project", 76, rows + 7, rows);
            let width = panel.content.width.saturating_sub(2);
            menu_list(
                frame,
                panel,
                &app.saved_projects,
                *selected,
                |project| {
                    let sessions = project
                        .workspaces
                        .iter()
                        .map(|w| w.sessions.len())
                        .sum::<usize>();
                    let hint = format!("{sessions} sessions");
                    let room = width.saturating_sub(hint.len() as u16 + 2);
                    (
                        project_row_label(&project.name, Some(project.path()), room.into()),
                        hint,
                    )
                },
                &ink,
            );
        }
        Modal::NewWorktree { input, split, .. } => {
            let panel = dialog(
                frame,
                if split.is_some() {
                    "New worktree in split"
                } else {
                    "New worktree tab"
                },
                76,
                13,
                4,
            );
            let mut body = panel.content;
            write(frame, take_top(&mut body, 1), "Branch name", ink.secondary);
            let field = take_top(&mut body, 1);
            input_line(frame, field, input, true);
            if input.is_empty() {
                write(
                    frame,
                    picker::indented(field, 2),
                    "Existing or new branch",
                    ink.secondary,
                );
            }
            if body.height > 2 {
                take_top(&mut body, 1);
                let outcome = match split {
                    Some(LayoutMode::Vertical) => "side by side with",
                    Some(_) => "below",
                    None => "in a new tab next to",
                };
                let detail = format!(
                    "Choose a program next. The worktree opens {outcome} {}. Docker starts only on a check request.",
                    app.focused().label()
                );
                frame.render_widget(
                    Paragraph::new(detail)
                        .style(ink.secondary)
                        .wrap(Wrap { trim: false }),
                    body,
                );
            }
            picker_footer(
                frame,
                panel.footer,
                "Ctrl+U clear",
                "Enter next",
                "Esc cancel",
                &ink,
            );
        }
        Modal::ChooseAgent {
            choices, selected, ..
        } => {
            let rows = choices.len() as u16;
            let panel = dialog(frame, "Choose agent", 48, rows + 7, rows);
            menu_list(
                frame,
                panel,
                choices,
                *selected,
                |choice| (choice.label(), ""),
                &ink,
            );
        }
        Modal::OpenWorktree {
            trees, selected, ..
        } => {
            let rows = trees.len().min(16) as u16;
            let panel = dialog(frame, "Open existing worktree", 76, rows + 7, rows);
            let width = panel.content.width.saturating_sub(2).into();
            menu_list(
                frame,
                panel,
                trees,
                *selected,
                |tree| (project_row_label(tree.label(), Some(&tree.path), width), ""),
                &ink,
            );
        }
        Modal::Preview { urls, selected } => {
            let rows = urls.len().min(16) as u16;
            let panel = dialog(frame, "Open endpoint", 76, rows + 7, rows);
            menu_list(
                frame,
                panel,
                urls,
                *selected,
                |(name, url)| (format!("{name}  {url}"), ""),
                &ink,
            );
        }
        Modal::MoveJob(job) => {
            let rows = job.hosts.len().min(6) as u16;
            let panel = dialog(
                frame,
                "Offload chat",
                76,
                rows + 12 + 2 * u16::from(job.error.is_some()),
                rows + 4,
            );
            let moving = job.moving.is_some();
            let mut body = panel.content;
            // Even with an error, keep the selected destination on screen.
            let list_rows = u16::from(!moving);
            let details = body
                .height
                .saturating_sub(list_rows + u16::from(job.error.is_some()))
                .min(3);
            let message = if moving {
                let host = job.hosts.get(job.selected).map_or("", |h| h.label.as_str());
                format!("Moving {} to {host}…", job.name)
            } else {
                format!("Move {} to which device?", job.name)
            };
            let mut detail = take_top(&mut body, details);
            write(
                frame,
                take_top(&mut detail, 1),
                &message,
                Style::default().bold(),
            );
            let consequences = if detail.height == 1 && detail.width < 48 {
                "Moves & closes here."
            } else if detail.width < 48 {
                "Checkout + chat move.\nSession closes here."
            } else {
                "Crit stops this agent, then sends its checkout and saved chat to the other device."
            };
            frame.render_widget(
                Paragraph::new(consequences)
                    .style(ink.secondary)
                    .wrap(Wrap { trim: false }),
                detail,
            );
            if let Some(error) = &job.error {
                let rows = body.height.saturating_sub(list_rows).min(3);
                draw_message(frame, error, take_top(&mut body, rows), &ink);
            }
            if moving {
                let actions = footer(frame, panel.footer, "Move continues", "", "Esc hide", &ink);
                register_choices(&job.pointer, body, 0..0, actions);
            } else {
                let visible = choice_list(
                    frame,
                    body,
                    &job.hosts,
                    job.selected,
                    |host| {
                        (
                            host.label.as_str(),
                            if host.reachable { "" } else { "offline" },
                        )
                    },
                    &ink,
                );
                let actions = footer(
                    frame,
                    panel.footer,
                    "↑↓ device",
                    "Enter offload",
                    "Esc cancel",
                    &ink,
                );
                register_choices(&job.pointer, body, visible, actions);
            }
        }
    }
}

fn confirmation_message(confirm: &Confirm, area: Rect) -> Cow<'static, str> {
    let compact = area.width < 48 || area.height < 5;
    let width = usize::from(area.width);
    match confirm {
        Confirm::CloseWorktree { .. } => unreachable!("close tab has three choices"),
        Confirm::Quit(_) => unreachable!("quit has its own dialog"),
        Confirm::CloseSession => if compact {
            "End focused session?\nEmpty tab closes.\nCheck turn ends.\nFiles & volumes stay."
        } else {
            "End the focused session?\nA tab left empty closes, like a Kitty window.\nIts check turn ends; checkouts and volumes remain."
        },
        Confirm::StopEnvironment => if compact {
            "Release check turn?\nOwned checks stop.\nNext turn can start.\nFiles & volumes stay."
        } else {
            "Release your project check turn?\nOwned checks stop before the next queued turn.\nCheckouts and volumes remain."
        },
        Confirm::StopCompose => if compact {
            "Stop this Compose app?\nContainers/networks go\nNamed volumes stay.\nSource files stay."
        } else {
            "Stop this folder's Docker Compose project?\nIts containers and networks are removed.\nNamed volumes and source files remain."
        },
        Confirm::OverviewStop { compose, path, .. } => {
            let path = middle_ellipsis(&path.to_string_lossy(), width);
            return Cow::Owned(if *compose {
                format!("Stop Compose here?\n{path}\nContainers/networks go\nNamed volumes stay.")
            } else {
                format!("Release check turn?\n{path}\nOwned checks stop.\nNext turn can start.")
            });
        }
        Confirm::Fetch { owner, description, .. } => {
            let description = middle_ellipsis(description, width);
            return Cow::Owned(if compact {
                let owner = middle_ellipsis(owner, width.saturating_sub("Fetch from ?".len()));
                format!("Fetch from {owner}?\n{description}\nCheckout + chat move.\nSource session closes.")
            } else {
                let owner = middle_ellipsis(owner, width.saturating_sub("Move this job from  to this device?".len()));
                format!("Move this job from {owner} to this device?\n{description}\nIts checkout and chat come here. It closes on {owner} once it is open here.")
            });
        }
        Confirm::RemoveWorktree { tree } => {
            let prompt = if let Some(tree) = tree {
                let action = if compact { "Delete " } else { "Delete worktree " };
                let label = middle_ellipsis(tree.label(), width.saturating_sub(action.len() + 1));
                format!("{action}{label}?")
            } else { "Delete this checkout?".to_owned() };
            let consequences = if compact {
                "Ignored files go too.\nClean idle trees only.\nBranch remains."
            } else {
                "Ignored files go with it.\nDirty/main/locked refused.\nRelease its check turn first.\nBranch remains."
            };
            return Cow::Owned(format!("{prompt}\n{consequences}"));
        }
    }.into()
}

fn draw_find(
    frame: &mut Frame,
    find: &crate::find::Find,
    body: Rect,
    first_visible: u16,
    chrome: Chrome,
) {
    if body.is_empty() {
        return;
    }
    // Reuse the pane header when visible. The native toolbar clips that row in a full pane,
    // so reserve a row in the search snapshot without resizing the running terminal.
    let bar = Rect::new(
        body.x,
        body.y.saturating_sub(1).max(first_visible),
        body.width,
        1,
    );
    let body = Rect::new(
        body.x,
        bar.bottom(),
        body.width,
        body.bottom().saturating_sub(bar.bottom()),
    );
    let (top, left) = find.viewport(usize::from(body.height), usize::from(body.width));
    frame.render_widget(Clear, body);
    frame.buffer_mut().set_style(body, chrome.fg(FG).bg(BG));
    for (index, y) in (top..).zip(body.y..body.bottom()) {
        let Some(cells) = find.cells(index) else {
            break;
        };
        let mut visible = cells.iter().skip(left);
        // A different row can have a wide glyph straddling the panned left edge.
        let clipped = usize::from(
            visible
                .clone()
                .next()
                .is_some_and(vt100::Cell::is_wide_continuation),
        );
        if clipped != 0 {
            visible.next();
        }
        let row = Rect::new(body.x + clipped as u16, y, body.width - clipped as u16, 1);
        if !row.is_empty() {
            copy_row(frame.buffer_mut(), row, y, visible, 0..0);
        }
        find.highlights(index, left, usize::from(body.width), |columns, current| {
            for col in columns {
                let cell = &mut frame.buffer_mut()[(body.x + col as u16, y)];
                cell.fg = SURFACE;
                cell.bg = if current { AMBER } else { ACCENT };
                cell.modifier.remove(Modifier::REVERSED);
            }
        });
    }
    frame.render_widget(Clear, bar);
    frame.buffer_mut().set_style(bar, chrome.fg(FG).bg(TOOLBAR));
    let (selected, total) = find.count();
    let count = if find.query.is_empty() {
        String::new()
    } else {
        format!("{selected}/{total} ")
    };
    let hints = if bar.width >= 55 {
        "↵ next  ⇧↵ prev  Esc close "
    } else {
        ""
    };
    let status = format!("{count}{hints}");
    let width = status.width().min(usize::from(bar.width.saturating_sub(9))) as u16;
    let label = " Find ";
    frame.buffer_mut().set_stringn(
        bar.x,
        bar.y,
        label,
        usize::from(bar.width),
        chrome.fg(ACCENT),
    );
    let start = bar.x + (label.len() as u16).min(bar.width);
    let status_x = bar.right() - width;
    input_line(
        frame,
        Rect::new(start, bar.y, status_x.saturating_sub(start), 1),
        &find.query,
        true,
    );
    frame.buffer_mut().set_stringn(
        status_x,
        bar.y,
        status,
        usize::from(width),
        chrome.fg(MUTED),
    );
}

fn input_line(frame: &mut Frame, area: Rect, input: &str, show_cursor: bool) {
    if area.is_empty() {
        return;
    }
    let line = Line::from(vec![Span::raw("› "), Span::raw(input)]);
    let cursor = line.width().min(u16::MAX as usize) as u16;
    let minimum_scroll = cursor.saturating_sub(area.width - 1);
    let mut scroll = 0_u16;
    // Ratatui retains a whole wide grapheme when an offset cuts through it.
    // Align the viewport to its end so the cursor cannot cover the last glyph.
    for grapheme in line.styled_graphemes(Style::default()) {
        if scroll >= minimum_scroll {
            break;
        }
        scroll = scroll.saturating_add(grapheme.symbol.width() as u16);
    }
    frame.render_widget(Paragraph::new(line).scroll((0, scroll)), area);
    if show_cursor {
        frame.set_cursor_position((area.x + cursor - scroll, area.y));
    }
}

fn draw_confirmation(frame: &mut Frame, panel: Panel, message: &str, ink: &Ink) -> picker::Actions {
    frame.render_widget(
        Paragraph::new(message).wrap(Wrap { trim: false }),
        panel.content,
    );
    footer(
        frame,
        panel.footer,
        "",
        "y confirm",
        if panel.footer.width < 23 {
            "Esc/n no"
        } else {
            "Esc/n cancel"
        },
        ink,
    )
}

/// Split off only as many rows as the content actually has, not the requested
/// height. A short dialog must never paint into its footer or the pane behind it.
fn take_top(area: &mut Rect, rows: u16) -> Rect {
    let top = Rect {
        height: area.height.min(rows),
        ..*area
    };
    area.y = top.bottom();
    area.height -= top.height;
    top
}

fn picker_footer(
    frame: &mut Frame,
    row: Rect,
    hint: &str,
    accept: &str,
    back: &str,
    ink: &Ink,
) -> picker::Actions {
    let compact = row.width < 38;
    let accept = if compact && !accept.is_empty() {
        "Enter"
    } else {
        accept
    };
    footer(
        frame,
        row,
        hint,
        accept,
        if compact { "Esc" } else { back },
        ink,
    )
}

// Character-wrap messages without dropping text or depending on paragraph's
// private word-wrap measurement. Slices borrow the existing message.
fn message_chunks<'a>(text: &'a str, width: u16, mut emit: impl FnMut(&'a str)) {
    if width == 0 {
        return;
    }
    for line in text.trim_end_matches('\n').split('\n') {
        let mut start = 0;
        let mut columns = 0;
        let mut place = |offset: usize, next: u16| {
            if columns + next > width && offset > start {
                emit(&line[start..offset]);
                start = offset;
                columns = 0;
            }
            columns += next;
        };
        // Ratatui draws whole grapheme clusters and drops those holding control
        // characters, so measure the same units. ASCII lines skip the segmentation.
        if line.is_ascii() {
            for (offset, byte) in line.bytes().enumerate() {
                place(offset, u16::from(!byte.is_ascii_control()));
            }
        } else {
            for (offset, grapheme) in line.grapheme_indices(true) {
                let next = if grapheme.contains(char::is_control) {
                    0
                } else {
                    grapheme.width() as u16
                };
                place(offset, next);
            }
        }
        emit(&line[start..]);
    }
}

fn message_rows(message: &str, width: u16) -> u16 {
    let mut rows = 0_u16;
    message_chunks(message, width, |_| rows = rows.saturating_add(1));
    rows
}

fn draw_message(frame: &mut Frame, message: &str, mut area: Rect, ink: &Ink) {
    if area.is_empty() {
        return;
    }
    // Only retain rows that could actually be shown, even for long subprocess logs.
    let mut lines = VecDeque::new();
    let mut overflow = false;
    message_chunks(message, area.width, |part| {
        if lines.len() == usize::from(area.height) {
            lines.pop_front();
            overflow = true;
        }
        lines.push_back(part);
    });
    if overflow {
        if area.height == 1 {
            write(frame, area, "↑", ink.secondary);
            area = picker::indented(area, 1);
            let last = lines.pop_back().unwrap();
            let tail = if last.width() > usize::from(area.width) {
                last.grapheme_indices(true)
                    .find(|(_, glyph)| glyph.width() != 0)
                    .map_or("", |(start, glyph)| &last[start + glyph.len()..])
            } else {
                last
            };
            frame.render_widget(Paragraph::new(tail), area);
            return;
        } else {
            write(
                frame,
                take_top(&mut area, 1),
                "↑ earlier message text",
                ink.secondary,
            );
            lines.pop_front();
        }
    }
    for part in lines {
        frame.render_widget(Paragraph::new(part), take_top(&mut area, 1));
    }
}

fn menu_list<'a, T, S: AsRef<str>, H: AsRef<str>>(
    frame: &mut Frame,
    panel: Panel,
    items: &'a [T],
    selected: usize,
    label: impl FnMut(&'a T) -> (S, H),
    ink: &Ink,
) -> (Range<usize>, picker::Actions) {
    let visible = choice_list(frame, panel.content, items, selected, label, ink);
    let hint = if usize::from(panel.content.height) < items.len() {
        Cow::Owned(format!("{}/{}  ↑↓", selected + 1, items.len()))
    } else {
        Cow::Borrowed("↑↓ choose")
    };
    let actions = picker_footer(
        frame,
        panel.footer,
        &hint,
        if items.is_empty() { "" } else { "Enter select" },
        "Esc close",
        ink,
    );
    (visible, actions)
}

fn register_choices(
    pointer: &crate::app::NewTabPointer,
    list: Rect,
    visible: Range<usize>,
    actions: picker::Actions,
) {
    use crate::app::NewTabHit;
    pointer.begin();
    for (offset, index) in visible.enumerate() {
        pointer.add(line(list, list.y + offset as u16), NewTabHit::Row(index));
    }
    pointer.add(actions.accept, NewTabHit::Accept);
    pointer.add(actions.back, NewTabHit::Back);
}

fn choice_list<'a, T, S: AsRef<str>, H: AsRef<str>>(
    frame: &mut Frame,
    area: Rect,
    items: &'a [T],
    selected: usize,
    mut label: impl FnMut(&'a T) -> (S, H),
    ink: &Ink,
) -> Range<usize> {
    if area.is_empty() {
        return 0..0;
    }
    let height = usize::from(area.height);
    let selected = selected.min(items.len().saturating_sub(1));
    let first = (selected / height * height).min(items.len().saturating_sub(height));
    for (offset, item) in items[first..].iter().take(height).enumerate() {
        let (name, hint) = label(item);
        option(
            frame,
            line(area, area.y + offset as u16),
            name.as_ref(),
            hint.as_ref(),
            first + offset == selected,
            ink,
        );
    }
    first..(first + height).min(items.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn check_entry(path: &str, session: u64) -> crate::checks::Entry {
        crate::checks::Entry {
            owner: crate::checks::Owner {
                window: 100,
                session,
                pid: 200,
                start: 1,
                window_start: 1,
            },
            worktree: path.into(),
            branch: format!("branch-{session}"),
            revision: "abcdef".into(),
            automatic: true,
            requested_at: 0,
        }
    }

    #[test]
    fn check_rows_track_project_owner_and_fifo_without_open_tabs() {
        let mut view = View {
            project: "/repo/.git".into(),
            phase: Phase::Starting,
            active: Some(check_entry("/repo/owner", 1)),
            queue: vec![
                check_entry("/repo/waiting", 2),
                check_entry("/repo/owner", 3),
                check_entry("/repo/waiting", 4),
            ],
            environment: None,
            error: None,
        };
        let rows = tree_checks(Some(&view));
        assert_eq!(
            rows[Path::new("/repo/owner")],
            (Some(&Phase::Starting), Some(2))
        );
        assert_eq!(rows[Path::new("/repo/waiting")], (None, Some(1)));
        assert!(!rows.contains_key(Path::new("/repo/unrequested")));
        for phase in [Phase::Active, Phase::Stopping, Phase::Blocked] {
            view.phase = phase;
            assert_eq!(
                tree_checks(Some(&view))[Path::new("/repo/owner")].0,
                Some(&view.phase)
            );
        }
        assert!(tree_checks(None).is_empty());
    }

    #[test]
    fn resource_inventory_keeps_project_order_and_external_check_owners_without_focus() {
        let make_project = |order| Project {
            custom_name: false,
            repository: None,
            name: format!("project-{order}"),
            workspaces: vec![test_workspace()],
            trees: Vec::new(),
            active: 0,
            secondary: None,
            secondary_session: None,
            tiled: false,
            focus_secondary: false,
            layout: LayoutMode::Full,
            split_ratio: crate::restore::default_split_ratio(),
            height_ratio: crate::restore::default_split_ratio(),
            grid_sizes: Default::default(),
            order,
        };
        let mut first = make_project(10);
        first.repository = Some(crate::worktree::Repository {
            root: "/repo".into(),
            common_dir: "/repo/.git".into(),
        });
        first.trees.push(test_workspace().tree);
        let second = make_project(20);
        let local = View {
            project: "/repo/.git".into(),
            phase: Phase::Stopped,
            active: None,
            queue: Vec::new(),
            environment: None,
            error: None,
        };
        let external = View {
            project: "/external/.git".into(),
            phase: Phase::Blocked,
            active: Some(check_entry("/external/owner", 71)),
            queue: vec![check_entry("/external/queue", 72)],
            environment: None,
            error: Some("Cleanup unresolved".into()),
        };
        let mut stopped = external.clone();
        stopped.project = "/stopped/.git".into();
        stopped.phase = Phase::Stopped;
        stopped.active = None;
        stopped.queue.clear();
        let checks = [local, external, stopped];
        let inventory = |current: &Project, saved: &[Project]| {
            let mut rows = Vec::new();
            visit_resource_rows(current, saved, &checks, |row| {
                rows.push(match row {
                    ResourceRow::Project(project) => (0, project.order),
                    ResourceRow::Tree(project, index, ..) => (1, project.order + index as u64),
                    ResourceRow::Workspace(project, ..) => (2, project.order),
                    ResourceRow::Check(Some(view)) => (3, u64::from(view.phase == Phase::Stopped)),
                    ResourceRow::External(_) => (4, 0),
                    ResourceRow::Owner(entry) => (5, entry.owner.session),
                    ResourceRow::Queue(position, entry) => {
                        (6 + position as u64, entry.owner.session)
                    }
                    ResourceRow::Blocked(_) => (8, 0),
                    _ => panic!("unexpected resource row"),
                })
            });
            rows
        };
        let before = inventory(&first, std::slice::from_ref(&second));
        let after = inventory(&second, std::slice::from_ref(&first));
        assert_eq!(before, after);
        assert_eq!(
            before,
            [
                (0, 10),
                (3, 1),
                (0, 20),
                (4, 0),
                (3, 0),
                (5, 71),
                (7, 72),
                (8, 0)
            ]
        );
        for width in [23, 37] {
            let bounds = Rect::new(0, 0, width + 2, 3);
            let area = Rect::new(1, 1, width, 1);
            let mut buffer = Buffer::empty(bounds);
            let mut hits = Vec::new();
            draw_resource_row(
                &mut buffer,
                area,
                ResourceRow::Tree(&first, 0, true, (None, None)),
                None,
                &mut hits,
                Chrome::default(),
            );
            assert_eq!(hits.len(), 2);
            assert!(matches!(
                hits[0].action,
                WorktreeHitAction::Open {
                    project: 10,
                    tree: 0
                }
            ));
            assert!(matches!(
                hits[1].action,
                WorktreeHitAction::Remove {
                    project: 10,
                    tree: 0
                }
            ));
            assert_eq!(hits[0].area.right(), hits[1].area.x);
            assert_eq!(hits[1].area.right(), area.right());
            assert_eq!(buffer[(0, 1)].symbol(), " ");
            assert_eq!(buffer[(bounds.right() - 1, 1)].symbol(), " ");
        }
    }

    #[test]
    fn resource_checkouts_follow_check_ownership_even_without_live_panes() {
        let mut owner = test_workspace().tree;
        owner.path = "/repo/owner".into();
        let mut queued = owner.clone();
        queued.id = "queued".into();
        queued.path = "/repo/queued".into();
        let mut dormant = owner.clone();
        dormant.id = "dormant".into();
        dormant.path = "/repo/dormant".into();
        let project = Project {
            custom_name: false,
            repository: Some(crate::worktree::Repository {
                root: "/repo".into(),
                common_dir: "/repo/.git".into(),
            }),
            name: "repo".into(),
            workspaces: vec![test_workspace()],
            trees: vec![owner, queued, dormant],
            active: 0,
            secondary: None,
            secondary_session: None,
            tiled: false,
            focus_secondary: false,
            layout: LayoutMode::Full,
            split_ratio: crate::restore::default_split_ratio(),
            height_ratio: crate::restore::default_split_ratio(),
            grid_sizes: Default::default(),
            order: 0,
        };
        let mut view = View {
            project: "/repo/.git".into(),
            phase: Phase::Active,
            active: Some(check_entry("/repo/owner", 1)),
            queue: vec![check_entry("/repo/queued", 2)],
            environment: None,
            error: None,
        };
        let visible = |view: &View| {
            let mut paths = Vec::new();
            visit_resource_rows(&project, &[], std::slice::from_ref(view), |row| {
                if let ResourceRow::Tree(project, index, ..) = row {
                    paths.push(project.trees[index].path.clone());
                }
            });
            paths
        };
        assert_eq!(
            visible(&view),
            vec![Path::new("/repo/owner"), Path::new("/repo/queued")]
        );
        view.active = None;
        assert_eq!(visible(&view), vec![Path::new("/repo/queued")]);
        view.queue.clear();
        view.phase = Phase::Stopped;
        assert!(visible(&view).is_empty());
    }

    #[test]
    fn resource_check_rows_clip_without_overwriting_neighbor_cells() {
        let view = View {
            project: "/repo/.git".into(),
            phase: Phase::Blocked,
            active: Some(check_entry("/repo/closed-tab", 1)),
            queue: vec![check_entry("/repo/waiting", 2)],
            environment: None,
            error: Some("Conflict: 外部の環境 is still running\nfull detail".into()),
        };
        for width in [1, 2, 23, 37] {
            let bounds = Rect::new(0, 0, width + 2, 3);
            let area = Rect::new(1, 1, width, 1);
            visit_check_rows(Some(&view), &mut |row| {
                let mut buffer = Buffer::empty(bounds);
                let mut hits = Vec::new();
                draw_resource_row(&mut buffer, area, row, None, &mut hits, Chrome::default());
                assert!(hits.is_empty());
                for x in 0..bounds.width {
                    assert_eq!(buffer[(x, 0)].symbol(), " ");
                    assert_eq!(buffer[(x, 2)].symbol(), " ");
                }
                assert_eq!(buffer[(0, 1)].symbol(), " ");
                assert_eq!(buffer[(bounds.right() - 1, 1)].symbol(), " ");
            });
        }
    }

    fn test_workspace() -> Workspace {
        Workspace {
            instance: 1,
            services: Default::default(),
            custom_name: None,
            tree: crate::worktree::Worktree {
                id: "terminal:test".into(),
                path: ".".into(),
                branch: String::new(),
                head: String::new(),
                is_main: false,
                locked: false,
                bare: false,
                prunable: false,
            },
            source: None,
            sessions: Vec::new(),
            terminal_splits: Vec::new(),
            selected: 0,
            removing: false,
        }
    }

    fn row_text(buffer: &Buffer, area: Rect, row: u16) -> String {
        let mut text = String::with_capacity(area.width as usize);
        let mut column = area.x;
        while column < area.right() {
            let symbol = buffer[(column, row)].symbol();
            text.push_str(symbol);
            column += symbol.width().max(1) as u16;
        }
        text
    }

    #[test]
    fn pane_targets_keep_shared_workspace_sessions_independent_when_collapsed() {
        let mut project = Project {
            custom_name: false,
            repository: None,
            name: "test".into(),
            workspaces: vec![test_workspace()],
            trees: Vec::new(),
            active: 0,
            secondary: Some(0),
            secondary_session: Some(1),
            tiled: false,
            focus_secondary: false,
            layout: LayoutMode::Vertical,
            split_ratio: crate::restore::default_split_ratio(),
            height_ratio: crate::restore::default_split_ratio(),
            grid_sizes: Default::default(),
            order: 0,
        };
        for layout in [LayoutMode::Vertical, LayoutMode::Horizontal] {
            project.layout = layout;
            for focus_secondary in [false, true] {
                project.focus_secondary = focus_secondary;
                for size in [Size::new(80, 24), Size::new(30, 10), Size::new(80, 15)] {
                    let (_, count) = pane_areas(layout, true, project.split_ratio, size);
                    if count == 2 {
                        assert_eq!(pane_target(&project, 0, count), (0, 0, false));
                        assert_eq!(pane_target(&project, 1, count), (0, 1, true));
                    } else {
                        assert_eq!(
                            pane_target(&project, 0, count),
                            (0, usize::from(focus_secondary), focus_secondary)
                        );
                    }
                }
            }
        }
        project.workspaces.push(test_workspace());
        project.workspaces[1].selected = 2;
        project.secondary = Some(1);
        project.secondary_session = None;
        assert_eq!(pane_target(&project, 0, 2), (0, 0, false));
        assert_eq!(pane_target(&project, 1, 2), (1, 2, true));
        assert_eq!(pane_target(&project, 0, 1), (1, 2, true));
        project.layout = LayoutMode::Full;
        assert_eq!(pane_target(&project, 0, 1), (0, 0, false));
    }

    #[test]
    fn shared_workspace_draws_each_sessions_header_output_cursor_and_selection() {
        let directory = tempfile::tempdir().unwrap();
        let mut workspace = test_workspace();
        workspace.tree.path = directory.path().to_owned();
        let (tx, _rx) = std::sync::mpsc::sync_channel(16);
        let panes = [Rect::new(0, 1, 100, 12), Rect::new(100, 1, 100, 12)];
        let bodies = panes.map(split_body);
        for id in 1..=2 {
            workspace.sessions.push(
                crate::terminal::Session::spawn(
                    id,
                    "shell",
                    None,
                    directory.path(),
                    &directory.path().join("unused.sock"),
                    tx.clone(),
                    bodies[0].height,
                    bodies[0].width,
                    Some(("/bin/cat".into(), Vec::new())),
                    false,
                    None,
                )
                .unwrap(),
            );
        }
        // The transcripts below stand in for what the programs wrote.
        for session in &workspace.sessions {
            session.mark_output();
        }
        workspace.sessions[0]
            .parser
            .lock()
            .process(b"first transcript");
        workspace.sessions[1]
            .parser
            .lock()
            .process(b"second transcript\r\nsecond cursor");
        let mut terminal = Terminal::new(TestBackend::new(200, 13)).unwrap();
        for focused in 0..2 {
            terminal
                .draw(|frame| {
                    for (selected, area) in panes.iter().copied().enumerate() {
                        let (body, scrollbar) = draw_workspace(
                            frame,
                            &workspace,
                            selected,
                            area,
                            2,
                            selected == focused,
                            PanePaint::WithCursor,
                            None,
                            Chrome::default(),
                        );
                        assert_eq!(body, bodies[selected]);
                        assert!(scrollbar.is_none());
                    }
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            for (selected, pane) in panes.iter().enumerate() {
                let header = row_text(buffer, *pane, pane.y);
                assert_eq!(header.contains('›'), selected == focused);
                let content = bodies[selected];
                for x in [content.x, content.right() - 1] {
                    let cell = &buffer[(x, content.y)];
                    assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
                }
                assert!(!workspace.sessions[selected].dirty.load(Ordering::Acquire));
            }
            assert!(row_text(buffer, bodies[0], bodies[0].y).starts_with("first transcript"));
            assert!(row_text(buffer, bodies[1], bodies[1].y).starts_with("second transcript"));
            let (row, column) = workspace.sessions[focused]
                .parser
                .lock()
                .screen()
                .cursor_position();
            let cursor = terminal.get_cursor_position().unwrap();
            assert_eq!(
                (cursor.x, cursor.y),
                (bodies[focused].x + column, bodies[focused].y + row)
            );
        }
        let mut selection = crate::selection::Selection::new(
            workspace.sessions[1].id,
            bodies[1],
            workspace.sessions[1].parser.lock().screen(),
            bodies[1].x,
            bodies[1].y,
        );
        selection.update(bodies[1].x + 5, bodies[1].y);
        workspace.sessions[1]
            .parser
            .lock()
            .process(b"\x1b[Hchanged");
        terminal
            .draw(|frame| {
                for (selected, area) in panes.iter().copied().enumerate() {
                    draw_workspace(
                        frame,
                        &workspace,
                        selected,
                        area,
                        2,
                        selected == 0,
                        PanePaint::WithCursor,
                        Some(&selection),
                        Chrome::default(),
                    );
                }
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(row_text(buffer, bodies[1], bodies[1].y).starts_with("second transcript"));
        assert_eq!(selection.text(), "second");
        assert_eq!(buffer[(bodies[1].x, bodies[1].y)].bg, ACCENT);
        assert_ne!(buffer[(bodies[0].x, bodies[0].y)].bg, ACCENT);
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (bodies[0].x + 16, bodies[0].y));

        workspace.sessions[1].state = AgentState::Exited;
        workspace.sessions[1].message = Some("test exit".into());
        for row in 0..30 {
            workspace.sessions[1]
                .parser
                .lock()
                .process(format!("history {row}\r\n").as_bytes());
        }
        terminal
            .draw(|frame| {
                for (selected, area) in panes.iter().copied().enumerate() {
                    let (_, bar) = draw_workspace(
                        frame,
                        &workspace,
                        selected,
                        area,
                        2,
                        selected == 1,
                        PanePaint::WithCursor,
                        None,
                        Chrome::default(),
                    );
                    assert_eq!(bar.is_some(), selected == 1);
                    if let Some(bar) = bar {
                        assert_eq!(bar.track.x, bodies[selected].right());
                    }
                }
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(!row_text(buffer, panes[0], panes[0].y).contains("Exited ("));
        assert!(row_text(buffer, panes[1], panes[1].y).contains("Exited (test exit)"));
    }

    /// A workspace whose only session is an idle `cat` sized to `body`.
    fn cat_workspace(
        directory: &std::path::Path,
        body: Rect,
    ) -> (Workspace, std::sync::mpsc::Receiver<crate::event::Event>) {
        let mut workspace = test_workspace();
        workspace.tree.path = directory.to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        workspace.sessions.push(
            crate::terminal::Session::spawn(
                1,
                "shell",
                None,
                directory,
                &directory.join("unused.sock"),
                tx,
                body.height,
                body.width,
                Some(("/bin/cat".into(), Vec::new())),
                false,
                None,
            )
            .unwrap(),
        );
        (workspace, rx)
    }

    #[test]
    fn find_defers_pane_cells_and_starting_line_but_keeps_fit_and_scrollbar() {
        let directory = tempfile::tempdir().unwrap();
        let area = Rect::new(0, 1, 35, 10);
        let (workspace, _rx) = cat_workspace(directory.path(), Rect::new(0, 0, 48, 18));
        let session = &workspace.sessions[0];
        session
            .parser
            .lock()
            .process(&b"under search\r\n".repeat(40));
        let mut terminal = Terminal::new(TestBackend::new(35, 11)).unwrap();
        for count in [1, 2] {
            let body = pane_body(area, count, Some(session));
            let selection = crate::selection::Selection::new(
                session.id,
                body,
                session.parser.lock().screen(),
                body.x,
                body.y,
            );
            for selection in [None, Some(&selection)] {
                session.dirty.store(true, Ordering::Release);
                terminal
                    .draw(|frame| {
                        frame
                            .buffer_mut()
                            .set_style(body, Style::default().bg(ACCENT));
                        let (drawn, bar) = draw_workspace(
                            frame,
                            &workspace,
                            0,
                            area,
                            count,
                            true,
                            PanePaint::Find,
                            selection,
                            Chrome::default(),
                        );
                        assert_eq!(drawn, body);
                        let buffer = frame.buffer_mut();
                        let bar = bar.unwrap();
                        if count == 2 {
                            assert_eq!(bar.track.x, body.right());
                            assert_eq!(buffer[(bar.thumb.x, bar.thumb.y)].symbol(), "┃");
                        } else {
                            assert_eq!(bar.track.x, body.right() - 1);
                        }
                        for y in body.y..body.bottom() {
                            for x in body.x..body.right() {
                                let cell = &buffer[(x, y)];
                                assert_eq!((cell.symbol(), cell.bg), (" ", ACCENT));
                            }
                        }
                    })
                    .unwrap();
                assert!(!session.dirty.load(Ordering::Acquire));
                let fitted = session.with_view_screen(session.parser.lock().screen(), |s| s.size());
                assert_eq!(fitted, (body.height, body.width));
            }
        }
    }

    #[test]
    fn find_paints_the_first_matching_split_pane_and_alerts_keep_the_live_background() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::strip_test_app();
        let (mut workspace, _rx) = cat_workspace(directory.path(), Rect::new(0, 0, 58, 20));
        let session = &mut workspace.sessions[0];
        session.kind = "remote".into();
        session.remote_host = Some(crate::terminal::RemoteHost {
            reconnect_error: None,
            listed_once: true,
            label: "Workbox".into(),
            device: "1".repeat(32).parse().unwrap(),
            job: "2".repeat(32).parse().unwrap(),
        });
        session.state = AgentState::Exited;
        session.mark_output();
        let parser = session.parser.clone();
        parser.lock().process(b"snapshot");
        let mut find = crate::find::Find::new(1, session.id, parser.lock().screen());
        find.edit(|query| query.push_str("snapshot"));
        parser.lock().process(b"\x1b[Hlatest output");
        app.project.workspaces[0] = workspace;
        app.project.secondary = Some(0);
        app.project.secondary_session = Some(0);
        app.project.layout = LayoutMode::Vertical;
        app.modal = Some(Modal::Find(find));
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        resize_sessions(&mut app, terminal.size().unwrap()).unwrap();
        for (search, alert) in [(true, false), (true, true), (false, false)] {
            if !search {
                app.modal = None;
            }
            app.alert = alert.then(|| crate::app::Alert {
                title: "Test alert",
                text: "message".into(),
            });
            terminal
                .draw(|frame| {
                    draw_window(frame, &mut app, true);
                })
                .unwrap();
            let [left, right] = &app.panes[..] else {
                panic!("expected two panes");
            };
            assert_eq!(left.body, Rect::new(1, 4, 58, 20));
            assert_eq!(right.body, Rect::new(61, 4, 58, 20));
            let buffer = terminal.backend().buffer();
            for pane in [left, right] {
                assert!(row_text(buffer, pane.area, pane.area.y).contains("Workbox"));
                assert_eq!(pane.viewer_controls.unwrap().close.y, pane.body.y - 1);
            }
            assert!(row_text(buffer, right.body, right.body.y - 1).contains("Close"));
            assert!(row_text(buffer, right.body, right.body.y).starts_with("latest output"));
            assert_eq!(buffer[(right.area.x, right.body.y)].symbol(), "│");
            let bar = row_text(buffer, left.body, left.body.y - 1);
            let content = row_text(buffer, left.body, left.body.y);
            if search && !alert {
                assert!(bar.contains("Find") && bar.contains("1/1"));
                assert!(content.starts_with("snapshot"));
                assert_eq!(buffer[(left.body.x, left.body.y)].bg, AMBER);
                let cursor = terminal.get_cursor_position().unwrap();
                assert_eq!((cursor.x, cursor.y), (left.body.x + 16, left.body.y - 1));
            } else {
                assert!(bar.contains("Close"));
                assert!(content.starts_with("latest output"));
            }
        }
    }

    #[test]
    fn vs16_emoji_keep_their_single_vt100_column() {
        let directory = tempfile::tempdir().unwrap();
        let area = Rect::new(0, 1, 40, 6);
        let content = split_body(area);
        let (workspace, _rx) = cat_workspace(directory.path(), content);
        workspace.sessions[0]
            .parser
            .lock()
            .process("⚠\u{fe0f}ab".as_bytes());
        workspace.sessions[0].mark_output();
        let mut terminal = Terminal::new(TestBackend::new(40, 7)).unwrap();
        terminal
            .draw(|frame| {
                draw_workspace(
                    frame,
                    &workspace,
                    0,
                    area,
                    2,
                    true,
                    PanePaint::WithCursor,
                    None,
                    Chrome::default(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        // vt100 keeps the sequence in one column, so the outer terminal must use one too.
        assert_eq!(buffer[(content.x, content.y)].symbol(), "⚠");
        assert_eq!(buffer[(content.x + 1, content.y)].symbol(), "a");
        // Copied text still comes from vt100's untouched cell.
        let parser = workspace.sessions[0].parser.lock();
        assert_eq!(parser.screen().cell(0, 0).unwrap().contents(), "⚠\u{fe0f}");
    }

    #[test]
    fn cursor_stays_visible_in_pending_wrap_column() {
        let directory = tempfile::tempdir().unwrap();
        let area = Rect::new(0, 1, 12, 6);
        let content = split_body(area);
        assert_eq!(content.width, 10);
        let (workspace, _rx) = cat_workspace(directory.path(), content);
        workspace.sessions[0].parser.lock().process(b"0123456789");
        // The last column is written, so vt100 parks the cursor one past it.
        let cursor = workspace.sessions[0]
            .parser
            .lock()
            .screen()
            .cursor_position();
        assert_eq!(cursor, (0, 10));
        let mut terminal = Terminal::new(TestBackend::new(12, 7)).unwrap();
        terminal
            .draw(|frame| {
                draw_workspace(
                    frame,
                    &workspace,
                    0,
                    area,
                    2,
                    true,
                    PanePaint::WithCursor,
                    None,
                    Chrome::default(),
                );
            })
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (content.x + 9, content.y));
    }

    #[test]
    fn fitted_linked_view_selects_the_link_painted_at_its_right_margin() {
        let directory = tempfile::tempdir().unwrap();
        let (workspace, _rx) = cat_workspace(directory.path(), Rect::new(0, 0, 32, 12));
        let session = &workspace.sessions[0];
        let mut parser = session.parser.lock();
        parser.process(
            b"\x1b[12;1Hinput\x1b[12;29H\x1b]8;;https://example.org\x07link\x1b]8;;\x07\x1b[12;6H",
        );
        let body = Rect::new(2, 1, 16, 4);
        session.fit_screen(&mut parser, body);
        let mut selection =
            session.selection(body, parser.screen(), body.right() - 4, body.bottom() - 1);
        assert_eq!(selection.link().as_deref(), Some("https://example.org"));
        selection.update(body.right() - 1, body.bottom() - 1);
        assert_eq!(selection.text(), "link");
    }

    #[test]
    fn narrowed_history_clips_wide_glyphs_at_the_pane_edge() {
        let mut parser = vt100::Parser::new(2, 5, 3);
        parser.process("ab界\r\nx\r\ny".as_bytes());
        parser.screen_mut().set_size(2, 3);
        parser.screen_mut().set_scrollback(1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
        buffer[(3, 0)].set_symbol("┃");
        let row = parser.screen().visible_rows().next().unwrap();
        copy_row(&mut buffer, Rect::new(0, 0, 3, 1), 0, row.cells(), 0..0);
        assert_eq!(buffer[(1, 0)].symbol(), "b");
        assert_eq!(buffer[(2, 0)].symbol(), " ");
        assert_eq!(buffer[(3, 0)].symbol(), "┃");
    }

    #[test]
    fn pane_rows_preserve_terminal_defaults_and_application_colors() {
        let mut parser = vt100::Parser::new(1, 5, 0);
        parser.process(b"D\x1b[7mR\x1b[0;34;48;2;1;2;3mA\x1b[39;49mZ");
        let area = Rect::new(0, 0, 5, 1);
        let mut buffer = Buffer::empty(area);
        buffer.set_style(area, Style::default().fg(FG).bg(SURFACE));
        let row = parser.screen().visible_rows().next().unwrap();
        copy_row(&mut buffer, area, 0, row.cells(), 0..0);
        for x in [0, 1, 3, 4] {
            let cell = &buffer[(x, 0)];
            assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
            assert_eq!(cell.modifier.contains(Modifier::REVERSED), x == 1);
        }
        let explicit = &buffer[(2, 0)];
        assert_eq!(
            (explicit.fg, explicit.bg),
            (Color::Indexed(4), Color::Rgb(1, 2, 3))
        );
    }

    #[test]
    fn blank_terminal_setup_does_not_hide_first_real_output() {
        use std::time::{Duration, Instant};
        let directory = tempfile::tempdir().unwrap();
        let area = Rect::new(0, 1, 100, 6);
        let content = split_body(area);
        let (tx, _rx) = std::sync::mpsc::sync_channel(16);
        let spawn = |kind: &str, chat: Option<&str>, program: &str, args: &[&str]| {
            let mut workspace = test_workspace();
            workspace.tree.path = directory.path().to_owned();
            workspace.sessions.push(
                crate::terminal::Session::spawn(
                    1,
                    kind,
                    chat.map(crate::integration::Resume::Chat),
                    directory.path(),
                    &directory.path().join("unused.sock"),
                    tx.clone(),
                    content.height,
                    content.width,
                    Some((program.into(), args.iter().map(|&arg| arg.into()).collect())),
                    false,
                    None,
                )
                .unwrap(),
            );
            workspace
        };
        let draw = |workspace: &Workspace, area: Rect| {
            let mut terminal = Terminal::new(TestBackend::new(100, 7)).unwrap();
            terminal
                .draw(|frame| {
                    draw_workspace(
                        frame,
                        workspace,
                        0,
                        area,
                        2,
                        true,
                        PanePaint::WithCursor,
                        None,
                        Chrome::default(),
                    );
                })
                .unwrap();
            terminal.backend().buffer().clone()
        };
        // Terminal setup and a screen of blanks show nothing, so an agent that has sent only
        // those is still starting. Once text shows, its output is drawn as it is.
        let script = "printf '\\033[?1049h\\033[?1000h%200s' ''; read line; \
                      printf '\\033[Hpainted'; sleep 5";
        let workspace = spawn("omp", None, "/bin/sh", &["-c", script]);
        let session = &workspace.sessions[0];
        let deadline = Instant::now() + Duration::from_secs(5);
        while session.parser.lock().screen().contents().is_empty() {
            assert!(Instant::now() < deadline, "the blanks never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!session.has_output());
        // The newline ends the program's `read`; its echo moves the cursor and paints nothing.
        session.paste("\n").unwrap();
        while !session.has_output() {
            assert!(Instant::now() < deadline, "the program never painted");
            std::thread::sleep(Duration::from_millis(10));
        }
        let buffer = draw(&workspace, area);
        assert_eq!(row_text(&buffer, content, content.y).trim_end(), "painted");
        // A program that exited without painting is not starting any more.
        let workspace = spawn("omp", None, "/bin/sh", &["-c", "exit 0"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while workspace.sessions[0].alive.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "the program never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        let buffer = draw(&workspace, area);
        assert!(row_text(&buffer, content, content.y).trim().is_empty());
    }

    #[test]
    fn split_picker_keeps_every_selection_and_controls_inside_available_space() {
        let ink = Ink::new(Some(crate::kitty::WindowColors {
            foreground: [55, 30, 20],
            background: [245, 230, 210],
        }));
        for size in [Size::new(30, 10), Size::new(80, 24)] {
            let bounds = Rect::new(0, 0, size.width, size.height);
            let mut terminal = Terminal::new(TestBackend::new(size.width, size.height)).unwrap();
            let mut selected_rows = Vec::new();
            for selected in 0..2 {
                terminal
                    .draw(|frame| {
                        draw_split_picker(
                            frame,
                            &Default::default(),
                            bounds,
                            selected,
                            &ink,
                            &Default::default(),
                        )
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let row = (0..bounds.bottom())
                    .find(|&row| row_text(buffer, bounds, row).contains('▎'))
                    .expect("selected split action must be visible");
                selected_rows.push(row);
                let marker = (0..bounds.width)
                    .find(|&x| buffer[(x, row)].symbol() == "▎")
                    .unwrap();
                assert_eq!(Some(buffer[(marker, row)].bg), ink.selection.bg);
                assert_eq!(Some(buffer[(marker - 1, row)].bg), ink.surface.bg);
                assert!((row + 1..bounds.bottom()).any(|row| {
                    let text = row_text(buffer, bounds, row);
                    text.contains("Enter") && text.contains("Esc")
                }));
            }
            assert!(selected_rows.windows(2).all(|rows| rows[0] < rows[1]));
        }
    }

    #[test]
    fn shell_side_margins_follow_the_available_pane_width() {
        for (width, inset) in [(30, 0), (39, 0), (40, 1), (79, 1), (80, 2), (160, 2)] {
            let area = Rect::new(3, 2, width, 24);
            assert_eq!(
                single_pane_body(area, "shell"),
                Rect::new(area.x + inset, area.y, width - 2 * inset, area.height)
            );
            assert_eq!(
                single_pane_body(area, "remote"),
                single_pane_body(area, "shell")
            );
            assert_eq!(single_pane_body(area, "codex"), area);
            assert_eq!(pane_body(area, 1, None), area);
        }
    }

    #[test]
    fn pane_bodies_fill_available_height_without_covering_headers() {
        for size in [
            Size::new(30, 10),
            Size::new(80, 23),
            Size::new(59, 24),
            Size::new(80, 24),
            Size::new(240, 80),
        ] {
            for layout in [
                LayoutMode::Full,
                LayoutMode::Vertical,
                LayoutMode::Horizontal,
            ] {
                let (panes, count) =
                    pane_areas(layout, true, crate::restore::default_split_ratio(), size);
                let top = if size.height < 24 { 1 } else { 2 };
                assert_eq!(panes[0].y, top);
                for area in panes.into_iter().take(count) {
                    let content = pane_body(area, count, None);
                    if count == 1 {
                        assert_eq!(content, Rect::new(0, top, size.width, size.height - top));
                    } else {
                        assert_eq!(content.y, area.y + 1);
                        assert_eq!(content.bottom(), area.bottom());
                        assert_eq!(content.width, area.width - 2);
                    }
                }
            }
        }
    }

    #[test]
    fn vertical_ratios_fill_width_without_moving_content_into_the_divider() {
        let scale = crate::restore::SPLIT_RATIO_SCALE;
        for width in [60, 61, 80, 121, 240] {
            let size = Size::new(width, 24);
            for ratio in [0, 1, scale / 4, scale / 2, 3 * scale / 4, scale, u16::MAX] {
                let (panes, count) = pane_areas(LayoutMode::Vertical, true, ratio, size);
                assert_eq!(count, 2);
                let divider = divider(Cut::pair(Axis::Columns), terminal_area(size, 0), panes[0]);
                let [left, right] = panes.map(split_body);
                assert_eq!(count, 2);
                assert_eq!(panes[0].x, 0);
                assert_eq!(panes[0].width + panes[1].width, size.width);
                assert!(panes.iter().all(|pane| pane.width >= 28));
                assert_eq!(panes[0].right(), panes[1].x);
                assert_eq!(panes[1].right(), size.width);
                assert_eq!(left.y, right.y);
                assert_eq!(left.height, right.height);
                assert_eq!(left.bottom(), size.height);
                assert_eq!(divider.span, size.width);
                assert_eq!(
                    divider.track,
                    Rect::new(panes[0].right(), left.y, 1, left.height)
                );
                assert_eq!(left.right() + MARGIN, divider.track.x);
                assert_eq!(divider.track.x, panes[1].x);
                assert_eq!(divider.handle.right(), right.x);
                assert_eq!(right.right() + MARGIN, size.width);
                assert_eq!(divider.handle.x, left.right());
                let above = divider.handle.y - divider.track.y;
                let below = divider.track.bottom() - divider.handle.bottom();
                assert!(above.abs_diff(below) <= 1);
                if ratio == 0 {
                    assert_eq!(panes[0].width, 28);
                } else if ratio >= scale {
                    assert_eq!(panes[1].width, 28);
                }
            }
        }
    }

    #[test]
    fn resizing_preserves_unclamped_split_proportions_and_body_alignment() {
        let scale = u32::from(crate::restore::SPLIT_RATIO_SCALE);
        for ratio in [2_500, 4_000, 6_500, 7_500] {
            for size in [
                Size::new(160, 24),
                Size::new(240, 48),
                Size::new(120, 16),
                Size::new(181, 25),
                Size::new(160, 24),
            ] {
                let (panes, count) = pane_areas(LayoutMode::Vertical, true, ratio, size);
                assert_eq!(count, 2);
                let divider = divider(Cut::pair(Axis::Columns), terminal_area(size, 0), panes[0]);
                let desired = u32::from(size.width) * u32::from(ratio);
                let actual = u32::from(panes[0].width) * scale;
                assert!(actual.abs_diff(desired) <= scale / 2);
                for pane in panes {
                    let content = split_body(pane);
                    assert_eq!(content.width + 2 * MARGIN, pane.width);
                    assert_eq!(content.y, pane.y + 1);
                    assert_eq!(content.bottom(), size.height);
                    assert_eq!(divider.track.y, content.y);
                    assert_eq!(divider.track.height, content.height);
                }
            }
        }
    }

    #[test]
    fn collapsed_and_full_panes_ignore_the_split_ratio() {
        for size in [
            Size::new(30, 10),
            Size::new(59, 24),
            Size::new(80, 15),
            Size::new(80, 24),
        ] {
            for layout in [
                LayoutMode::Full,
                LayoutMode::Horizontal,
                LayoutMode::Vertical,
            ] {
                for split in [false, true] {
                    if layout != LayoutMode::Full && split && size.width >= 60 && size.height >= 16
                    {
                        continue;
                    }
                    let baseline =
                        pane_areas(layout, split, crate::restore::default_split_ratio(), size);
                    for ratio in [0, 2_500, 7_500, u16::MAX] {
                        let (panes, count) = pane_areas(layout, split, ratio, size);
                        assert_eq!((panes, count), baseline);
                        assert_eq!(count, 1);
                        if count == 1 {
                            assert_eq!(panes, [terminal_area(size, 0), Rect::default()]);
                        } else {
                            assert_eq!(count, 2);
                            assert_eq!(panes[0].width, size.width);
                            assert_eq!(panes[1].width, size.width);
                            assert_eq!(panes[0].bottom() + 1, panes[1].y);
                            assert_eq!(panes[1].bottom(), size.height);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn scrollbar_measurement_preserves_history_view_and_hides_on_alternate_screen() {
        let mut parser = vt100::Parser::new(8, 30, 32);
        let body = Rect::new(1, 2, 30, 8);
        let measure = |screen: &vt100::Screen| {
            scrollbar(
                screen,
                body,
                body.right(),
                (screen.scrollback(), screen.history_rows()),
            )
        };
        assert!(measure(parser.screen()).is_none());
        for row in 0..70 {
            parser.process(format!("line-{row}\r\n").as_bytes());
        }
        parser.screen_mut().set_scrollback(15);
        let contents = parser.screen().contents();
        let bar = measure(parser.screen()).unwrap();
        assert_eq!(bar.max_offset, 32);
        assert_eq!(parser.screen().scrollback(), 15);
        assert_eq!(parser.screen().contents(), contents);
        assert!(bar.thumb.y > bar.track.y);
        assert!(bar.thumb.bottom() < bar.track.bottom());
        parser.process(b"\x1b[?1049h");
        assert!(measure(parser.screen()).is_none());
    }

    #[test]
    fn long_unicode_input_scrolls_with_cursor_inside_input_row() {
        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        let area = Rect::new(3, 4, 24, 1);
        for input in ["short".to_owned(), "界e\u{301}".repeat(100)] {
            terminal
                .draw(|frame| input_line(frame, area, &input, true))
                .unwrap();
            let cursor = terminal.get_cursor_position().unwrap();
            assert_eq!(cursor.y, area.y);
            assert!(cursor.x >= area.x && cursor.x < area.right());
            if input.width() >= area.width as usize {
                assert_eq!(
                    terminal.backend().buffer()[(cursor.x - 1, cursor.y)].symbol(),
                    "e\u{301}"
                );
            }
        }
    }

    #[test]
    fn quit_dialog_fits_the_window_with_and_without_handoff() {
        for (width, height) in [(30, 10), (44, 10), (100, 32)] {
            for handoff in [false, true] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|frame| {
                        quit::draw(
                            frame,
                            &Default::default(),
                            &Default::default(),
                            handoff,
                            &Ink::new(None),
                        );
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let screen = (0..height)
                    .map(|row| row_text(buffer, buffer.area, row))
                    .collect::<Vec<_>>()
                    .join("\n");
                let (stops, stays, back) = if width == 30 {
                    ("Sessions & checks stop", "Checkouts/volumes stay", "Stay")
                } else {
                    (
                        "Sessions and owned checks stop",
                        "Checkouts and volumes stay",
                        "Keep open",
                    )
                };
                for label in [
                    "Exit Crit?",
                    stops,
                    "Saved chats reopen",
                    stays,
                    "Esc",
                    back,
                    "Y  Exit",
                ] {
                    assert!(
                        screen.contains(label),
                        "{label:?} missing at {width}×{height}\n{screen}"
                    );
                }
                let handoff_label = if width == 30 {
                    "M  Hand off & exit"
                } else {
                    "M  Hand off eligible chats and quit"
                };
                assert_eq!(screen.contains(handoff_label), handoff, "{screen}");
                assert!(!screen.contains('…'), "{screen}");
            }
        }
    }

    #[test]
    fn minimum_size_confirmation_keeps_deletion_consequences_and_controls_visible() {
        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        terminal
            .draw(|frame| {
                let ink = Ink::new(None);
                let panel = ink.dialog(
                    frame,
                    &Default::default(),
                    frame.area(),
                    "Confirm",
                    Size::new(76, 14),
                    6,
                );
                let message =
                    confirmation_message(&Confirm::RemoveWorktree { tree: None }, panel.content);
                draw_confirmation(frame, panel, &message, &ink);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<_> = (0..10).map(|y| row_text(buffer, buffer.area, y)).collect();
        for text in [
            "Delete this checkout?",
            "Ignored files",
            "Branch remains.",
            "y confirm",
            "Esc/n",
        ] {
            assert!(
                rows.iter().any(|row| row.contains(text)),
                "{text}: {rows:?}"
            );
        }
    }

    #[test]
    fn overflow_message_shows_final_cause_and_overflow_marker() {
        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        terminal
            .draw(|frame| {
                draw_message(
                    frame,
                    "preparing\nchecking\nprogress\nFATAL\n",
                    Rect::new(1, 8, 28, 2),
                    &Ink::new(None),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(1, 8)].symbol(), "↑");
        assert_eq!(buffer[(1, 9)].symbol(), "F");
        assert_eq!(buffer[(5, 9)].symbol(), "L");
    }

    #[test]
    fn message_chunks_preserve_unicode_and_newline_boundaries() {
        let mut chunks = Vec::new();
        message_chunks("界界e\u{301}\nlast", 4, |chunk| chunks.push(chunk));
        assert_eq!(chunks, ["界界", "e\u{301}", "last"]);
        assert!(chunks.iter().all(|chunk| chunk.width() <= 4));
        // A VS16 emoji is one two-column unit, and a ZWJ sequence is never split.
        let vs16 = "⚠\u{fe0f}".repeat(3);
        let mut emoji = Vec::new();
        message_chunks(&vs16, 4, |chunk| emoji.push(chunk));
        assert_eq!(emoji, ["⚠\u{fe0f}⚠\u{fe0f}", "⚠\u{fe0f}"]);
        let mut family = Vec::new();
        message_chunks("ab👨\u{200d}👩\u{200d}👧cd", 4, |chunk| {
            family.push(chunk)
        });
        assert_eq!(family, ["ab👨\u{200d}👩\u{200d}👧", "cd"]);
        // Ratatui drops control characters, so they take no columns on either path.
        let mut controls = Vec::new();
        message_chunks("ab\tcd\r\n界\u{1b}[0m", 4, |chunk| controls.push(chunk));
        assert_eq!(controls, ["ab\tcd\r", "界\u{1b}[0", "m"]);
    }

    #[test]
    fn list_keeps_selected_item_visible_after_overflow() {
        let mut terminal = Terminal::new(TestBackend::new(30, 10)).unwrap();
        let mut formatted = Vec::new();
        let choices: Vec<_> = (0..4000).collect();
        terminal
            .draw(|frame| {
                let panel = Panel {
                    header: Rect::default(),
                    content: Rect::new(2, 2, 24, 3),
                    footer: Rect::new(2, 5, 24, 1),
                };
                menu_list(
                    frame,
                    panel,
                    &choices,
                    3999,
                    |&index| {
                        formatted.push(index);
                        (format!("item {index}\ncontinued"), "")
                    },
                    &Ink::new(None),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(formatted, [3997, 3998, 3999]);
        assert!(row_text(buffer, buffer.area, 4).contains("▎ item 3999�continued"));
        let footer = row_text(buffer, buffer.area, 5);
        assert!(footer.contains("4000/4000") && footer.contains("Enter") && footer.contains("Esc"));
    }

    #[test]
    fn project_picker_labels_keep_parent_suffixes_on_one_line() {
        let first = Path::new("/very/long/shared/path/界面");
        let second = Path::new("/very/long/shared/path/文書");
        assert_eq!(project_row_label("cli", Some(first), 10), "cli  …界面");
        assert_eq!(project_row_label("cli", Some(second), 9), "cli  …書");
        assert_eq!(project_row_label("界面-tools", Some(first), 5), "界面…");
        assert_eq!(
            project_row_label("cli\napp", Some(Path::new("/work\rdir")), 30),
            "cli�app  /work�dir"
        );
    }

    #[test]
    fn alert_preserves_dismiss_controls_and_final_unicode_cause() {
        for size in [Size::new(30, 10), Size::new(80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(size.width, size.height)).unwrap();
            let diagnostic = format!("{}原因: 界e\u{301}", "checking\n".repeat(100));
            terminal
                .draw(|frame| draw_alert(frame, &Default::default(), "Error", &diagnostic))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let rows: Vec<_> = (0..size.height)
                .map(|row| row_text(buffer, buffer.area, row))
                .collect();
            let cause = rows
                .iter()
                .position(|row| row.contains("原因: 界e\u{301}"))
                .unwrap();
            let controls = rows
                .iter()
                .position(|row| row.contains("Enter") && row.contains("Esc"))
                .unwrap();
            assert!(cause < controls);
            assert!(rows.iter().any(|row| row.contains('↑')));
        }
    }

    #[test]
    fn startup_wave_bounces_and_keeps_the_label_at_narrow_widths() {
        let rows = |width, height, tick| {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| draw_startup_updates(frame, tick))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..height)
                .map(|y| row_text(buffer, buffer.area, y).trim().to_owned())
                .filter(|row| !row.is_empty())
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(80, 10, 0), ["Checking for updates...  ⣿⣶⣤⣀········"]);
        assert_eq!(rows(80, 10, 11), ["Checking for updates...  ········⣀⣤⣶⣿"]);
        assert_eq!(rows(80, 10, 12), rows(80, 10, 11));
        assert_eq!(rows(80, 10, 23), rows(80, 10, 0));
        assert_eq!(rows(30, 4, 0), ["Checking for updates...", "⣿⣶⣤⣀········"]);
        assert_eq!(rows(24, 2, 1), ["Checking for updates...", "⣤"]);
        assert_eq!(rows(28, 1, 1), ["Checking for updates...  ⣤"]);
        assert_eq!(rows(23, 1, 1), ["Checking for updates..."]);
    }

    #[test]
    fn selected_tab_uses_the_renderers_own_colors() {
        let foreground = [224, 216, 208];
        let background = [32, 24, 16];
        for (fg, bg, tint) in [
            (foreground, background, Color::Rgb(56, 48, 40)),
            (background, foreground, Color::Rgb(200, 192, 184)),
        ] {
            let colors = crate::kitty::WindowColors {
                foreground: fg,
                background: bg,
            };
            assert_eq!(tab_color(colors, 32), tint);
            let [r, g, b] = fg;
            assert_eq!(tab_color(colors, 256), Color::Rgb(r, g, b));
        }
    }

    #[test]
    fn unsaved_window_label_leaves_the_toolbar_controls_clickable() {
        let mut terminal = Terminal::new(TestBackend::new(30, 1)).unwrap();
        for (native, interactive, expected) in [
            (false, false, "Unsaved"),
            (false, true, "Unsaved  ⋯  +"),
            (true, true, "Unsaved  Pane keys"),
        ] {
            let mut hits = Vec::new();
            terminal
                .draw(|frame| {
                    draw_toolbar(
                        frame,
                        native,
                        true,
                        interactive.then_some(&mut hits),
                        Chrome::default(),
                    );
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            let row = row_text(buf, buf.area, 0);
            assert_eq!(row.trim(), expected);
            let label_end = row.find("Unsaved").unwrap() + "Unsaved".len();
            for (rect, _) in hits {
                assert!(usize::from(rect.x) >= label_end);
            }
        }
    }

    #[test]
    fn workspace_toolbar_leaves_room_for_tabs_and_has_only_two_controls() {
        for width in [30, 60, 100, 160] {
            let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
            for (native, interactive, expected) in
                [(false, false, 0), (false, true, 6), (true, true, 11)]
            {
                let mut hits = Vec::new();
                terminal
                    .draw(|frame| {
                        assert_eq!(
                            draw_toolbar(
                                frame,
                                native,
                                false,
                                interactive.then_some(&mut hits),
                                Chrome::default()
                            ),
                            expected
                        );
                    })
                    .unwrap();
                assert!(width - expected >= 15);
                let row: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                if interactive && !native {
                    assert_eq!(row.trim(), "⋯  +");
                    assert_eq!(
                        hits,
                        [
                            (Rect::new(width - 3, 0, 3, 1), Action::NewTab),
                            (Rect::new(width - 6, 0, 3, 1), Action::Palette)
                        ]
                    );
                } else {
                    if interactive && native {
                        assert_eq!(
                            hits,
                            [(
                                Rect::new(width - expected, 0, expected, 1),
                                Action::ToggleNative
                            )]
                        );
                    } else {
                        assert!(hits.is_empty());
                    }
                    assert_eq!(row.trim(), if native { "Pane keys" } else { "" });
                }
            }
        }
    }

    #[test]
    fn clip_width_cuts_between_graphemes_and_leaves_a_column_for_the_ellipsis() {
        assert_eq!(clip_width("main", 4), ("main", false));
        assert_eq!(clip_width("main", 9), ("main", false));
        assert_eq!(clip_width("feature/login", 8), ("feature", true));
        assert_eq!(clip_width("abc", 0), ("", true));
        // A wide character is never split, and neither is a base with its combining mark.
        assert_eq!(clip_width("界界界", 5), ("界界", true));
        assert_eq!(clip_width("界界界", 4), ("界", true));
        assert_eq!(clip_width("e\u{301}xy", 2), ("e\u{301}", true));
        assert_eq!(clip_width("e\u{301}xy", 1), ("", true));
        let (text, _) = clip_width("日本語のブランチ", 7);
        assert!(text.width() <= 6 && "日本語のブランチ".starts_with(text));
    }

    #[test]
    fn worktree_window_reserves_indicator_lines_and_clamps_the_scroll() {
        // Everything fits: no indicators, and an offset has nothing to scroll.
        assert_eq!(worktree_window(0, 5, 0), (0, 0, false, false));
        assert_eq!(worktree_window(3, 5, 9), (0, 3, false, false));
        assert_eq!(worktree_window(5, 5, 1), (0, 5, false, false));
        // Ten rows in five lines: `↓` at the top of the list, both in the middle, `↑` at the end.
        assert_eq!(worktree_window(10, 5, 0), (0, 4, false, true));
        assert_eq!(worktree_window(10, 5, 3), (3, 3, true, true));
        assert_eq!(worktree_window(10, 5, 6), (6, 4, true, false));
        assert_eq!(worktree_window(10, 5, 99), (6, 4, true, false));
        // Every row is reachable, and the lines always add up.
        for total in 0..30 {
            for capacity in 0..12 {
                let mut seen = vec![false; total];
                for scroll in 0..total + 2 {
                    let (first, count, above, below) = worktree_window(total, capacity, scroll);
                    assert!(first + count <= total);
                    assert!(count + usize::from(above) + usize::from(below) <= capacity);
                    seen[first..first + count].fill(true);
                    assert_eq!(above, first > 0 && capacity >= 3 && total > capacity);
                }
                assert!(seen.iter().all(|&shown| shown) || capacity == 0);
            }
        }
    }

    #[test]
    fn tab_reveal_retargets_immediately_and_sleeps_when_settled() {
        let mut motion = TabMotion::default();
        let first = (2, 0, Some(0));
        let next = (2, 0, Some(1));
        let ms = Duration::from_millis;
        assert_eq!(motion.elapsed(first, ms(0)), TAB_REVEAL);
        assert_eq!(motion.elapsed(next, ms(100)), ms(0));
        assert_eq!(motion.elapsed(next, ms(139)), ms(39));
        assert_eq!(motion.elapsed(first, ms(140)), ms(0));
        assert_eq!(motion.elapsed(first, ms(170)), ms(30));
        assert_eq!(motion.elapsed(first, ms(140) + TAB_REVEAL), TAB_REVEAL);
        assert_eq!(motion.elapsed(next, ms(400)), ms(0));
        assert_eq!(motion.elapsed(next, ms(500)), ms(100));
    }

    #[test]
    fn bar_fades_while_fill_expands_only_inside_its_tab() {
        let room = Rect::new(0, 0, 24, 1);
        let tab = Rect::new(2, 0, 20, 1);
        let palette = crate::kitty::WindowColors {
            foreground: [255; 3],
            background: [0; 3],
        };
        let mut previous = [0; 20];
        let mut previous_ink = 0;
        let mut positions = 0;
        for time in (0..=208).step_by(16) {
            let mut buffer = Buffer::empty(room);
            buffer[(tab.x, 0)].set_symbol("▎");
            buffer[(tab.x + 3, 0)].set_symbol("界");
            let elapsed = Duration::from_millis(time);
            let tick = paint_tab_reveal(&mut buffer, tab, Some(palette), elapsed);
            assert_eq!(tick.is_some(), elapsed < TAB_REVEAL);
            let weights = std::array::from_fn(|i| match buffer[(tab.x + i as u16, 0)].bg {
                Color::Reset => 0,
                Color::Rgb(r, g, b) if r == g && g == b && r <= 32 => r,
                other => panic!("unexpected highlight color {other:?}"),
            });
            assert!(weights.windows(2).all(|pair| pair[0] >= pair[1]));
            assert!(
                weights
                    .iter()
                    .zip(previous)
                    .all(|(&now, before)| now >= before)
            );
            assert_eq!(weights[3], weights[4], "wide glyph split at {time} ms");
            if time == 0 {
                assert_eq!(weights, [0; 20]);
            }
            if time == 16 {
                assert!((1..32).contains(&weights[0]) && weights[1] == 0);
            }
            if elapsed >= TAB_REVEAL {
                assert_eq!(weights, [32; 20]);
            }
            positions += usize::from(weights != previous);
            previous = weights;
            for x in [0, 1, tab.right(), room.right() - 1] {
                assert_eq!(buffer[(x, 0)].bg, Color::Reset);
            }
            let marker = &buffer[(tab.x, 0)];
            assert_eq!(marker.symbol(), "▎");
            let Color::Rgb(ink, _, _) = marker.fg else {
                panic!("missing marker ink")
            };
            if elapsed < MARKER_FADE {
                assert!(ink > previous_ink);
            }
            if elapsed >= MARKER_FADE {
                assert_eq!(ink, 255);
            }
            previous_ink = ink;
        }
        assert!(positions >= 12);
        let mut buffer = Buffer::empty(room);
        assert_eq!(
            paint_tab_reveal(&mut buffer, tab, None, Duration::ZERO),
            Some(Duration::from_millis(65))
        );
        assert!(buffer[(tab.x, 0)].modifier.contains(Modifier::DIM));
        assert_eq!(buffer[(tab.x, 0)].bg, Color::Reset);
    }

    fn chat_strip_app() -> App {
        use crate::link::JobState;
        let mut app = crate::app::strip_test_app();
        for (i, host) in [
            "e\u{301}東京",
            "Workbox",
            "laptop",
            "desktop",
            "server",
            "studio",
        ]
        .into_iter()
        .enumerate()
        {
            app.remote_jobs.push(crate::overview::remote::RemoteJob {
                device: format!("{:032x}", i + 1).parse().unwrap(),
                id: format!("{:032x}", i + 100),
                owner: host.into(),
                reachable: true,
                state: [JobState::Running, JobState::Waiting, JobState::Idle][i % 3],
                work: i == 1,
                description: Some(format!("task {i}")),
            });
        }
        let peers: Vec<_> = app
            .remote_jobs
            .iter()
            .map(|job| crate::link::PeerView {
                device: job.device.clone(),
                label: job.owner.clone(),
                work: job.work,
                work_trusted: false,
                reachable: true,
                jobs: Vec::new(),
            })
            .collect();
        app.chat_strip.set_peers(&peers);
        app
    }

    fn render_chat_strip(app: &mut App, width: u16, desktop: bool) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, 15)).unwrap();
        terminal
            .draw(|frame| {
                draw_window(frame, app, desktop);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn shortened_workspace_tab_ends_next_to_its_caption_after_resize() {
        let mut app = chat_strip_app();
        app.remote_jobs.truncate(1);
        let local = "workspace-name · codex";
        app.project.workspaces[0].custom_name = Some(local.into());
        app.project.workspaces[1].custom_name =
            Some("workspace-name · code (feature/review) @ Workbox".into());
        app.project.active = 1;

        for width in [179, 86, 64, 179] {
            let buffer = render_chat_strip(&mut app, width, false);
            let area = app.tab_hits.iter().find(|hit| hit.active).unwrap().area;
            let tab = row_text(&buffer, area, 0);
            let caption = tab.trim_end();
            assert!(
                caption.contains('…') && caption.ends_with("@ Workbox"),
                "{tab:?}"
            );
            assert!(
                tab.width() - caption.width() <= 3,
                "{width} columns: {tab:?}"
            );
            assert_eq!(area.right(), app.chat_strip.hits[0].0.x);
            if width == 179 {
                assert!(row_text(&buffer, app.tab_hits[0].area, 0).contains(local));
            }
        }
    }

    #[test]
    fn chat_strip_reclaims_spare_columns_for_host_status_and_work_labels() {
        let mut app = chat_strip_app();
        let buffer = render_chat_strip(&mut app, 160, false);
        let filter = app.chat_strip.filter_hit.unwrap();
        assert_eq!(filter.x, 2);
        assert_eq!(row_text(&buffer, Rect::new(0, 0, filter.x, 1), 0), "  ");
        assert_eq!(row_text(&buffer, filter, 0).trim_end(), "All ▾");
        assert_eq!(filter.right(), app.tab_hits[0].area.x);
        let mut last = app.tab_hits.last().unwrap().area.right();
        let controls = app.chrome_hits.iter().map(|(a, _)| a.x).min().unwrap();
        for (i, ((area, target), job)) in
            app.chat_strip.hits.iter().zip(&app.remote_jobs).enumerate()
        {
            let qualifier = if job.work { " [Work]" } else { "" };
            let mark = ["● ", "◆ ", ""][i % 3];
            let expected = format!("{mark}{}{qualifier}: task {i}", job.owner);
            assert!(row_text(&buffer, *area, 0).contains(&expected));
            assert_eq!(*target, Some(i));
            assert!(last <= area.x && area.right() <= controls);
            last = area.right();
        }
        assert_eq!(app.chat_strip.hits.len(), app.remote_jobs.len());
        let hits = app.chat_strip.hits.clone();
        render_chat_strip(&mut app, 160, true);
        assert_eq!(app.chat_strip.filter_hit, Some(filter));
        assert_eq!(app.chat_strip.hits, hits);
        render_chat_strip(&mut app, 28, false);
        assert!(app.chat_strip.hits.is_empty());
        assert!(app.chat_strip.filter_hit.is_none());
    }

    #[test]
    fn chat_strip_narrow_keeps_focus_clips_graphemes_and_counts_only_hidden_jobs() {
        let mut app = chat_strip_app();
        app.remote_jobs[0].description = Some("日本語で相談している長いチャット".into());
        for i in 0..7 {
            let mut workspace = test_workspace();
            workspace.custom_name = Some(format!("view{i}"));
            app.project.workspaces.push(workspace);
        }
        app.project.active = 4;
        let buffer = render_chat_strip(&mut app, 38, false);
        let focused = app.tab_hits.iter().find(|hit| hit.active).unwrap();
        assert_eq!(focused.workspace, 4);
        assert!(row_text(&buffer, focused.area, 0).contains("view2"));
        let local_end = app.tab_hits.last().unwrap().area.right();
        let (more, visible) = app.chat_strip.hits.split_last().unwrap();
        let &(first, Some(0)) = visible.first().unwrap() else {
            panic!("expected a visible chat");
        };
        let label = row_text(&buffer, first, 0);
        assert!(
            label.contains("● e\u{301}東京") && label.trim_end().ends_with('…'),
            "{label:?}"
        );
        assert!(local_end <= first.x && visible.last().unwrap().0.right() == more.0.x);
        assert_eq!(more.1, None);
        assert_eq!(
            row_text(&buffer, more.0, 0).trim(),
            format!("+{}", app.remote_jobs.len() - visible.len())
        );
        let toolbar = Rect::new(more.0.right(), 0, 38 - more.0.right(), 1);
        assert!(row_text(&buffer, toolbar, 0).contains("⋯  +"));
        let hits = app.chat_strip.hits.clone();
        render_chat_strip(&mut app, 38, true);
        assert_eq!(app.chat_strip.hits, hits);
        app.remote_jobs.clear();
        app.tab_views.clear();
        let buffer = render_chat_strip(&mut app, 38, false);
        assert_eq!(
            row_text(&buffer, app.chat_strip.filter_hit.unwrap(), 0).trim_end(),
            "All ▾"
        );
        assert!(app.chat_strip.hits.is_empty());
    }

    #[test]
    fn chat_strip_minimum_window_preserves_counter_focus_and_controls() {
        let mut app = chat_strip_app();
        app.project.workspaces[1].custom_name = Some("branch-for-release".into());
        app.project.workspaces.push(test_workspace());
        app.project.active = 1;
        let buffer = render_chat_strip(&mut app, 30, false);
        let focused = app.tab_hits.iter().find(|h| h.active).unwrap();
        let title = row_text(&buffer, focused.area, 0);
        assert!(
            title.contains("br") && title.contains("se") && title.contains('…'),
            "{title:?}"
        );
        assert!(matches!(app.chat_strip.hits.as_slice(), [(_, None)]));

        app.native_keys = true;
        let job = app.remote_jobs[0].clone();
        for id in 200..300 {
            app.remote_jobs.push(crate::overview::remote::RemoteJob {
                id: format!("{id:032x}"),
                ..job.clone()
            });
        }
        app.tab_views.clear();
        let buffer = render_chat_strip(&mut app, 30, false);
        let [(more, None)] = app.chat_strip.hits[..] else {
            panic!("expected only the counter");
        };
        let focused = app.tab_hits.iter().find(|h| h.active).unwrap();
        assert_eq!(focused.workspace, 1);
        assert!(focused.area.right() <= more.x);
        assert!(row_text(&buffer, more, 0).contains("+106"));
        let toolbar = Rect::new(more.right(), 0, 30 - more.right(), 1);
        assert!(
            row_text(&buffer, toolbar, 0)
                .to_ascii_lowercase()
                .contains("keys")
        );
        assert_eq!(
            row_text(&buffer, app.chat_strip.filter_hit.unwrap(), 0).trim_end(),
            "All ▾"
        );
    }

    #[test]
    fn chat_strip_leaves_busy_toolbar_untouched_with_ten_cells_remaining() {
        let mut app = chat_strip_app();
        let right = 10;
        place_tabs(&mut app, right);
        let filter = app.chat_strip.filter_hit.unwrap();
        assert_eq!(filter.x, 1);
        let focus = app.tab_hits.iter().find(|hit| hit.active).unwrap().area;
        let [(more, None)] = app.chat_strip.hits[..] else {
            panic!("expected a narrow overflow control");
        };
        assert!(filter.right() <= focus.x && focus.right() <= more.x && more.right() <= right);
        let mut buffer = Buffer::empty(Rect::new(0, 0, right, 1));
        app.chat_strip
            .paint(&mut buffer, right, None, |_| Style::default());
        assert_eq!(row_text(&buffer, filter, 0).trim_end(), "All▾");
        assert_eq!(row_text(&buffer, more, 0), "+6");
    }

    #[test]
    fn device_picker_fits_full_status_and_both_lines_select_the_same_device() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = crate::app::strip_test_app();
        let peers =
            [("Linux", false), ("Workbox", true)].map(|(label, work)| crate::link::PeerView {
                device: (if work { "2" } else { "1" }).repeat(32).parse().unwrap(),
                label: label.into(),
                work,
                work_trusted: false,
                reachable: false,
                jobs: Vec::new(),
            });
        app.chat_strip.set_peers(&peers);
        for (width, height) in [(149, 46), (80, 24), (30, 10)] {
            app.open_chat_filter();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|f| {
                    draw_window(f, &mut app, true);
                })
                .unwrap();
            let Some(Modal::ChatMenu(menu)) = &app.modal else {
                panic!("missing filter")
            };
            let list = menu.list.get();
            let bounds = menu.bounds.get();
            let buffer = terminal.backend().buffer();
            assert!(bounds.right() <= width && bounds.bottom() <= height);
            let index = menu.rows.iter().position(|r| r.label == "Workbox").unwrap();
            let rows: Vec<_> = menu
                .visible_rows
                .borrow()
                .iter()
                .enumerate()
                .filter_map(|(line, &item)| (item == index).then_some(list.y + line as u16))
                .collect();
            assert_eq!(rows.len(), if width == 30 { 2 } else { 1 });
            let hit = *rows.last().unwrap();
            assert!(row_text(buffer, list, rows[0]).contains("Workbox"));
            assert!(row_text(buffer, list, hit).contains("status only · offline"));
            assert!(menu.actions.get().back.y <= hit + 2);
            app.chat_menu_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: list.x + 3,
                row: hit,
                modifiers: KeyModifiers::NONE,
            })
            .unwrap();
            assert!(app.modal.is_none());
            assert_eq!(app.chat_strip.filter_label(), Some("Workbox"));
        }
    }

    #[test]
    fn chat_strip_device_menu_scrolls_below_native_chrome_and_click_scopes_the_bar() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut app = chat_strip_app();
        let dir = tempfile::tempdir().unwrap();
        let (mut viewer, _rx) = cat_workspace(dir.path(), Rect::new(0, 2, 28, 8));
        let job = &app.remote_jobs[5];
        viewer.sessions[0].remote_host = Some(crate::terminal::RemoteHost {
            listed_once: true,
            reconnect_error: None,
            label: job.owner.clone(),
            device: job.device.clone(),
            job: job.id.parse().unwrap(),
        });
        app.project.workspaces.push(viewer);
        app.project.active = 2;
        app.open_chat_filter();
        let Some(Modal::ChatMenu(menu)) = &mut app.modal else {
            panic!("no filter picker");
        };
        menu.selected = menu.rows.iter().position(|r| r.label == "studio").unwrap();
        let selected = menu.selected;
        for (width, height) in [(80, 24), (30, 10), (80, 24), (30, 10)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|f| {
                    draw_window(f, &mut app, true);
                })
                .unwrap();
            let Some(Modal::ChatMenu(menu)) = &app.modal else {
                unreachable!()
            };
            let list = menu.list.get();
            let y = list.y
                + menu
                    .visible_rows
                    .borrow()
                    .iter()
                    .position(|&i| i == selected)
                    .unwrap() as u16;
            assert_eq!(menu.first.get() == 0, width == 80);
            let buffer = terminal.backend().buffer();
            assert!(list.y > app.panes[0].area.y && y < list.bottom());
            let bounds = menu.bounds.get();
            assert_eq!(buffer[(bounds.x, bounds.y)].symbol(), "╭");
            assert!(
                (bounds.y + 1..list.y)
                    .any(|y| row_text(buffer, bounds, y).contains("Filter chats by device"))
            );
            assert!(row_text(buffer, list, y).starts_with("▎ studio"));
            assert!(row_text(buffer, bounds, menu.actions.get().back.y).contains("Esc"));
        }
        let Some(Modal::ChatMenu(menu)) = &app.modal else {
            unreachable!()
        };
        let list = menu.list.get();
        assert!(menu.first.get() > 0);
        let selected_row = menu
            .visible_rows
            .borrow()
            .iter()
            .position(|&i| i == selected)
            .unwrap();
        app.chat_menu_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: list.right() - 1,
            row: list.y + selected_row as u16,
            modifiers: KeyModifiers::NONE,
        })
        .unwrap();
        assert!(app.modal.is_none());
        let buffer = render_chat_strip(&mut app, 60, false);
        assert!(app.tab_hits.is_empty());
        assert_eq!(
            row_text(&buffer, app.chat_strip.filter_hit.unwrap(), 0).trim_end(),
            "studio ▾"
        );
        let [(chip, Some(_))] = app.chat_strip.hits[..] else {
            panic!("expected one studio chat");
        };
        assert_eq!(buffer[(chip.x, 0)].symbol(), "▎");
        assert_eq!(
            row_text(&buffer, chip, 0).trim_start_matches(['▎', ' ']),
            "task 5"
        );
        app.project.active = 0;
        let buffer = render_chat_strip(&mut app, 60, false);
        assert!(!row_text(&buffer, chip, 0).contains('▎'));
        render_chat_strip(&mut app, 60, true);
        assert!(app.tab_hits.is_empty());
        assert_eq!(app.chat_strip.hits[0].0, chip);

        app.remote_jobs.pop();
        app.project.workspaces.pop();
        app.tab_views.clear();
        let buffer = render_chat_strip(&mut app, 30, false);
        assert!(row_text(&buffer, buffer.area, 0).contains("studio ▾ No live chats"));
        assert!(app.chat_strip.hits.is_empty() && app.tab_hits.is_empty());
        app.native_keys = true;
        let buffer = render_chat_strip(&mut app, 30, false);
        assert!(row_text(&buffer, buffer.area, 0).contains("▾ No live chats"));
        render_chat_strip(&mut app, 30, true);
        assert!(app.chat_strip.filter_hit.is_some());
        assert!(app.chat_strip.hits.is_empty() && app.tab_hits.is_empty());
    }

    #[test]
    fn chat_strip_adjacent_chats_spend_their_shared_host_label_only_once() {
        let mut app = chat_strip_app();
        app.remote_jobs.truncate(3);
        let mut second = app.remote_jobs[1].clone();
        second.id = format!("{:032x}", 200);
        second.description = Some("follow-up".into());
        app.remote_jobs.insert(2, second);
        let buffer = render_chat_strip(&mut app, 120, false);
        let text = |i: usize| {
            let (area, target) = app.chat_strip.hits[i];
            assert_eq!(target, Some(i));
            row_text(&buffer, area, 0)
        };
        assert!(text(1).contains("Workbox [Work]: task 1"));
        assert_eq!(text(2).trim(), "◆ follow-up");
        assert!(text(3).contains("laptop: task 2"));
    }

    #[test]
    fn chat_strip_idle_projects_keep_details_off_the_bar() {
        let mut app = chat_strip_app();
        let mut job = app.remote_jobs[0].clone();
        job.owner = "Linux".into();
        job.state = crate::link::JobState::Idle;
        app.remote_jobs = ["codex · workbox / main", "codex · crit / main"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| crate::overview::RemoteJob {
                id: format!("{:032x}", i + 1),
                description: Some(name.into()),
                ..job.clone()
            })
            .collect();
        let buffer = render_chat_strip(&mut app, 110, false);
        let (first, second) = (app.chat_strip.hits[0].0, app.chat_strip.hits[1].0);
        assert_eq!(row_text(&buffer, first, 0).trim(), "Linux: workbox");
        assert_eq!(row_text(&buffer, second, 0).trim(), "crit");
        assert_eq!(app.chat_strip.chips[1].title, "Linux: codex · crit / main");

        for (i, name) in [
            "claude · crit / master",
            "codex · crit / main",
            "omp · crit / fix/ui",
            "Notes / API",
        ]
        .into_iter()
        .enumerate()
        {
            app.remote_jobs.push(crate::overview::RemoteJob {
                id: format!("{:032x}", i + 3),
                description: Some(name.into()),
                ..job.clone()
            });
        }
        app.tab_views.clear();
        render_chat_strip(&mut app, 160, false);
        let captions: Vec<_> = app
            .chat_strip
            .chips
            .iter()
            .map(|chip| chip.label())
            .collect();
        assert_eq!(
            captions,
            [
                "Linux: workbox",
                "codex #1",
                "claude",
                "codex #2",
                "crit (fix/ui)",
                "Notes / API"
            ]
        );
        app.remote_jobs.push(crate::overview::RemoteJob {
            id: format!("{:032x}", 8),
            description: Some("opencode · workbox / main".into()),
            ..job
        });
        app.tab_views.clear();
        render_chat_strip(&mut app, 160, false);
        let labels: Vec<_> = app
            .chat_strip
            .chips
            .iter()
            .map(|chip| chip.label())
            .collect();
        assert_eq!(
            labels,
            [
                "Linux: workbox · codex",
                "crit · codex #1",
                "claude",
                "crit · codex #2",
                "crit (fix/ui)",
                "Notes / API",
                "opencode",
            ]
        );
    }

    #[test]
    fn chat_strip_unpaired_all_starts_with_the_focused_workspace() {
        let mut app = crate::app::strip_test_app();
        app.project.workspaces[0].custom_name = Some("review".into());
        let buffer = render_chat_strip(&mut app, 30, false);
        assert_eq!(app.chat_strip.filter_hit, None);
        let focused = app.tab_hits.iter().find(|hit| hit.active).unwrap();
        assert_eq!(focused.area.x, 0);
        assert!(row_text(&buffer, focused.area, 0).contains("review"));
    }

    #[test]
    fn chat_strip_single_and_tiled_viewer_tabs_keep_the_execution_host_when_renamed() {
        let mut app = crate::app::strip_test_app();
        let dir = tempfile::tempdir().unwrap();
        let (mut workspace, _rx) = cat_workspace(dir.path(), Rect::new(0, 2, 60, 12));
        app.chat_strip.set_peers(&[crate::link::PeerView {
            device: "1".repeat(32).parse().unwrap(),
            label: "京都".into(),
            reachable: true,
            work: false,
            work_trusted: false,
            jobs: vec![],
        }]);
        workspace.custom_name = Some("review".into());
        workspace.sessions[0].label = Some("renamed".into());
        workspace.sessions[0].remote_host = Some(crate::terminal::RemoteHost {
            listed_once: true,
            reconnect_error: None,
            label: "京都".into(),
            device: "1".repeat(32).parse().unwrap(),
            job: "2".repeat(32).parse().unwrap(),
        });
        app.project.workspaces = vec![workspace];
        for tiled in [false, true] {
            app.project.tiled = tiled;
            app.tab_views.clear();
            let buffer = render_chat_strip(&mut app, 80, false);
            let hit = app.tab_hits.iter().find(|h| h.active).unwrap();
            assert!(row_text(&buffer, hit.area, 0).contains("review · @京都"));
        }
        app.project.workspaces[0].custom_name = None;
        for label in ["fairy", "fairy @ 京都"] {
            app.project.workspaces[0].sessions[0].label = Some(label.into());
            app.tab_views.clear();
            render_chat_strip(&mut app, 80, false);
            assert_eq!(app.tab_views[0].caption(), "fairy @ 京都");
        }
    }

    #[test]
    fn tab_windows_balance_neighbors_and_disclose_every_hidden_view() {
        let views = (0..61)
            .map(|i| {
                let title = format!("crit · codex #{i:02}");
                WorkspaceView {
                    project: None,
                    order: 0,
                    workspace: 0,
                    session: Some(i),
                    peer: None,
                    title_width: title.width(),
                    title,
                    suffix_start: Some(8),
                    show_suffix_only: false,
                    short_title: None,
                }
            })
            .collect::<Vec<_>>();
        for width in [24, 44, 74, 124, 194] {
            for focus in [0, 1, 30, 59, 60] {
                let window = TabWindow::new(&views, focus, width);
                assert!((window.start..window.end).contains(&focus));
                let occupied: u16 = (window.start..window.end)
                    .map(|i| window.tab_width(&views[i], i == focus))
                    .sum();
                assert!(
                    occupied + window.edge(window.start) + window.edge(61 - window.end) <= width
                );
                assert!(window.compact);
                if focus == 30 {
                    assert!((focus - window.start).abs_diff(window.end - focus - 1) <= 1);
                }
                let available = (window.tab_width(&views[focus], true) - window.chrome()) as usize;
                let (label, _) = view_label(&views[focus], available, false, Duration::ZERO, false);
                assert_eq!(label, views[focus].title);
            }
        }
        assert!(TabWindow::new(&views[..3], 0, 140).spacious);
        assert!(TabWindow::new(&views[..3], 0, 64).compact);
    }

    #[test]
    fn ticker_scrolls_long_labels_round_without_splitting_wide_characters() {
        let label = "fix-juror-ranker";
        let width = 8;
        // The start rests for the dwell, and asks for a frame when the dwell ends.
        let (text, tick) = ticker(label, width, Duration::from_millis(1000));
        assert_eq!(text, "fix-juro");
        assert_eq!(tick, Some(TICKER_DWELL - Duration::from_millis(1000)));
        // Then one column per step: three steps in, three columns are gone.
        let (text, tick) = ticker(label, width, TICKER_DWELL + TICKER_STEP * 3);
        assert_eq!(text, "-juror-r");
        assert_eq!(tick, Some(TICKER_STEP));
        let (text, _) = ticker(
            label,
            width,
            TICKER_DWELL + TICKER_STEP * 3 + Duration::from_millis(50),
        );
        assert_eq!(text, "-juror-r");
        // Past the end, the gap and the label's beginning come round.
        let steps = (label.width() + TICKER_GAP.width()) as u32;
        let (text, _) = ticker(label, width, TICKER_DWELL + TICKER_STEP * (steps - 3));
        assert_eq!(text, "·  fix-j");
        // A full cycle later it rests at the start again.
        let (text, tick) = ticker(label, width, TICKER_DWELL + TICKER_STEP * steps);
        assert_eq!(text, "fix-juro");
        assert_eq!(tick, Some(TICKER_DWELL));
        // Every frame is exactly as wide as the slot, wide characters included.
        let wide = "日本語のブランチ名です";
        for step in 0..60 {
            let (text, _) = ticker(wide, 7, TICKER_DWELL + TICKER_STEP * step);
            assert_eq!(text.width(), 7, "{text:?} at step {step}");
        }
    }
}
