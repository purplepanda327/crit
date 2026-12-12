use super::*;
use crate::hosting::{Account, Destination, Operation, Provider, Task, Update};

pub(super) struct Hosted {
    provider: Provider,
    request: Arc<()>,
    view: View,
    progress: Option<(&'static str, u64)>,
}

enum View {
    Loading,
    SignIn,
    Authorizing { host: String, code: Option<String> },
    Ready(Account),
    Destination(Box<Destination>),
    Opening,
    Opened(PathBuf),
    Error(String),
}

impl ProjectPicker {
    pub fn source(&self) -> Option<Provider> {
        self.hosted.as_ref().map(|remote| remote.provider)
    }

    pub fn hosted_busy(&self) -> bool {
        matches!(
            self.hosted.as_ref().map(|remote| &remote.view),
            Some(View::Loading | View::Opening | View::Authorizing { .. })
        )
    }

    pub fn destination(&self) -> Option<&Destination> {
        match &self.hosted.as_deref()?.view {
            View::Destination(destination) => Some(destination),
            _ => None,
        }
    }

    pub fn clone_parent(&self, destination: &Destination) -> Result<PathBuf> {
        let input = self.input.trim();
        if input.is_empty() {
            Ok(destination.parent.clone())
        } else {
            project_path(input, &destination.parent)
        }
    }

    pub fn clone_actions(&self, destination: &Destination) -> usize {
        if self
            .clone_parent(destination)
            .is_ok_and(|path| path == self.base)
        {
            1
        } else {
            2
        }
    }

    pub(super) fn back_from_destination(&mut self) -> bool {
        if self.destination().is_none() {
            return false;
        }
        self.input.clear();
        let provider = self.source().unwrap();
        if let Err(error) = self.start_hosted(provider, Task::List, View::Loading) {
            self.hosted.as_mut().unwrap().view = View::Error(error.to_string());
        }
        true
    }

    pub fn source_hint(&self) -> &'static str {
        match self.hosted.as_deref() {
            None => "Filter or enter a path",
            Some(Hosted {
                view: View::Destination(_),
                ..
            }) => "Type a parent folder or browse below",
            Some(Hosted {
                provider: Provider::GitLab,
                view: View::SignIn,
                ..
            }) => "gitlab.com or company hostname",
            Some(Hosted {
                view: View::SignIn, ..
            }) => "Sign in to this Crit profile",
            Some(_) => "Filter repositories",
        }
    }

