//! One connection owns protocol/input/decoder execution. Presentations only
//! consume the resulting window hierarchy and independently fenced images.
use super::frame::Frame;
use super::window_frames::{WindowChannel, WindowFrames};
use super::{Controller, Shared, input, lock, receiver};
use crate::presentation::{ConfigureSizing, XrPreferences};
use crate::presentation_rules::{WindowRule, WindowRules};
use anyhow::{Context, Result, ensure};
use godot::{classes::Object, prelude::*};
use std::cell::RefCell;
use std::io::ErrorKind;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::Ordering},
    thread::{self, JoinHandle},
    time::Instant,
};
use weld_client::{
    ClientId, ClientSurfaceCommit, ClientSurfaceEvent, ClientSurfaceEventKind, ClientSurfaceId,
    ClientSurfaceMetadata, ClientSurfaceRequest, ClientSurfaceRequestKind, ClientSurfaceRole,
    InputPosition, PresentationRate, SurfaceBufferChange, SurfaceInputGeometry, SurfaceLayerId,
};

const MAX_SURFACES: usize = 8;
const MAX_LAYERS: usize = 8;

/// Immutable topology for one presentation tick. Channels keep only bounded
/// snapshots; neither Godot nor the renderer borrows the receiver's inventory.
#[derive(Default)]
pub(crate) struct Presentation {
    pub panes: Vec<Pane>,
    windows: Vec<(u64, Arc<WindowChannel>, u64)>,
}
impl Presentation {
    pub fn present_ready(&self, ready: &BTreeMap<u64, bool>) {
        let now = Instant::now();
        for (window, channel, epoch) in &self.windows {
            if ready.get(window) == Some(&true) {
                channel.present(*epoch, now);
            }
        }
    }
}

#[derive(Default)]
struct Publication(Mutex<Arc<Presentation>>);
impl Publication {
    fn read(&self) -> Arc<Presentation> {
        lock(&self.0).clone()
    }
    fn publish(&self, inventory: &Inventory) {
        let next = Arc::new(Presentation {
            panes: inventory.panes(),
            windows: inventory
                .surfaces
                .values()
                .map(|surface| {
                    let channel = surface.frames.channel.clone();
                    (surface.id, channel.clone(), channel.epoch())
                })
                .collect(),
        });
        let old = std::mem::replace(&mut *lock(&self.0), next);
        // Never destroy a last channel/pixel lease under the topology lock.
        drop(old);
    }
}

#[derive(Clone)]
pub(crate) struct Pane {
    pub id: u64,
    pub client: ClientId,
    pub window: u64,
    pub parent: u64,
    /// 0 independent, 1 related toplevel, 2 popup, 3 subsurface.
    pub kind: i32,
    pub position: [f32; 2],
    pub size: [f32; 2],
    pub stack: i32,
    pub visible: bool,
    pub selected: bool,
    pub metadata: Arc<ClientSurfaceMetadata>,
    pub rule: Option<Arc<WindowRule>>,
    pub(super) shared: Arc<Shared>,
}

impl Pane {
    pub fn controls_window(&self) -> Option<u64> {
        // Subsurfaces carry application input, but shell operations belong to
        // their containing window. Popups never acquire window controls.
        (self.kind != 2).then_some(self.window)
    }

    pub fn panel_slot(&self) -> Option<u32> {
        // Client-owned layers stay attached to their window, including when
        // the window has an explicit presentation slot.
        (self.kind <= 1)
            .then(|| self.rule.as_ref().map(|rule| rule.slot))
            .flatten()
    }

    pub fn is_stereo(&self) -> bool {
        self.kind != 2 && self.rule.as_ref().is_some_and(|rule| rule.stereo)
    }
}

struct Surface {
    id: u64,
    role: ClientSurfaceRole,
    sizing: ConfigureSizing,
    mapped: bool,
    root: Option<SurfaceLayerId>,
    layers: BTreeMap<SurfaceLayerId, Pane>,
    frames: WindowFrames,
    metadata: Arc<ClientSurfaceMetadata>,
}

