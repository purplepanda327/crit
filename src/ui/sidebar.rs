//! Draws the list beside the terminals, and the title that replaces the tab row above them.
use super::*;
use crate::app::sidebar::{Entry, Order, Row, Status, Target, key};
use motion::{Drawn, fade};

mod motion;
pub(crate) use motion::Motion;

/// The marker, a status mark, and the space after each.
const INDENT: u16 = 3;

/// A waiting chat's message needs this much room beside the name. If there is less, a long name
/// gives way, down to `SHORT_NAME`, for a message of `MESSAGE` columns.
const LEAST_MESSAGE: u16 = 8;
const MESSAGE: u16 = 12;
const SHORT_NAME: u16 = 8;

/// A long message scrolls by; nobody waits for the end of an essay.
const LONGEST_MESSAGE: usize = 160;

/// Where a row's 🗑 is: under the `+` of its project, a space on each side of the glyph.
fn trash_cell(row: Rect) -> Rect {
    Rect::new(row.right() - 3, row.y, 3, 1)
}

/// The button that shows or hides the sidebar, at the start of the top row in both cases.
pub(crate) const TOGGLE: Rect = Rect::new(0, 0, 3, 1);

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

/// A chat that waits for an answer beats twice and rests, so that it stands out from those at
/// work without nagging.
fn beat(clock: Duration) -> (&'static str, Duration) {
    const STEPS: usize = 12;
    let (step, next) = phase(clock, SPINNER_STEP);
    match step % STEPS {
        0 | 2 => ("◇", next),
        1 => ("◆", next),
        rest => ("◆", next + SPINNER_STEP * (STEPS - 1 - rest) as u32),
    }
}

/// How brightly each of a working chat's dots is lit: in turn, each leaving a trail, once a
/// second. They change with the spinner.
fn dots(clock: Duration) -> [f32; 3] {
    let (step, _) = phase(clock, SPINNER_STEP);
    std::array::from_fn(|dot| match (step + 8 - 2 * dot) % 8 {
        0 | 1 => 1.0,
        2 | 3 => 0.65,
        _ => 0.4,
    })
}

/// The full reason when it fits beside the label, or one word.
fn words(status: Status<'_>) -> (&'static str, &'static str) {
    match (status.mark, status.kind) {
        (TabIndicator::Blocked, Some("permission")) => ("needs approval", "approval"),
        (TabIndicator::Blocked, Some("question")) => ("has a question", "question"),
        (TabIndicator::Blocked, Some("auth")) => ("needs sign-in", "sign-in"),
        (TabIndicator::Blocked, _) => ("needs you", "waiting"),
        (mark, _) => (mark.appearance().0, mark.appearance().0),
    }
}

/// What the rows and the title share: the window's colours, and one clock for every animation.
struct Paint<F: Fn(Color) -> Style> {
    order: Order,
    palette: Option<crate::kitty::WindowColors>,
    ink: F,
    rule: Style,
    /// Headings, hints and program names.
    quiet: Style,
    clock: Duration,
}

impl<F: Fn(Color) -> Style> Paint<F> {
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
// Each parameter is one thing that the top row decided about the frame.
#[expect(clippy::too_many_arguments)]
pub(super) fn draw(
    frame: &mut Frame,
    app: &mut App,
    columns: u16,
    right: u16,
    palette: Option<crate::kitty::WindowColors>,
    rule: Style,
    ink: impl Fn(Color) -> Style,
    clock: Duration,
) -> Option<Duration> {
    let bounds = frame.area();
    let top = terminal_area(bounds.as_size(), 0).y;
    let mut sidebar = std::mem::take(&mut app.sidebar);
    sidebar.area = Rect::new(0, 0, columns, bounds.height);
    let paint = Paint {
        order: sidebar.order,
        palette,
        ink,
        rule,
        quiet: quiet(palette),
        clock,
    };
    let entries = app.sidebar_entries(sidebar.order, true);
    let buffer = frame.buffer_mut();
    for y in 0..bounds.height {
        buffer[(columns - 1, y)].set_symbol("│").set_style(rule);
    }
    let filter = heading(buffer, &mut sidebar, app.chat_strip.filter_label(), &paint);
    let title = Rect::new(columns + 1, 0, right.saturating_sub(columns + 1), 1);
    let waiting = app.waiting_chats().len();
    let (title, beat) = attention(buffer, title, waiting, &mut sidebar, &paint);
    let active = entries.iter().find_map(|entry| match entry {
        Entry::Row(row) if row.active => Some(row),
        _ => None,
    });
    draw_title(buffer, title, app, active, &paint);
    let list = Rect::new(0, top, columns - 1, bounds.height - top);
    let tick = draw_list(buffer, list, &entries, &mut sidebar, &paint);
    drop(entries);
    app.chat_strip.filter_hit = filter;
    app.sidebar = sidebar;
    sooner(tick, beat)
}

fn sooner(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    [a, b].into_iter().flatten().min()
}

/// The sidebar's own controls. Returns where the tab row's device filter is, which paired
/// windows keep in place of a title.
fn heading<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    sidebar: &mut crate::app::sidebar::Sidebar,
    filter: Option<&str>,
    paint: &Paint<F>,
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

/// Counts the chats that wait for an answer at the end of `area`; returns what is left of it,
/// and when the mark changes.
fn attention<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    waiting: usize,
    sidebar: &mut crate::app::sidebar::Sidebar,
    paint: &Paint<F>,
) -> (Rect, Option<Duration>) {
    if waiting == 0 {
        return (area, None);
    }
    let (mark, next) = beat(paint.clock);
    let verb = if waiting == 1 { "needs" } else { "need" };
    let text = format!("{mark} {waiting} {verb} you");
    let width = text.width() as u16;
    if width + 12 > area.width {
        return (area, None);
    }
    let hit = Rect::new(area.right() - width - 1, area.y, width, 1);
    buffer.set_string(hit.x, hit.y, text, paint.word(AMBER));
    buffer.set_string(hit.x, hit.y, mark, (paint.ink)(AMBER));
    sidebar.hits.push((hit, Target::NextWaiting));
    let rest = Rect {
        width: hit.x - area.x - 2,
        ..area
    };
    (rest, Some(next))
}

