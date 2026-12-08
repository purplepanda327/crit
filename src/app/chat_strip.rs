use super::*;
use crate::link::{DeviceId, JobId, JobState};
use unicode_width::UnicodeWidthStr;

/// Jobs not already represented by the open-pane tabs. Cached alongside `tab_views`.
#[derive(Default)]
pub(crate) struct ChatStrip {
    pub chips: Vec<ChatChip>,
    /// Frame-owned hit regions: `None` is the overflow button.
    pub hits: Vec<(Rect, Option<usize>)>,
}

pub(crate) struct ChatChip {
    device: Option<DeviceId>,
    id: JobId,
    work: bool,
    pub title: String,
    pub title_width: usize,
    pub state: JobState,
}

impl ChatChip {
    fn new(
        device: Option<DeviceId>,
        id: JobId,
        owner: &str,
        work: bool,
        name: Option<&str>,
        state: JobState,
    ) -> Self {
        let class = if work { " [Work]" } else { "" };
        let title = format!(
            "{owner}{class}: {}",
            name.filter(|s| !s.is_empty()).unwrap_or("Chat")
        );
        Self {
            device,
            id,
            work,
            title_width: title.width(),
            title,
            state,
        }
    }
}

impl App {
    pub(crate) fn link_is_work(&self) -> bool {
        self.link
            .as_ref()
            .and_then(|link| link.publisher.as_ref())
            .is_some_and(link::Runtime::work)
    }

    fn viewers(&self) -> impl Iterator<Item = (&crate::terminal::RemoteHost, u64)> {
        project_slots(&self.project, &self.saved_projects)
            .flat_map(|(_, p)| &p.workspaces)
            .flat_map(|w| &w.sessions)
            .filter_map(|s| Some((s.remote_host.as_ref().filter(|_| live_link_pane(s))?, s.id)))
    }

    pub(super) fn viewer_session(&self, device: &DeviceId, job: &JobId) -> Option<u64> {
        self.viewers()
            .find(|(host, _)| &host.device == device && &host.job == job)
            .map(|(_, id)| id)
    }

    pub(crate) fn rebuild_chat_strip(&mut self) {
        let mut chips = std::mem::take(&mut self.chat_strip.chips);
        chips.clear();
        for job in self.local_link_jobs() {
            if job.state != JobState::Stopped && self.local_job_session(&job.id).is_none() {
                chips.push(ChatChip::new(
                    None,
                    job.id.clone(),
                    link::local_host_name(),
                    job.work,
                    job.description.as_deref(),
                    job.state,
                ));
            }
        }
        let open: HashSet<_> = self
            .viewers()
            .map(|(host, _)| (&host.device, host.job.as_str()))
            .collect();
        for job in &self.remote_jobs {
            if job.reachable
                && job.state != JobState::Stopped
                && !open.contains(&(&job.device, job.id.as_str()))
                && let Ok(id) = job.id.parse()
            {
                chips.push(ChatChip::new(
                    Some(job.device.clone()),
                    id,
                    &job.owner,
                    job.work,
                    job.description.as_deref(),
                    job.state,
                ));
            }
        }
        self.chat_strip.chips = chips;
    }

    pub(super) fn open_chat_chip(&mut self, which: Option<usize>) -> Result<()> {
        let chip = which.and_then(|idx| self.chat_strip.chips.get(idx));
        if let Some(c) = chip
            && !c.work
            && !self.link_is_work()
            && let Some(device) = c.device.clone()
        {
            let id = c.id.clone();
            return self.view_job(&device, id.as_str());
        }
        self.modal = Some(Modal::Overview(crate::overview::Overview::open_all(
            self,
            chip.map(|c| (c.device.as_ref(), &c.id)),
        )));
        Ok(())
    }
}
