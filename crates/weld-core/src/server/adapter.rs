//! Same-thread adapter boundary between Smithay dispatch and neutral clients.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
};

use smithay::wayland::presentation::PresentationFeedbackCachedState;
use tracing::warn;
use weld_client::{
    ClientAdapter, ClientAdapterCommandEnvelope, ClientAdapterRegistration, ClientBufferId,
    ClientBufferLease, ClientBufferMetadata, ClientBufferUseId, ClientCommitRevision,
    ClientEventQueue, ClientInputEvent, ClientProvenance, ClientRequest, ClientSourceDescriptor,
    ClientSurfaceCommit, ClientSurfaceEvent, ClientSurfaceEventKind, ClientSurfaceId,
    SurfaceAlphaMode, SurfaceBufferChange, SurfaceBufferUpdate, SurfaceLayerId,
};

use crate::{
    WAYLAND_CLIENT_SOURCE,
    dmabuf::{DirectClientBufferAccess, DmabufContext, WaylandShmBuffer},
    host::SurfacePresentation,
};

use super::{
    PendingSurfaceBufferContent, PendingSurfaceEvent, PendingSurfaceEventKind,
    PendingSurfaceTreeSnapshot,
};

#[derive(Default)]
struct WaylandClientBridgeState {
    feedback: HashMap<ClientSurfaceId, PendingFeedback>,
    events: VecDeque<PendingSurfaceEvent>,
    retired_dmabufs: VecDeque<crate::dmabuf::ImportId>,
    work: VecDeque<WaylandClientWork>,
    cursors: HashMap<weld_client::ClientSurfaceId, weld_client::ClientCursor>,
}

struct PendingFeedback {
    revision: ClientCommitRevision,
    layers: Vec<(SurfaceLayerId, PresentationFeedbackCachedState)>,
}

/// Shared same-thread mailbox used because Smithay owns its concrete dispatch state.
#[derive(Clone, Default)]
pub(crate) struct WaylandClientBridge(Rc<RefCell<WaylandClientBridgeState>>);

impl WaylandClientBridge {
    pub(crate) fn take_feedback(
        &self,
        sampled: SurfacePresentation,
    ) -> Option<PresentationFeedbackCachedState> {
        let mut state = self.0.borrow_mut();
        let pending = state.feedback.get_mut(&sampled.surface)?;
        if pending.revision != sampled.revision {
            return None;
        }
        let feedback = pending
            .layers
            .iter()
            .position(|(layer, _)| *layer == sampled.layer)
            .map(|index| pending.layers.swap_remove(index).1);
        if pending.layers.is_empty() {
            state.feedback.remove(&sampled.surface);
        }
        feedback
    }
    pub(crate) fn discard_feedback(&self, surface: ClientSurfaceId) {
        let mut state = self.0.borrow_mut();
        state.feedback.remove(&surface);
        for event in &mut state.events {
            if event.surface == surface
                && let PendingSurfaceEventKind::TreeSnapshot(snapshot) = &mut event.kind
            {
                snapshot.feedback.clear();
            }
        }
    }
    pub(crate) fn publish_cursor(&self, update: weld_client::ClientCursorUpdate) {
        self.0
            .borrow_mut()
            .cursors
            .insert(update.surface, update.cursor);
    }
    pub(crate) fn push_back(&self, event: PendingSurfaceEvent) {
        let mut state = self.0.borrow_mut();
        if matches!(event.kind, PendingSurfaceEventKind::Metadata(_)) {
            state.events.retain(|queued| {
                queued.surface != event.surface
                    || !matches!(queued.kind, PendingSurfaceEventKind::Metadata(_))
            });
        }
        state.events.push_back(event);
    }

    fn pop_event(&self) -> Option<PendingSurfaceEvent> {
        self.0.borrow_mut().events.pop_front()
    }

    pub(crate) fn retire_dmabuf(&self, import: crate::dmabuf::ImportId) {
        self.0.borrow_mut().retired_dmabufs.push_back(import);
    }