#[derive(Default)]
pub(crate) struct Inventory {
    publication: Arc<Publication>,
    next_id: u64,
    surfaces: BTreeMap<ClientSurfaceId, Surface>,
    presentation_rate: Option<PresentationRate>,
    /// Diagnostic source cadence only; local queue age still follows the display.
    half_rate: bool,
    rules: WindowRules,
}
impl Inventory {
    fn requested_rate(&self, display: PresentationRate) -> PresentationRate {
        if self.half_rate {
            PresentationRate::try_from((display.millihertz() / 2).max(1_000)).unwrap_or(display)
        } else {
            display
        }
    }
    fn id(&mut self) -> Result<u64> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .context("presentation identity exhausted")?;
        ensure!(
            self.next_id <= i64::MAX as u64,
            "presentation identity exhausted"
        );
        Ok(self.next_id)
    }
    pub fn clear(&mut self) {
        for surface in self.surfaces.values() {
            for pane in surface.layers.values() {
                pane.shared.clear();
            }
        }
        self.surfaces.clear();
        self.presentation_rate = None;
        self.publication.publish(self);
    }
    pub(super) fn set_presentation_rate(
        &mut self,
        rate: PresentationRate,
    ) -> Vec<ClientSurfaceRequest> {
        if self.presentation_rate == Some(rate) {
            return Vec::new();
        }
        self.presentation_rate = Some(rate);
        let requested = self.requested_rate(rate);
        tracing::debug!(target: "weld_vr_diag", display_millihertz = rate.millihertz(),
            requested_millihertz = requested.millihertz(), half_rate = self.half_rate,
            "stream cadence preference");
        self.surfaces
            .keys()
            .map(|surface| ClientSurfaceRequest {
                surface: *surface,
                kind: ClientSurfaceRequestKind::SetPresentation {
                    // Selection must not depend on receiving the first frame:
                    // pausing an unmapped selection prevents it from ever mapping.
                    rate: (!self.rules.filtered() || self.selection_matches(*surface, false))
                        .then_some(requested),
                },
            })
            .collect()
    }
    pub(super) fn apply(
        &mut self,
        event: ClientSurfaceEvent,
        session: &Shared,
        preferences: Option<XrPreferences>,
    ) -> Result<Vec<ClientSurfaceRequest>> {
        let surface_id = event.surface;
        let mut requests = Vec::new();
        match event.kind {
            ClientSurfaceEventKind::Metadata(metadata) => {
                if let Some(surface) = self.surfaces.get_mut(&surface_id) {
                    let previous = self
                        .rules
                        .select(surface.metadata.app_id(), surface.metadata.title());
                    let next = self.rules.select(metadata.app_id(), metadata.title());
                    let previous_bitrate = previous.and_then(|rule| rule.bitrate);
                    let next_bitrate = next.and_then(|rule| rule.bitrate);
                    let changed =
                        previous != next || *surface.metadata == ClientSurfaceMetadata::default();
                    if previous != next {
                        surface.sizing = ConfigureSizing::default();
                    }
                    tracing::debug!(target: "weld_vr_diag", ?surface_id, app_id = metadata.app_id(), title = metadata.title(), "received window metadata");
                    surface.metadata = Arc::new(metadata);
                    if previous_bitrate != next_bitrate {
                        requests.push(ClientSurfaceRequest {
                            surface: surface_id,
                            kind: ClientSurfaceRequestKind::SetBitratePreference {
                                preference: next_bitrate,
                            },
                        });
                    }
                    if self.rules.filtered() && changed {
                        requests.push(ClientSurfaceRequest {
                            surface: surface_id,
                            kind: ClientSurfaceRequestKind::SetPresentation {
                                rate: next.map(|_| {
                                    self.requested_rate(
                                        self.presentation_rate.unwrap_or(PresentationRate::HZ_60),
                                    )
                                }),
                            },
                        });
                    }
                }
            }
            ClientSurfaceEventKind::Role(role) => {
                ensure!(
                    !matches!(role, ClientSurfaceRole::Layer(_)),
                    "desktop layer surfaces cannot be hoisted"
                );
                if let Some(surface) = self.surfaces.get_mut(&surface_id) {
                    surface.role = role;
                } else {
                    ensure!(
                        self.surfaces.len() < MAX_SURFACES,
                        "receiver surface budget exceeded (8)"
                    );
                    let id = self.id()?;
                    self.surfaces.insert(
                        surface_id,
                        Surface {
                            id,
                            role,
                            sizing: ConfigureSizing::default(),
                            mapped: false,
                            root: None,
                            layers: BTreeMap::new(),
                            frames: WindowFrames::default(),
                            metadata: Arc::new(ClientSurfaceMetadata::default()),
                        },
                    );
                    requests.push(ClientSurfaceRequest {
                        surface: surface_id,
                        kind: ClientSurfaceRequestKind::SetPresentation {
                            rate: Some(self.requested_rate(
                                self.presentation_rate.unwrap_or(PresentationRate::HZ_60),
                            )),
                        },
                    });
                }
            }
            ClientSurfaceEventKind::Destroyed => {
                if let Some(surface) = self.surfaces.remove(&surface_id) {
                    for pane in surface.layers.values() {
                        pane.shared.clear();
                    }
                    lock(&session.session.input).remove_surface(surface_id);
                }
            }
            ClientSurfaceEventKind::Commit(commit) => {
                if let Some(request) = self.size_request(surface_id, &commit, preferences) {
                    requests.push(request);
                }
                self.commit(surface_id, commit, session)?;
            }
            // XR retains its spatial window sizing; desktop fullscreen intents
            // are handled by desktop WM policies.
            ClientSurfaceEventKind::Interaction(_) | ClientSurfaceEventKind::StateRequest(_) => {}
        }
        let mut input = lock(&session.session.input);
        for id in self.surfaces.keys() {
            input.set_surface_visible(*id, self.visible(*id));
        }
        drop(input);
        self.publication.publish(self);
        Ok(requests)
    }
    fn size_request(
        &mut self,
        id: ClientSurfaceId,
        commit: &ClientSurfaceCommit,
        preferences: Option<XrPreferences>,
    ) -> Option<ClientSurfaceRequest> {
        let surface = self.surfaces.get_mut(&id)?;
        // Popups follow their owner's protocol geometry. Do not enlarge menus
        // or transient dialogs to the independent-window envelope.
        if !matches!(surface.role, ClientSurfaceRole::Toplevel(state) if state.parent.is_none() || self.rules.filtered())
        {
            return None;
        }
        let root = commit.root.filter(|_| commit.mapped)?;
        let view = commit
            .window_geometry
            .map_or(root.view, |geometry| geometry.view);
        if self.rules.filtered() {
            let rule = self
                .rules
                .select(surface.metadata.app_id(), surface.metadata.title())?;
            return surface
                .sizing
                .observe_fixed(
                    rule.size,
                    commit.revision,
                    [
                        f64::from(view.logical_width),
                        f64::from(view.logical_height),
                    ],
                    root.view,
                )
                .map(|kind| ClientSurfaceRequest { surface: id, kind });
        }
        let preferences = preferences?;
        surface
            .sizing
            .observe(
                preferences,
                commit.revision,
                [
                    f64::from(view.logical_width),
                    f64::from(view.logical_height),
                ],
                root.view,
            )
            .map(|kind| ClientSurfaceRequest { surface: id, kind })
    }
    fn commit(
        &mut self,
        id: ClientSurfaceId,
        commit: ClientSurfaceCommit,
        session: &Shared,
    ) -> Result<()> {
        let commit = commit.into_state();
        let root = commit.root.filter(|_| commit.mapped);
        let existing_layers: usize = self
            .surfaces
            .values()
            .map(|surface| surface.layers.len())
            .sum();
        let surface = self
            .surfaces
            .get(&id)
            .context("commit without surface role")?;
        let retained: Vec<_> = commit
            .buffers
            .iter()
            .filter(|b| !matches!(b.change, SurfaceBufferChange::Removed))
            .map(|b| b.layer)
            .collect();
        ensure!(
            existing_layers - surface.layers.len() + retained.len() <= MAX_LAYERS,
            "receiver presentation layer budget exceeded (8)"
        );
        ensure!(
            commit
                .inputs
                .iter()
                .map(|input| input.regions.len())
                .sum::<usize>()
                <= 1024,
            "displayed input region bound exceeded"
        );
        let window = surface.id;
        let new_ids: HashMap<_, _> = retained
            .iter()
            .filter(|layer| !surface.layers.contains_key(layer))
            .copied()
            .collect::<Vec<_>>()
            .into_iter()
            .map(|layer| self.id().map(|id| (layer, id)))
            .collect::<Result<_>>()?;
        let surface = self.surfaces.get_mut(&id).context("surface disappeared")?;
        if surface.mapped && root.is_none() {
            lock(&session.session.input).remove_surface(id);
        }
        surface.mapped = root.is_some();
        surface.root = root.map(|root| root.layer);
        surface.layers.retain(|layer, pane| {
            if retained.contains(layer) {
                true
            } else {
                pane.shared.clear();
                false
            }
        });
        let geometry = commit.window_geometry;
        let root_origin =
            geometry.map_or([0.0; 2], |geometry| [geometry.origin.x, geometry.origin.y]);
        for buffer in commit.buffers {
            if matches!(buffer.change, SurfaceBufferChange::Removed) {
                continue;
            }
            if let Some(new_id) = new_ids.get(&buffer.layer) {
                surface.layers.insert(
                    buffer.layer,
                    Pane {
                        id: *new_id,
                        client: id.client(),
                        window,
                        parent: 0,
                        kind: 3,
                        position: [0.0; 2],
                        size: [1.0; 2],
                        stack: 0,
                        visible: false,
                        selected: false,
                        metadata: Arc::new(ClientSurfaceMetadata::default()),
                        rule: None,
                        shared: Arc::new(Shared {
                            session: session.session.clone(),
                            ..Shared::default()
                        }),
                    },
                );
            }
            let pane = surface
                .layers
                .get_mut(&buffer.layer)
                .context("missing layer presentation")?;
            let placement = root.filter(|root| root.layer == buffer.layer).or_else(|| {
                commit
                    .overlays
                    .iter()
                    .find(|overlay| overlay.layer == buffer.layer)
                    .copied()
            });
            pane.visible = placement.is_some();
            let Some(placement) = placement else {
                // Retained inventory can become visible without new pixels.
                // Keep its newest image, including replacements while hidden.
                surface
                    .frames
                    .update(buffer.layer, &pane.shared, None, None, None);
                if let SurfaceBufferChange::Replaced { buffer: lease, .. } = buffer.change {
                    let slot = lease
                        .access::<RefCell<Option<Frame>>>()
                        .context("unexpected native frame payload")?;
                    if let Some(frame) = slot
                        .try_borrow_mut()
                        .context("native frame already borrowed")?
                        .take()
                    {
                        surface
                            .frames
                            .update(buffer.layer, &pane.shared, Some(frame), None, None);
                    }
                }
                continue;
            };
            let is_root = root.is_some_and(|root| root.layer == buffer.layer);
            let view = if is_root {
                geometry.map_or(placement.view, |geometry| geometry.view)
            } else {
                placement.view
            };
            pane.position = if is_root {
                [0.0; 2]
            } else {
                [
                    placement.position.x - root_origin[0],
                    placement.position.y - root_origin[1],
                ]
            };
            pane.size = [view.logical_width, view.logical_height];
            pane.kind = if is_root { 0 } else { 3 };
            pane.stack = if is_root {
                0
            } else {
                i32::try_from(
                    commit
                        .overlays
                        .iter()
                        .position(|p| p.layer == buffer.layer)
                        .unwrap_or(0),
                )? + 1
            };
            let origin = if is_root {
                root_origin
            } else {
                [placement.position.x, placement.position.y]
            };
            let target = input::Target {
                epoch: lock(&session.session.input).epoch,
                geometry: SurfaceInputGeometry {
                    surface: id,
                    origin: InputPosition::new(f64::from(origin[0]), f64::from(origin[1])),
                    logical_size: [
                        f64::from(view.logical_width),
                        f64::from(view.logical_height),
                    ],
                    inputs: commit
                        .inputs
                        .iter()
                        .filter(|input| input.layer == buffer.layer)
                        .cloned()
                        .collect(),
                },
            };
            match buffer.change {
                SurfaceBufferChange::Replaced { buffer: lease, .. } => {
                    let slot = lease
                        .access::<RefCell<Option<Frame>>>()
                        .context("unexpected native frame payload")?;
                    if let Some(frame) = slot
                        .try_borrow_mut()
                        .context("native frame already borrowed")?
                        .take()
                    {
                        frame.crop(Some(view))?;
                        surface.frames.update(
                            buffer.layer,
                            &pane.shared,
                            Some(frame),
                            Some(view),
                            Some(target),
                        );
                    } else {
                        surface.frames.update(
                            buffer.layer,
                            &pane.shared,
                            None,
                            Some(view),
                            Some(target),
                        );
                    }
                }
                SurfaceBufferChange::Retained { .. } => surface.frames.update(
                    buffer.layer,
                    &pane.shared,
                    None,
                    Some(view),
                    Some(target),
                ),
                SurfaceBufferChange::Removed => {}
            }
        }
        surface.frames.enqueue(
            &surface.layers,
            surface.mapped,
            surface.root,
            self.presentation_rate
                .unwrap_or(PresentationRate::HZ_60)
                .interval(),
        );
        Ok(())
    }
    pub fn panes(&self) -> Vec<Pane> {
        let mut panes = Vec::new();
        for (id, surface) in &self.surfaces {
            let parent = match surface.role {
                ClientSurfaceRole::Layer(_) => continue,
                ClientSurfaceRole::Toplevel(state) => state.parent,
                ClientSurfaceRole::Popup(state) => Some(state.owner),
            };
            let parent_key = parent
                .and_then(|parent| self.surfaces.get(&parent))
                .map_or(0, |s| s.id);
            let visible = self.visible(*id);
            for pane in surface.layers.values() {
                let mut pane = pane.clone();
                pane.metadata = surface.metadata.clone();
                pane.rule = self
                    .rules
                    .select(surface.metadata.app_id(), surface.metadata.title())
                    .cloned();
                pane.selected = !self.rules.filtered() || pane.rule.is_some();
                if let Some(parent) = parent.and_then(|id| self.surfaces.get(&id)) {
                    pane.selected |= self
                        .rules
                        .select(parent.metadata.app_id(), parent.metadata.title())
                        .is_some();
                }
                pane.visible &= visible;
                if pane.kind == 3 {
                    pane.parent = surface.id;
                } else {
                    pane.parent = parent_key;
                    match surface.role {
                        ClientSurfaceRole::Layer(_) => continue,
                        ClientSurfaceRole::Toplevel(state) => {
                            pane.kind = i32::from(state.parent.is_some())
                        }
                        ClientSurfaceRole::Popup(state) => {
                            pane.kind = 2;
                            pane.position = [state.position.x, state.position.y];
                            pane.stack = state.stack_index;
                        }
                    }
                }
                panes.push(pane);
            }
        }
        panes
    }
    fn visible(&self, id: ClientSurfaceId) -> bool {
        self.selection_matches(id, true)
    }
    fn selection_matches(&self, mut id: ClientSurfaceId, require_mapped: bool) -> bool {
        for _ in 0..=MAX_SURFACES {
            let Some(surface) = self
                .surfaces
                .get(&id)
                .filter(|s| !require_mapped || s.mapped)
            else {
                return false;
            };
            match surface.role {
                ClientSurfaceRole::Layer(_) => return false,
                ClientSurfaceRole::Toplevel(state) => match state.parent {
                    Some(parent) => id = parent,
                    None => {
                        return !self.rules.filtered()
                            || self
                                .rules
                                .select(surface.metadata.app_id(), surface.metadata.title())
                                .is_some();
                    }
                },
                ClientSurfaceRole::Popup(state) => id = state.owner,
            }
        }
        false // A cycle or missing owner never becomes a floating orphan.
    }
}

