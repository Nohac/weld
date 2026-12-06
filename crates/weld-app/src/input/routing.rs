//! Frame-paced picking and protocol-neutral client focus publication.

use std::collections::{HashSet, VecDeque};

use bevy::{
    app::{App, PreUpdate},
    ecs::{
        change_detection::DetectChanges,
        resource::Resource,
        schedule::IntoScheduleConfigs,
        system::{Query, Res, ResMut, SystemParam},
        world::World,
    },
    picking::{
        PickingSystems,
        pointer::{PointerId, PointerInteraction, PointerLocation},
    },
    ui::{ComputedNode, ComputedUiTargetCamera, UiGlobalTransform},
};
use leafwing_input_manager::plugin::InputManagerSystem;

use super::{
    InputSystems,
    raw::{ButtonState, LinuxButtonCode, RawSeatEvent, RawSeatEventKind},
    state::{InputUpdateTime, PendingSeatInput, PointerPositionState},
};
use crate::output::{OutputPosition, RendersOutput};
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
mod tests {
    use std::f32::consts::FRAC_PI_2;

    use bevy::math::{Affine2, Vec2};

    use super::*;
    use crate::surface::{SurfaceId, SurfaceLayerId};

    fn target(transform: InputTransform) -> ClientPointerRoute {
        ClientPointerRoute {
            surface: SurfaceId::for_test(1),
            layer: SurfaceLayerId::new(2),
            transform,
        }
    }

    fn assert_position_close(actual: super::super::raw::InputPosition, expected: Vec2) {
        assert!((actual.x - f64::from(expected.x)).abs() < 0.0001);
        assert!((actual.y - f64::from(expected.y)).abs() < 0.0001);
    }

    #[test]
    fn affine_mapping_converts_compositor_global_logical_to_surface_local() {
        let physical_size = Vec2::new(240.0, 120.0);
        let local_origin = Vec2::new(7.0, 11.0);
        for logical_per_physical in [1.0, 0.8] {
            for output_position in [Vec2::ZERO, Vec2::new(0.0, 1_080.0)] {
                for global in [
                    Affine2::IDENTITY,
                    Affine2::from_translation(Vec2::new(80.0, -25.0)),
                    Affine2::from_scale_angle_translation(
                        Vec2::new(1.25, 0.75),
                        FRAC_PI_2,
                        Vec2::new(320.0, 180.0),
                    ),
                ] {
                    let local_centered = Vec2::new(24.0, -18.0);
                    let target_physical = global.transform_point2(local_centered);
                    let compositor_global =
                        output_position + target_physical * logical_per_physical;
                    let transform = compositor_to_surface_transform(
                        global.inverse(),
                        physical_size,
                        logical_per_physical,
                        local_origin,
                        output_position,
                    );
                    let actual = transform.transform(super::super::raw::InputPosition::new(
                        f64::from(compositor_global.x),
                        f64::from(compositor_global.y),
                    ));
                    let expected = local_centered * logical_per_physical
                        + physical_size * logical_per_physical * 0.5
                        + local_origin;
                    assert_position_close(actual, expected);
                }
            }
        }
    }

    #[test]
    fn stationary_pointer_republishes_a_changed_surface_transform() {
        let previous = Some(ResolvedPointer {
            target: Some(target(InputTransform::IDENTITY)),
        });
        let mut moved = InputTransform::IDENTITY;
        moved.x = -40.0;
        let current = Some(ResolvedPointer {
            target: Some(target(moved)),
        });

        assert!(
            publish_pointer_focus(
                previous,
                current,
                super::super::raw::InputPosition::new(100.0, 80.0),
                12,
            )
            .is_some()
        );
    }

    #[test]
    fn unchanged_pointer_routing_does_not_mark_published_target_dirty() {
        let mut world = World::new();
        world.init_resource::<InputUpdateTime>();
        world.init_resource::<PendingSeatInput>();
        world.init_resource::<InputEffects>();
        world.init_resource::<PointerRoutingState>();
        world.init_resource::<PublishedPointerTarget>();
        world.init_resource::<InputRetirements>();
        world.init_resource::<LocalInputBlockedSurfaces>();

        let mut schedule = bevy::ecs::schedule::Schedule::default();
        schedule.add_systems(resolve_input_effects);
        schedule.run(&mut world);
        world.clear_trackers();

        schedule.run(&mut world);
        assert!(
            !world
                .get_resource_ref::<PublishedPointerTarget>()
                .expect("published target")
                .is_changed(),
            "unchanged pointer routing must not bump PublishedPointerTarget change tick"
        );
        assert!(
            !world
                .get_resource_ref::<PendingSeatInput>()
                .expect("pending input")
                .is_changed(),
            "empty pending input must not bump PendingSeatInput change tick"
        );
    }
}