fn draw_title<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    app: &App,
    active: Option<&Row<'_>>,
    paint: &Paint<F>,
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
    paint: &Paint<F>,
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
    let focused = entries
        .iter()
        .enumerate()
        .find_map(|(at, entry)| match entry {
            Entry::Row(row) if row.active => Some((at, &row.target)),
            _ => None,
        });
    if overflow > 0
        && let Some((at, target)) = focused
        && sidebar.revealed.as_ref() != Some(target)
    {
        sidebar.revealed = Some(target.clone());
        // Clear of the faded rows at both ends. Above it, that shows the group's heading too
        // when the focused chat is the first in it.
        sidebar.scroll = sidebar
            .scroll
            .min(at.saturating_sub(1))
            .max((at + 2).saturating_sub(rows));
    }
    sidebar.scroll = sidebar.scroll.min(overflow);
    let now = paint.clock;
    let motion = &mut sidebar.motion;
    motion.begin_list(area);
    let scroll = motion.scroll_to(sidebar.scroll, now);
    let mut placed = Vec::with_capacity(rows + 1);
    let mut gaps = 0;
    for (index, entry) in entries.iter().enumerate() {
        gaps += usize::from(airy && breaks(index));
        let line = index + gaps;
        let asks = match entry {
            Entry::Row(row) => key(row.status.and_then(|status| status.message)),
            _ => 0,
        };
        let focused = focused.is_some_and(|(at, _)| at == index);
        placed.extend(motion.place(entry.key(), index, line, asks, focused, now));
    }
    motion.place_ghosts(&mut placed, now);
    let moving = motion.moving();
    if moving {
        placed.sort_by(|a, b| a.layer.total_cmp(&b.layer));
    }
    let mut tick = None;
    for at in &placed {
        let y = at.y;
        let line = Rect::new(area.x, y, area.width, 1);
        if moving {
            // Whatever this passes over.
            for x in area.x..area.right() {
                buffer[(x, y)].reset();
            }
            buffer[(area.right(), y)].set_symbol("│");
            sidebar.hits.retain(|(hit, _)| hit.y != y);
        }
        let entry = match at.what {
            Drawn::Entry(index) => &entries[index],
            Drawn::Ghost(index) => {
                motion.draw_ghost(buffer, index, y);
                fade(buffer, line, paint.palette, at.ink);
                continue;
            }
        };
        match entry {
            Entry::Device { name, note, .. } => draw_device(buffer, line, name, note, paint),
            Entry::Group { name, new, .. } => {
                put_clipped(buffer, 1, y, name, area.width - 5, paint.quiet);
                if let Some(order) = new {
                    let hit = Rect::new(line.right() - 3, y, 3, 1);
                    buffer.set_string(hit.x, y, " + ", paint.quiet);
                    sidebar.hits.push((hit, Target::New(*order)));
                }
            }
            Entry::Row(row) => {
                tick = sooner(tick, draw_row(buffer, line, row, at.asked, paint));
                // Ahead of the row, whose hit covers this cell too: the first hit takes a click.
                if let Some(trash) = &row.trash {
                    sidebar.hits.push((trash_cell(line), trash.clone()));
                }
                sidebar.hits.push((line, row.target.clone()));
            }
        }
        fade(buffer, line, paint.palette, at.ink);
    }
    if overflow > 0 {
        // The ends fade while there is more beyond them.
        let last = area.bottom() - 1;
        for (y, beyond) in [(area.y, scroll), (last, overflow as f32 - scroll)] {
            let line = Rect::new(area.x, y, area.width, 1);
            fade(
                buffer,
                line,
                paint.palette,
                1.0 - 0.6 * beyond.clamp(0.0, 1.0),
            );
        }
        // The edge doubles as the scroll position.
        let thumb = (rows * rows / entries.len()).max(1);
        let first = scroll * (rows - thumb) as f32 / overflow as f32;
        let first = (first as usize).min(rows - thumb);
        for y in first..first + thumb {
            buffer[(area.right(), area.y + y as u16)]
                .set_symbol("┃")
                .set_style(paint.quiet);
        }
    }
    motion.draw_highlight(buffer, paint.palette, now);
    sooner(tick, motion.tick())
}

