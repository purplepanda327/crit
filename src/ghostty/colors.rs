use crate::{event::Event, kitty::WindowColors};
use crossterm::event::{self, Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::Mutex,
    time::{Duration, Instant},
};

static COLORS: Mutex<Option<WindowColors>> = Mutex::new(None);

pub(crate) fn cached_colors() -> Option<WindowColors> {
    *COLORS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn request_colors() -> io::Result<()> {
    let mut output = io::stdout().lock();
    output.write_all(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\")?;
    output.flush()
}

/// Crossterm delivers OSC as ordinary key events (Alt+], text, Alt+\ or BEL).
/// Only consume a complete color report. A partial match, including a
/// genuine Option+] shortcut, is replayed in order through the same input reader.
#[derive(Default)]
pub(crate) struct ColorInput {
    pending: VecDeque<Input>,
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
}

impl ColorInput {
    fn next(&mut self) -> io::Result<Input> {
        self.pending.pop_front().map_or_else(event::read, Ok)
    }

    pub(crate) fn read(&mut self) -> io::Result<Event> {
        loop {
            let first = self.next()?;
            if !key(&first, ']', KeyModifiers::ALT) {
                return Ok(Event::Input(first));
            }
            let mut consumed = Vec::new();
            let mut text = String::new();
            let started = Instant::now();
            let report = loop {
                // A genuine Option+] must reach the pane promptly. After the
                // terminal's full OSC header arrives, allow a fragmented RGB
                // payload to finish even over a delayed connection.
                let limit = if text.starts_with("10;rgb:") || text.starts_with("11;rgb:") {
                    Duration::from_millis(500)
                } else {
                    Duration::from_millis(40)
                };
                let deadline = started + limit;
                if self.pending.is_empty()
                    && !event::poll(deadline.saturating_duration_since(Instant::now()))?
                {
                    break None;
                }
                let next = self.next()?;
                consumed.push(next);
                let last = consumed.last().unwrap();
                if key(last, '\\', KeyModifiers::ALT) || key(last, 'g', KeyModifiers::CONTROL) {
                    break parse_color(&text);
                }
                let Input::Key(KeyEvent {
                    code: KeyCode::Char(ch),
                    kind: KeyEventKind::Press,
                    modifiers,
                    ..
                }) = last
                else {
                    break None;
                };
                if !modifiers.difference(KeyModifiers::SHIFT).is_empty() || !ch.is_ascii() {
                    break None;
                }
                text.push(*ch);
                if !color_prefix(&text) {
                    break None;
                }
            };
            if let Some((foreground, color)) = report {
                if foreground {
                    self.foreground = Some(color);
                } else {
                    self.background = Some(color);
                }
                if let (Some(foreground), Some(background)) = (self.foreground, self.background) {
                    self.foreground = None;
                    self.background = None;
                    let colors = WindowColors {
                        foreground,
                        background,
                    };
                    *COLORS.lock().unwrap_or_else(|e| e.into_inner()) = Some(colors);
                    return Ok(Event::WindowColors(Some(colors)));
                }
            } else {
                for input in consumed.into_iter().rev() {
                    self.pending.push_front(input);
                }
                return Ok(Event::Input(first));
            }
        }
    }
}

fn key(input: &Input, ch: char, modifiers: KeyModifiers) -> bool {
    matches!(input, Input::Key(key) if key.kind == KeyEventKind::Press
        && key.code == KeyCode::Char(ch) && key.modifiers == modifiers)
}

fn color_prefix(text: &str) -> bool {
    ["10;rgb:", "11;rgb:"].iter().any(|prefix| {
        prefix.starts_with(text)
            || text.strip_prefix(prefix).is_some_and(|rgb| {
                rgb.len() <= 14 && rgb.bytes().all(|b| b.is_ascii_hexdigit() || b == b'/')
            })
    })
}

fn parse_color(text: &str) -> Option<(bool, [u8; 3])> {
    let (code, rgb) = text.split_once(";rgb:")?;
    let foreground = match code {
        "10" => true,
        "11" => false,
        _ => return None,
    };
    let mut fields = rgb.split('/');
    let mut color = [0; 3];
    for channel in &mut color {
        let value = fields.next()?;
        if !(1..=4).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let scale = (1u32 << (4 * value.len())) - 1;
        *channel = ((u32::from_str_radix(value, 16).ok()? * 255 + scale / 2) / scale) as u8;
    }
    fields.next().is_none().then_some((foreground, color))
}
