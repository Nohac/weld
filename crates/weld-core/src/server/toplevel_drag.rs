//! XDG toplevel attachments are scoped to a validated Wayland data-device grab.

use std::collections::HashMap;

use smithay::{
    backend::input::InputTime,
    input::Seat,
    reexports::{
        wayland_protocols::xdg::toplevel_drag::v1::server::{
            xdg_toplevel_drag_manager_v1::{self as manager, XdgToplevelDragManagerV1},
            xdg_toplevel_drag_v1::{self as drag, XdgToplevelDragV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource,
            protocol::wl_data_source::{self, WlDataSource},
        },
    },
    utils::SERIAL_COUNTER,
    wayland::{Dispatch2, GlobalDispatch2},
};

use super::ServerState;
use crate::{
    host::{ToplevelDrag, ToplevelDragPreview},
    surface::SurfaceId,
};

pub(super) fn init(display: &DisplayHandle) {
    display.create_global::<ServerState, XdgToplevelDragManagerV1, _>(1, Manager);
}

struct Manager;
struct DragSource(WlDataSource);

#[derive(Default)]
pub(super) struct ToplevelDrags {
    sources: HashMap<WlDataSource, Attachment>,
    active: Option<(WlDataSource, Seat<ServerState>)>,
}

#[derive(Default)]
struct Attachment {
    submitted: bool,
    surface: Option<(SurfaceId, i32, i32)>,
}

impl ToplevelDrags {
    pub(super) fn contains(&self, source: &WlDataSource) -> bool {
        self.sources.contains_key(source)
    }

    pub(super) fn allow_selection(&self, source: &WlDataSource) -> bool {
        if self.contains(source) {
            source.post_error(
                wl_data_source::Error::InvalidSource,
                "toplevel drag source used for selection",
            );
            return false;
        }
        true
    }

    pub(super) fn submit(&mut self, source: &WlDataSource) -> bool {
        if let Some(entry) = self.sources.get_mut(source)
            && std::mem::replace(&mut entry.submitted, true)
        {
            source.post_error(
                wl_data_source::Error::InvalidSource,
                "drag source already submitted",
            );
            return false;
        }
        true
    }

    pub(super) fn start(&mut self, source: WlDataSource, seat: Seat<ServerState>) {
        self.active = Some((source, seat));
    }

    pub(super) fn seat(&self) -> Option<&Seat<ServerState>> {
        self.active.as_ref().map(|(_, seat)| seat)
    }

    pub(super) fn attached(&self) -> Option<(SurfaceId, i32, i32)> {
        self.sources.get(&self.active.as_ref()?.0)?.surface
    }

    pub(super) fn detach(&mut self, surface: SurfaceId) {
        for entry in self.sources.values_mut() {
            if entry
                .surface
                .is_some_and(|(attached, _, _)| attached == surface)
            {
                entry.surface = None;
            }
        }
    }

    pub(super) fn finish(&mut self, seat: &Seat<ServerState>) {
        if self.seat() == Some(seat)
            && let Some((source, _)) = self.active.take()
            && let Some(entry) = self.sources.get_mut(&source)
        {
            entry.surface = None;
        }
    }
}

impl ServerState {
    pub(crate) fn toplevel_drag(&self) -> Option<ToplevelDrag> {
        let seat = self.toplevel_drags.seat()?;
        let input = self.input_for_native(seat)?;
        let position = input.pointer_position.get();
        Some(ToplevelDrag {
            preview: self
                .toplevel_drags
                .attached()
                .map(|(surface, x, y)| ToplevelDragPreview {
                    surface,
                    pointer: position,
                    offset: (x, y),
                }),
        })
    }

    pub(super) fn cancel_toplevel_drag(&mut self) {
        if let Some(pointer) = self.toplevel_drags.seat().and_then(Seat::get_pointer) {
            pointer.unset_grab(
                self,
                SERIAL_COUNTER.next_serial(),
                InputTime::from_millis(self.event_time()),
            );
        }
    }

    pub(super) fn drag_source_destroyed(&mut self, source: &WlDataSource) {
        if self
            .toplevel_drags
            .active
            .as_ref()
            .is_some_and(|(active, _)| active == source)
        {
            self.cancel_toplevel_drag();
        }
        self.toplevel_drags.sources.remove(source);
    }
}

impl GlobalDispatch2<XdgToplevelDragManagerV1, ServerState> for Manager {
    fn bind(
        &self,
        _: &mut ServerState,
        _: &DisplayHandle,
        _: &Client,
        resource: New<XdgToplevelDragManagerV1>,
        init: &mut DataInit<'_, ServerState>,
    ) {
        init.init(resource, Manager);
    }
}

impl Dispatch2<XdgToplevelDragManagerV1, ServerState> for Manager {
    fn request(
        &self,
        state: &mut ServerState,
        _: &Client,
        resource: &XdgToplevelDragManagerV1,
        request: manager::Request,
        _: &DisplayHandle,
        init: &mut DataInit<'_, ServerState>,
    ) {
        if let manager::Request::GetXdgToplevelDrag { id, data_source } = request {
            if state.toplevel_drags.contains(&data_source)
                || state.data_device_state.source_used(&data_source)
            {
                init.init(id, DragSource(data_source));
                resource.post_error(manager::Error::InvalidSource, "data source already used");
                return;
            }
            state
                .toplevel_drags
                .sources
                .insert(data_source.clone(), Attachment::default());
            init.init(id, DragSource(data_source));
        }
    }
}

impl Dispatch2<XdgToplevelDragV1, ServerState> for DragSource {
    fn request(
        &self,
        state: &mut ServerState,
        _: &Client,
        resource: &XdgToplevelDragV1,
        request: drag::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, ServerState>,
    ) {
        match request {
            drag::Request::Attach {
                toplevel,
                x_offset,
                y_offset,
            } => {
                let Some(id) = state
                    .xdg_shell_state
                    .get_toplevel(&toplevel)
                    .and_then(|surface| state.toplevels.id_for_surface(surface.wl_surface()))
                else {
                    return;
                };
                if let Some(entry) = state.toplevel_drags.sources.get_mut(&self.0) {
                    if entry.surface.is_some() {
                        resource.post_error(
                            drag::Error::ToplevelAttached,
                            "a toplevel is already attached",
                        );
                    } else {
                        entry.surface = Some((id, x_offset, y_offset));
                    }
                }
            }
            drag::Request::Destroy => {
                if !state.data_device_state.source_used(&self.0) && self.0.is_alive()
                    || state
                        .toplevel_drags
                        .active
                        .as_ref()
                        .is_some_and(|(source, _)| *source == self.0)
                {
                    resource.post_error(drag::Error::OngoingDrag, "drag is still active");
                }
            }
            _ => {}
        }
    }
}
