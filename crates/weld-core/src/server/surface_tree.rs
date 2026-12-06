//! Lock-safe import and protocol-neutral snapshots of one Wayland surface tree.

use std::collections::{HashMap, HashSet};

use anyhow::Context;
use smithay::{
    backend::allocator::{Buffer, format::has_alpha},
    reexports::wayland_server::{
        Resource,
        backend::ObjectId,
        protocol::{wl_buffer::WlBuffer, wl_output, wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Point, Rectangle},
    wayland::{
        compositor::{
            BufferAssignment, Damage, RectangleKind, RegionAttributes, SUBSURFACE_ROLE,
            SubsurfaceCachedState, SurfaceAttributes, TraversalAction, get_parent,
            is_sync_subsurface, with_states, with_surface_tree_upward,
        },
        dmabuf::get_dmabuf,
        drm_syncobj::{DrmSyncPoint, DrmSyncobjCachedState},
        presentation::PresentationFeedbackCachedState,
        viewporter::ViewportCachedState,
    },
};
use tracing::warn;

use crate::surface::{
    LogicalPoint, LogicalSize, SurfaceContentView, SurfaceId, SurfaceInputPlacement,
    SurfaceInputRect, SurfaceLayerId, SurfaceLayerPlacement, SurfaceWindowGeometry,
};

use crate::dmabuf::{PendingWaylandDmabufUse, ShmDamageRect};

use super::dmabuf::{DmabufReleaseStore, signal_release_point};
use super::shm::{
    SurfaceBufferMetadata, buffer_damage_rects, checked_buffer_scale, copy_shm_buffer,
    surface_content_view,
};

#[derive(Debug)]
pub enum PendingSurfaceBufferContent {
    Retained,
    ShmPixels {
        pixels: Vec<u8>,
        damage: Option<Vec<ShmDamageRect>>,
    },
    ImportedDmabuf(PendingWaylandDmabufUse),
}

#[derive(Debug)]
pub struct PendingSurfaceBufferUpdate {
    pub layer: SurfaceLayerId,
    pub width: u32,
    pub height: u32,
    pub content: PendingSurfaceBufferContent,
    pub opaque: bool,
}

#[derive(Debug)]
pub struct PendingSurfaceTreeSnapshot {
    pub(crate) feedback: Vec<(SurfaceLayerId, PresentationFeedbackCachedState)>,
    pub(crate) has_frame_callbacks: bool,
    pub client_mapped: bool,
    pub root: Option<SurfaceLayerPlacement>,
    pub window_geometry: Option<SurfaceWindowGeometry>,
    pub overlays: Vec<SurfaceLayerPlacement>,
    pub inputs: Vec<SurfaceInputPlacement>,
    pub buffers: Vec<PendingSurfaceBufferUpdate>,
}

pub(super) struct SurfaceTreeState {
    shm_only: bool,
    buffers: HashMap<ObjectId, CachedSurfaceBuffer>,
    nodes: Vec<TreeNode>,
    root_geometry: Option<Rectangle<i32, Logical>>,
    next_layer_id: Option<u64>,
    scratch: TreeUpdateScratch,
}

/// Reused between commits; protocol handles and pending uses are drained each turn.
#[derive(Default)]
struct TreeUpdateScratch {
    committed: Vec<CommittedNode>,
    live_ids: HashSet<ObjectId>,
    content_updates: HashMap<ObjectId, PendingSurfaceBufferContent>,
    index_by_id: HashMap<ObjectId, usize>,
    visible: Vec<Option<bool>>,
}

impl Default for SurfaceTreeState {
    fn default() -> Self {
        Self {
            shm_only: false,
            buffers: HashMap::new(),
            nodes: Vec::new(),
            root_geometry: None,
            next_layer_id: Some(1),
            scratch: TreeUpdateScratch::default(),
        }
    }
}

struct CachedSurfaceBuffer {
    layer: SurfaceLayerId,
    metadata: Option<SurfaceBufferMetadata>,
    view: Option<SurfaceContentView>,
    opaque: bool,
    client_mapped: bool,
    dmabuf_buffer: Option<WlBuffer>,
    input: SurfaceInputRegion,
}

struct TreeNode {
    surface: WlSurface,
    object_id: ObjectId,
    parent: Option<ObjectId>,
    position: Point<i32, Logical>,
}

struct CommittedNode {
    node: TreeNode,
    assignment: Option<BufferAssignment>,
    damage: Vec<Damage>,
    release_point: Option<DrmSyncPoint>,
    buffer_scale: i32,
    buffer_transform: wl_output::Transform,
    input_region: InputRegionUpdate,
}

enum InputRegionUpdate {
    Unchanged,
    Changed(Option<RegionAttributes>),
}

/// Effective rectangles depend on region and bounds; region changes invalidate the cache.
#[derive(Default)]
struct SurfaceInputRegion {
    region: Option<RegionAttributes>,
    bounds: Option<Rectangle<i32, Logical>>,
    dirty: bool,
    rects: Vec<Rectangle<i32, Logical>>,
}

impl SurfaceInputRegion {
    fn matches(&self, region: Option<&RegionAttributes>) -> bool {
        match (self.region.as_ref(), region) {
            (None, None) => true,
            (Some(previous), Some(current)) => {
                previous.rects.len() == current.rects.len()
                    && previous.rects.iter().zip(&current.rects).all(
                        |((old_kind, old_rect), (kind, rect))| {
                            old_rect == rect
                                && matches!(
                                    (old_kind, kind),
                                    (RectangleKind::Add, RectangleKind::Add)
                                        | (RectangleKind::Subtract, RectangleKind::Subtract)
                                )
                        },
                    )
            }
            _ => false,
        }
    }

    fn update(&mut self, update: &mut InputRegionUpdate) {
        if let InputRegionUpdate::Changed(region) = update {
            self.region = region.take();
            self.dirty = true;
        }
    }

    fn refresh(&mut self, bounds: Option<Rectangle<i32, Logical>>) {
        if !self.dirty && self.bounds == bounds {
            return;
        }
        self.bounds = bounds;
        self.dirty = false;
        self.rects.clear();
        if let Some(bounds) = bounds {
            if let Some(region) = &self.region {
                self.rects = effective_region(region, bounds);
            } else {
                self.rects.push(bounds);
            }
        }
    }
}

#[derive(Clone)]
struct TraversalContext {
    position: Point<i32, Logical>,
    parent: Option<ObjectId>,
}

impl Default for TraversalContext {
    fn default() -> Self {
        Self {
            position: (0, 0).into(),
            parent: None,
        }
    }
}

impl SurfaceTreeState {
    pub(super) fn shm_only() -> Self {
        Self {
            shm_only: true,
            ..Self::default()
        }
    }
    pub(super) fn should_process_commit(surface: &WlSurface) -> bool {
        !is_sync_subsurface(surface)
    }

    pub(super) fn update(
        &mut self,
        surface_id: SurfaceId,
        root: &WlSurface,
        releases: &mut DmabufReleaseStore,
        root_geometry: Option<Rectangle<i32, Logical>>,
    ) -> PendingSurfaceTreeSnapshot {
        let _update_span = tracing::trace_span!(
            target: crate::PROFILE_TARGET,
            "smithay_surface_tree_update"
        )
        .entered();

        let mut scratch = std::mem::take(&mut self.scratch);
        let mut has_frame_callbacks = false;
        with_surface_tree_upward(
            root,
            TraversalContext::default(),
            |surface, states, context| {
                let position = context.position + surface_offset(states);
                TraversalAction::DoChildren(TraversalContext {
                    position,
                    parent: Some(surface.id()),
                })
            },
            |surface, states, context| {
                let position = context.position + surface_offset(states);
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                let current = attributes.current();
                has_frame_callbacks |= !current.frame_callbacks.is_empty();
                let mut syncobj = states.cached_state.get::<DrmSyncobjCachedState>();
                let syncobj = syncobj.current();
                syncobj.acquire_point = None;
                let release_point = syncobj.release_point.take();
                let input_region = if self
                    .buffers
                    .get(&surface.id())
                    .is_some_and(|cached| cached.input.matches(current.input_region.as_ref()))
                {
                    InputRegionUpdate::Unchanged
                } else {
                    InputRegionUpdate::Changed(current.input_region.clone())
                };
                scratch.committed.push(CommittedNode {
                    node: TreeNode {
                        surface: surface.clone(),
                        object_id: surface.id(),
                        parent: context.parent.clone(),
                        position,
                    },
                    assignment: current.buffer.take(),
                    damage: std::mem::take(&mut current.damage),
                    release_point,
                    buffer_scale: current.buffer_scale,
                    buffer_transform: current.buffer_transform,
                    input_region,
                });
            },
            |_, _, _| true,
        );
        self.root_geometry = root_geometry;

        if scratch.committed.len() == 1 {
            let only_id = &scratch.committed[0].node.object_id;
            self.buffers.retain(|object_id, _| object_id == only_id);
        } else {
            scratch.live_ids.extend(
                scratch
                    .committed
                    .iter()
                    .map(|committed| committed.node.object_id.clone()),
            );
            self.buffers
                .retain(|object_id, _| scratch.live_ids.contains(object_id));
            scratch.live_ids.clear();
        }
        self.nodes.clear();

        for mut committed in scratch.committed.drain(..) {
            self.apply_commit(
                surface_id,
                &mut committed,
                releases,
                &mut scratch.content_updates,
            );
            self.nodes.push(committed.node);
        }
        self.refresh_input_rects(&root.id());
        let snapshot = self.snapshot(
            root.id(),
            has_frame_callbacks,
            &mut scratch.content_updates,
            &mut scratch.index_by_id,
            &mut scratch.visible,
        );
        scratch.content_updates.clear();
        scratch.index_by_id.clear();
        self.scratch = scratch;
        snapshot
    }

    pub(super) fn remove_surface(
        &mut self,
        root: &WlSurface,
        removed: &WlSurface,
    ) -> PendingSurfaceTreeSnapshot {
        let removed_id = removed.id();
        let mut removed_ids = HashSet::from([removed_id.clone()]);
        loop {
            let descendants = self
                .nodes
                .iter()
                .filter(|node| {
                    node.parent
                        .as_ref()
                        .is_some_and(|parent| removed_ids.contains(parent))
                })
                .map(|node| node.object_id.clone())
                .filter(|object_id| !removed_ids.contains(object_id))
                .collect::<Vec<_>>();
            if descendants.is_empty() {
                break;
            }
            removed_ids.extend(descendants);
        }
        self.nodes
            .retain(|node| !removed_ids.contains(&node.object_id));
        self.buffers
            .retain(|object_id, _| !removed_ids.contains(object_id));
        let mut index_by_id = HashMap::new();
        let mut visible = Vec::new();
        self.snapshot(
            root.id(),
            false,
            &mut HashMap::new(),
            &mut index_by_id,
            &mut visible,
        )
    }

    pub(super) fn client_mapped(&self, root: &WlSurface) -> bool {
        self.buffers
            .get(&root.id())
            .is_some_and(|buffer| buffer.client_mapped)
    }

    pub(super) fn scanout_buffer(
        &self,
        layer: SurfaceLayerId,
    ) -> Option<(WlBuffer, wl_output::Transform, bool)> {
        let cached = self
            .buffers
            .values()
            .find(|cached| cached.layer == layer && cached.client_mapped)?;
        let buffer = cached.dmabuf_buffer.as_ref()?;
        if !buffer.is_alive() {
            return None;
        }
        let metadata = cached.metadata?;
        Some((buffer.clone(), metadata.transform, cached.opaque))
    }

    fn apply_commit(
        &mut self,
        surface_id: SurfaceId,
        committed: &mut CommittedNode,
        releases: &mut DmabufReleaseStore,
        content_updates: &mut HashMap<ObjectId, PendingSurfaceBufferContent>,
    ) {
        let object_id = committed.node.object_id.clone();
        if self.layer_for(&object_id).is_none() {
            release_without_sampling(
                committed.assignment.take(),
                committed.release_point.take(),
                "surface layer identity exhaustion",
            );
            warn!(?surface_id, surface = ?object_id, "could not allocate a surface layer id");
            return;
        }
        let cached = self
            .buffers
            .get_mut(&object_id)
            .expect("layer was just inserted");
        cached.input.update(&mut committed.input_region);
        let release_point = retain_release_for_import(
            committed.release_point.take(),
            matches!(
                committed.assignment.as_ref(),
                Some(BufferAssignment::NewBuffer(_))
            ),
            |point| {
                signal_release_point(
                    Some(point),
                    "buffer assignment was superseded before import",
                )
            },
        );

        match committed.assignment.take() {
            Some(BufferAssignment::NewBuffer(buffer)) => {
                let imported = import_buffer(
                    &committed.node.surface,
                    &buffer,
                    &committed.damage,
                    committed.buffer_scale,
                    committed.buffer_transform,
                    release_point,
                    releases,
                    self.shm_only,
                );
                cached.client_mapped = true;
                match imported {
                    Ok(imported) => {
                        let is_dmabuf = matches!(
                            imported.content,
                            PendingSurfaceBufferContent::ImportedDmabuf(_)
                        );
                        cached.metadata = Some(imported.metadata);
                        cached.view = Some(imported.view);
                        cached.opaque = imported.opaque;
                        cached.dmabuf_buffer = is_dmabuf.then_some(buffer);
                        content_updates.insert(object_id, imported.content);
                    }
                    Err(error) => {
                        cached.metadata = None;
                        cached.view = None;
                        cached.dmabuf_buffer = None;
                        warn!(%error, ?surface_id, surface = ?object_id, "could not import a mapped client buffer");
                    }
                }
            }
            Some(BufferAssignment::Removed) => {
                cached.metadata = None;
                cached.view = None;
                cached.client_mapped = false;
                cached.dmabuf_buffer = None;
            }
            None => {
                let Some(previous) = cached.metadata else {
                    return;
                };
                let metadata = match checked_buffer_scale(committed.buffer_scale) {
                    Ok(scale) => SurfaceBufferMetadata {
                        scale,
                        transform: committed.buffer_transform,
                        ..previous
                    },
                    Err(error) => {
                        warn!(%error, ?surface_id, surface = ?object_id, "ignored an invalid client surface scale");
                        return;
                    }
                };
                match with_states(&committed.node.surface, |states| {
                    surface_content_view(states, metadata)
                }) {
                    Ok(view) => {
                        cached.metadata = Some(metadata);
                        cached.view = Some(view);
                    }
                    Err(error) => {
                        warn!(%error, ?surface_id, surface = ?object_id, "ignored an invalid client surface view");
                    }
                }
            }
        }
    }

    fn layer_for(&mut self, object_id: &ObjectId) -> Option<SurfaceLayerId> {
        if let Some(buffer) = self.buffers.get(object_id) {
            return Some(buffer.layer);
        }
        let raw = self.next_layer_id?;
        self.next_layer_id = raw.checked_add(1);
        let layer = SurfaceLayerId::new(raw);
        self.buffers.insert(
            object_id.clone(),
            CachedSurfaceBuffer {
                layer,
                metadata: None,
                view: None,
                opaque: false,
                client_mapped: false,
                dmabuf_buffer: None,
                input: SurfaceInputRegion::default(),
            },
        );
        Some(layer)
    }

    fn snapshot(
        &self,
        root_id: ObjectId,
        has_frame_callbacks: bool,
        content_updates: &mut HashMap<ObjectId, PendingSurfaceBufferContent>,
        index_by_id: &mut HashMap<ObjectId, usize>,
        visible: &mut Vec<Option<bool>>,
    ) -> PendingSurfaceTreeSnapshot {
        let _snapshot_span = tracing::trace_span!(
            target: crate::PROFILE_TARGET,
            "smithay_surface_tree_snapshot"
        )
        .entered();

        let client_mapped = self
            .buffers
            .get(&root_id)
            .is_some_and(|buffer| buffer.client_mapped);
        let root_index = self.nodes.iter().position(|node| node.object_id == root_id);
        self.compute_visibility(index_by_id, visible);
        let (root, window_geometry) = self
            .placement(&root_id, (0, 0).into())
            .map(|root| {
                let (view, origin) = crop_root_view(root.view, self.root_geometry);
                (Some(root), Some(SurfaceWindowGeometry { origin, view }))
            })
            .unwrap_or((None, None));
        let overlays = root_index
            .map(|index| {
                self.nodes[index + 1..]
                    .iter()
                    .enumerate()
                    .filter(|(offset, _)| visible[index + 1 + offset] == Some(true))
                    .filter_map(|(_, node)| self.placement(&node.object_id, node.position))
                    .collect()
            })
            .unwrap_or_default();
        let inputs = root_index
            .map(|index| {
                self.nodes[index..]
                    .iter()
                    .enumerate()
                    .filter(|(offset, _)| visible[index + offset] == Some(true))
                    .filter_map(|(_, node)| self.input_placement(node))
                    .collect()
            })
            .unwrap_or_default();
        let mut buffers = self
            .nodes
            .iter()
            .filter_map(|node| {
                let cached = self.buffers.get(&node.object_id)?;
                let metadata = cached.metadata?;
                cached.view?;
                Some(PendingSurfaceBufferUpdate {
                    layer: cached.layer,
                    width: metadata.width,
                    height: metadata.height,
                    content: content_updates
                        .remove(&node.object_id)
                        .unwrap_or(PendingSurfaceBufferContent::Retained),
                    opaque: cached.opaque,
                })
            })
            .collect::<Vec<_>>();
        buffers.sort_unstable_by_key(|buffer| buffer.layer.raw());
        let mut feedback = Vec::new();
        for (index, node) in self.nodes.iter().enumerate() {
            let pending = with_states(&node.surface, |states| {
                std::mem::take(
                    &mut *states
                        .cached_state
                        .get::<PresentationFeedbackCachedState>()
                        .current(),
                )
            });
            if client_mapped
                && root_index.is_some_and(|root| index >= root)
                && visible[index] == Some(true)
                && !pending.callbacks.is_empty()
                && let Some(buffer) = self.buffers.get(&node.object_id)
            {
                feedback.push((buffer.layer, pending));
            }
        }
        PendingSurfaceTreeSnapshot {
            feedback,
            has_frame_callbacks,
            client_mapped,
            root,
            window_geometry,
            overlays,
            inputs,
            buffers,
        }
    }

    fn input_placement(&self, node: &TreeNode) -> Option<SurfaceInputPlacement> {
        let cached = self.buffers.get(&node.object_id)?;
        cached.view?;
        Some(SurfaceInputPlacement {
            layer: cached.layer,
            position: LogicalPoint::new(node.position.x as f32, node.position.y as f32),
            regions: cached
                .input
                .rects
                .iter()
                .map(|rectangle| SurfaceInputRect {
                    position: LogicalPoint::new(rectangle.loc.x as f32, rectangle.loc.y as f32),
                    size: LogicalSize::new(rectangle.size.w as f32, rectangle.size.h as f32),
                })
                .collect(),
        })
    }

    fn refresh_input_rects(&mut self, root_id: &ObjectId) {
        for node in &self.nodes {
            let Some(cached) = self.buffers.get_mut(&node.object_id) else {
                continue;
            };
            let bounds = cached.view.map(|view| {
                if cached.input.region.is_none() && &node.object_id == root_id {
                    displayed_root_bounds(view, self.root_geometry)
                } else {
                    logical_view_bounds(view)
                }
            });
            cached.input.refresh(bounds);
        }
    }

    pub(super) fn input_surface(
        &self,
        layer: SurfaceLayerId,
        local: Point<f64, Logical>,
    ) -> Option<WlSurface> {
        let local = local.to_i32_floor();
        let node = self.nodes.iter().find(|node| {
            self.buffers.get(&node.object_id).is_some_and(|cached| {
                cached.layer == layer
                    && cached.client_mapped
                    && cached
                        .input
                        .rects
                        .iter()
                        .any(|rectangle| rectangle.contains(local))
            })
        })?;
        node.surface.alive().then(|| node.surface.clone())
    }

    pub(super) fn input_region(
        &self,
        layer: SurfaceLayerId,
    ) -> Option<(&WlSurface, &[Rectangle<i32, Logical>])> {
        let node = self.nodes.iter().find(|node| {
            self.buffers
                .get(&node.object_id)
                .is_some_and(|buffer| buffer.layer == layer && buffer.client_mapped)
        })?;
        let buffer = self.buffers.get(&node.object_id)?;
        node.surface
            .alive()
            .then_some((&node.surface, buffer.input.rects.as_slice()))
    }

    fn placement(
        &self,
        object_id: &ObjectId,
        position: Point<i32, Logical>,
    ) -> Option<SurfaceLayerPlacement> {
        let cached = self.buffers.get(object_id)?;
        let view = cached.view?;
        Some(SurfaceLayerPlacement {
            layer: cached.layer,
            position: (position.x as f32, position.y as f32).into(),
            view,
        })
    }

    fn compute_visibility(
        &self,
        index_by_id: &mut HashMap<ObjectId, usize>,
        visible: &mut Vec<Option<bool>>,
    ) {
        let len = self.nodes.len();
        visible.clear();
        visible.resize(len, None);
        if len == 0 {
            return;
        }
        if len == 1 {
            let node = &self.nodes[0];
            let mapped = self
                .buffers
                .get(&node.object_id)
                .is_some_and(|buffer| buffer.client_mapped);
            visible[0] = Some(mapped && node.parent.is_none());
            return;
        }
        index_by_id.clear();
        for (index, node) in self.nodes.iter().enumerate() {
            index_by_id.insert(node.object_id.clone(), index);
        }
        let mut chain = Vec::new();
        for start in 0..len {
            if visible[start].is_some() {
                continue;
            }
            chain.clear();
            let mut current = Some(start);
            let result = loop {
                let Some(index) = current else {
                    break true;
                };
                if let Some(cached) = visible[index] {
                    break cached;
                }
                if chain.contains(&index) {
                    break false;
                }
                chain.push(index);
                let node = &self.nodes[index];
                if !self
                    .buffers
                    .get(&node.object_id)
                    .is_some_and(|buffer| buffer.client_mapped)
                {
                    break false;
                }
                current = match &node.parent {
                    Some(parent_id) => match index_by_id.get(parent_id).copied() {
                        Some(parent_index) => Some(parent_index),
                        None => {
                            if !self
                                .buffers
                                .get(parent_id)
                                .is_some_and(|buffer| buffer.client_mapped)
                            {
                                break false;
                            }
                            None
                        }
                    },
                    None => None,
                };
            };
            for &index in &chain {
                visible[index] = Some(result);
            }
        }
    }
}

fn logical_view_bounds(view: SurfaceContentView) -> Rectangle<i32, Logical> {
    Rectangle::new(
        (0, 0).into(),
        (
            view.logical_width.ceil() as i32,
            view.logical_height.ceil() as i32,
        )
            .into(),
    )
}

fn displayed_root_bounds(
    view: SurfaceContentView,
    geometry: Option<Rectangle<i32, Logical>>,
) -> Rectangle<i32, Logical> {
    let (displayed, origin) = crop_root_view(view, geometry);
    Rectangle::new(
        (origin.x as i32, origin.y as i32).into(),
        (
            displayed.logical_width.ceil() as i32,
            displayed.logical_height.ceil() as i32,
        )
            .into(),
    )
}

pub(super) fn effective_region(
    region: &RegionAttributes,
    bounds: Rectangle<i32, Logical>,
) -> Vec<Rectangle<i32, Logical>> {
    let mut effective = Vec::new();
    for (kind, rectangle) in &region.rects {
        let Some(rectangle) = bounds.intersection(*rectangle) else {
            continue;
        };
        match kind {
            RectangleKind::Add => effective.push(rectangle),
            RectangleKind::Subtract => {
                effective = Rectangle::subtract_rects_many(effective, [rectangle]);
            }
        }
    }
    effective
}

fn crop_root_view(
    view: SurfaceContentView,
    geometry: Option<Rectangle<i32, Logical>>,
) -> (SurfaceContentView, LogicalPoint) {
    let Some(geometry) = geometry else {
        return (view, LogicalPoint::ZERO);
    };
    let root_width = f64::from(view.logical_width);
    let root_height = f64::from(view.logical_height);
    let left = f64::from(geometry.loc.x).max(0.0);
    let top = f64::from(geometry.loc.y).max(0.0);
    let right = (f64::from(geometry.loc.x) + f64::from(geometry.size.w)).min(root_width);
    let bottom = (f64::from(geometry.loc.y) + f64::from(geometry.size.h)).min(root_height);
    if right <= left || bottom <= top {
        return (view, LogicalPoint::ZERO);
    }
    if left == 0.0 && top == 0.0 && right == root_width && bottom == root_height {
        return (view, LogicalPoint::ZERO);
    }

    let source_left = f64::from(view.source_x);
    let source_top = f64::from(view.source_y);
    let source_right = f64::from(view.source_x + view.source_width);
    let source_bottom = f64::from(view.source_y + view.source_height);
    let scale_x = f64::from(view.source_width) / root_width;
    let scale_y = f64::from(view.source_height) / root_height;
    let cropped_left = (source_left + left * scale_x).clamp(source_left, source_right);
    let cropped_top = (source_top + top * scale_y).clamp(source_top, source_bottom);
    let cropped_right = (source_left + right * scale_x).clamp(cropped_left, source_right);
    let cropped_bottom = (source_top + bottom * scale_y).clamp(cropped_top, source_bottom);
    let source_x = cropped_left as f32;
    let source_y = cropped_top as f32;
    let source_width = ((cropped_right - cropped_left) as f32)
        .min((view.source_x + view.source_width - source_x).max(0.0));
    let source_height = ((cropped_bottom - cropped_top) as f32)
        .min((view.source_y + view.source_height - source_y).max(0.0));
    if source_width <= 0.0 || source_height <= 0.0 {
        return (view, LogicalPoint::ZERO);
    }

    (
        SurfaceContentView {
            source_x,
            source_y,
            source_width,
            source_height,
            logical_width: (right - left) as f32,
            logical_height: (bottom - top) as f32,
        },
        LogicalPoint::new(left as f32, top as f32),
    )
}

pub(super) fn owning_root(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

pub(super) fn collect_surfaces(root: &WlSurface) -> Vec<WlSurface> {
    let mut surfaces = Vec::new();
    with_surface_tree_upward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |surface, _, _| surfaces.push(surface.clone()),
        |_, _, _| true,
    );
    surfaces
}

fn surface_offset(states: &smithay::wayland::compositor::SurfaceData) -> Point<i32, Logical> {
    if states.role != Some(SUBSURFACE_ROLE) {
        return (0, 0).into();
    }
    states
        .cached_state
        .get::<SubsurfaceCachedState>()
        .current()
        .location
}

struct ImportedBuffer {
    metadata: SurfaceBufferMetadata,
    view: SurfaceContentView,
    content: PendingSurfaceBufferContent,
    opaque: bool,
}

fn import_buffer(
    surface: &WlSurface,
    buffer: &WlBuffer,
    damage: &[Damage],
    buffer_scale: i32,
    buffer_transform: wl_output::Transform,
    release_point: Option<DrmSyncPoint>,
    releases: &mut DmabufReleaseStore,
    shm_only: bool,
) -> anyhow::Result<ImportedBuffer> {
    if let Ok(dmabuf) = get_dmabuf(buffer).cloned() {
        if shm_only {
            buffer.release();
            signal_release_point(release_point, "SHM-only consumer declined DMA-BUF");
            anyhow::bail!("surface consumer requires SHM buffers");
        }
        let registered_release_point = release_point.clone();
        let imported = (|| {
            let size = dmabuf.size();
            let width = u32::try_from(size.w).context("negative DMA-BUF width")?;
            let height = u32::try_from(size.h).context("negative DMA-BUF height")?;
            tracing::trace!(target: "weld_surface_diag", surface = ?surface.id(), width, height, buffer_kind = "dma-buf", "importing client buffer");
            let metadata = SurfaceBufferMetadata {
                width,
                height,
                scale: checked_buffer_scale(buffer_scale)?,
                transform: buffer_transform,
            };
            let view = with_states(surface, |states| surface_content_view(states, metadata))?;
            let release = releases
                .register(buffer.clone(), registered_release_point)
                .context("DMA-BUF release identity space is exhausted")?;
            Ok(ImportedBuffer {
                metadata,
                view,
                content: PendingSurfaceBufferContent::ImportedDmabuf(PendingWaylandDmabufUse::new(
                    dmabuf.clone(),
                    release,
                )),
                opaque: !has_alpha(dmabuf.format().code),
            })
        })();
        if imported.is_err() {
            signal_release_point(release_point, "rejected client DMA-BUF import");
            buffer.release();
        }
        return imported;
    }

    signal_release_point(
        release_point,
        "non-DMA-BUF buffer carrying an explicit release point",
    );
    let copied = match copy_shm_buffer(buffer) {
        Ok(copied) => copied,
        Err(error) => {
            buffer.release();
            return Err(error);
        }
    };
    buffer.release();
    tracing::trace!(target: "weld_surface_diag", surface = ?surface.id(), width = copied.width, height = copied.height, buffer_kind = "shm", "importing client buffer");
    let metadata = SurfaceBufferMetadata {
        width: copied.width,
        height: copied.height,
        scale: checked_buffer_scale(buffer_scale)?,
        transform: buffer_transform,
    };
    let (view, has_viewport) = with_states(surface, |states| {
        let view = surface_content_view(states, metadata)?;
        let viewport = *states.cached_state.get::<ViewportCachedState>().current();
        let has_viewport = viewport.src.is_some() || viewport.dst.is_some();
        Ok::<_, anyhow::Error>((view, has_viewport))
    })?;
    let damage = buffer_damage_rects(damage, metadata, has_viewport);
    Ok(ImportedBuffer {
        metadata,
        view,
        content: PendingSurfaceBufferContent::ShmPixels {
            pixels: copied.bgra_pixels,
            damage,
        },
        opaque: copied.opaque,
    })
}

pub(super) fn release_untracked_surface_tree(root: &WlSurface) {
    with_surface_tree_upward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, states, _| {
            let assignment = states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer
                .take();
            let mut syncobj = states.cached_state.get::<DrmSyncobjCachedState>();
            let syncobj = syncobj.current();
            syncobj.acquire_point = None;
            let release_point = syncobj.release_point.take();
            release_without_sampling(assignment, release_point, "untracked surface commit");
        },
        |_, _, _| true,
    );
}

