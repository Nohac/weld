//! Frame-paced picking and protocol-neutral client focus publication.

use std::collections::{HashSet, VecDeque};

use bevy::{
    app::{App, PreUpdate},
    camera::visibility::InheritedVisibility,
    ecs::{
        change_detection::DetectChanges,
        resource::Resource,
        schedule::IntoScheduleConfigs,
        system::{Query, Res, ResMut, SystemParam},
        world::World,
    },
    math::{Affine2, Rect, Vec2},
    picking::{
        Pickable, PickingSystems,
        pointer::{PointerId, PointerInteraction, PointerLocation},
    },
    ui::{CalculatedClip, ComputedNode, ComputedUiTargetCamera, UiGlobalTransform, UiStack},
};
use leafwing_input_manager::plugin::InputManagerSystem;

use super::{
    InputSystems,
    raw::{ButtonState, InputPosition, LinuxButtonCode, RawSeatEvent, RawSeatEventKind},
    state::{InputUpdateTime, PendingSeatInput, PointerPositionState},
};
use crate::output::{OutputGeometry, OutputPosition, RendersOutput};
use crate::surface::SurfaceInputNode;
use weld_client::{ClientPointerRoute, ClientPointerRouteUpdate, InputTransform};
use weld_input::PublishedPointerTarget;

/// Surfaces whose local presentation is a read-only view.
#[derive(Resource, Default)]
pub struct LocalInputBlockedSurfaces(pub HashSet<crate::surface::SurfaceId>);

pub(super) fn register(app: &mut App) {
    app.init_resource::<InputEffects>()
        .init_resource::<InputRetirements>()
        .init_resource::<LocalInputBlockedSurfaces>()
        .init_resource::<PointerRoutingState>()
        .add_systems(
            PreUpdate,
            resolve_input_effects
                .in_set(InputSystems::Resolve)
                .in_set(PickingSystems::PostHover)
                .after(InputManagerSystem::Update),
        );
}

#[derive(Resource, Default)]
struct InputEffects(VecDeque<ClientPointerRouteUpdate>);

#[derive(Resource, Default)]
struct InputRetirements(Vec<weld_client::ClientInputRetirement>);

#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedPointer {
    target: Option<ClientPointerRoute>,
}

#[derive(Resource, Default)]
struct PointerRoutingState {
    pointer: PointerPositionState,
    last_sent: Option<ResolvedPointer>,
    pressed_buttons: HashSet<LinuxButtonCode>,
    blocked: HashSet<crate::surface::SurfaceId>,
}

pub(crate) fn take_input_retirements(world: &mut World) -> Vec<weld_client::ClientInputRetirement> {
    world
        .get_resource_mut::<InputRetirements>()
        .map(|mut pending| std::mem::take(&mut pending.0))
        .unwrap_or_default()
}

pub(crate) fn take_input_effects(world: &mut World) -> Vec<ClientPointerRouteUpdate> {
    world
        .get_resource_mut::<InputEffects>()
        .map(|mut effects| effects.0.drain(..).collect())
        .unwrap_or_default()
}

#[derive(SystemParam)]
struct InputPickingQueries<'w, 's> {
    pointers: Query<
        'w,
        's,
        (
            &'static PointerId,
            &'static PointerInteraction,
            &'static PointerLocation,
        ),
    >,
    picked_nodes: Query<
        'w,
        's,
        (
            &'static SurfaceInputNode,
            &'static ComputedNode,
            &'static UiGlobalTransform,
            &'static ComputedUiTargetCamera,
        ),
    >,
    cameras: Query<'w, 's, &'static RendersOutput>,
    output_positions: Query<'w, 's, &'static OutputPosition>,
}

