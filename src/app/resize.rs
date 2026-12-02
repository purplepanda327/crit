use super::App;
use crate::{dialog_size::Layer, ui};
use crossterm::event::{Event, MouseButton, MouseEventKind};

impl App {
    pub(crate) fn resource_columns(&self, width: u16) -> u16 {
        if self.worktree_pane.is_some() {
            ui::resource_columns(width, self.resource_width)
        } else {
            0
        }
    }

    pub(super) fn finish_resource_drag(&mut self) {
        if std::mem::take(&mut self.resources_drag) {
            self.state_dirty = true;
        }
    }

    pub(super) fn resize_input(&mut self, input: &Event) -> Option<bool> {
        let layer = Layer::current(self.alert.is_some(), self.modal.as_ref());
        if (!self.native_keys || self.alert.is_some())
            && let Some(changed) = self.dialogs.input(layer, input)
        {
            return Some(changed);
        }
        if !self.interaction_visible || layer != Layer::None || self.native_keys {
            self.finish_resource_drag();
            return None;
        }
        let Event::Mouse(mouse) = input else {
            if matches!(
                input,
                Event::Key(_) | Event::Paste(_) | Event::Resize(..) | Event::FocusLost
            ) {
                self.finish_resource_drag();
            }
            return None;
        };
        let area = self.worktree_area?;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.finish_resource_drag();
                if self.split_drag.is_none()
                    && self.scroll_drag.is_none()
                    && self.mouse_capture.is_none()
                    && mouse.column == area.x
                    && (area.y..area.bottom()).contains(&mouse.row)
                {
                    self.resources_drag = true;
                    return Some(true);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if self.resources_drag =>
            {
                let width = area.right();
                let desired = ui::resource_columns(width, Some(width.saturating_sub(mouse.column)));
                let changed = self.resource_columns(width) != desired;
                if changed {
                    self.resource_width = Some(desired);
                }
                let released = mouse.kind == MouseEventKind::Up(MouseButton::Left);
                if released {
                    self.finish_resource_drag();
                }
                return Some(changed || released);
            }
            _ => {}
        }
        None
    }
}
