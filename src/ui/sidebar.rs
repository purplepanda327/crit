//! Draws the list beside the terminals, and the title that replaces the tab row above them.
use super::*;
use crate::app::sidebar::{Entry, Order, Row, Status, Target};

/// The marker, a status mark, and the space after each.
const INDENT: u16 = 3;

/// The button that shows or hides the sidebar, at the start of the top row in both cases.
pub(super) const TOGGLE: Rect = Rect::new(0, 0, 3, 1);

/// Headings, hints and buttons. As the rule is: a blend of the terminal's own text and
/// background, or dimmed text where those are unknown. A light background needs more ink for
/// the same contrast.
fn quiet(palette: Option<crate::kitty::WindowColors>) -> Style {
    palette.map_or_else(
        || Style::default().dim(),
        |colors| {
            let light = Chrome::new(palette).0.is_some();
            Style::default().fg(tab_color(colors, if light { 192 } else { 176 }))
        },
    )
}

/// The button while the tab row is shown.
pub(super) fn draw_show_button(
    buffer: &mut Buffer,
    sidebar: &mut crate::app::sidebar::Sidebar,
    palette: Option<crate::kitty::WindowColors>,
) {
    buffer.set_string(1, 0, "»", quiet(palette));
    sidebar.hits.push((TOGGLE, Target::Toggle));
}

/// The full reason when it fits beside the label, or one word.
fn words(status: Status) -> (&'static str, &'static str) {
    match (status.mark, status.kind) {
        (TabIndicator::Blocked, Some("permission")) => ("needs approval", "approval"),
        (TabIndicator::Blocked, Some("question")) => ("has a question", "question"),
        (TabIndicator::Blocked, Some("auth")) => ("needs sign-in", "sign-in"),
        (TabIndicator::Blocked, _) => ("needs you", "waiting"),
        (mark, _) => (mark.appearance().0, mark.appearance().0),
    }
}

/// What the rows and the title share: the window's colours, and one clock for every animation.
struct Paint<'a, F: Fn(Color) -> Style> {
    order: Order,
    palette: Option<crate::kitty::WindowColors>,
    ink: F,
    rule: Style,
    /// Headings, hints and program names.
    quiet: Style,
    clock: Duration,
    motion: &'a mut TabMotion,
    /// Identifies the focused terminal to `motion`.
    focus: (u64, usize, Option<usize>),
}

impl<F: Fn(Color) -> Style> Paint<'_, F> {
    /// For whole words in a status colour. Where the terminal does not tell its colours, only
    /// the marks keep theirs: the words could be too pale for a light background.
    fn word(&self, color: Color) -> Style {
        if self.palette.is_some() {
            (self.ink)(color)
        } else {
            Style::default()
        }
    }
}

/// Fills the sidebar's `columns` and the top row up to `right`, where the toolbar starts.
pub(super) fn draw(
    frame: &mut Frame,
    app: &mut App,
    columns: u16,
    right: u16,
    palette: Option<crate::kitty::WindowColors>,
    rule: Style,
    ink: impl Fn(Color) -> Style,
) -> Option<Duration> {
    let bounds = frame.area();
    let top = terminal_area(bounds.as_size(), 0).y;
    let mut sidebar = std::mem::take(&mut app.sidebar);
    let mut motion = std::mem::take(&mut app.tab_motion);
    sidebar.area = Rect::new(0, 0, columns, bounds.height);
    let mut paint = Paint {
        order: sidebar.order,
        palette,
        ink,
        rule,
        quiet: quiet(palette),
        clock: ANIMATION.elapsed(),
        motion: &mut motion,
        focus: (
            app.project.order,
            app.focused_index(),
            Some(app.focused_session_index()),
        ),
    };
    let entries = app.sidebar_entries(sidebar.order, true);
    let buffer = frame.buffer_mut();
    for y in 0..bounds.height {
        buffer[(columns - 1, y)].set_symbol("│").set_style(rule);
    }
    let filter = heading(buffer, &mut sidebar, app.chat_strip.filter_label(), &paint);
    let title = Rect::new(columns + 1, 0, right.saturating_sub(columns + 1), 1);
    let title = attention(
        buffer,
        title,
        app.waiting_chats().len(),
        &mut sidebar,
        &paint,
    );
    let active = entries.iter().find_map(|entry| match entry {
        Entry::Row(row) if row.active => Some(row),
        _ => None,
    });
    draw_title(buffer, title, app, active, &paint);
    let list = Rect::new(0, top, columns - 1, bounds.height - top);
    let tick = draw_list(buffer, list, &entries, &mut sidebar, &mut paint);
    drop(entries);
    app.chat_strip.filter_hit = filter;
    app.sidebar = sidebar;
    app.tab_motion = motion;
    tick
}

