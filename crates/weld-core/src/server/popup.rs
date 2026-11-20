//! XDG popup registration, committed geometry, surface trees, and explicit grabs.

use smithay::{
    backend::input::InputTime,
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
        find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output,
    },
    input::{Seat, pointer::Focus},
    reexports::wayland_server::{
        Resource,
        backend::ObjectId,
        protocol::{wl_seat, wl_surface::WlSurface},
    },
    utils::{Point, Rectangle, SERIAL_COUNTER, Serial},
    wayland::shell::xdg::{PopupSurface, PositionerState},
};
use tracing::{debug, info, warn};
use weld_client::ClientSurfaceRole;

use crate::surface::{LogicalPoint, PopupDescriptor, SurfaceId};

use super::{
    PendingSurfaceEvent, PendingSurfaceEventKind, ServerState,
    surface_tree::SurfaceTreeState,
    toplevel::{IndexedStore, allocate_surface_id, client_id_for_surface},
};

pub(super) struct PopupState {
    pub(super) surface: PopupSurface,
    pub(super) tree: SurfaceTreeState,
    // Popups deliberately inherit their root toplevel's assignment in this
    // first multi-output slice, even when popup geometry crosses an output.
    pub(super) owner: Option<SurfaceId>,
    published: Option<PopupDescriptor>,
}

#[derive(Default)]
pub(super) struct PopupStore(IndexedStore<ObjectId, PopupState>);

fn popup_grab_matches(
    serial: Serial,
    previous: Option<Serial>,
    has_grab: impl Fn(Serial) -> bool,
) -> bool {
    has_grab(serial) || previous.is_some_and(has_grab)
}

impl PopupStore {
    fn insert(&mut self, id: SurfaceId, state: PopupState) -> bool {
        let object_id = state.surface.wl_surface().id();
        self.0.insert(id, object_id, state)
    }

    pub(super) fn get(&self, id: SurfaceId) -> Option<&PopupState> {
        self.0.get(id)
    }

    pub(super) fn get_mut(&mut self, id: SurfaceId) -> Option<&mut PopupState> {
        self.0.get_mut(id)
    }

    pub(super) fn id_for_surface(&self, surface: &WlSurface) -> Option<SurfaceId> {
        self.0.id_for_key(&surface.id())
    }

    fn remove_surface(&mut self, surface: &WlSurface) -> Option<(SurfaceId, PopupState)> {
        self.0.remove_by_key(&surface.id())
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &PopupState> {
        self.0.values()
    }
}

impl ServerState {
    pub(super) fn register_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        let Some(client) = client_id_for_surface(surface.wl_surface()) else {
            warn!("refused an xdg-popup without a registered client identity");
            surface.send_popup_done();
            return;
        };
        let Some(id) = allocate_surface_id(&mut self.next_surface_id, client) else {
            warn!("refused an xdg-popup because SurfaceId space is exhausted");
            surface.send_popup_done();
            return;
        };
        let kind = PopupKind::Xdg(surface.clone());
        let owner = find_popup_root_surface(&kind).ok().and_then(|root| {
            self.toplevels
                .id_for_surface(&root)
                .or_else(|| self.layers.id_for_surface(&root))
        });
        if let Err(error) = self.popup_manager.track_popup(kind) {
            warn!(%error, "refused an xdg-popup that could not be tracked");
            surface.send_popup_done();
            return;
        }

        let rejection_surface = surface.clone();
        if !self.popups.insert(
            id,
            PopupState {
                surface,
                tree: SurfaceTreeState::default(),
                owner,
                published: None,
            },
        ) {
            warn!(?id, "refused a duplicate xdg-popup registration");
            rejection_surface.send_popup_done();
            return;
        }
        self.apply_popup_output_assignment(id);
        info!(surface_id = id.local(), "created a nested xdg-popup");
    }

    /// Handle a commit whose subsurface root has the xdg-popup role.
    pub(super) fn commit_popup(&mut self, root: &WlSurface) -> bool {
        let Some(surface_id) = self.popups.id_for_surface(root) else {
            return false;
        };
        self.popup_manager.commit(root);

        let Some(popup) = self.popups.get(surface_id) else {
            return true;
        };
        if !popup.surface.is_initial_configure_sent() {
            let surface = popup.surface.clone();
            self.constrain_popup(&surface);
            if let Err(error) = surface.send_configure() {
                warn!(%error, ?surface_id, "failed to send an initial xdg-popup configure");
                surface.send_popup_done();
            }
            return true;
        }

        let snapshot = {
            let (popups, releases) = (&mut self.popups, &mut self.dmabuf_releases);
            let Some(popup) = popups.get_mut(surface_id) else {
                return true;
            };
            popup.tree.update(
                surface_id,
                root,
                releases,
                super::window::xdg_geometry(root),
            )
        };
        if snapshot.root.is_none() {
            self.clear_input_focus_for_surface(root, self.event_time());
        }

        // PopupManager traverses its own cached popup state. Keep this outside
        // SurfaceTreeState::update so neither traversal can recursively lock a
        // surface's MultiCache entry.
        self.publish_popup_layout(root);
        self.presentation_requested = true;
        self.publish_surface_snapshot(surface_id, snapshot);
        true
    }

