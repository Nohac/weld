//! Input-transparent projection of a native toplevel being dragged across outputs.

use bevy::{
    ecs::{
        entity::Entity,
        system::{Commands, Query, Res},
    },
    math::{Rect, Vec2},
    picking::Pickable,
    prelude::{Component, GlobalZIndex, Node, PositionType, UiTargetCamera, UiTransform, px},
};
use weld_app::{
    layer::DRAG_PREVIEW_Z_INDEX,
    output::{OutputCompositionCamera, OutputGeometry, OutputPosition},
    surface::{
        ClientToplevel, LocalToplevelDrag, MappedSurface, PassiveSurfaceNode, SurfaceNode,
        SurfaceView,
    },
};

#[derive(Component)]
pub(super) struct DragProjection(Entity);

pub(super) fn sync(
    mut commands: Commands,
    drag: Option<Res<LocalToplevelDrag>>,
    surfaces: Query<(&ClientToplevel, &MappedSurface)>,
    outputs: Query<(
        Entity,
        &OutputCompositionCamera,
        &OutputPosition,
        &OutputGeometry,
    )>,
    mut projections: Query<(
        Entity,
        &DragProjection,
        &mut SurfaceNode,
        &mut Node,
        &mut UiTargetCamera,
        &mut UiTransform,
    )>,
) {
    let preview = drag.and_then(|drag| drag.0.preview).and_then(|preview| {
        let (_, mapped) = surfaces
            .iter()
            .find(|(client, _)| client.surface == preview.surface)?;
        let size = mapped.visual_size;
        let scale = (Vec2::new(360.0, 240.0) / size).min_element().min(1.0);
        let pointer = Vec2::new(preview.pointer.x as f32, preview.pointer.y as f32);
        let hotspot =
            Vec2::new(preview.offset.0 as f32, preview.offset.1 as f32) - mapped.visual_offset;
        let origin = pointer - hotspot * scale;
        let bounds = Rect::from_corners(origin, origin + size * scale);
        Some((
            preview.surface,
            bounds,
            size,
            UiTransform::from_scale(Vec2::splat(scale)),
        ))
    });
    let mut retained = Vec::new();
    if let Some((surface, bounds, size, transform)) = preview {
        for (output, camera, position, geometry) in &outputs {
            let Some(camera) = camera.entity() else {
                continue;
            };
            let screen = Rect::from_corners(position.0, position.0 + geometry.logical_size());
            if bounds.intersect(screen).is_empty() {
                continue;
            }
            // UI scales about the untransformed node center.
            let location = bounds.center() - size * 0.5 - position.0;
            if let Some((entity, _, mut content, mut node, mut target, mut local_transform)) =
                projections
                    .iter_mut()
                    .find(|(_, projection, ..)| projection.0 == output)
            {
                if content.surface != surface {
                    content.surface = surface;
                }
                let expected_left = px(location.x);
                let expected_top = px(location.y);
                if node.left != expected_left || node.top != expected_top {
                    node.left = expected_left;
                    node.top = expected_top;
                }
                if target.0 != camera {
                    *target = UiTargetCamera(camera);
                }
                if *local_transform != transform {
                    *local_transform = transform;
                }
                retained.push(entity);
            } else {
                commands.spawn((
                    DragProjection(output),
                    PassiveSurfaceNode,
                    transform,
                    SurfaceNode {
                        surface,
                        view: SurfaceView::FullSurface,
                    },
                    Pickable::IGNORE,
                    UiTargetCamera(camera),
                    GlobalZIndex(DRAG_PREVIEW_Z_INDEX),
                    Node {
                        position_type: PositionType::Absolute,
                        left: px(location.x),
                        top: px(location.y),
                        ..Default::default()
                    },
                ));
            }
        }
    }
    for (entity, ..) in &projections {
        if !retained.contains(&entity) {
            commands.entity(entity).despawn();
        }
    }
}