    fn pop_retired_dmabuf(&self) -> Option<crate::dmabuf::ImportId> {
        self.0.borrow_mut().retired_dmabufs.pop_front()
    }

    fn push_work(&self, work: WaylandClientWork) {
        self.0.borrow_mut().work.push_back(work);
    }

    pub(crate) fn pop_work(&self) -> Option<WaylandClientWork> {
        self.0.borrow_mut().work.pop_front()
    }
}

pub(crate) enum WaylandClientWork {
    ResolveKeys(
        weld_client::ClientInputController,
        weld_client::ClientKeyboardQuery,
    ),
    RemoteInput(weld_client::ClientInputController, ClientInputEvent),
    RemoteFocus(
        weld_client::ClientInputController,
        weld_client::ClientFocusRequest,
    ),
    RetireInput(weld_client::ClientInputController),
    ConnectInput(weld_client::ClientInputController),
    Request(ClientRequest),
    Input(ClientInputEvent),
    HostFocusLost(u32),
    RetireLocalInput(ClientSurfaceId, u32),
    Presentation(
        weld_client::ClientSourceId,
        weld_client::ClientPresentationUpdate,
    ),
}

/// Marker paired with the built-in adapter for application-side buffer import.
#[derive(Debug)]
pub struct WaylandClientImporter;

pub(crate) fn registration(
    bridge: WaylandClientBridge,
    dmabuf: DmabufContext,
) -> ClientAdapterRegistration {
    let descriptor = ClientSourceDescriptor::new(WAYLAND_CLIENT_SOURCE, ClientProvenance::Local);
    ClientAdapterRegistration::new(
        descriptor,
        WaylandClientAdapter::new(bridge, dmabuf),
        WaylandClientImporter,
    )
}

struct WaylandClientAdapter {
    bridge: WaylandClientBridge,
    dmabuf: DmabufContext,
    revisions: HashMap<crate::surface::SurfaceId, u64>,
    buffer_ids: WaylandBufferIds,
    next_buffer_use: Option<u64>,
    retired_buffers: Vec<ClientBufferId>,
}

struct WaylandBufferIds {
    dmabufs: HashMap<crate::dmabuf::ImportId, u64>,
    next: Option<u64>,
}

impl Default for WaylandBufferIds {
    fn default() -> Self {
        Self {
            dmabufs: HashMap::new(),
            next: Some(1),
        }
    }
}

impl WaylandBufferIds {
    fn allocate(&mut self) -> Option<u64> {
        let current = self.next?;
        self.next = current.checked_add(1);
        Some(current)
    }

    fn dmabuf(&mut self, import: crate::dmabuf::ImportId) -> Option<u64> {
        if let Some(local) = self.dmabufs.get(&import) {
            return Some(*local);
        }
        let local = self.allocate()?;
        self.dmabufs.insert(import, local);
        Some(local)
    }

    fn retire_dmabuf(&mut self, import: crate::dmabuf::ImportId) -> Option<u64> {
        self.dmabufs.remove(&import)
    }
}

impl WaylandClientAdapter {
    fn new(bridge: WaylandClientBridge, dmabuf: DmabufContext) -> Self {
        Self {
            bridge,
            dmabuf,
            revisions: HashMap::new(),
            buffer_ids: WaylandBufferIds::default(),
            next_buffer_use: Some(1),
            retired_buffers: Vec::new(),
        }
    }

    fn translate_event(&mut self, event: PendingSurfaceEvent) -> Option<ClientSurfaceEvent> {
        if matches!(&event.kind, PendingSurfaceEventKind::Destroyed) {
            self.revisions.remove(&event.surface);
            self.bridge.0.borrow_mut().feedback.remove(&event.surface);
        }
        if !matches!(&event.kind, PendingSurfaceEventKind::TreeSnapshot(_)) {
            return translate_non_commit_event(event);
        }
        let PendingSurfaceEvent { surface, kind } = event;
        let kind = match kind {
            PendingSurfaceEventKind::TreeSnapshot(snapshot) => {
                ClientSurfaceEventKind::Commit(self.translate_commit(surface, snapshot))
            }
            PendingSurfaceEventKind::Role(_)
            | PendingSurfaceEventKind::Metadata(_)
            | PendingSurfaceEventKind::WindowInteraction(_)
            | PendingSurfaceEventKind::WindowStateRequest(_)
            | PendingSurfaceEventKind::Destroyed => return None,
        };
        Some(ClientSurfaceEvent { surface, kind })
    }