/// The sidebar's own controls. Returns where the tab row's device filter is, which paired
/// windows keep in place of a title.
fn heading<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    sidebar: &mut crate::app::sidebar::Sidebar,
    filter: Option<&str>,
    paint: &Paint<'_, F>,
) -> Option<Rect> {
    let width = sidebar.area.width - 1;
    buffer.set_string(1, 0, "«", paint.quiet);
    sidebar.hits.push((TOGGLE, Target::Toggle));
    let order = match paint.order {
        Order::Project => "by project ",
        Order::Activity => "by activity ",
    };
    let columns = order.len() as u16;
    let hit = Rect::new(width - columns, 0, columns, 1);
    buffer.set_string(hit.x, 0, order, paint.quiet);
    sidebar.hits.push((hit, Target::Order));
    let Some(filter) = filter else {
        buffer.set_string(3, 0, "Sessions", Style::default().bold());
        return None;
    };
    let style = paint.word(ACCENT).bold();
    let x = put_clipped(buffer, 3, 0, filter, hit.x - 6, style);
    buffer.set_string(x, 0, " ▾", style);
    Some(Rect::new(3, 0, x - 1, 1))
}

/// Counts the chats that wait for an answer at the end of `area`; returns what is left of it.
fn attention<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    waiting: usize,
    sidebar: &mut crate::app::sidebar::Sidebar,
    paint: &Paint<'_, F>,
) -> Rect {
    if waiting == 0 {
        return area;
    }
    let verb = if waiting == 1 { "needs" } else { "need" };
    let text = format!("◆ {waiting} {verb} you");
    let width = text.width() as u16;
    if width + 12 > area.width {
        return area;
    }
    let hit = Rect::new(area.right() - width - 1, area.y, width, 1);
    buffer.set_string(hit.x, hit.y, text, paint.word(AMBER));
    buffer.set_string(hit.x, hit.y, "◆", (paint.ink)(AMBER));
    sidebar.hits.push((hit, Target::NextWaiting));
    Rect {
        width: hit.x - area.x - 2,
        ..area
    }
}

fn draw_title<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    app: &App,
    active: Option<&Row<'_>>,
    paint: &Paint<'_, F>,
) {
    let muted = paint.quiet;
    let mut x = area.x;
    let mut put = |text: &str, style: Style| {
        x = put_clipped(
            buffer,
            x,
            area.y,
            text,
            area.right().saturating_sub(x),
            style,
        );
    };
    if let Some(row) = active {
        if let Some(device) = row.device {
            put(device, Style::default().bold());
            put(" / ", muted);
        }
        if !row.project.is_empty() {
            put(&row.project, Style::default().bold());
            put(" / ", muted);
        }
        put(&row.label, Style::default());
    } else {
        put(&app.project.name, Style::default().bold());
        put(" / ", muted);
        put(app.focused().label(), Style::default());
    }
    if let Some(title) = app
        .focused_session()
        .and_then(|pane| pane.program_status.as_ref()?.detail.title.as_deref())
    {
        put("  ", muted);
        put(title, muted);
    }
}

fn draw_list<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    entries: &[Entry<'_>],
    sidebar: &mut crate::app::sidebar::Sidebar,
    paint: &mut Paint<'_, F>,
) -> Option<Duration> {
    // Blank lines set the groups apart while there is room for all of them.
    let breaks = |index: usize| {
        index > 0
            && match &entries[index] {
                Entry::Device { .. } => true,
                Entry::Group { .. } => !matches!(entries[index - 1], Entry::Device { .. }),
                Entry::Row(_) => false,
            }
    };
    let rows = usize::from(area.height);
    let airy = entries.len() + (0..entries.len()).filter(|&at| breaks(at)).count() <= rows;
    let overflow = entries.len().saturating_sub(rows);
    if overflow > 0
        && let Some((at, target)) = entries
            .iter()
            .enumerate()
            .find_map(|(at, entry)| match entry {
                Entry::Row(row) if row.active => Some((at, &row.target)),
                _ => None,
            })
        && sidebar.revealed.as_ref() != Some(target)
    {
        sidebar.revealed = Some(target.clone());
        // Show the group's heading too when the focused chat is the first in it.
        sidebar.scroll = sidebar
            .scroll
            .min(at.saturating_sub(1))
            .max((at + 1).saturating_sub(rows));
    }
    sidebar.scroll = sidebar.scroll.min(overflow);
    let mut tick = None;
    let mut y = area.y;
    for (index, entry) in entries.iter().enumerate().skip(sidebar.scroll) {
        if airy && breaks(index) {
            y += 1;
        }
        if y >= area.bottom() {
            break;
        }
        let line = Rect::new(area.x, y, area.width, 1);
        match entry {
            Entry::Device { name, note } => draw_device(buffer, line, name, note, paint),
            Entry::Group { name, new } => {
                put_clipped(buffer, 1, y, name, area.width - 5, paint.quiet);
                if let Some(order) = new {
                    let hit = Rect::new(line.right() - 3, y, 3, 1);
                    buffer.set_string(hit.x, y, " + ", paint.quiet);
                    sidebar.hits.push((hit, Target::New(*order)));
                }
            }
            Entry::Row(row) => {
                let next = draw_row(buffer, line, row, paint);
                tick = [tick, next].into_iter().flatten().min();
                sidebar.hits.push((line, row.target.clone()));
            }
        }
        y += 1;
    }
    if let Some(overflow) = std::num::NonZeroUsize::new(overflow) {
        // The edge doubles as the scroll position.
        let thumb = (rows * rows / entries.len()).max(1);
        let first = sidebar.scroll * (rows - thumb) / overflow;
        for y in first..first + thumb {
            buffer[(area.right(), area.y + y as u16)]
                .set_symbol("┃")
                .set_style(paint.quiet);
        }
    }
    tick
}