    pub fn source_action(&self) -> &'static str {
        if self.pending {
            return "";
        }
        match self.hosted.as_ref().map(|remote| &remote.view) {
            Some(View::SignIn) => "Enter sign in",
            Some(View::Destination(destination))
                if self.selected < self.clone_actions(destination) =>
            {
                "Enter clone"
            }
            Some(View::Destination(_)) => "Enter browse",
            Some(View::Error(_)) => "Enter retry",
            Some(View::Ready(_) | View::Opened(_)) | None => "Enter open",
            _ => "",
        }
    }

    pub fn source_status(&self) -> Option<Vec<String>> {
        let remote = self.hosted.as_ref()?;
        let label = remote.provider.label();
        Some(match &remote.view {
            View::Loading | View::Opening if let Some((step, seconds)) = remote.progress => {
                if seconds == 0 {
                    vec![format!("{step}…")]
                } else {
                    vec![format!("{step}…  {seconds}s")]
                }
            }
            View::Loading => vec![format!("Loading {label}…")],
            View::SignIn => vec![
                format!("Enter to sign in to {label}"),
                if remote.provider == Provider::GitHub {
                    "Handoff pushes your tracked personal branches."
                } else {
                    "Handoff pushes tracked branches on this host."
                }
                .into(),
            ],
            View::Authorizing { host, code } => match code {
                Some(code) => vec![
                    format!("Enter code  {code}"),
                    match remote.provider {
                        Provider::GitHub => "github.com/login/device".to_owned(),
                        Provider::GitLab => format!("{host}/oauth/device"),
                    },
                ],
                None => vec![format!("Signing in to {host}…")],
            },
            View::Opening => vec!["Looking for a local checkout…".into()],
            View::Opened(_) if self.pending => vec!["Opening project…".into()],
            View::Opened(_) => vec!["Repository ready".into()],
            View::Error(error) => vec![error.clone()],
            View::Ready(_) if self.projects.is_empty() => {
                vec!["No repositories for this account".into()]
            }
            View::Ready(_) if self.row_count() == 0 => vec!["No matching repositories".into()],
            View::Ready(_) | View::Destination(_) => return None,
        })
    }

    pub fn account_name(&self) -> Option<&str> {
        match &self.hosted.as_deref()?.view {
            View::Ready(account) => Some(&account.user),
            View::Destination(destination) => Some(&destination.account.user),
            _ => None,
        }
    }

    pub(super) fn change_source(&mut self, backwards: bool) -> Result<()> {
        let provider = match (self.source(), backwards) {
            (None, false) | (Some(Provider::GitLab), true) => Some(Provider::GitHub),
            (None, true) | (Some(Provider::GitHub), false) => Some(Provider::GitLab),
            _ => None,
        };
        self.pending_paste = None;
        self.input.clear();
        self.pointer.invalidate();
        if let Some(provider) = provider {
            self.start_hosted(provider, Task::List, View::Loading)?;
        } else {
            self.jobs
                .try_send(Job::Projects {
                    request: self.request,
                    base: self.base.clone(),
                })
                .context("command queue is busy")?;
            self.hosted = None;
            self.set_list(Vec::new());
            self.searching = true;
        }
        Ok(())
    }

    fn start_hosted(&mut self, provider: Provider, task: Task, view: View) -> Result<()> {
        let request = Arc::new(());
        self.jobs
            .try_send(Job::Hosting(provider, task, Arc::downgrade(&request)))
            .context("command queue is busy")?;
        self.set_list(Vec::new());
        self.searching = matches!(view, View::Loading);
        self.hosted = Some(Box::new(Hosted {
            request,
            provider,
            view,
            progress: None,
        }));
        Ok(())
    }

    pub(super) fn remote_enter(&mut self) -> Result<Option<ProjectSelection>> {
        let remote = self.hosted.as_ref().unwrap();
        let provider = remote.provider;
        match &remote.view {
            View::Opened(path) => return Ok(Some(ProjectSelection::Folder(path.clone()))),
            View::SignIn => {
                let host = provider.server(if provider == Provider::GitLab {
                    &self.input
                } else {
                    ""
                })?;
                self.input.clear();
                self.start_hosted(
                    provider,
                    Task::Login(host.clone()),
                    View::Authorizing { host, code: None },
                )?;
            }
            View::Loading => self.submit_after_search = !self.input.trim().is_empty(),
            View::Ready(account) => {
                if let Some(index) = self.matches.get(self.selected) {
                    let repository = self.projects[*index]
                        .to_str()
                        .context("Invalid repository")?
                        .to_owned();
                    let task = Task::Open {
                        operation: Operation::Locate,
                        root: self.base.clone(),
                        account: account.clone(),
                        repository,
                    };
                    self.start_hosted(provider, task, View::Opening)?;
                }
            }
            View::Destination(destination) => {
                let actions = self.clone_actions(destination);
                let (operation, root) = if self.selected < actions {
                    (
                        Operation::Clone {
                            make_default: self.selected == 1,
                        },
                        self.clone_parent(destination)?,
                    )
                } else {
                    let Some(path) = destination.folders.get(self.selected - actions) else {
                        return Ok(None);
                    };
                    (Operation::Browse, path.clone())
                };
                let task = Task::Open {
                    operation,
                    root,
                    account: destination.account.clone(),
                    repository: destination.repository.clone(),
                };
                self.input.clear();
                self.start_hosted(provider, task, View::Opening)?;
            }
            View::Error(_) => self.start_hosted(provider, Task::List, View::Loading)?,
            View::Authorizing { .. } | View::Opening => (),
        }
        Ok(None)
    }

    pub(super) fn hosted_update(&mut self, request: std::sync::Weak<()>, update: Update) -> bool {
        let Some(remote) = &mut self.hosted else {
            return false;
        };
        if !request.ptr_eq(&Arc::downgrade(&remote.request)) {
            return false;
        }
        if !matches!(update, Update::Progress(..)) {
            self.pointer.invalidate();
            self.searching = false;
        }
        match update {
            Update::Progress(step, seconds) => {
                if matches!(remote.view, View::Authorizing { .. }) {
                    // Stop showing the device code as soon as browser login finishes.
                    remote.view = View::Loading;
                    self.searching = true;
                }
                remote.progress = Some((step, seconds));
            }
            Update::SignIn => {
                self.input.clear();
                self.submit_after_search = false;
                remote.view = View::SignIn;
            }
            Update::Code(value) => {
                if let View::Authorizing { code, .. } = &mut remote.view {
                    *code = Some(value);
                }
            }
            Update::Repositories { account, names } => {
                remote.view = View::Ready(account);
                return self.set_list(names);
            }
            Update::Destination(destination) => {
                self.input.clear();
                self.selected = 0;
                self.submit_after_search = false;
                self.viewport.set((0, 1));
                remote.view = View::Destination(destination);
            }
            Update::Opened(path) => {
                remote.view = View::Opened(path);
                return true;
            }
            Update::Error(error) => {
                self.submit_after_search = false;
                remote.view = View::Error(error);
            }
        }
        false
    }
}