    fn translate_commit(
        &mut self,
        surface: crate::surface::SurfaceId,
        snapshot: PendingSurfaceTreeSnapshot,
    ) -> ClientSurfaceCommit {
        let revision = {
            let revision = self.revisions.entry(surface).or_default();
            *revision = revision.saturating_add(1);
            *revision
        };
        let PendingSurfaceTreeSnapshot {
            feedback,
            has_frame_callbacks: _,
            client_mapped,
            root,
            window_geometry,
            overlays,
            inputs,
            buffers,
        } = snapshot;
        let mut accepted = true;
        let buffers = buffers
            .into_iter()
            .map(|buffer| {
                let metadata = ClientBufferMetadata::new(
                    weld_client::Extent::new(buffer.width, buffer.height),
                    buffer.opaque,
                );
                let change = match buffer.content {
                    PendingSurfaceBufferContent::Retained => {
                        SurfaceBufferChange::Retained { metadata }
                    }
                    PendingSurfaceBufferContent::ShmPixels {
                        pixels: bgra_pixels,
                        damage,
                    } => {
                        let Some(use_local) = self.allocate_buffer_use() else {
                            accepted = false;
                            warn!(?surface, layer = ?buffer.layer, "discarded SHM content because client-buffer use identity space is exhausted");
                            return SurfaceBufferUpdate {
                                layer: buffer.layer,
                                change: SurfaceBufferChange::Retained { metadata },
                            };
                        };
                        let Some(buffer_local) = self.buffer_ids.allocate() else {
                            accepted = false;
                            warn!(?surface, layer = ?buffer.layer, "discarded SHM content because client-buffer identity space is exhausted");
                            return SurfaceBufferUpdate {
                                layer: buffer.layer,
                                change: SurfaceBufferChange::Retained { metadata },
                            };
                        };
                        let lease = ClientBufferLease::new(
                            ClientBufferId::new(WAYLAND_CLIENT_SOURCE, buffer_local),
                            ClientBufferUseId::new(WAYLAND_CLIENT_SOURCE, use_local),
                            metadata,
                            Rc::new(DirectClientBufferAccess::Shm(WaylandShmBuffer {
                                bgra_pixels,
                                damage,
                            })),
                            |_| {},
                        );
                        match lease {
                            Ok(buffer) => SurfaceBufferChange::Replaced { metadata, buffer },
                            Err(error) => {
                                accepted = false;
                                warn!(%error, ?surface, layer = ?buffer.layer, "rejected SHM client-buffer lease");
                                SurfaceBufferChange::Retained { metadata }
                            }
                        }
                    }
                    PendingSurfaceBufferContent::ImportedDmabuf(frame) => {
                        let Some(import_id) = self.dmabuf.import_id(&frame) else {
                            accepted = false;
                            self.dmabuf.release_unrendered(frame);
                            warn!(?surface, layer = ?buffer.layer, "discarded DMA-BUF content because its protocol import is unavailable");
                            return SurfaceBufferUpdate {
                                layer: buffer.layer,
                                change: SurfaceBufferChange::Retained { metadata },
                            };
                        };
                        let Some(buffer_local) = self.buffer_ids.dmabuf(import_id) else {
                            accepted = false;
                            self.dmabuf.release_unrendered(frame);
                            warn!(?surface, layer = ?buffer.layer, "discarded DMA-BUF content because client-buffer identity space is exhausted");
                            return SurfaceBufferUpdate {
                                layer: buffer.layer,
                                change: SurfaceBufferChange::Retained { metadata },
                            };
                        };
                        let Some(use_local) = self.allocate_buffer_use() else {
                            accepted = false;
                            self.dmabuf.release_unrendered(frame);
                            warn!(?surface, layer = ?buffer.layer, "discarded DMA-BUF content because client-buffer use identity space is exhausted");
                            return SurfaceBufferUpdate {
                                layer: buffer.layer,
                                change: SurfaceBufferChange::Retained { metadata },
                            };
                        };
                        match self.dmabuf.lease_dmabuf(
                            WAYLAND_CLIENT_SOURCE,
                            buffer_local,
                            use_local,
                            metadata,
                            frame,
                        ) {
                            Ok(buffer) => SurfaceBufferChange::Replaced { metadata, buffer },
                            Err(error) => {
                                accepted = false;
                                warn!(%error, ?surface, layer = ?buffer.layer, "rejected DMA-BUF client-buffer lease");
                                SurfaceBufferChange::Retained { metadata }
                            }
                        }
                    }
                };
                SurfaceBufferUpdate {
                    layer: buffer.layer,
                    change,
                }
            })
            .collect();
        let mut bridge = self.bridge.0.borrow_mut();
        bridge.feedback.remove(&surface);
        if accepted && !feedback.is_empty() {
            bridge.feedback.insert(
                surface,
                PendingFeedback {
                    revision: ClientCommitRevision::new(revision),
                    layers: feedback,
                },
            );
        }
        ClientSurfaceCommit::from(weld_client::ClientSurfaceState {
            revision: ClientCommitRevision::new(revision),
            alpha_mode: SurfaceAlphaMode::Preserved,
            mapped: client_mapped,
            root,
            window_geometry,
            overlays,
            inputs,
            buffers,
        })
    }

