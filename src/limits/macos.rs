use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const DEFAULT_PERCENT: u8 = 50;

#[derive(Clone)]
pub struct Limiter {
    limited: Arc<AtomicBool>,
    percent: u8,
}

impl Limiter {
    pub fn new(_directory: &Path, percent: u8, limited: bool) -> Self {
        Self {
            limited: Arc::new(AtomicBool::new(limited)),
            percent,
        }
    }

    #[cfg(test)]
    pub fn off() -> Self {
        Self::new(Path::new(""), DEFAULT_PERCENT, false)
    }

    pub fn limited(&self) -> bool {
        self.limited.load(Ordering::Acquire)
    }

    pub fn set_limited(&self, limited: bool) {
        self.limited.store(limited, Ordering::Release);
    }

    pub fn percent(&self) -> u8 {
        self.percent
    }

    pub fn hint(&self) -> &str {
        if self.limited() { "LOW" } else { "OFF" }
    }

    pub fn startup_warning(&self) -> Option<String> {
        self.limited().then(|| format!(
            "Agent CPU limit: CPU and memory quotas are unavailable on macOS. New agent panes run at a lower priority instead of at {}% of the CPU.",
            self.percent
        ))
    }

    pub fn retune(&self) -> Result<(), String> {
        Err("macOS cannot retune running agent panes; the new priority applies only to newly opened agent panes.".into())
    }
}