fn resolve_input_effects(
    picking: InputPickingQueries,
    update_time: Res<InputUpdateTime>,
    resources: InputRoutingResources,
    blocked: Res<LocalInputBlockedSurfaces>,
    drag: Option<Res<crate::surface::LocalToplevelDrag>>,
) {
    let InputRoutingResources {
        mut pending,
        mut effects,
        mut routing,
        mut published_target,
        mut retirements,
    } = resources;

    let trace_button = tracing::enabled!(target: "weld_input_diag", tracing::Level::DEBUG)
        && pending
            .0
            .iter()
            .any(|event| matches!(event.event, RawSeatEventKind::PointerButton { .. }));
    if !pending.0.is_empty() {
        replay_input_batch(&mut routing, pending.0.drain(..));
    }
    if blocked.is_changed() {
        retirements
            .0
            .extend(blocked.0.difference(&routing.blocked).map(|surface| {
                weld_client::ClientInputRetirement {
                    surface: *surface,
                    time: update_time.0,
                }
            }));
        routing.blocked.clone_from(&blocked.0);
    }
    if trace_button {
        let picked = picked_pointer_target(
            &picking.pointers,
            &picking.picked_nodes,
            &picking.cameras,
            &picking.output_positions,
        );
        tracing::debug!(
            target: "weld_input_diag",
            time = update_time.0, ?picked,
            published = ?routing.last_sent,
            pressed_buttons = ?routing.pressed_buttons,
            "frame pointer picking after button batch"
        );
    }

    // Client protocol delivery is not performed here. Core retains this
    // frame-published target and independently forwards every raw event using
    // it until a later frame publishes a different target.
    let blocked_grab = routing
        .last_sent
        .and_then(|route| route.target)
        .is_some_and(|route| blocked.0.contains(&route.surface));
    if !routing.pressed_buttons.is_empty() && !blocked_grab && drag.is_none() {
        return;
    }
    if blocked_grab {
        routing.pressed_buttons.clear();
    }
    let picked = picked_pointer_target(
        &picking.pointers,
        &picking.picked_nodes,
        &picking.cameras,
        &picking.output_positions,
    );
    let next_published = routing
        .pointer
        .host_position
        .and_then(|_| picked.map(|picked| picked.entity));
    if published_target.0 != next_published {
        published_target.0 = next_published;
    }
    let target = picked
        .and_then(|picked| picked.surface)
        .filter(|route| !blocked.0.contains(&route.surface));
    let current = routing
        .pointer
        .host_position
        .map(|_| ResolvedPointer { target });
    if let Some(effect) = publish_pointer_focus(
        routing.last_sent,
        current,
        routing.pointer.last_known_position,
        update_time.0,
    ) {
        effects.0.push_back(effect);
        routing.last_sent = current;
    }
}

#[derive(SystemParam)]
struct InputRoutingResources<'w> {
    pending: ResMut<'w, PendingSeatInput>,
    effects: ResMut<'w, InputEffects>,
    routing: ResMut<'w, PointerRoutingState>,
    published_target: ResMut<'w, PublishedPointerTarget>,
    retirements: ResMut<'w, InputRetirements>,
}

