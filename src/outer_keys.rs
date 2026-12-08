use crate::kitty;
use anyhow::Result;
use std::io;

#[derive(Clone, Default)]
pub(crate) enum OuterKeys {
    #[default]
    None,
    Kitty,
    #[cfg(target_os = "macos")]
    Ghostty(std::sync::Arc<crate::ghostty::Surface>),
}

impl OuterKeys {
    pub fn detect() -> Self {
        #[cfg(target_os = "macos")]
        if let Some(surface) = crate::ghostty::Surface::current() {
            return Self::Ghostty(surface.into());
        }
        if kitty::is_outer_terminal() {
            Self::Kitty
        } else {
            Self::None
        }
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
            #[cfg(target_os = "macos")]
            Self::Ghostty(surface) => surface.route(!native, _events),
        }
    }

    pub fn leave(&self) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Kitty => Ok(kitty::leave(&mut io::stdout())?),
            #[cfg(target_os = "macos")]
            Self::Ghostty(surface) => {
                surface.leave();
                Ok(())
            }
        }
    }
}
