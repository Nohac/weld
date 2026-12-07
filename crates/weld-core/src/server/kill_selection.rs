//! One-shot local pointer selection for disconnecting a window's display client.

use anyhow::{Context, Result};
use smithay::reexports::{
    wayland_server::{Resource, backend::DisconnectReason},
    x11rb::protocol::xproto::ConnectionExt,
};
use tracing::warn;
use weld_client::InputPosition;

use super::{ServerState, window::WindowSurface};
use crate::surface::SurfaceId;

#[derive(Default)]
pub(super) enum KillSelection {
    #[default]
    Idle,
    Armed,
    Clicked(InputPosition),
}

impl ServerState {
    pub(crate) fn begin_kill_selection(&mut self) -> Result<()> {
        self.check_desktop_pointer_available()?;
        self.kill_selection = KillSelection::Armed;
        self.record_presentation_event(super::PresentationDemandEvent::ProtocolStateChanged);
        Ok(())
    }

    pub(super) fn kill_selection_active(&self) -> bool {
        !matches!(self.kill_selection, KillSelection::Idle)
    }

    pub(crate) fn kill_selection_pending(&self) -> bool {
        matches!(self.kill_selection, KillSelection::Clicked(_))
    }

    pub(super) fn cancel_kill_selection(&mut self) {
        if self.kill_selection_active() {
            self.kill_selection = KillSelection::Idle;
            self.record_presentation_event(super::PresentationDemandEvent::ProtocolStateChanged);
        }
    }

    pub(crate) fn publish_window_pick(&mut self, pick: Option<(InputPosition, SurfaceId)>) {
        let previous = std::mem::replace(&mut self.picked_window, pick);
        let KillSelection::Clicked(clicked) = self.kill_selection else {
            return;
        };
        self.cancel_kill_selection();
        // Picking is frame-paced. Only accept the hit at the consumed click location.
        if !self.session_locked()
            && let Some((position, surface)) = pick
            && position == clicked
            // A window disappearing between the click and this frame must not redirect the kill.
            && !previous.is_some_and(|(old_position, old_surface)| old_position == clicked && old_surface != surface)
            && let Err(error) = self.disconnect_window_client(surface)
        {
            warn!(%error, ?surface, "could not disconnect picked client");
        }
    }

    fn disconnect_window_client(&mut self, surface: SurfaceId) -> Result<()> {
        let Some(window) = self.toplevels.get(surface) else {
            return Ok(());
        };
        if !window.tree.client_mapped(window.surface.wl_surface()) {
            return Ok(());
        }
        match &window.surface {
            WindowSurface::Xdg(toplevel) => {
                if let Some(client) = toplevel.wl_surface().client() {
                    let mut display = self
                        .display
                        .take()
                        .context("Wayland display is dispatching")?;
                    self.display_handle
                        .backend_handle()
                        .kill_client(client.id(), DisconnectReason::ConnectionClosed);
                    // The Rust backend retires killed resources during dispatch. A frozen
                    // client may never make its socket readable again.
                    let cleanup = display.backend().dispatch_single_client(self, client.id());
                    self.display = Some(display);
                    if let Err(error) = cleanup
                        && error.kind() != std::io::ErrorKind::BrokenPipe
                    {
                        return Err(error.into());
                    }
                }
            }
            WindowSurface::X11 { window, .. } if window.alive() => {
                let display = self
                    .xwayland
                    .display
                    .context("XWayland display unavailable")?;
                let (connection, _) =
                    smithay::reexports::x11rb::connect(Some(&format!(":{display}")))?;
                connection.kill_client(window.window_id())?.check()?;
            }
            WindowSurface::X11 { .. } => {}
        }
        Ok(())
    }
}
