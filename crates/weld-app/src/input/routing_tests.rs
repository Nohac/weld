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
                let compositor_global = output_position + target_physical * logical_per_physical;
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

fn fast_path_app() -> (App, bevy::ecs::entity::Entity, bevy::ecs::entity::Entity) {
    use bevy::{
        app::{HierarchyPropagatePlugin, PostUpdate, PropagateSet, Update},
        camera::Camera,
        ui::{Node, UiScale, UiTargetCamera, update::propagate_ui_target_cameras},
    };

    let mut app = App::new();
    app.init_resource::<UiScale>()
        .add_plugins(HierarchyPropagatePlugin::<ComputedUiTargetCamera>::new(
            PostUpdate,
        ))
        .configure_sets(
            PostUpdate,
            PropagateSet::<ComputedUiTargetCamera>::default(),
        )
        .add_systems(Update, propagate_ui_target_cameras);

    let output = app
        .world_mut()
        .spawn((
            OutputPosition(Vec2::new(100.0, 50.0)),
            OutputGeometry::new(weld_core::surface::Extent::new(1920, 1080), 2.0),
        ))
        .id();
    let camera = app
        .world_mut()
        .spawn((Camera::default(), RendersOutput(output)))
        .id();
    let surface_id = SurfaceId::for_test(7);
    let layer_id = SurfaceLayerId::new(1);

    let mut target_node = ComputedNode::default();
    target_node.size = Vec2::new(800.0, 600.0);
    target_node.inverse_scale_factor = 0.5;
    let target_entity = app
        .world_mut()
        .spawn((
            Node::default(),
            SurfaceInputNode {
                surface: surface_id,
                layer: layer_id,
                local_origin: Vec2::ZERO,
            },
            target_node,
            UiGlobalTransform::from(Affine2::from_translation(Vec2::new(500.0, 400.0))),
            UiTargetCamera(camera),
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let mut routing = PointerRoutingState::default();
    routing.pointer.apply(InputPosition::new(300.0, 200.0));
    routing.last_sent = Some(ResolvedPointer {
        target: Some(ClientPointerRoute {
            surface: surface_id,
            layer: layer_id,
            transform: InputTransform::IDENTITY,
        }),
    });
    app.insert_resource(routing);
    app.insert_resource(PublishedPointerTarget(Some(target_entity)));
    app.insert_resource(LocalInputBlockedSurfaces::default());
    app.insert_resource(UiStack {
        uinodes: vec![target_entity],
        partition: vec![0..1],
    });
    app.update();
    (app, camera, target_entity)
}

#[test]
fn fast_path_computes_inset_rect_and_excludes_front_occluders() {
    use bevy::ui::{Node, UiTargetCamera};
    let (mut app, camera, target_entity) = fast_path_app();

    let mut occluder_node = ComputedNode::default();
    occluder_node.size = Vec2::new(100.0, 100.0);
    occluder_node.inverse_scale_factor = 0.5;
    // Centered at physical (400, 300) => physical [350..450, 250..350]
    // Logical on output (100, 50) at scale 2.0 => [275..325, 175..225]
    let occluder = app
        .world_mut()
        .spawn((
            Node::default(),
            occluder_node,
            UiGlobalTransform::from(Affine2::from_translation(Vec2::new(400.0, 300.0))),
            UiTargetCamera(camera),
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let mut ignored_node = ComputedNode::default();
    ignored_node.size = Vec2::new(100.0, 100.0);
    ignored_node.inverse_scale_factor = 0.5;
    // Pickable::IGNORE in front must not carve out an occluder
    let ignored = app
        .world_mut()
        .spawn((
            Node::default(),
            ignored_node,
            UiGlobalTransform::from(Affine2::from_translation(Vec2::new(600.0, 300.0))),
            UiTargetCamera(camera),
            InheritedVisibility::VISIBLE,
            Pickable::IGNORE,
        ))
        .id();

    app.insert_resource(UiStack {
        uinodes: vec![target_entity, occluder, ignored],
        partition: vec![0..3],
    });
    app.update();

    let fast_path = PointerInteriorFastPath::compute(app.world()).expect("valid fast path");
    // Target physical: [100..900, 100..700] => logical [150..550, 100..400], inset 0.5
    assert!(fast_path.contains(InputPosition::new(151.0, 101.0)));
    assert!(!fast_path.contains(InputPosition::new(150.2, 101.0)));
    assert!(!fast_path.contains(InputPosition::new(300.0, 200.0)));
    // Ignored node at physical 600, 300 => logical (400, 200) stays inside fast path
    assert!(fast_path.contains(InputPosition::new(400.0, 200.0)));
}

#[test]
fn fast_path_disables_on_button_grab_or_blocked_surface() {
    let (mut app, _, _) = fast_path_app();
    assert!(PointerInteriorFastPath::compute(app.world()).is_some());

    app.world_mut()
        .resource_mut::<PointerRoutingState>()
        .pressed_buttons
        .insert(LinuxButtonCode(0x110));
    assert!(PointerInteriorFastPath::compute(app.world()).is_none());
    app.world_mut()
        .resource_mut::<PointerRoutingState>()
        .pressed_buttons
        .clear();
    assert!(PointerInteriorFastPath::compute(app.world()).is_some());

    app.world_mut()
        .resource_mut::<LocalInputBlockedSurfaces>()
        .0
        .insert(SurfaceId::for_test(7));
    assert!(PointerInteriorFastPath::compute(app.world()).is_none());
}
