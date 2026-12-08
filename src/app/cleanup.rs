use super::*;
use crate::ui::picker::Actions;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CleanupStep {
    Browse,
    Confirm,
    Removing,
}

pub(crate) struct Cleanup {
    project: u64,
    pub name: String,
    pub trees: Vec<Worktree>,
    pub selected: usize,
    pub step: CleanupStep,
    pub back: Option<crate::overview::Overview>,
    hits: Cell<CleanupHits>,
    review_click: Option<(u16, u16, Instant)>,
}

#[derive(Clone, Copy, Default)]
struct CleanupHits {
    scroll: Rect,
    rows: Rect,
    first: usize,
    footer: Actions,
}

impl Cleanup {
    pub(super) fn new(project: &Project, workspace: usize) -> Self {
        let trees: Vec<_> = project
            .trees
            .iter()
            .filter(|tree| !tree.is_main && !tree.bare)
            .cloned()
            .collect();
        let selected = trees
            .iter()
            .position(|tree| tree.id == project.workspaces[workspace].tree.id)
            .unwrap_or(0);
        Self {
            project: project.order,
            name: project.name.clone(),
            trees,
            selected,
            step: CleanupStep::Browse,
            back: None,
            hits: Cell::default(),
            review_click: None,
        }
    }

    pub fn tree(&self) -> Option<&Worktree> {
        self.trees.get(self.selected)
    }

    pub(crate) fn first_visible(&self, rows: usize) -> usize {
        if rows == 0 {
            return 0;
        }
        (self.selected / rows * rows).min(self.trees.len().saturating_sub(rows))
    }

    pub(crate) fn set_hits(&self, scroll: Rect, rows: Rect, first: usize, footer: Actions) {
        self.hits.set(CleanupHits {
            scroll,
            rows,
            first,
            footer,
        });
    }

    pub(super) fn clear_hits(&self) {
        self.hits.set(CleanupHits::default());
    }

    fn set_step(&mut self, step: CleanupStep) {
        self.step = step;
        self.clear_hits();
    }

    /// The rendered dialog owns all pointer events, including its confirmation footer.
    pub(super) fn mouse(&mut self, event: crossterm::event::MouseEvent) -> Option<KeyCode> {
        let hits = self.hits.get();
        let point = (event.column, event.row).into();
        let code = match event.kind {
            MouseEventKind::ScrollUp if hits.scroll.contains(point) => Some(KeyCode::Up),
            MouseEventKind::ScrollDown if hits.scroll.contains(point) => Some(KeyCode::Down),
            MouseEventKind::Down(MouseButton::Left) if hits.footer.back.contains(point) => {
                Some(KeyCode::Esc)
            }
            MouseEventKind::Down(MouseButton::Left) if hits.footer.accept.contains(point) => {
                match self.step {
                    CleanupStep::Browse => Some(KeyCode::Enter),
                    CleanupStep::Confirm => Some(KeyCode::Char('y')),
                    CleanupStep::Removing => None,
                }
            }
            MouseEventKind::Down(MouseButton::Left) if hits.rows.contains(point) => {
                self.selected = hits.first + usize::from(event.row - hits.rows.y);
                Some(KeyCode::Enter)
            }
            _ => None,
        };
        if self.step == CleanupStep::Browse && code == Some(KeyCode::Enter) {
            self.review_click = Some((event.column, event.row, Instant::now()));
        } else if code == Some(KeyCode::Char('y'))
            && self.review_click.is_some_and(|(x, y, time)| {
                x == event.column && y == event.row && time.elapsed() < Duration::from_millis(500)
            })
        {
            // A double-click on a list row cannot click through to a newly displayed button.
            return None;
        }
        code
    }

    pub(super) fn refresh(&mut self, project: &Project) -> bool {
        if self.project != project.order || self.step != CleanupStep::Browse {
            return false;
        }
        let selected = self.tree().map(|tree| tree.id.clone());
        self.trees = project
            .trees
            .iter()
            .filter(|tree| !tree.is_main && !tree.bare)
            .cloned()
            .collect();
        self.selected = self
            .trees
            .iter()
            .position(|tree| Some(&tree.id) == selected.as_ref())
            .unwrap_or_else(|| self.selected.min(self.trees.len().saturating_sub(1)));
        self.clear_hits();
        true
    }

    fn discard(&mut self, id: &str) {
        if let Some(index) = self.trees.iter().position(|tree| tree.id == id) {
            self.trees.remove(index);
            self.selected = self
                .selected
                .saturating_sub(usize::from(index < self.selected))
                .min(self.trees.len().saturating_sub(1));
            self.clear_hits();
        }
    }
}

