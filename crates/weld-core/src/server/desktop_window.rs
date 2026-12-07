//! WLR foreign-toplevel management over policy-owned desktop inventory.

use super::ServerState;
use crate::{
    desktop_window::{DesktopWindow, DesktopWindowAction, DesktopWindowRequest},
    surface::SurfaceId,
};
use smithay::{
    input::Seat,
    reexports::{
        wayland_protocols_wlr::foreign_toplevel::v1::server::{
            zwlr_foreign_toplevel_handle_v1::{self as handle, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self as manager, ZwlrForeignToplevelManagerV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource,
            backend::{ClientId, GlobalId},
            protocol::wl_output::WlOutput,
        },
    },
    wayland::{Dispatch2, GlobalDispatch2},
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_PENDING_REQUESTS: usize = 256;

#[derive(Default)]
pub(super) struct DesktopWindowProtocol {
    global: Option<GlobalId>,
    snapshot: BTreeMap<SurfaceId, DesktopWindow>,
    bindings: Vec<Binding>,
    pending: Vec<DesktopWindowRequest>,
}

struct Binding {
    manager: ZwlrForeignToplevelManagerV1,
    stopped: bool,
    windows: BTreeMap<SurfaceId, PublishedWindow>,
    ignored: BTreeSet<SurfaceId>,
}

struct PublishedWindow {
    handle: ZwlrForeignToplevelHandleV1,
    snapshot: DesktopWindow,
    outputs: Vec<WlOutput>,
}

struct ManagerData;
struct HandleData {
    manager: ZwlrForeignToplevelManagerV1,
    surface: SurfaceId,
}

impl ServerState {
    pub(crate) fn publish_desktop_windows(&mut self, windows: Vec<DesktopWindow>) {
        self.desktop_windows.snapshot = windows.into_iter().map(|w| (w.surface, w)).collect();
        self.desktop_windows
            .pending
            .retain(|request| self.desktop_windows.snapshot.contains_key(&request.surface));
        if self.desktop_windows.global.is_none() {
            self.desktop_windows.global = Some(
                self.display_handle
                    .create_global::<Self, ZwlrForeignToplevelManagerV1, _>(2, ManagerData),
            );
        }
        self.refresh_desktop_windows();
    }

    pub(super) fn refresh_desktop_windows(&mut self) {
        let mut bindings = std::mem::take(&mut self.desktop_windows.bindings);
        bindings.retain(|binding| {
            binding.manager.is_alive() || binding.windows.values().any(|w| w.handle.is_alive())
        });
        for binding in &mut bindings {
            binding.publish(self);
        }
        self.desktop_windows.bindings = bindings;
    }

    pub(crate) fn take_desktop_window_requests(&mut self) -> Vec<DesktopWindowRequest> {
        let mut pending = std::mem::take(&mut self.desktop_windows.pending);
        if self.session_locked() {
            pending.clear();
        } else {
            pending.retain(|r| self.desktop_windows.snapshot.contains_key(&r.surface));
        }
        pending
    }
}

impl Binding {
    fn publish(&mut self, state: &ServerState) {
        self.ignored
            .retain(|id| state.desktop_windows.snapshot.contains_key(id));
        self.windows.retain(|id, window| {
            if state.desktop_windows.snapshot.contains_key(id) {
                true
            } else {
                window.handle.closed();
                false
            }
        });
        for (id, next) in &state.desktop_windows.snapshot {
            if self.ignored.contains(id) {
                continue;
            }
            let fresh = !self.windows.contains_key(id);
            if fresh {
                if self.stopped {
                    continue;
                }
                let Some(client) = self.manager.client() else {
                    continue;
                };
                let Ok(handle) = client
                    .create_resource::<ZwlrForeignToplevelHandleV1, _, ServerState>(
                        &state.display_handle,
                        self.manager.version(),
                        HandleData {
                            manager: self.manager.clone(),
                            surface: *id,
                        },
                    )
                else {
                    continue;
                };
                self.manager.toplevel(&handle);
                self.windows.insert(
                    *id,
                    PublishedWindow {
                        handle,
                        snapshot: next.clone(),
                        outputs: Vec::new(),
                    },
                );
            }
            let Some(window) = self.windows.get_mut(id) else {
                continue;
            };
            let Some(client) = window.handle.client() else {
                continue;
            };
            let outputs: Vec<_> = next
                .outputs
                .iter()
                .filter_map(|id| state.outputs.get(id))
                .flat_map(|output| output.native.client_outputs(&client))
                .collect();
            let old = &window.snapshot;
            let mut changed = fresh;
            if fresh || old.title != next.title {
                window.handle.title(next.title.clone());
                changed = true;
            }
            if fresh || old.app_id != next.app_id {
                window.handle.app_id(next.app_id.clone());
                changed = true;
            }
            if fresh || old.activated != next.activated || old.fullscreen != next.fullscreen {
                let mut values = Vec::new();
                if next.activated {
                    values.extend_from_slice(&(handle::State::Activated as u32).to_ne_bytes());
                }
                if next.fullscreen && window.handle.version() >= 2 {
                    values.extend_from_slice(&(handle::State::Fullscreen as u32).to_ne_bytes());
                }
                window.handle.state(values);
                changed = true;
            }
            for output in &window.outputs {
                if output.is_alive() && !outputs.contains(output) {
                    window.handle.output_leave(output);
                    changed = true;
                }
            }
            for output in &outputs {
                if !window.outputs.contains(output) {
                    window.handle.output_enter(output);
                    changed = true;
                }
            }
            window.outputs = outputs;
            window.snapshot = next.clone();
            if changed {
                window.handle.done();
            }
        }
    }
}

impl GlobalDispatch2<ZwlrForeignToplevelManagerV1, ServerState> for ManagerData {
    fn bind(
        &self,
        state: &mut ServerState,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        init: &mut DataInit<'_, ServerState>,
    ) {
        let mut binding = Binding {
            manager: init.init(resource, ManagerData),
            stopped: false,
            windows: BTreeMap::new(),
            ignored: BTreeSet::new(),
        };
        binding.publish(state);
        state.desktop_windows.bindings.push(binding);
    }
}

impl Dispatch2<ZwlrForeignToplevelManagerV1, ServerState> for ManagerData {
    fn request(
        &self,
        state: &mut ServerState,
        _: &Client,
        resource: &ZwlrForeignToplevelManagerV1,
        request: manager::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, ServerState>,
    ) {
        if matches!(request, manager::Request::Stop) {
            if let Some(binding) = state
                .desktop_windows
                .bindings
                .iter_mut()
                .find(|b| b.manager == *resource)
            {
                // Stop only retires the manager; existing handles retain their lifetimes.
                binding.stopped = true;
            }
            resource.finished();
        }
    }
}

impl Dispatch2<ZwlrForeignToplevelHandleV1, ServerState> for HandleData {
    fn request(
        &self,
        state: &mut ServerState,
        _: &Client,
        resource: &ZwlrForeignToplevelHandleV1,
        request: handle::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, ServerState>,
    ) {
        if !state.desktop_windows.bindings.iter().any(|b| {
            b.manager == self.manager
                && b.windows
                    .get(&self.surface)
                    .is_some_and(|w| w.handle == *resource)
        }) {
            return;
        }
        let action = match request {
            handle::Request::Activate { seat } => {
                // Applications bind private input contexts; authorize the named
                // desktop seat from which their wl_seat resource originated.
                if Seat::<ServerState>::global_from_resource(&seat).as_ref()
                    != Some(&state.local_input.native)
                {
                    return;
                }
                DesktopWindowAction::Activate
            }
            handle::Request::Close => DesktopWindowAction::Close,
            handle::Request::SetFullscreen { .. } => DesktopWindowAction::Fullscreen(true),
            handle::Request::UnsetFullscreen => DesktopWindowAction::Fullscreen(false),
            handle::Request::SetRectangle { width, height, .. } if width < 0 || height < 0 => {
                resource.post_error(handle::Error::InvalidRectangle, "negative rectangle extent");
                return;
            }
            // Minimize/maximize and animation rectangles are optional policy hints.
            _ => return,
        };
        if !state.session_locked() && state.desktop_windows.pending.len() < MAX_PENDING_REQUESTS {
            state.desktop_windows.pending.push(DesktopWindowRequest {
                surface: self.surface,
                action,
            });
            state.record_presentation_event(super::PresentationDemandEvent::ProtocolStateChanged);
        }
    }

    fn destroyed(
        &self,
        state: &mut ServerState,
        _: ClientId,
        resource: &ZwlrForeignToplevelHandleV1,
    ) {
        if let Some(binding) = state
            .desktop_windows
            .bindings
            .iter_mut()
            .find(|b| b.manager == self.manager)
            && binding
                .windows
                .get(&self.surface)
                .is_some_and(|w| w.handle == *resource)
        {
            binding.windows.remove(&self.surface);
            binding.ignored.insert(self.surface);
        }
    }
}
