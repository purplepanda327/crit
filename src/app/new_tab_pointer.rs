use super::{NewTabPicker, NewTabStep};
use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NewTabHit {
    Row(usize),
    PreviousProgram,
    NextProgram,
    /// The device that the tab's program runs on.
    RunOn,
    Back,
    Accept,
}

#[derive(Default)]
pub(crate) struct NewTabPointer {
    hits: RefCell<Vec<(Rect, NewTabHit)>>,
    pressed: Cell<Option<NewTabHit>>,
    folder: Cell<Option<PathBuf>>,
}

impl NewTabPointer {
    pub(crate) fn begin(&self) {
        self.hits.borrow_mut().clear();
    }

    pub(crate) fn add(&self, area: Rect, target: NewTabHit) {
        if !area.is_empty() {
            self.hits.borrow_mut().push((area, target));
        }
    }

    pub(crate) fn invalidate(&self) {
        self.pressed.set(None);
        self.folder.take();
        self.begin();
    }

    pub(super) fn take_folder(&self) -> Option<PathBuf> {
        self.folder.take()
    }

    fn hit(&self, mouse: MouseEvent) -> Option<NewTabHit> {
        self.hits.borrow().iter().rev().find_map(|(area, target)| {
            area.contains((mouse.column, mouse.row).into())
                .then_some(*target)
        })
    }
}

impl NewTabPicker {
    pub(super) fn mouse_key(&mut self, mouse: MouseEvent) -> Option<KeyCode> {
        let hit = self.pointer.hit(mouse);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.pointer.pressed.set(hit);
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                // A dialog opened by a click must never accept the opening release.
                if self.pointer.pressed.take() != hit {
                    return None;
                }
                match hit? {
                    NewTabHit::Row(index) => {
                        match &mut self.step {
                            NewTabStep::Destinations if index < self.destinations.len() => {
                                self.selected = index;
                            }
                            NewTabStep::Folder(folder) if index < folder.row_count() => {
                                folder.selected = index;
                                self.pointer
                                    .folder
                                    .set(folder.visible_projects(index).next().cloned());
                            }
                            NewTabStep::Worktrees {
                                trees: Some(trees),
                                selected,
                                ..
                            } if index < trees.len() => *selected = index,
                            _ => return None,
                        }
                        Some(KeyCode::Enter)
                    }
                    NewTabHit::PreviousProgram => Some(KeyCode::Left),
                    NewTabHit::NextProgram => Some(KeyCode::Right),
                    NewTabHit::RunOn => Some(KeyCode::Tab),
                    NewTabHit::Back => Some(KeyCode::Esc),
                    NewTabHit::Accept => Some(KeyCode::Enter),
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if matches!(hit, Some(NewTabHit::Row(_))) =>
            {
                self.pointer.pressed.set(None);
                Some(if mouse.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                })
            }
            _ => None,
        }
    }
}
