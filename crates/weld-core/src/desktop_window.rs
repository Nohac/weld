//! Owned window-switcher inventory and requests across the host/policy boundary.

use crate::{OutputId, surface::SurfaceId};

/// A mapped application admitted to the local desktop, including hidden workspaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopWindow {
    pub surface: SurfaceId,
    pub title: String,
    pub app_id: String,
    pub outputs: Vec<OutputId>,
    pub activated: bool,
    pub fullscreen: bool,
}

/// A request against one occupant incarnation; policy revalidates it before use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopWindowRequest {
    pub surface: SurfaceId,
    pub action: DesktopWindowAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopWindowAction {
    Activate,
    Close,
    Fullscreen(bool),
}