/// A device's name on a rule that meets the edge, as the rule under the top row does.
fn draw_device<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    name: &str,
    note: &str,
    paint: &Paint<'_, F>,
) {
    let online = note != "offline";
    let end = area.right() - note.width() as u16 - 2 * u16::from(!note.is_empty());
    let style = if online {
        Style::default().bold()
    } else {
        paint.quiet
    };
    let x = put_clipped(buffer, 1, area.y, name, end.saturating_sub(3), style) + 1;
    for x in x..end.max(x) {
        buffer[(x, area.y)].set_symbol("─").set_style(paint.rule);
    }
    if note.is_empty() {
        buffer[(area.right(), area.y)]
            .set_symbol("┤")
            .set_style(paint.rule);
    } else {
        buffer.set_string(end + 1, area.y, note, paint.quiet);
    }
}

fn draw_row<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    row: &Row<'_>,
    paint: &mut Paint<'_, F>,
) -> Option<Duration> {
    let label_style = if row.active {
        Style::default().bold()
    } else if let Some(colors) = paint.palette {
        Style::default().fg(tab_color(colors, 205))
    } else {
        Style::default()
    };
    if row.active {
        buffer[(area.x, area.y)].set_symbol("▎");
    }
    let columns = |text: &str| text.width().min(1000) as u16;
    let (label_width, detail_width) = (columns(&row.label), columns(&row.detail));
    // Rows that share a label need the detail more than the word for their status.
    let (whole, least) = if row.shared {
        let detail = 2 + detail_width;
        (label_width + detail, label_width.min(6) + detail)
    } else {
        (label_width, 0)
    };
    let x = area.x + INDENT;
    let mut tick = None;
    let mut end = area.right() - 1;
    if let Some(status) = row.status {
        let (mark, color, next) = mark_frame(status.mark, paint.clock);
        tick = next;
        buffer.set_string(area.x + 1, area.y, mark, (paint.ink)(color));
        // The headings of activity order say everything but why a chat needs you.
        if paint.order == Order::Project
            || matches!(
                status.mark,
                TabIndicator::Blocked | TabIndicator::Error { .. }
            )
        {
            let (long, short) = words(status);
            let fits = |word: &str, need: u16| x + need + 2 + word.len() as u16 <= end;
            let word = if fits(long, whole) { long } else { short };
            if least == 0 || fits(word, least) {
                end -= word.len() as u16;
                buffer.set_string(end, area.y, word, paint.word(color));
                end -= 2;
            }
        }
    }
    let room = end.saturating_sub(x);
    let detail = !row.detail.is_empty()
        && (label_width + 2 + detail_width <= room || (row.shared && least <= room));
    let label_room = if detail {
        room - detail_width - 2
    } else {
        room
    };
    let label = middle_ellipsis(&row.label, usize::from(label_room));
    let (x, _) = buffer.set_stringn(x, area.y, &label, usize::from(label_room), label_style);
    if detail {
        let room = end.saturating_sub(x + 2);
        put_clipped(buffer, x + 2, area.y, &row.detail, room, paint.quiet);
    }
    if row.active {
        let elapsed = paint.motion.elapsed(paint.focus, paint.clock);
        let next = paint_tab_reveal(buffer, area, paint.palette, elapsed);
        paint.motion.revealing = paint.palette.is_some() && next.is_some();
        tick = [tick, next].into_iter().flatten().min();
    }
    tick
}