pub(crate) struct Session {
    publication: Arc<Publication>,
    bootstrap: Controller,
    worker: Option<JoinHandle<()>>,
}
impl Session {
    pub fn start(
        texture: Gd<Object>,
        material: Gd<Object>,
        directory: PathBuf,
        rate: PresentationRate,
        sizing: Option<XrPreferences>,
    ) -> Result<Self> {
        // One-shot private development marker, written by run-godot-hoist.
        // Consume it before connecting; an ordinary subsequent launch stays full-rate.
        let half_rate = match std::fs::remove_file(directory.join("diagnostic-half-rate")) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(error).context("consume half-rate diagnostic marker"),
        };
        let shared = Arc::new(Shared::default());
        *lock(&shared.session.presentation_rate) = Some(rate);
        let bootstrap = Controller::open(texture, material, shared.clone())?;
        let publication = Arc::new(Publication::default());
        let mut inventory = Inventory {
            publication: publication.clone(),
            half_rate,
            rules: WindowRules::consume(&directory)?,
            ..Inventory::default()
        };
        let worker = thread::Builder::new()
            .name("weld-receiver".into())
            .spawn(move || {
                *lock(&shared.session.wake) = Some(thread::current());
                if let Err(error) =
                    receiver::run_session(&shared, directory, rate, sizing, &mut inventory)
                {
                    shared.fail(format!("receiver: {error:#}"));
                }
                inventory.clear();
                shared.done.store(true, Ordering::Release);
            })?;
        Ok(Self {
            publication,
            bootstrap,
            worker: Some(worker),
        })
    }
    pub fn panes(&self) -> Vec<Pane> {
        self.publication.read().panes.clone()
    }
    pub fn presentation(&self) -> Arc<Presentation> {
        self.publication.read()
    }
    pub fn set_presentation_rate(&self, rate: PresentationRate) -> bool {
        self.bootstrap.shared.session.set_presentation_rate(rate)
    }
    pub fn attach(
        &self,
        pane: &Pane,
        texture: Gd<Object>,
        material: Gd<Object>,
    ) -> Result<Controller> {
        Controller::open(texture, material, pane.shared.clone())
    }
    pub fn status(&self) -> String {
        if let Some(error) = lock(&self.bootstrap.shared.session.error).as_ref() {
            return error.clone();
        }
        let panes = self.panes();
        let decoded: u64 = panes
            .iter()
            .map(|pane| pane.shared.decoded.load(Ordering::Relaxed))
            .sum();
        let presented: u64 = panes
            .iter()
            .map(|pane| pane.shared.presented.load(Ordering::Relaxed))
            .sum();
        let superseded: u64 = panes
            .iter()
            .map(|pane| pane.shared.replaced.load(Ordering::Relaxed))
            .sum();
        if panes.is_empty() {
            return self.bootstrap.status();
        }
        format!(
            "Receiving streamed windows: {} layers, decoded {decoded}, presented {presented}, superseded {superseded}",
            panes.len()
        )
    }
    pub fn is_cancelled(&self) -> bool {
        self.bootstrap
            .shared
            .session
            .cancelled
            .load(Ordering::Acquire)
    }
    pub fn stop(&mut self) {
        self.bootstrap
            .shared
            .session
            .cancelled
            .store(true, Ordering::Release);
        self.bootstrap.reset_input();
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
        self.bootstrap.stop();
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

