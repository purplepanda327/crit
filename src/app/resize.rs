use super::App;
use crate::dialog_size::Layer;
use crossterm::event::Event;

impl App {
    pub(super) fn resize_input(&mut self, input: &Event) -> Option<bool> {
        let layer = Layer::current(self.alert.is_some(), self.modal.as_ref());
        if (!self.native_keys || self.alert.is_some())
            && let Some(changed) = self.dialogs.input(layer, input)
        {
            return Some(changed);
        }
        None
    }
}