fn replay_input_batch(
    routing: &mut PointerRoutingState,
    events: impl IntoIterator<Item = RawSeatEvent>,
) {
    for raw_event in events {
        match raw_event.event {
            RawSeatEventKind::PointerMotion { position, .. } => routing.pointer.apply(position),
            RawSeatEventKind::PointerLeft { position } => {
                routing.pointer.apply(position);
                routing.pointer.clear_host();
            }
            RawSeatEventKind::PointerButton {
                position,
                button,
                state,
            } => {
                if let Some(position) = position {
                    routing.pointer.apply(position);
                }
                match state {
                    ButtonState::Pressed => {
                        routing.pressed_buttons.insert(button);
                    }
                    ButtonState::Released => {
                        routing.pressed_buttons.remove(&button);
                    }
                }
            }
            RawSeatEventKind::PointerAxis { position, .. } => {
                if let Some(position) = position {
                    routing.pointer.apply(position);
                }
            }
            RawSeatEventKind::HostFocusLost => {
                routing.pointer.clear_host();
                routing.pressed_buttons.clear();
            }
            RawSeatEventKind::PointerGesture { .. } | RawSeatEventKind::Keyboard { .. } => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PickedPointerTarget {
    entity: bevy::ecs::entity::Entity,
    surface: Option<ClientPointerRoute>,
}

fn picked_pointer_target(
    pointers: &Query<(&PointerId, &PointerInteraction, &PointerLocation)>,
    picked_nodes: &Query<(
        &SurfaceInputNode,
        &ComputedNode,
        &UiGlobalTransform,
        &ComputedUiTargetCamera,
    )>,
    cameras: &Query<&RendersOutput>,
    output_positions: &Query<&OutputPosition>,
) -> Option<PickedPointerTarget> {
    let (_, interaction, location) = pointers
        .iter()
        .find(|(pointer, _, _)| **pointer == PointerId::Mouse)?;
    location.location()?;
    // The frontmost hit is authoritative. Falling through compositor-owned UI
    // to a client surface below it would leak raw input through decorations and
    // would also hand cursor ownership back to that client during shell grabs.
    let (entity, _) = interaction.iter().next()?;
    let surface = (|| {
        let (surface, node, transform, target_camera) = picked_nodes.get(*entity).ok()?;
        let camera = target_camera.get()?;
        let output = cameras.get(camera).ok()?.0;
        let output_position = output_positions.get(output).ok()?.0;
        surface_input_target(*surface, node, transform, output_position)
    })();
    Some(PickedPointerTarget {
        entity: *entity,
        surface,
    })
}

fn surface_input_target(
    surface: SurfaceInputNode,
    node: &ComputedNode,
    transform: &UiGlobalTransform,
    output_position: bevy::math::Vec2,
) -> Option<ClientPointerRoute> {
    let inverse = transform.try_inverse()?;
    Some(ClientPointerRoute {
        surface: surface.surface,
        layer: surface.layer,
        transform: compositor_to_surface_transform(
            inverse,
            node.size(),
            node.inverse_scale_factor(),
            surface.local_origin,
            output_position,
        ),
    })
}

fn compositor_to_surface_transform(
    inverse: bevy::math::Affine2,
    physical_size: bevy::math::Vec2,
    logical_per_physical: f32,
    local_origin: bevy::math::Vec2,
    output_position: bevy::math::Vec2,
) -> InputTransform {
    let matrix = inverse.matrix2;
    let logical_size = physical_size * logical_per_physical;
    let translation =
        inverse.translation * logical_per_physical + logical_size * 0.5 + local_origin
            - matrix * output_position;
    InputTransform {
        xx: f64::from(matrix.x_axis.x),
        xy: f64::from(matrix.y_axis.x),
        yx: f64::from(matrix.x_axis.y),
        yy: f64::from(matrix.y_axis.y),
        x: f64::from(translation.x),
        y: f64::from(translation.y),
    }
}

/// Conservative compositor-global logical region where pointer motion stays
/// strictly inside the currently focused client [`SurfaceInputNode`] without
/// crossing any occluding UI node or output boundary.
///
/// While subsequent `PointerMotion` events remain inside this region (and no
/// grab, cursor override, shortcut capture, or discrete event is active),
/// `weld-core` can forward motion directly to the client and move the hardware
/// cursor without waking Bevy's policy schedule.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PointerInteriorFastPath {
    rect: Rect,
    occluders: Vec<Rect>,
}

const FAST_PATH_SAFETY_MARGIN: f32 = 0.5;

impl PointerInteriorFastPath {
    pub(crate) fn compute(world: &World) -> Option<Self> {
        if world
            .get_resource::<crate::surface::LocalToplevelDrag>()
            .is_some()
            || crate::cursor::has_cursor_override(world)
        {
            return None;
        }
        let routing = world.get_resource::<PointerRoutingState>()?;
        if !routing.pressed_buttons.is_empty() || routing.pointer.host_position.is_none() {
            return None;
        }
        let route = routing.last_sent?.target?;
        if world
            .get_resource::<LocalInputBlockedSurfaces>()
            .is_some_and(|blocked| blocked.0.contains(&route.surface))
        {
            return None;
        }
        let target_entity = world.get_resource::<PublishedPointerTarget>()?.0?;
        let ui_stack = world.get_resource::<UiStack>()?;

        let target_ref = world.get_entity(target_entity).ok()?;
        let surface_node = target_ref.get::<SurfaceInputNode>()?;
        if surface_node.surface != route.surface || surface_node.layer != route.layer {
            return None;
        }
        if !target_ref
            .get::<InheritedVisibility>()
            .copied()
            .is_some_and(InheritedVisibility::get)
        {
            return None;
        }
        let computed = target_ref.get::<ComputedNode>()?;
        let logical_per_physical = computed.inverse_scale_factor();
        if !logical_per_physical.is_finite() || logical_per_physical <= 0.0 {
            return None;
        }
        let transform = target_ref.get::<UiGlobalTransform>()?;
        let target_camera = target_ref.get::<ComputedUiTargetCamera>()?.get()?;
        let camera_output = world.get::<RendersOutput>(target_camera)?.0;
        let output_position = world.get::<OutputPosition>(camera_output)?.0;
        let output_geometry = world.get::<OutputGeometry>(camera_output)?;

        let mut physical_rect = axis_aligned_node_rect(computed.size(), **transform)?;
        if let Some(clip) = target_ref.get::<CalculatedClip>() {
            physical_rect = intersect_calculated_clip_exact(physical_rect, clip)?;
        }
        let logical_rect = Rect::from_corners(
            output_position + physical_rect.min * logical_per_physical,
            output_position + physical_rect.max * logical_per_physical,
        );
        let output_rect = Rect::from_corners(
            output_position,
            output_position + output_geometry.logical_size(),
        );
        let clamped = intersect_rects(logical_rect, output_rect)?;
        let safe_rect = Rect {
            min: clamped.min + Vec2::splat(FAST_PATH_SAFETY_MARGIN),
            max: clamped.max - Vec2::splat(FAST_PATH_SAFETY_MARGIN),
        };
        if safe_rect.min.x >= safe_rect.max.x || safe_rect.min.y >= safe_rect.max.y {
            return None;
        }

        let mut occluders = Vec::new();
        let mut found_target = false;
        'slices: for uinodes in ui_stack
            .partition
            .iter()
            .rev()
            .map(|range| &ui_stack.uinodes[range.clone()])
        {
            let Some(&first) = uinodes.first() else {
                continue;
            };
            let slice_camera = world
                .get::<ComputedUiTargetCamera>(first)
                .and_then(ComputedUiTargetCamera::get);
            if slice_camera != Some(target_camera) {
                continue;
            }
            for &node_entity in uinodes.iter().rev() {
                if node_entity == target_entity {
                    found_target = true;
                    break 'slices;
                }
                let Ok(node_ref) = world.get_entity(node_entity) else {
                    continue;
                };
                let Some(node) = node_ref.get::<ComputedNode>() else {
                    continue;
                };
                if node.size() == Vec2::ZERO {
                    continue;
                }
                if !node_ref
                    .get::<InheritedVisibility>()
                    .copied()
                    .is_some_and(InheritedVisibility::get)
                {
                    continue;
                }
                if node_ref
                    .get::<Pickable>()
                    .is_some_and(|pickable| !pickable.should_block_lower && !pickable.is_hoverable)
                {
                    continue;
                }
                let Some(node_transform) = node_ref.get::<UiGlobalTransform>() else {
                    continue;
                };
                let Some(mut node_physical) = outer_node_aabb(node.size(), **node_transform) else {
                    return None;
                };
                if let Some(clip) = node_ref.get::<CalculatedClip>() {
                    match tighten_aabb_with_clip(node_physical, clip) {
                        Some(tightened) => node_physical = tightened,
                        None => continue,
                    }
                }
                let node_logical_per_physical = node.inverse_scale_factor();
                if !node_logical_per_physical.is_finite() || node_logical_per_physical <= 0.0 {
                    return None;
                }
                let inflated = Rect {
                    min: output_position + node_physical.min * node_logical_per_physical
                        - Vec2::splat(FAST_PATH_SAFETY_MARGIN),
                    max: output_position
                        + node_physical.max * node_logical_per_physical
                        + Vec2::splat(FAST_PATH_SAFETY_MARGIN),
                };
                if intersect_rects(inflated, safe_rect).is_some() {
                    occluders.push(inflated);
                }
            }
        }
        if !found_target {
            return None;
        }
        Some(Self {
            rect: safe_rect,
            occluders,
        })
    }

    pub(crate) fn contains(&self, position: InputPosition) -> bool {
        if !position.x.is_finite() || !position.y.is_finite() {
            return false;
        }
        let point = Vec2::new(position.x as f32, position.y as f32);
        rect_contains_inclusive(self.rect, point)
            && !self
                .occluders
                .iter()
                .any(|occluder| rect_contains_inclusive(*occluder, point))
    }

    #[cfg(test)]
    pub(crate) fn for_test(rect: Rect, occluders: Vec<Rect>) -> Self {
        Self { rect, occluders }
    }
}

fn is_positive_axis_aligned(transform: Affine2) -> bool {
    let matrix = transform.matrix2;
    transform.is_finite()
        && matrix.x_axis.y.abs() <= f32::EPSILON
        && matrix.y_axis.x.abs() <= f32::EPSILON
        && matrix.x_axis.x > 0.0
        && matrix.y_axis.y > 0.0
}

fn axis_aligned_node_rect(size: Vec2, transform: Affine2) -> Option<Rect> {
    if !size.is_finite() || size.min_element() <= 0.0 || !is_positive_axis_aligned(transform) {
        return None;
    }
    let half = 0.5 * size;
    let min = transform.transform_point2(-half);
    let max = transform.transform_point2(half);
    if min.x >= max.x || min.y >= max.y {
        return None;
    }
    Some(Rect { min, max })
}

fn outer_node_aabb(size: Vec2, transform: Affine2) -> Option<Rect> {
    if !size.is_finite() || !transform.is_finite() {
        return None;
    }
    let half = 0.5 * size;
    let corners = [
        transform.transform_point2(Vec2::new(-half.x, -half.y)),
        transform.transform_point2(Vec2::new(half.x, -half.y)),
        transform.transform_point2(Vec2::new(-half.x, half.y)),
        transform.transform_point2(Vec2::new(half.x, half.y)),
    ];
    let mut min = corners[0];
    let mut max = corners[0];
    for corner in &corners[1..] {
        min = min.min(*corner);
        max = max.max(*corner);
    }
    Some(Rect { min, max })
}

fn intersect_calculated_clip_exact(mut rect: Rect, clip: &CalculatedClip) -> Option<Rect> {
    let CalculatedClip::Rects(rects) = clip else {
        return None;
    };
    for clip_rect in rects {
        if clip_rect.world_to_clip_local.matrix2.determinant().abs() <= f32::EPSILON {
            return None;
        }
        let clip_to_world = clip_rect.world_to_clip_local.inverse();
        if !is_positive_axis_aligned(clip_to_world) {
            return None;
        }
        let world_clip = Rect {
            min: clip_to_world.transform_point2(clip_rect.rect.min),
            max: clip_to_world.transform_point2(clip_rect.rect.max),
        };
        rect = intersect_rects(rect, world_clip)?;
    }
    Some(rect)
}

fn tighten_aabb_with_clip(mut rect: Rect, clip: &CalculatedClip) -> Option<Rect> {
    let CalculatedClip::Rects(rects) = clip else {
        return None;
    };
    for clip_rect in rects {
        if clip_rect.world_to_clip_local.matrix2.determinant().abs() <= f32::EPSILON {
            continue;
        }
        let clip_to_world = clip_rect.world_to_clip_local.inverse();
        if !is_positive_axis_aligned(clip_to_world) {
            continue;
        }
        let world_clip = Rect {
            min: clip_to_world.transform_point2(clip_rect.rect.min),
            max: clip_to_world.transform_point2(clip_rect.rect.max),
        };
        rect = intersect_rects(rect, world_clip)?;
    }
    Some(rect)
}

fn intersect_rects(a: Rect, b: Rect) -> Option<Rect> {
    let min = a.min.max(b.min);
    let max = a.max.min(b.max);
    (min.x < max.x && min.y < max.y).then_some(Rect { min, max })
}

fn rect_contains_inclusive(rect: Rect, point: Vec2) -> bool {
    point.x >= rect.min.x && point.x <= rect.max.x && point.y >= rect.min.y && point.y <= rect.max.y
}

fn publish_pointer_focus(
    previous: Option<ResolvedPointer>,
    current: Option<ResolvedPointer>,
    position: super::raw::InputPosition,
    time: u32,
) -> Option<ClientPointerRouteUpdate> {
    (previous != current).then(|| ClientPointerRouteUpdate {
        route: current.and_then(|pointer| pointer.target),
        position,
        time,
    })
}

#[cfg(test)]
#[path = "routing_tests.rs"]
mod tests;