    pub(super) fn remove_popup_surface(&mut self, root: &WlSurface, removed: &WlSurface) -> bool {
        let Some(surface_id) = self.popups.id_for_surface(root) else {
            return false;
        };
        self.clear_input_focus_for_surface(removed, self.event_time());
        let Some(popup) = self.popups.get_mut(surface_id) else {
            return true;
        };
        let snapshot = popup.tree.remove_surface(root, removed);
        self.presentation_requested = true;
        self.publish_surface_snapshot(surface_id, snapshot);
        true
    }

    pub(super) fn destroy_popup(&mut self, surface: PopupSurface) {
        let wl_surface = surface.wl_surface();
        let Some((id, _state)) = self.popups.remove_surface(wl_surface) else {
            return;
        };
        self.forget_presentation(id);
        self.retire_input_target(id, self.event_time());
        self.clear_input_focus_for_surface(wl_surface, self.event_time());
        self.leave_all_outputs(wl_surface);
        self.presentation_requested = true;
        self.pending_surface_events.push_back(PendingSurfaceEvent {
            surface: id,
            kind: PendingSurfaceEventKind::Destroyed,
        });
    }

    pub(super) fn reposition_popup(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.constrain_popup(&surface);
        surface.send_repositioned(token);
    }

    /// Apply the client's flip/slide/resize policy in its parent's coordinates.
    fn constrain_popup(&self, popup: &PopupSurface) {
        let kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let parent_offset = get_popup_toplevel_coords(&kind);
        if let Some(toplevel) = self
            .toplevels
            .id_for_surface(&root)
            .and_then(|id| self.toplevels.get(id))
        {
            let Some(origin) = toplevel.geometry_origin else {
                return;
            };
            let parent = Point::from(origin) + parent_offset;
            popup.with_pending_state(|state| {
                let anchor = parent + state.positioner.get_anchor_point();
                let output = toplevel
                    .outputs
                    .memberships
                    .iter()
                    .filter_map(|id| self.outputs.get(id))
                    .find(|output| output.logical_bounds().contains(anchor))
                    .or_else(|| self.outputs.get(&toplevel.outputs.preferred));
                if let Some(output) = output {
                    let mut target = output.logical_bounds();
                    target.loc -= parent;
                    state.geometry = state.positioner.get_unconstrained_geometry(target);
                }
            });
        } else if let Some(layer) = self
            .layers
            .id_for_surface(&root)
            .and_then(|id| self.layers.0.get(id))
            && let Some(output) = self.outputs.get(&layer.outputs.preferred)
            && let Some(geometry) =
                layer_map_for_output(&output.native).layer_geometry(&layer.surface)
        {
            let mut target = Rectangle::from_size(output.logical_bounds().size);
            target.loc -= geometry.loc + parent_offset;
            popup.with_pending_state(|state| {
                state.geometry = state.positioner.get_unconstrained_geometry(target);
            });
        }
    }

    pub(super) fn begin_popup_grab(
        &mut self,
        surface: PopupSurface,
        seat_resource: wl_seat::WlSeat,
        serial: Serial,
    ) {
        let Some(seat) = Seat::<Self>::from_resource(&seat_resource) else {
            warn!("ignored an xdg-popup grab from an unknown seat");
            return;
        };
        let Some(input_seat) = self.input_for_native(&seat) else {
            return;
        };
        if self.session_locked() && input_seat.controller.get().is_none() {
            return;
        }

        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            debug!("ignored an xdg-popup grab without a live toplevel root");
            return;
        };
        if self.toplevels.id_for_surface(&root).is_none()
            && self.layers.id_for_surface(&root).is_none()
        {
            debug!("ignored an xdg-popup grab whose root is not a Weld toplevel");
            return;
        }