/// A device's name on a rule that meets the edge, as the rule under the top row does.
fn draw_device<F: Fn(Color) -> Style>(
    buffer: &mut Buffer,
    area: Rect,
    name: &str,
    note: &str,
    paint: &Paint<F>,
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
    asked: Duration,
    paint: &Paint<F>,
) -> Option<Duration> {
    let label_style = if row.active {
        Style::default().bold()
    } else if let Some(colors) = paint.palette {
        Style::default().fg(tab_color(colors, 205))
    } else {
        Style::default()
    };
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
    if row.trash.is_some() {
        let cell = trash_cell(area);
        buffer.set_string(cell.x, cell.y, " 🗑 ", paint.quiet);
        end = cell.x;
    }
    if let Some(status) = row.status {
        let (mut mark, color, next) = mark_frame(status.mark, paint.clock);
        tick = next;
        if matches!(status.mark, TabIndicator::Blocked) {
            let (shown, next) = beat(paint.clock);
            mark = shown;
            tick = Some(next);
        }
        buffer.set_string(area.x + 1, area.y, mark, (paint.ink)(color));
        let fits = |width: u16, need: u16| x + need + 2 + width <= end;
        let message = message(status, end.saturating_sub(x + 2), whole, label_width, least);
        if let Some((message, room)) = message {
            let (shown, next) = ticker(
                &message,
                usize::from(room),
                paint.clock.saturating_sub(asked),
            );
            tick = sooner(tick, next);
            end -= room;
            put_clipped(buffer, end, area.y, &shown, room, paint.word(color));
            end -= 2;
        } else if matches!(status.mark, TabIndicator::Working) {
            let percent = status.progress.map(|done| format!("{done}%"));
            let width = percent.as_ref().map_or(3, |text| text.len() as u16);
            if least == 0 || fits(width, least) {
                end -= width;
                if let Some(text) = percent {
                    buffer.set_string(end, area.y, text, paint.word(color));
                } else {
                    for (x, light) in (end..).zip(dots(paint.clock)) {
                        buffer.set_string(x, area.y, "•", paint.word(color));
                        fade(buffer, Rect::new(x, area.y, 1, 1), paint.palette, light);
                    }
                }
                end -= 2;
            }
        } else if paint.order == Order::Project
            // The headings of activity order say everything but why a chat needs you.
            || matches!(
                status.mark,
                TabIndicator::Blocked | TabIndicator::Error { .. }
            )
        {
            let (long, short) = words(status);
            let width = |word: &str| word.len() as u16;
            let word = if fits(width(long), whole) {
                long
            } else {
                short
            };
            if least == 0 || fits(width(word), least) {
                end -= width(word);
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
    tick
}

/// What a waiting chat asks, and the columns it gets out of `room` beside the name: those that
/// the name leaves free, or some that a long one gives up. `None` if that is too little.
fn message(
    status: Status<'_>,
    room: u16,
    whole: u16,
    label: u16,
    least: u16,
) -> Option<(String, u16)> {
    let words = status
        .message?
        .split_whitespace()
        .flat_map(|word| [" ", word]);
    let text: String = words
        .skip(1)
        .flat_map(str::chars)
        .take(LONGEST_MESSAGE)
        .collect();
    let width = text.width() as u16;
    let free = room.saturating_sub(whole);
    if width == 0 || free >= width.min(LEAST_MESSAGE) {
        return (width > 0).then_some((text, free.min(width)));
    }
    let name = if least > 0 {
        least
    } else {
        label.min(SHORT_NAME)
    };
    let columns = width.min(MESSAGE);
    (room >= name + columns).then_some((text, columns))
}
