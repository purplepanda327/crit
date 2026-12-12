use super::{NewTabPicker, NewTabStep, ProjectPicker};
use crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NewTabHit {
    Row(usize),
    PreviousProgram,
    Source(bool),
    NextProgram,
    Back,
    Accept,
    Shortcut(char),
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

    pub(super) fn list_key(
        &self,
        mouse: MouseEvent,
        selected: &mut usize,
        count: usize,
        key: KeyCode,
    ) -> Option<KeyCode> {
        self.mouse_key(mouse, |index| {
            if index >= count {
                return None;
            }
            *selected = index;
            Some(key)
        })
    }

    pub(super) fn mouse_key(
        &self,
        mouse: MouseEvent,
        mut select: impl FnMut(usize) -> Option<KeyCode>,
    ) -> Option<KeyCode> {
        let hit = self.hit(mouse);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed.set(hit);
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                // A dialog opened by a click must never accept the opening release.
                if self.pressed.take() != hit {
                    return None;
                }
                match hit? {
                    NewTabHit::Row(index) => select(index),
                    NewTabHit::Source(back) => {
                        Some(if back { KeyCode::BackTab } else { KeyCode::Tab })
                    }
                    NewTabHit::PreviousProgram => Some(KeyCode::Left),
                    NewTabHit::NextProgram => Some(KeyCode::Right),
                    NewTabHit::Back => Some(KeyCode::Esc),
                    NewTabHit::Accept => Some(KeyCode::Enter),
                    NewTabHit::Shortcut(key) => Some(KeyCode::Char(key)),
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if matches!(hit, Some(NewTabHit::Row(_))) =>
            {
                self.pressed.set(None);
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

impl NewTabPicker {
    pub(super) fn mouse_key(&mut self, mouse: MouseEvent) -> Option<KeyCode> {
        self.pointer.mouse_key(mouse, |index| {
            match &mut self.step {
                NewTabStep::Destinations if index < self.destinations.len() => {
                    self.selected = index
                }
                NewTabStep::Folder(folder) if index < folder.row_count() => {
                    folder.selected = index;
                    if folder.source().is_none() {
                        self.pointer
                            .folder
                            .set(folder.visible_projects(index).next().cloned());
                    }
                }
                NewTabStep::Worktrees {
                    trees: Some(trees),
                    selected,
                    ..
                } if index < trees.len() => *selected = index,
                _ => return None,
            }
            Some(KeyCode::Enter)
        })
    }
}

impl ProjectPicker {
    pub(super) fn mouse_key(&mut self, mouse: MouseEvent) -> Option<KeyCode> {
        let terminal = usize::from(self.shows_terminal());
        let count = self.row_count();
        self.pointer.mouse_key(mouse, |index| {
            if index >= count || self.pending {
                return None;
            }
            self.selected = index;
            if self.hosted.is_none()
                && let Some(row) = index.checked_sub(terminal)
            {
                self.pointer
                    .folder
                    .set(Some(self.projects[self.matches[row]].clone()));
            }
            Some(KeyCode::Enter)
        })
    }
}
