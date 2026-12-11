use super::*;
use crate::compose::services;

impl App {
    pub(super) fn spawn_compose(&mut self, workspace: usize, action: &str) -> Result<()> {
        // Validate the folder before opening a pane. Docker runs only in the pane helper,
        // which checks the containers at execution time using this checkout as its cwd.
        services::args(&self.project.workspaces[workspace].tree.path)?;
        let args = vec!["__compose-project".to_owned(), action.to_owned()];
        self.spawn(
            workspace,
            "compose",
            Some((crate::platform::executable_argument()?, args)),
        )
    }
}
