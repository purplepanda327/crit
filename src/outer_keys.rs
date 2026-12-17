use crate::kitty;
use anyhow::Result;
use std::io;

#[derive(Clone, Default)]
pub(crate) enum OuterKeys {
    #[default]
    None,
    Kitty,
    /// Crit runs in its own tmux. The launcher in each window sets up that terminal, and only a
    /// change of mode has to reach it from here.
    Hosted,
    #[cfg(target_os = "macos")]
    Ghostty(std::sync::Arc<crate::ghostty::Surface>),
}

impl OuterKeys {
    /// Finding the Ghostty surface can ask for Automation access, which `attach`, always behind
    /// tmux, has no use for.
    pub fn detect(attach: bool) -> Self {
        #[cfg(not(target_os = "macos"))]
        let _ = attach;
        #[cfg(target_os = "macos")]
        if !attach && let Some(surface) = crate::ghostty::Surface::current() {
            return Self::Ghostty(surface.into());
        }
        if kitty::is_outer_terminal() {
            Self::Kitty
        } else {
            Self::None
        }
    }

    /// Whether this terminal's keys all arrive with tmux in between. Ghostty routes its
    /// shortcuts for one process on one surface, so Crit runs there directly.
    pub fn works_through_tmux(&self) -> bool {
        match self {
            Self::None => true,
            Self::Kitty => kitty::maps_keys_for_tmux(),
            Self::Hosted => false,
            #[cfg(target_os = "macos")]
            Self::Ghostty(_) => false,
        }
    }

    /// The launcher's part of `set_native`: this window starts in the saved mode.
    pub fn mark_native(&self, native: bool) -> Result<()> {
        if let Self::Kitty = self {
            kitty::set_native(&mut io::stdout(), native)?;
        }
        Ok(())
    }

    pub fn enter(&self) -> Result<()> {
        // Ghostty activates after we know the saved F12 mode.
        if let Self::Kitty = self {
            kitty::enter(&mut io::stdout())?;
        }
        Ok(())
    }

    pub fn set_native(
        &self,
        native: bool,
        _events: &std::sync::mpsc::SyncSender<crate::event::Event>,
    ) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Kitty => Ok(kitty::set_native(&mut io::stdout(), native)?),
            Self::Hosted => Ok(kitty::set_native_through_tmux(&mut io::stdout(), native)?),
            #[cfg(target_os = "macos")]
            Self::Ghostty(surface) => surface.route(!native, _events),
        }
    }

    pub fn leave(&self) -> Result<()> {
        match self {
            Self::None | Self::Hosted => Ok(()),
            Self::Kitty => Ok(kitty::leave(&mut io::stdout())?),
            #[cfg(target_os = "macos")]
            Self::Ghostty(surface) => {
                surface.leave();
                Ok(())
            }
        }
    }
}