    fn allocate_buffer_use(&mut self) -> Option<u64> {
        let current = self.next_buffer_use?;
        self.next_buffer_use = current.checked_add(1);
        Some(current)
    }
}

fn translate_non_commit_event(event: PendingSurfaceEvent) -> Option<ClientSurfaceEvent> {
    let PendingSurfaceEvent { surface, kind } = event;
    let kind = match kind {
        PendingSurfaceEventKind::Metadata(metadata) => ClientSurfaceEventKind::Metadata(metadata),
        PendingSurfaceEventKind::Role(role) => ClientSurfaceEventKind::Role(role),
        PendingSurfaceEventKind::WindowInteraction(interaction) => {
            ClientSurfaceEventKind::Interaction(interaction)
        }
        PendingSurfaceEventKind::WindowStateRequest(request) => {
            ClientSurfaceEventKind::StateRequest(request)
        }
        PendingSurfaceEventKind::Destroyed => ClientSurfaceEventKind::Destroyed,
        PendingSurfaceEventKind::TreeSnapshot(_) => return None,
    };
    Some(ClientSurfaceEvent { surface, kind })
}

impl ClientAdapter for WaylandClientAdapter {
    fn connect_remote_input(&mut self, controller: weld_client::ClientInputController) {
        self.bridge
            .push_work(WaylandClientWork::ConnectInput(controller));
    }
    fn apply_remote_input(
        &mut self,
        controller: weld_client::ClientInputController,
        event: ClientInputEvent,
    ) -> bool {
        self.bridge
            .push_work(WaylandClientWork::RemoteInput(controller, event));
        true
    }

    fn resolve_keyboard_query(
        &mut self,
        controller: weld_client::ClientInputController,
        query: weld_client::ClientKeyboardQuery,
    ) {
        self.bridge
            .push_work(WaylandClientWork::ResolveKeys(controller, query));
    }

    fn apply_remote_focus(
        &mut self,
        controller: weld_client::ClientInputController,
        focus: weld_client::ClientFocusRequest,
    ) -> bool {
        self.bridge
            .push_work(WaylandClientWork::RemoteFocus(controller, focus));
        true
    }

