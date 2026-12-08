//! Workspace inventory publication and external activation requests for WM policy.

use bevy::ecs::{message::Message, resource::Resource};
pub use weld_core::workspace::{DesktopWorkspace, DesktopWorkspaceId};

/// One committed local desktop-control transaction, resolved at policy pace.
#[derive(Message)]
pub struct DesktopWorkspaceActivation(pub Vec<DesktopWorkspaceId>);

/// Complete workspace inventory, published only when its contents change.
#[derive(Resource, Default)]
pub struct DesktopWorkspaces {
    current: Vec<DesktopWorkspace>,
    pending: bool,
    initialized: bool,
}

impl DesktopWorkspaces {
    pub fn publish(&mut self, mut workspaces: Vec<DesktopWorkspace>) {
        workspaces.sort_by_key(|workspace| workspace.id);
        if !self.initialized || self.current != workspaces {
            self.current = workspaces;
            self.initialized = true;
            self.pending = true;
        }
    }
    pub(crate) fn take(&mut self) -> Option<Vec<DesktopWorkspace>> {
        std::mem::take(&mut self.pending).then(|| self.current.clone())
    }
}