// A synchronized assignment may be superseded while its release point remains
// cached. Only a new buffer transfers that point to an imported buffer lease.
fn retain_release_for_import<T>(
    point: Option<T>,
    new_buffer: bool,
    signal: impl FnOnce(T),
) -> Option<T> {
    if new_buffer {
        point
    } else {
        if let Some(point) = point {
            signal(point);
        }
        None
    }
}

fn release_without_sampling(
    assignment: Option<BufferAssignment>,
    release_point: Option<DrmSyncPoint>,
    reason: &'static str,
) {
    if let Some(BufferAssignment::NewBuffer(buffer)) = assignment {
        buffer.release();
    }
    signal_release_point(release_point, reason);
}

#[cfg(test)]
mod tests {
    use super::{
        InputRegionUpdate, SurfaceInputRegion, crop_root_view, displayed_root_bounds,
        effective_region, retain_release_for_import,
    };
    use crate::surface::{LogicalPoint, SurfaceContentView};
    use smithay::{
        utils::Rectangle,
        wayland::compositor::{RectangleKind, RegionAttributes},
    };

    #[test]
    fn unchanged_input_region_reuses_effective_rectangles() {
        let bounds = Rectangle::new((0, 0).into(), (100, 80).into());
        let region = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, bounds),
                (
                    RectangleKind::Subtract,
                    Rectangle::new((20, 10).into(), (30, 40).into()),
                ),
            ],
        };
        let mut input = SurfaceInputRegion::default();
        input.update(&mut InputRegionUpdate::Changed(Some(region.clone())));
        input.refresh(Some(bounds));
        assert_eq!(input.rects, effective_region(&region, bounds));
        let storage = input.rects.as_ptr();
        for _ in 0..100 {
            assert!(input.matches(Some(&region)));
            input.update(&mut InputRegionUpdate::Unchanged);
            input.refresh(Some(bounds));
            assert_eq!(input.rects.as_ptr(), storage);
            assert!(!input.dirty);
        }
    }

    #[test]
    fn region_cache_distinguishes_order_operations_and_default_input() {
        let bounds = Rectangle::new((0, 0).into(), (100, 80).into());
        let mut region = RegionAttributes {
            rects: vec![(RectangleKind::Add, bounds)],
        };
        let mut input = SurfaceInputRegion::default();
        input.update(&mut InputRegionUpdate::Changed(Some(region.clone())));
        input.refresh(Some(bounds));
        assert_eq!(input.rects, [bounds]);
        region.rects[0].0 = RectangleKind::Subtract;
        assert!(!input.matches(Some(&region)));
        input.update(&mut InputRegionUpdate::Changed(Some(region.clone())));
        input.refresh(Some(bounds));
        assert!(input.rects.is_empty());

        region.rects.push((RectangleKind::Add, bounds));
        input.update(&mut InputRegionUpdate::Changed(Some(region.clone())));
        input.refresh(Some(bounds));
        assert_eq!(input.rects, [bounds]);
        region.rects.reverse();
        assert!(!input.matches(Some(&region)));
        input.update(&mut InputRegionUpdate::Changed(Some(region)));
        input.refresh(Some(bounds));
        assert!(input.rects.is_empty());

        input.update(&mut InputRegionUpdate::Changed(Some(
            RegionAttributes::default(),
        )));
        input.refresh(Some(bounds));
        assert!(input.rects.is_empty());
        assert!(!input.matches(None));
        input.update(&mut InputRegionUpdate::Changed(None));
        input.refresh(Some(bounds));
        assert!(input.matches(None));
        assert_eq!(input.rects, [bounds]);
    }

    #[test]
    fn input_bounds_refresh_after_crop_resize_unmap_and_remap() {
        let bounds = Rectangle::new((5, 10).into(), (100, 80).into());
        let resized = Rectangle::new((15, 20).into(), (60, 40).into());
        let mut input = SurfaceInputRegion::default();
        input.refresh(Some(bounds));
        assert_eq!(input.rects, [bounds]);
        input.refresh(Some(resized));
        assert_eq!(input.rects, [resized]);
        input.refresh(None);
        assert!(input.rects.is_empty());
        let region = RegionAttributes {
            rects: vec![(RectangleKind::Add, bounds)],
        };
        input.update(&mut InputRegionUpdate::Changed(Some(region)));
        input.refresh(None);
        assert!(input.rects.is_empty());
        input.refresh(Some(resized));
        assert_eq!(input.rects, [resized]);
        input.refresh(Some(bounds));
        assert_eq!(input.rects, [bounds]);
    }

    #[test]
    fn explicit_release_points_are_retained_only_for_new_buffer_imports() {
        for (assignment, new_buffer) in [
            ("new buffer", true),
            ("removed", false),
            ("no assignment", false),
        ] {
            for point in [None, Some(7)] {
                let mut signalled = None;
                let retained = retain_release_for_import(point, new_buffer, |point| {
                    assert!(signalled.is_none(), "release must occur only once");
                    signalled = Some(point);
                });
                assert_eq!(
                    retained,
                    if new_buffer { point } else { None },
                    "{assignment}"
                );
                assert_eq!(
                    signalled,
                    if new_buffer { None } else { point },
                    "{assignment}"
                );
            }
        }
    }

    #[test]
    fn identity_window_geometry_preserves_the_view_exactly() {
        let view = SurfaceContentView {
            source_x: 7.0,
            source_y: 9.0,
            source_width: 1919.0,
            source_height: 1079.0,
            logical_width: 853.0,
            logical_height: 479.0,
        };

        let (cropped, origin) =
            crop_root_view(view, Some(Rectangle::new((0, 0).into(), (853, 479).into())));

        assert_eq!(cropped, view);
        assert_eq!(origin, LogicalPoint::ZERO);
    }

    #[test]
    fn window_geometry_crops_scaled_source_and_records_surface_origin() {
        let view = SurfaceContentView {
            source_x: 4.0,
            source_y: 8.0,
            source_width: 1600.0,
            source_height: 1200.0,
            logical_width: 800.0,
            logical_height: 600.0,
        };

        let (cropped, origin) = crop_root_view(
            view,
            Some(Rectangle::new((20, 30).into(), (760, 540).into())),
        );

        assert_eq!(origin, LogicalPoint::new(20.0, 30.0));
        assert_eq!(cropped.source_x, 44.0);
        assert_eq!(cropped.source_y, 68.0);
        assert_eq!(cropped.source_width, 1520.0);
        assert_eq!(cropped.source_height, 1080.0);
        assert_eq!(cropped.logical_width, 760.0);
        assert_eq!(cropped.logical_height, 540.0);
    }

    #[test]
    fn ordered_input_region_subtraction_is_clipped_to_the_surface() {
        let region = RegionAttributes {
            rects: vec![
                (
                    RectangleKind::Add,
                    Rectangle::new((-10, -10).into(), (120, 120).into()),
                ),
                (
                    RectangleKind::Subtract,
                    Rectangle::new((25, 25).into(), (50, 50).into()),
                ),
            ],
        };

        let effective = effective_region(&region, Rectangle::new((0, 0).into(), (100, 100).into()));

        assert!(
            effective
                .iter()
                .all(|rectangle| !rectangle.contains((50, 50)))
        );
        assert!(
            effective
                .iter()
                .any(|rectangle| rectangle.contains((10, 10)))
        );
        assert!(effective.iter().all(|rectangle| {
            rectangle.loc.x >= 0
                && rectangle.loc.y >= 0
                && rectangle.loc.x + rectangle.size.w <= 100
                && rectangle.loc.y + rectangle.size.h <= 100
        }));
    }

    #[test]
    fn explicit_root_input_can_extend_outside_the_displayed_window_geometry() {
        let bounds = Rectangle::new((0, 0).into(), (688, 528).into());
        let geometry = Rectangle::new((24, 21).into(), (640, 480).into());
        let explicit = RegionAttributes {
            rects: vec![(
                RectangleKind::Add,
                Rectangle::new((14, 11).into(), (660, 500).into()),
            )],
        };

        let regions = effective_region(&explicit, bounds);
        let implicit = displayed_root_bounds(
            SurfaceContentView {
                source_x: 0.0,
                source_y: 0.0,
                source_width: 688.0,
                source_height: 528.0,
                logical_width: 688.0,
                logical_height: 528.0,
            },
            Some(geometry),
        );

        assert!(regions.iter().any(|region| region.contains((14, 11))));
        assert!(!implicit.contains((14, 11)));
    }
}
