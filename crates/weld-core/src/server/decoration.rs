//! Native decoration negotiation for XDG and legacy KDE clients (including GTK 3).

use std::cell::Cell;

use smithay::{
    reexports::{
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
        wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration::{
            Mode as KdeMode, OrgKdeKwinServerDecoration,
        },
        wayland_server::{WEnum, protocol::wl_surface::WlSurface},
    },
    wayland::{
        compositor::with_states,
        shell::{
            kde::decoration::{KdeDecorationHandler, KdeDecorationState},
            xdg::{ToplevelSurface, decoration::XdgDecorationHandler},
        },
    },
};
use weld_client::{ClientSurfaceRole, ToplevelState as ClientToplevelState, WindowDecoration};

use super::{PendingSurfaceEvent, PendingSurfaceEventKind, ServerState};

// KDE negotiation addresses a wl_surface and can precede creation of its XDG role.
#[derive(Default)]
struct KdeSurfaceDecoration(Cell<WindowDecoration>);

pub(super) fn initial_decoration(surface: &WlSurface) -> WindowDecoration {
    with_states(surface, |states| {
        states
            .data_map
            .get::<KdeSurfaceDecoration>()
            .map_or(WindowDecoration::ClientSide, |state| state.0.get())
    })
}

impl ServerState {
    fn set_kde_mode(&mut self, surface: &WlSurface, mode: KdeMode) {
        let decoration = if mode == KdeMode::Server {
            WindowDecoration::ServerSide
        } else {
            WindowDecoration::ClientSide
        };
        with_states(surface, |states| {
            states
                .data_map
                .get_or_insert(KdeSurfaceDecoration::default)
                .0
                .set(decoration)
        });
        self.record_decoration(surface, decoration);
    }

    fn record_decoration(&mut self, surface: &WlSurface, decoration: WindowDecoration) {
        let Some(surface_id) = self.toplevels.id_for_surface(surface) else {
            return;
        };
        let Some(toplevel) = self.toplevels.get_mut(surface_id) else {
            return;
        };
        if toplevel.decoration == decoration {
            return;
        }
        toplevel.decoration = decoration;
        self.pending_surface_events.push_back(PendingSurfaceEvent {
            surface: surface_id,
            kind: PendingSurfaceEventKind::Role(ClientSurfaceRole::Toplevel(ClientToplevelState {
                parent: toplevel.parent,
                decoration,
                hints: toplevel.hints,
            })),
        });
    }
}

impl KdeDecorationHandler for ServerState {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.kde_decoration_state
    }

    fn new_decoration(&mut self, surface: &WlSurface, decoration: &OrgKdeKwinServerDecoration) {
        self.set_kde_mode(surface, KdeMode::Server);
        decoration.mode(KdeMode::Server);
    }

    fn request_mode(
        &mut self,
        surface: &WlSurface,
        decoration: &OrgKdeKwinServerDecoration,
        mode: WEnum<KdeMode>,
    ) {
        if let WEnum::Value(mode) = mode {
            self.set_kde_mode(surface, mode);
            decoration.mode(mode);
        }
    }

    fn release(&mut self, _: &OrgKdeKwinServerDecoration, surface: &WlSurface) {
        self.set_kde_mode(surface, KdeMode::Client);
    }
}

fn stage_server_side_decoration(toplevel: &ToplevelSurface) {
    toplevel.with_pending_state(|state| {
        state.decoration_mode = Some(Mode::ServerSide);
    });
}

impl XdgDecorationHandler for ServerState {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        stage_server_side_decoration(&toplevel);
        self.record_decoration(toplevel.wl_surface(), WindowDecoration::ServerSide);
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: Mode) {
        stage_server_side_decoration(&toplevel);
        self.record_decoration(toplevel.wl_surface(), WindowDecoration::ServerSide);
        if toplevel.is_initial_configure_sent() {
            // Respond even when the client requested client-side decorations and the
            // compositor's server-side mode therefore did not change.
            toplevel.send_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        stage_server_side_decoration(&toplevel);
        self.record_decoration(toplevel.wl_surface(), WindowDecoration::ServerSide);
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }
}