    fn retire_remote_input(&mut self, controller: weld_client::ClientInputController) {
        self.bridge
            .push_work(WaylandClientWork::RetireInput(controller));
    }
    fn apply_presentation(
        &mut self,
        claimant: weld_client::ClientSourceId,
        update: weld_client::ClientPresentationUpdate,
    ) {
        self.bridge
            .push_work(WaylandClientWork::Presentation(claimant, update));
    }
    fn drain_cursor_updates(&mut self, updates: &mut Vec<weld_client::ClientCursorUpdate>) {
        updates.extend(
            self.bridge
                .0
                .borrow_mut()
                .cursors
                .drain()
                .map(|(surface, cursor)| weld_client::ClientCursorUpdate { surface, cursor }),
        );
    }
    fn drain_events(&mut self, events: &mut ClientEventQueue) {
        while let Some(import) = self.bridge.pop_retired_dmabuf() {
            if let Some(local) = self.buffer_ids.retire_dmabuf(import) {
                self.retired_buffers
                    .push(ClientBufferId::new(WAYLAND_CLIENT_SOURCE, local));
            }
        }
        while let Some(event) = self.bridge.pop_event() {
            if let Some(event) = self.translate_event(event) {
                events.push(event);
            }
        }
    }

    fn apply_request(&mut self, request: ClientRequest) {
        self.bridge.push_work(WaylandClientWork::Request(request));
    }

    fn apply_input(&mut self, event: ClientInputEvent) {
        self.bridge.push_work(WaylandClientWork::Input(event));
    }

    fn apply_command(&mut self, _command: ClientAdapterCommandEnvelope) {
        warn!("ignored an unsupported command for the Wayland client adapter");
    }

    fn host_focus_lost(&mut self, time: u32) {
        self.bridge
            .push_work(WaylandClientWork::HostFocusLost(time));
    }

    fn retire_local_input(&mut self, surface: ClientSurfaceId, time: u32) {
        self.bridge
            .push_work(WaylandClientWork::RetireLocalInput(surface, time));
    }

    fn drain_retired_buffers(&mut self, buffers: &mut Vec<ClientBufferId>) {
        buffers.append(&mut self.retired_buffers);
    }
}

#[cfg(test)]
mod tests {
    use weld_client::{ClientSurfaceEventKind, ClientSurfaceRole, ToplevelState, WindowDecoration};

    use super::{
        PendingSurfaceEvent, PendingSurfaceEventKind, WaylandBufferIds, translate_non_commit_event,
    };
    use crate::surface::SurfaceId;

    #[test]
    fn bridge_translation_preserves_identity_and_atomic_toplevel_role() {
        let surface = SurfaceId::for_test(7);
        let role = ClientSurfaceRole::Toplevel(ToplevelState {
            parent: Some(SurfaceId::for_test(3)),
            decoration: WindowDecoration::ServerSide,
            hints: Default::default(),
        });

        let translated = translate_non_commit_event(PendingSurfaceEvent {
            surface,
            kind: PendingSurfaceEventKind::Role(role),
        })
        .expect("role events do not require buffer importer state");

        assert_eq!(translated.surface, surface);
        assert!(matches!(
            translated.kind,
            ClientSurfaceEventKind::Role(translated_role) if translated_role == role
        ));
    }

    #[test]
    fn wayland_buffer_ids_share_one_namespace_and_reuse_dmabuf_allocations() {
        let mut ids = WaylandBufferIds::default();
        let shm = ids.allocate().expect("SHM buffer ID");
        let dmabuf = ids
            .dmabuf(crate::dmabuf::ImportId::for_test(1))
            .expect("DMA-BUF buffer ID");

        assert_ne!(shm, dmabuf);
        assert_eq!(
            ids.dmabuf(crate::dmabuf::ImportId::for_test(1)),
            Some(dmabuf)
        );
        assert_eq!(
            ids.retire_dmabuf(crate::dmabuf::ImportId::for_test(1)),
            Some(dmabuf)
        );
        assert_ne!(
            ids.dmabuf(crate::dmabuf::ImportId::for_test(1)),
            Some(dmabuf)
        );
    }
}
