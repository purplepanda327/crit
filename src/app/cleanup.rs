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
    /// Opened on one checkout, as the sidebar's 🗑 does: there is no list to go back to, and
    /// the dialog closes with that checkout's removal.
    pub direct: bool,
    /// What removing the checkout under review would lose, once Git has told.
    pub loss: Option<std::result::Result<worktree::Loss, String>>,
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
    /// The linked checkouts of `project`, starting at the one of its tab `workspace`.
    pub(super) fn new(project: &Project, workspace: usize) -> Self {
        let mut dialog = Self::listing(project);
        let open = project.workspaces.get(workspace);
        let selected = open.and_then(|tab| dialog.position(&tab.tree.id));
        dialog.selected = selected.unwrap_or(0);
        dialog
    }

    /// The dialog for one linked checkout of `project`, or `None` if `tree` is not one.
    fn for_tree(project: &Project, tree: &str) -> Option<Self> {
        let mut dialog = Self::listing(project);
        dialog.selected = dialog.position(tree)?;
        dialog.direct = true;
        Some(dialog)
    }

    fn listing(project: &Project) -> Self {
        Self {
            project: project.order,
            name: project.name.clone(),
            trees: (project.trees.iter())
                .filter(|tree| !tree.is_main && !tree.bare)
                .cloned()
                .collect(),
            selected: 0,
            step: CleanupStep::Browse,
            direct: false,
            loss: None,
            hits: Cell::default(),
            review_click: None,
        }
    }

    fn position(&self, tree: &str) -> Option<usize> {
        self.trees.iter().position(|listed| listed.id == tree)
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

    /// Where a click confirms, in the last frame.
    #[cfg(test)]
    pub(super) fn hits_accept(&self) -> Rect {
        self.hits.get().footer.accept
    }

    fn set_step(&mut self, step: CleanupStep) {
        self.step = step;
        self.clear_hits();
    }

    /// Leaves the review of a checkout: for the list, or for good where the dialog has none.
    /// Returns whether the dialog stays open.
    fn leave_review(&mut self) -> bool {
        if !self.direct {
            self.set_step(CleanupStep::Browse);
        }
        !self.direct
    }

    /// Takes Git's report on the checkout under review; returns whether it was awaited.
    pub(super) fn inspected(
        &mut self,
        tree: &str,
        result: std::result::Result<worktree::Loss, String>,
    ) -> bool {
        let awaited = self.step == CleanupStep::Confirm
            && self.loss.is_none()
            && self.tree().is_some_and(|picked| picked.id == tree);
        if awaited {
            self.loss = Some(result);
            self.clear_hits();
        }
        awaited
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
        // The checkout's own tab closes with it. A list of checkouts ends no chat.
        let own: usize = project
            .workspaces
            .iter()
            .filter(|tab| dialog.direct && tab.tree.id == tree.id)
            .map(|tab| tab.sessions.len())
            .sum();
        anyhow::ensure!(
            self.cleanup_sessions(tree) == own,
            "This checkout has open panes. Close its open tabs before removing it."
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
            return dialog.step == CleanupStep::Confirm && dialog.leave_review();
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
                return dialog.leave_review();
            }
            // Nothing is deleted before its loss is known and shown.
            CleanupStep::Confirm
                if key.kind == KeyEventKind::Press
                    && matches!(key.code, KeyCode::Char('y' | 'Y'))
                    && matches!(dialog.loss, Some(Ok(_))) =>
            {
                false
            }
            _ => return true,
        };
        if review {
            self.review_cleanup(dialog)
        } else {
            self.confirm_cleanup(dialog)
        }
    }

    /// Opens the removal dialog on one linked checkout, as the sidebar's 🗑 does.
    pub(super) fn trash_checkout(&mut self, project: u64, tree: &str) {
        let Some(slot) = self.project_slot(project) else {
            return;
        };
        let Some(mut dialog) = Cleanup::for_tree(self.project_at(slot), tree) else {
            return;
        };
        if self.review_cleanup(&mut dialog) {
            self.modal = Some(Modal::Cleanup(dialog));
        }
    }

    /// Shows the selected checkout for confirmation and asks Git what its removal would lose.
    /// Returns whether the dialog stays open.
    fn review_cleanup(&mut self, dialog: &mut Cleanup) -> bool {
        let Some(picked) = dialog.tree() else {
            return true;
        };
        let inspection = self
            .cleanup_target(dialog, picked)
            .and_then(|(repository, tree)| {
                let job = Job::Inspect {
                    repository,
                    tree: tree.clone(),
                };
                self.jobs.try_send(job).context("command queue is busy")?;
                Ok(tree)
            });
        match inspection {
            Ok(tree) => {
                dialog.trees[dialog.selected] = tree;
                dialog.loss = None;
                dialog.set_step(CleanupStep::Confirm);
                true
            }
            Err(error) => {
                self.show_error(format!("{error:#}"));
                dialog.leave_review()
            }
        }
    }

    /// Removes the checkout that was confirmed, with the loss the dialog showed. Returns
    /// whether the dialog stays open.
    fn confirm_cleanup(&mut self, dialog: &mut Cleanup) -> bool {
        let (Some(picked), Some(Ok(loss))) = (dialog.tree(), &dialog.loss) else {
            return true;
        };
        let discard = !loss.is_none();
        let queued = match self.cleanup_target(dialog, picked) {
            Ok((_, tree)) if !tree.matches_removal(picked) => {
                dialog.trees[dialog.selected] = tree;
                Err(anyhow::anyhow!(
                    "The checkout changed. Review its current branch before removing it."
                ))
            }
            Ok((repository, tree)) => self.queue_removal(repository, tree, discard),
            Err(error) => Err(error),
        };
        match queued {
            Ok(()) => {
                dialog.set_step(CleanupStep::Removing);
                true
            }
            Err(error) => {
                self.show_error(format!("{error:#}"));
                dialog.leave_review()
            }
        }
    }

    /// Starts removing a checkout. `discard` also deletes what `worktree::loss` reports.
    pub(super) fn queue_removal(
        &mut self,
        repository: worktree::Repository,
        tree: Worktree,
        discard: bool,
    ) -> Result<()> {
        let id = tree.id.clone();
        let path = tree.path.clone();
        anyhow::ensure!(
            !self.pending_removals.contains_key(&id)
                && !self
                    .all_workspaces_mut()
                    .any(|tab| tab.tree.id == id && tab.removing),
            "This worktree is already being removed."
        );
        self.jobs
            .try_send(Job::Remove {
                repository,
                tree,
                discard,
            })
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
        if selected && dialog.direct {
            // A refusal is shown as an error. The next 🗑 inspects the checkout again.
            self.modal = None;
            return true;
        }
        if selected {
            dialog.set_step(CleanupStep::Browse);
        }
        if result.is_ok() {
            dialog.discard(tree);
        }
        true
    }
}
