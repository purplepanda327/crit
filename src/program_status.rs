//! Per-PTY display records for the OSC 7501 Program Status Protocol.
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Idle,
    Working,
    Done,
    Error,
    Blocked,
}

impl State {
    pub fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Error)
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Detail {
    pub app: Option<String>,
    pub title: Option<String>,
    pub message: Option<String>,
    pub kind: Option<&'static str>,
    pub progress: Option<u8>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Summary {
    pub id: String,
    pub state: State,
    pub detail: Detail,
}

#[derive(Default)]
pub struct Records {
    // Least recently updated first. Ties of display priority prefer the latest report.
    entries: Vec<Summary>,
    changed: bool,
    pending: bool,
}

fn segment_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_.+-".contains(&b)
}
fn valid_segment(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(segment_byte)
}

fn decode(s: &str, max: usize) -> Option<String> {
    if s.len() > max.div_ceil(3) * 4 {
        return None;
    }
    let bytes = if s.ends_with('=') {
        STANDARD.decode(s)
    } else {
        STANDARD_NO_PAD.decode(s)
    }
    .ok()?;
    if bytes.len() > max {
        return None;
    }
    let mut text = String::from_utf8(bytes).ok()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    // Titles and messages may appear in Crit's chrome, outside the terminal grid.
    text.retain(|c| {
        !matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' |
        '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    });
    Some(text)
}

impl Records {
    pub fn report(&mut self, bytes: &[u8]) {
        if bytes.len() > 4087 {
            return;
        }
        let mut state = None;
        let mut id = "";
        let mut detail = Detail::default();
        for pair in bytes.split(|&b| b == b':') {
            let Some(equals) = pair.iter().position(|&b| b == b'=') else {
                continue;
            };
            let key = pair[..equals].trim_ascii();
            let raw = pair[equals + 1..].trim_ascii();
            if key.len() > 16 {
                return;
            }
            if !key.iter().all(u8::is_ascii_lowercase) || key.is_empty() {
                continue;
            }
            // Protocol size violations invalidate the entire sequence, even a superseded pair.
            let limit = match key {
                b"title" => 256,
                b"msg" => 2732,
                b"id" => 128,
                b"app" => 32,
                _ => 4087,
            };
            if raw.len() > limit {
                return;
            }
            if !raw.iter().all(|&b| segment_byte(b) || b",/=".contains(&b)) {
                if matches!(key, b"id" | b"msg" | b"title") {
                    return;
                }
                continue;
            }
            let Ok(value) = std::str::from_utf8(raw) else {
                continue;
            };
            match key {
                b"state" => state = Some(value),
                b"id" => {
                    if value.split('/').count() > 8 || value.split('/').any(|s| s.len() > 32) {
                        return;
                    }
                    id = value;
                    if !id.split('/').all(valid_segment) {
                        return;
                    }
                }
                b"app" => detail.app = valid_segment(value).then(|| value.to_owned()),
                b"msg" | b"title" => {
                    let Some(text) = decode(value, if key == b"msg" { 2048 } else { 192 }) else {
                        return;
                    };
                    if key == b"msg" {
                        detail.message = Some(text);
                    } else {
                        detail.title = Some(text);
                    }
                }
                b"kind" => {
                    detail.kind = match value {
                        "permission" => Some("permission"),
                        "question" => Some("question"),
                        "auth" => Some("auth"),
                        _ => None,
                    }
                }
                b"progress" => {
                    detail.progress = value
                        .bytes()
                        .all(|c| c.is_ascii_digit())
                        .then(|| value.parse::<u8>().ok())
                        .flatten()
                        .filter(|&v| v <= 100)
                }
                _ => {}
            }
        }
        let state = match state {
            Some("idle") => State::Idle,
            Some("working") => State::Working,
            Some("done") => State::Done,
            Some("blocked") => State::Blocked,
            Some("error") => State::Error,
            Some("clear") => {
                let before = self.entries.len();
                self.entries.retain(|entry| {
                    !id.is_empty()
                        && entry.id != id
                        && !entry
                            .id
                            .strip_prefix(id)
                            .is_some_and(|tail| tail.starts_with('/'))
                });
                self.changed |= self.entries.len() != before;
                return;
            }
            _ => return,
        };
        if state != State::Blocked {
            detail.kind = None;
        }
        if !matches!(state, State::Blocked | State::Working) {
            detail.progress = None;
        }
        let entry = Summary {
            id: id.to_owned(),
            state,
            detail,
        };
        if self.entries.last() == Some(&entry) {
            return;
        }
        if let Some(old) = self.entries.iter().position(|r| r.id == id) {
            self.entries.remove(old);
        } else if self.entries.len() == 64 {
            self.entries.remove(0);
        }
        self.entries.push(entry);
        self.changed = true;
    }

    pub fn prompt(&mut self) {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.state.finished());
        self.changed |= before != self.entries.len();
    }

    pub fn clear(&mut self) {
        self.changed |= !self.entries.is_empty();
        self.entries.clear();
    }

    // Only one wakeup per pane can be pending, including when hidden from the current layout.
    pub fn notify(&mut self) -> bool {
        if !self.changed || self.pending {
            return false;
        }
        self.pending = true;
        true
    }

    pub fn current(&mut self) -> Option<Summary> {
        self.changed = false;
        self.pending = false;
        let mut entry = self.entries.iter().max_by_key(|r| r.state)?.clone();
        let mut parent = entry.id.as_str();
        while entry.detail.app.is_none() && !parent.is_empty() {
            parent = parent.rsplit_once('/').map_or("", |(prefix, _)| prefix);
            entry.detail.app = self
                .entries
                .iter()
                .find(|r| r.id == parent)
                .and_then(|r| r.detail.app.clone());
        }
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_inheritance_prompt_subtree_clear_and_eviction() {
        let mut records = Records::default();
        records.report(b"state=idle:app=builder");
        records.report(b"id=build:state=working:progress=80:app=compiled");
        records.report(b"id=build/test:state=blocked:kind=auth:msg=V2FpdA");
        records.report(b"id=build2:state=done");
        let active = records.current().unwrap();
        assert_eq!(active.detail.app.as_deref(), Some("compiled"));
        assert_eq!(active.detail.message.as_deref(), Some("Wait"));
        records.report(b"id=build:state=clear");
        assert_eq!(records.current().unwrap().id, "build2");
        records.report(b"state=error:msg=QmFk");
        records.report(b"state=error:progress=2:title=QmFzZQ");
        let replacement = records.current().unwrap();
        assert!(replacement.detail.message.is_none() && replacement.detail.progress.is_none());
        records.report(b"state=blocked:kind=permission:id=transient");
        records.prompt();
        assert!(records.current().unwrap().state == State::Error);
        records.report(b"state=clear");
        for n in 0..65 {
            records.report(format!("state=idle:id=x{n}").as_bytes());
        }
        assert_eq!(records.entries.len(), 64);
        assert_eq!(records.entries[0].id, "x1");
    }

    #[test]
    fn malformed_or_oversized_reports_cannot_change_existing_records() {
        let mut records = Records::default();
        records.report(b"broken: state = working : unknown = ignored :progress=50");
        for report in [
            "id=bad%:state=error".to_owned(),
            "id=a//b:state=clear".into(),
            "state=clear:title=Cg==".into(),
            "state=idle:msg=xx=".into(),
            "state=clear:msg=AAA".into(),
            "state=clear:app=".to_owned() + &"x".repeat(33),
        ] {
            records.report(report.as_bytes());
            assert!(records.current().unwrap().state == State::Working);
        }
        assert_eq!(records.current().unwrap().detail.progress, Some(50));
        records.report(b"state=working:state=done");
        assert!(records.current().unwrap().state == State::Done);
    }
}