impl App {
    /// Also count sessions launched in a subdirectory through another workspace.
    pub(crate) fn cleanup_sessions(&self, tree: &Worktree) -> usize {
        project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, project)| &project.workspaces)
            .map(|tab| {
                if tab.tree.path.starts_with(&tree.path) {
                    tab.sessions.len()
                } else {
                    tab.sessions
                        .iter()
                        .filter(|pane| pane.launch_cwd.starts_with(&tree.path))
                        .count()
                }
            })
            .sum()
    }

    pub(crate) fn cleanup_status(&self, tree: &Worktree) -> String {
        if self.pending_removals.contains_key(&tree.id) {
            return "removing".into();
        }
        if tree.locked {
            return "locked".into();
        }
        match self.cleanup_sessions(tree) {
            0 if tree.prunable => "missing on disk".into(),
            0 => String::new(),
            1 => "1 open pane".into(),
            count => format!("{count} open panes"),
        }
    }

    fn cleanup_target(
        &self,
        dialog: &Cleanup,
        picked: &Worktree,
    ) -> Result<(worktree::Repository, Worktree)> {
        let slot = self
            .project_slot(dialog.project)
            .context("This project has closed.")?;
        let project = slot.map_or(&self.project, |slot| &self.saved_projects[slot]);
        let tree = project
            .trees
            .iter()
            .find(|tree| tree.id == picked.id && tree.path == picked.path)
            .context("This checkout is no longer registered in the project.")?;
        anyhow::ensure!(
            !tree.is_main && !tree.bare,
            "The main checkout stays with its repository."
        );
        anyhow::ensure!(
            !tree.locked,
            "This worktree is locked. Unlock it in Git before removing it."
        );
        anyhow::ensure!(
            !self.pending_removals.contains_key(&tree.id),
            "This worktree is already being removed."
        );
        anyhow::ensure!(
            self.cleanup_sessions(tree) == 0,
            "This checkout has open panes. Return to F4 and press x on its workspace to close them first."
        );
        let repository = project
            .repository
            .clone()
            .context("This project has no Git repository.")?;
        Ok((repository, tree.clone()))
    }

    pub(super) fn cleanup_key(&mut self, dialog: &mut Cleanup, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release
            || !key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
            return true;
        }
        if key.code == KeyCode::Esc || key.code == KeyCode::Char('q') {
            if dialog.step == CleanupStep::Confirm {
                dialog.set_step(CleanupStep::Browse);
                return true;
            }
            return false;
        }
        let review = match dialog.step {
            CleanupStep::Browse => {
                let code = match key.code {
                    KeyCode::Char('j') => KeyCode::Down,
                    KeyCode::Char('k') => KeyCode::Up,
                    other => other,
                };
                navigate(
                    KeyEvent { code, ..key },
                    &mut dialog.selected,
                    dialog.trees.len(),
                );
                if key.code != KeyCode::Enter || key.kind != KeyEventKind::Press {
                    return true;
                }
                true
            }
            CleanupStep::Confirm
                if matches!(key.code, KeyCode::Char('n' | 'N') | KeyCode::Enter) =>
            {
                dialog.set_step(CleanupStep::Browse);
                return true;
            }
            CleanupStep::Confirm
                if key.kind == KeyEventKind::Press
                    && matches!(key.code, KeyCode::Char('y' | 'Y')) =>
            {
                false
            }
            _ => return true,
        };
        let Some(picked) = dialog.tree() else {
            return true;
        };
        let target = self.cleanup_target(dialog, picked);
        match target {
            Err(error) => {
                self.show_error(format!("{error:#}"));
                dialog.set_step(CleanupStep::Browse);
            }
            Ok((_, target)) if review => {
                dialog.trees[dialog.selected] = target;
                dialog.set_step(CleanupStep::Confirm);
            }
            Ok((_, target)) if !target.matches_removal(picked) => {
                dialog.trees[dialog.selected] = target;
                dialog.set_step(CleanupStep::Browse);
                self.show_error(
                    "The checkout changed. Review its current branch before removing it.",
                );
            }
            Ok((repository, tree)) => match self.queue_removal(repository, tree) {
                Ok(()) => dialog.set_step(CleanupStep::Removing),
                Err(error) => {
                    dialog.set_step(CleanupStep::Browse);
                    self.show_error(format!("{error:#}"));
                }
            },
        }
        true
    }

    pub(super) fn queue_removal(
        &mut self,
        repository: worktree::Repository,
        tree: Worktree,
    ) -> Result<()> {
        let id = tree.id.clone();
        let path = tree.path.clone();
        anyhow::ensure!(
            !self
                .service_jobs
                .iter()
                .any(|pending| pending.starts_with(&path)),
            "A Compose service operation is running in this checkout."
        );
        anyhow::ensure!(
            !self.pending_removals.contains_key(&id)
                && !self
                    .all_workspaces_mut()
                    .any(|tab| tab.tree.id == id && tab.removing),
            "This worktree is already being removed."
        );
        self.jobs
            .try_send(Job::Remove { repository, tree })
            .context("command queue is busy")?;
        self.pending_removals.insert(id.clone(), path);
        for tab in self.all_workspaces_mut().filter(|w| w.tree.id == id) {
            tab.removing = true;
        }
        Ok(())
    }

    pub(super) fn ensure_checkout_available(&self, path: &Path) -> Result<()> {
        anyhow::ensure!(
            !self
                .pending_removals
                .values()
                .any(|pending| path.starts_with(pending)),
            "This worktree is being removed."
        );
        Ok(())
    }

    /// If the user is still cleaning worktrees, stay in that picker for the next checkout.
    pub(super) fn finish_cleanup(
        &mut self,
        tree: &str,
        result: &std::result::Result<(), String>,
    ) -> bool {
        let Some(Modal::Cleanup(dialog)) = &mut self.modal else {
            return false;
        };
        let selected = dialog.tree().is_some_and(|picked| picked.id == tree);
        if selected {
            dialog.set_step(CleanupStep::Browse);
        }
        if result.is_ok() {
            dialog.discard(tree);
        }
        true
    }
}
