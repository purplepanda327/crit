//! Geometry and input shared by Crit's centered terminal dialogs.
use crate::app::{CleanupStep, Modal};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::{
    backend::WindowSize,
    layout::{Rect, Size},
};
use std::{cell::Cell, collections::HashMap, mem::Discriminant};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Layer {
    #[default]
    None,
    Alert,
    Modal {
        kind: Discriminant<Modal>,
        keep_prompt: bool,
    },
    Standalone,
}

impl Layer {
    pub(crate) fn current(alert: bool, modal: Option<&Modal>) -> Self {
        if alert {
            Self::Alert
        } else {
            modal.map_or(Self::None, |m| Self::Modal {
                kind: std::mem::discriminant(m),
                keep_prompt: matches!(
                    m,
                    Modal::Confirm(_) | Modal::CloseGroup { .. } | Modal::Removal { .. }
                ) || matches!(m, Modal::Cleanup(c) if c.step != CleanupStep::Browse),
            })
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct PreferredSize {
    width: Option<u16>,
    height: Option<u16>,
}

impl PreferredSize {
    fn apply(self, desired: Size) -> Size {
        Size::new(
            self.width.unwrap_or(desired.width),
            self.height.unwrap_or(desired.height),
        )
    }
}

#[derive(Clone, Copy)]
struct Geometry {
    preferred: PreferredSize,
    title: &'static str,
    area: Rect,
    min: Size,
    max: Size,
}

impl Geometry {
    fn clamp(self, width: i32, height: i32) -> Size {
        Size::new(
            width.clamp(i32::from(self.min.width), i32::from(self.max.width)) as u16,
            height.clamp(i32::from(self.min.height), i32::from(self.max.height)) as u16,
        )
    }
}

/// Pixel geometry and block rendering of the terminal showing this dialog.
#[derive(Clone, Copy)]
pub(crate) struct TerminalCell {
    pub(crate) pixels: Size,
    pub(crate) kitty: bool,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self {
            pixels: Size::default(),
            kitty: crate::kitty::is_outer_terminal(),
        }
    }
}

#[derive(Default)]
pub(crate) struct DialogSizes {
    layer: Layer,
    pub(crate) cell: TerminalCell,
    drawn: Cell<Option<Geometry>>,
    preferred: HashMap<&'static str, PreferredSize>,
    // Fixed origin for the entire drag, even while the centered dialog is moving.
    drag: Option<(Geometry, u16, u16)>,
}

impl DialogSizes {
    pub(crate) fn set_window_size(&mut self, window: WindowSize) {
        self.cell.pixels = Size::new(
            window
                .pixels
                .width
                .checked_div(window.columns_rows.width)
                .unwrap_or(0),
            window
                .pixels
                .height
                .checked_div(window.columns_rows.height)
                .unwrap_or(0),
        );
    }

    fn preference(&self, title: &str) -> PreferredSize {
        self.preferred.get(title).copied().unwrap_or_default()
    }

    pub(crate) fn begin(&mut self, layer: Layer) {
        if self.layer != layer {
            self.drag = None;
        }
        self.layer = layer;
        self.drawn.set(None);
    }

    pub(crate) fn bounds(&self, bounds: Rect, title: &'static str, desired: Size) -> Rect {
        let max = Size::new(
            bounds.width.saturating_sub(4),
            bounds.height.saturating_sub(2),
        );
        let min = if matches!(
            self.layer,
            Layer::Alert
                | Layer::Modal {
                    keep_prompt: true,
                    ..
                }
        ) {
            desired
        } else {
            Size::new(desired.width.min(38), desired.height.min(8))
        };
        let mut geom = Geometry {
            preferred: self.preference(title),
            title,
            area: Rect::default(),
            min: Size::new(min.width.min(max.width), min.height.min(max.height)),
            max,
        };
        let size = geom.preferred.apply(desired);
        let size = geom.clamp(size.width.into(), size.height.into());
        geom.area = Rect::new(
            bounds.x + (bounds.width - size.width) / 2,
            bounds.y + (bounds.height - size.height) / 2,
            size.width,
            size.height,
        );
        self.drawn.set(Some(geom));
        geom.area
    }

    /// Return Some only for events owned by this dialog's resize affordance.
    pub(crate) fn input(&mut self, layer: Layer, event: &Event) -> Option<bool> {
        if layer != self.layer || layer == Layer::None {
            self.drag = None;
            return None;
        }
        let geom = self.drawn.get()?;
        match event {
            Event::Mouse(mouse) => {
                let (x, y) = (mouse.column, mouse.row);
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.drag = None;
                        let a = geom.area;
                        if a.contains((x, y).into())
                            && ((y + 1 == a.bottom() && a.right() - x <= 3)
                                || (x + 1 == a.right() && a.bottom() - y <= 2))
                        {
                            self.drag = Some((
                                Geometry {
                                    preferred: self.preference(geom.title),
                                    ..geom
                                },
                                x,
                                y,
                            ));
                            return Some(false);
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                    | MouseEventKind::Up(MouseButton::Left) => {
                        let (original, x0, y0) = self.drag?;
                        if matches!(mouse.kind, MouseEventKind::Up(_)) {
                            self.drag = None;
                        }
                        if geom.title != original.title || geom.max != original.max {
                            self.drag = None;
                            return None;
                        }
                        return Some(self.adjust(
                            original,
                            2 * (i32::from(x) - i32::from(x0)),
                            2 * (i32::from(y) - i32::from(y0)),
                        ));
                    }
                    _ => {}
                }
            }
            Event::Key(key) => {
                self.drag = None;
                if key.kind != KeyEventKind::Release
                    && key.modifiers == KeyModifiers::ALT | KeyModifiers::SHIFT
                {
                    let (dx, dy) = match key.code {
                        KeyCode::Left => (-4, 0),
                        KeyCode::Right => (4, 0),
                        KeyCode::Up => (0, -2),
                        KeyCode::Down => (0, 2),
                        _ => return None,
                    };
                    // Keyboard repeats may arrive before the next draw.
                    let mut current = geom;
                    current.preferred = self.preference(geom.title);
                    let size = current.preferred.apply(geom.area.as_size());
                    let size = geom.clamp(size.width.into(), size.height.into());
                    current.area.width = size.width;
                    current.area.height = size.height;
                    return Some(self.adjust(current, dx, dy));
                }
            }
            Event::Resize(..) => {
                self.drag = None;
                self.drawn.set(None);
            }
            Event::FocusLost | Event::Paste(_) => self.drag = None,
            _ => {}
        }
        None
    }

    fn adjust(&mut self, original: Geometry, dx: i32, dy: i32) -> bool {
        let size = original.clamp(
            i32::from(original.area.width) + dx,
            i32::from(original.area.height) + dy,
        );
        // A temporarily clamped dimension keeps its preference until the user moves that edge.
        let mut next = original.preferred;
        if size.width != original.area.width {
            next.width = Some(size.width);
        }
        if size.height != original.area.height {
            next.height = Some(size.height);
        }
        if next == self.preference(original.title) {
            return false;
        }
        self.preferred.insert(original.title, next);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, MouseEvent};

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn drag_tracks_the_centered_corner_and_keeps_preferences_after_a_temporary_clamp() {
        let mut dialogs = DialogSizes::default();
        let screen = Rect::new(0, 0, 150, 50);
        let default = Size::new(70, 20);
        dialogs.begin(Layer::Standalone);
        let area = dialogs.bounds(screen, "settings", default);
        let down = mouse(
            MouseEventKind::Down(MouseButton::Left),
            area.right() - 1,
            area.bottom() - 1,
        );
        assert_eq!(dialogs.input(Layer::Standalone, &down), Some(false));
        let up = mouse(
            MouseEventKind::Up(MouseButton::Left),
            area.right() + 4,
            area.bottom() + 2,
        );
        assert_eq!(dialogs.input(Layer::Standalone, &up), Some(true));
        let larger = dialogs.bounds(screen, "settings", default);
        assert_eq!(larger.as_size(), Size::new(80, 26));
        assert_eq!(
            (larger.right(), larger.bottom()),
            (area.right() + 5, area.bottom() + 3)
        );

        let small = dialogs.bounds(Rect::new(0, 0, 35, 11), "settings", default);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            assert_eq!(
                dialogs.input(
                    Layer::Standalone,
                    &mouse(kind, small.right() - 1, small.bottom() - 1)
                ),
                Some(false)
            );
        }
        assert_eq!(dialogs.bounds(screen, "settings", default), larger);
        assert_eq!(dialogs.bounds(screen, "commands", default), area);

        dialogs.bounds(Rect::new(0, 0, 48, 50), "settings", default);
        let shorter = Event::Key(KeyEvent::new(
            KeyCode::Up,
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert_eq!(dialogs.input(Layer::Standalone, &shorter), Some(true));
        assert_eq!(
            dialogs.bounds(screen, "settings", default).as_size(),
            Size::new(80, 24)
        );

        let short = dialogs.bounds(Rect::new(0, 0, 150, 12), "settings", default);
        let (x, y) = (short.right() - 1, short.bottom() - 1);
        dialogs.input(
            Layer::Standalone,
            &mouse(MouseEventKind::Down(MouseButton::Left), x, y),
        );
        dialogs.input(
            Layer::Standalone,
            &mouse(MouseEventKind::Drag(MouseButton::Left), x + 2, y - 1),
        );
        dialogs.input(
            Layer::Standalone,
            &mouse(MouseEventKind::Up(MouseButton::Left), x + 2, y),
        );
        assert_eq!(
            dialogs.bounds(screen, "settings", default).as_size(),
            Size::new(84, 24)
        );
    }

    #[test]
    fn keyboard_steps_accumulate_and_confirmations_keep_their_prompt() {
        let mut d = DialogSizes::default();
        let screen = Rect::new(0, 0, 120, 40);
        let default = Size::new(66, 10);
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::ALT | KeyModifiers::SHIFT));
        d.begin(Layer::Standalone);
        d.bounds(screen, "settings", default);
        for _ in 0..3 {
            assert_eq!(d.input(Layer::Standalone, &key(KeyCode::Left)), Some(true));
        }
        assert_eq!(d.bounds(screen, "settings", default).width, 54);
        d.begin(Layer::Alert);
        let area = d.bounds(screen, "error", default);
        assert_eq!(d.input(Layer::Alert, &key(KeyCode::Up)), Some(false));
        assert_eq!(d.input(Layer::Alert, &key(KeyCode::Left)), Some(false));
        assert_eq!(d.bounds(screen, "error", default), area);
    }
}