        // PopupManager contains an internal root equality assertion. Supplying
        // the exact root returned by find_popup_root_surface keeps that
        // invariant protocol-derived instead of relying on Weld's index.
        let Ok(mut grab) = self
            .popup_manager
            .grab_popup(root.into(), kind, &seat, serial)
        else {
            return;
        };
        let previous_serial = grab.previous_serial();

        let keyboard = seat.get_keyboard();
        let pointer = seat.get_pointer();
        // Validate both devices before installing either grab, so rejection
        // cannot leave an unrecorded keyboard-only popup grab behind.
        if keyboard.as_ref().is_some_and(|keyboard| {
            keyboard.is_grabbed()
                && !popup_grab_matches(serial, previous_serial, |serial| keyboard.has_grab(serial))
        }) || pointer.as_ref().is_some_and(|pointer| {
            pointer.is_grabbed()
                && !popup_grab_matches(serial, previous_serial, |serial| pointer.has_grab(serial))
        }) {
            grab.ungrab(PopupUngrabStrategy::All);
            return;
        }
        if let Some(keyboard) = keyboard {
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = pointer {
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        input_seat.ordinary_implicit_grab.set(None);
        *input_seat.popup_grab.borrow_mut() = Some(grab);
    }

    /// End only our popup grabs. Callers clear keyboard focus immediately after
    /// this, including the keyboard-only case where there is no pointer cascade.
    pub(super) fn dismiss_popup_grab(
        &mut self,
        input_seat: &super::input_seat::InputSeat,
        time: u32,
    ) {
        let grab = input_seat.popup_grab.borrow_mut().take();
        if let Some(mut grab) = grab {
            let serial = grab.serial();
            let previous_serial = grab.previous_serial();
            grab.ungrab(PopupUngrabStrategy::All);
            if let Some(pointer) = input_seat.native.get_pointer()
                && popup_grab_matches(serial, previous_serial, |serial| pointer.has_grab(serial))
            {
                pointer.unset_grab(
                    self,
                    SERIAL_COUNTER.next_serial(),
                    InputTime::from_millis(time),
                );
            }
            if let Some(keyboard) = input_seat.native.get_keyboard()
                && popup_grab_matches(serial, previous_serial, |serial| keyboard.has_grab(serial))
            {
                keyboard.unset_grab(self);
            }
        }
    }

    pub(super) fn publish_popup_layout(&mut self, popup_root: &WlSurface) {
        let Some(kind) = self.popup_manager.find_popup(popup_root) else {
            return;
        };
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let Some(owner) = self
            .toplevels
            .id_for_surface(&root)
            .or_else(|| self.layers.id_for_surface(&root))
        else {
            return;
        };
        // Smithay returns topmost-first. Bevy's local ZIndex increases toward
        // the front, so assign the first item the highest rank.
        let layouts = PopupManager::popups_for_surface(&root).collect::<Vec<_>>();
        let count = layouts.len();
        let layouts = layouts
            .into_iter()
            .enumerate()
            .filter_map(|(index, (popup, location))| {
                let surface = self.popups.id_for_surface(popup.wl_surface())?;
                let stack_index = i32::try_from(count.saturating_sub(index)).unwrap_or(i32::MAX);
                Some((
                    surface,
                    PopupDescriptor {
                        owner,
                        position: LogicalPoint::new(location.x as f32, location.y as f32),
                        stack_index,
                    },
                ))
            })
            .collect::<Vec<_>>();
        for (surface, popup) in layouts {
            let Some(state) = self.popups.get_mut(surface) else {
                continue;
            };
            let owner_changed = state.owner != Some(owner);
            state.owner = Some(owner);
            if state.published == Some(popup) {
                continue;
            }
            state.published = Some(popup);
            if owner_changed {
                self.apply_popup_output_assignment(surface);
            }
            self.pending_surface_events.push_back(PendingSurfaceEvent {
                surface,
                kind: PendingSurfaceEventKind::Role(ClientSurfaceRole::Popup(popup)),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::popup_grab_matches;
    use smithay::utils::Serial;

    #[test]
    fn popup_grab_ownership_accepts_current_or_parent_serial_only() {
        let current = Serial::from(20);
        let parent = Serial::from(10);
        let unrelated = Serial::from(30);
        for (previous, candidate, expected) in [
            (None, Some(current), true),
            (None, Some(parent), false),
            (Some(parent), Some(current), true),
            (Some(parent), Some(parent), true),
            (Some(parent), Some(unrelated), false),
            (Some(parent), None, false),
            (None, None, false),
        ] {
            assert_eq!(
                popup_grab_matches(current, previous, |serial| candidate == Some(serial)),
                expected
            );
        }
    }
}
