//! Changed window inventories and queued desktop-switcher actions.

use bevy::ecs::{message::Message, resource::Resource};
pub use weld_core::desktop_window::{DesktopWindow, DesktopWindowAction, DesktopWindowRequest};

/// Native requests delivered together at the next policy update.
#[derive(Message)]
pub struct DesktopWindowRequests(pub Vec<DesktopWindowRequest>);

/// Complete desktop inventory with coalesced, change-only host publication.
#[derive(Resource, Default)]
pub struct DesktopWindows {
    current: Vec<DesktopWindow>,
    initialized: bool,
    pending: bool,
}

impl DesktopWindows {
    pub fn publish(&mut self, mut windows: Vec<DesktopWindow>) {
        windows.sort_by_key(|window| window.surface);
        if !self.initialized || windows != self.current {
            self.current = windows;
            self.initialized = true;
            self.pending = true;
        }
    }

    pub(crate) fn take(&mut self) -> Option<Vec<DesktopWindow>> {
        std::mem::take(&mut self.pending).then(|| self.current.clone())
    }
}
