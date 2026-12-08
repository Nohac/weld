//! Screen-space alignment applied between UI layout and clipping.

use bevy::{
    app::{App, Plugin, PostUpdate},
    ecs::{
        component::Component,
        entity::Entity,
        hierarchy::{ChildOf, Children},
        lifecycle::RemovedComponents,
        query::{Added, Changed, Has, Or, With},
        schedule::{IntoScheduleConfigs, SystemSet},
        system::{Local, ParamSet, Query},
    },
    math::{Affine2, Vec2},
    ui::{CalculatedClip, ComputedNode, Node, UiGlobalTransform, UiSystems},
};

/// Aligns an axis-aligned UI node's top-left corner to physical display pixels.
///
/// Attach to the content that needs a stable pixel origin. Its descendants follow
/// the adjustment, while ancestors retain their continuous layout and motion.
/// Rotated, sheared, and reflected nodes retain their authored transform.
#[derive(Component, Clone, Copy, Debug, Default)]
#[require(Node)]
pub struct PixelSnap;

/// Aligns only this node's painted bounds and inherited clips after layout.
/// Descendant text and controls retain their independently computed transforms.
#[derive(Component, Clone, Copy, Debug, Default)]
#[require(Node)]
pub struct PixelSnapPaint;

/// Exact physical extent supplied by a presenter that knows its raster dimensions.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PixelSnapSize(pub Option<Vec2>);

/// Post-layout snapping completes before Bevy calculates clipping rectangles.
#[derive(SystemSet, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PixelSnapSystems;

/// Paint bounds and clips are aligned before surface masks are resolved.
#[derive(SystemSet, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PixelSnapPaintSystems;

/// Installs screen-space snapping for [`PixelSnap`] nodes.
pub struct PixelSnapPlugin;

impl Plugin for PixelSnapPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            PostUpdate,
            snap_nodes
                .in_set(PixelSnapSystems)
                .after(UiSystems::Layout)
                .before(UiSystems::PostLayout),
        )
        .add_systems(
            PostUpdate,
            snap_paint
                .in_set(PixelSnapPaintSystems)
                .after(UiSystems::PostLayout),
        );
    }
}

type SnappedPaintNodes<'w, 's> = Query<
    'w,
    's,
    (&'static ComputedNode, &'static mut UiGlobalTransform),
    (
        With<PixelSnapPaint>,
        Or<(
            Added<PixelSnapPaint>,
            Changed<ComputedNode>,
            Changed<UiGlobalTransform>,
        )>,
    ),
>;

type SnappedClipNodes<'w, 's> = Query<
    'w,
    's,
    &'static mut CalculatedClip,
    (
        Or<(With<PixelSnap>, With<PixelSnapPaint>)>,
        Or<(
            Added<PixelSnap>,
            Added<PixelSnapPaint>,
            Changed<CalculatedClip>,
        )>,
    ),
>;

fn snap_paint(mut paints: SnappedPaintNodes, mut clips: SnappedClipNodes) {
    for (node, mut transform) in &mut paints {
        if let Some((minimum, maximum)) =
            aligned_bounds(**transform, -0.5 * node.size(), 0.5 * node.size())
        {
            let next = snapped_transform(**transform, node.size(), Some(maximum - minimum));
            if next != **transform {
                *transform = next.into();
            }
        }
    }
    for mut clip in &mut clips {
        if clip_needs_alignment(&clip) {
            align_clip_in_place(&mut clip);
        }
    }
}

pub(crate) fn align_clip_in_place(clip: &mut CalculatedClip) {
    if !clip_needs_alignment(clip) {
        return;
    }
    if let CalculatedClip::Rects(rects) = clip {
        for rect in rects {
            if rect.world_to_clip_local.matrix2.determinant() == 0.0 {
                continue;
            }
            let inverse = rect.world_to_clip_local.inverse();
            if let Some((minimum, maximum)) = aligned_bounds(inverse, rect.rect.min, rect.rect.max)
            {
                rect.rect.min = rect.world_to_clip_local.transform_point2(minimum);
                rect.rect.max = rect.world_to_clip_local.transform_point2(maximum);
            }
        }
    }
}

pub(crate) fn clip_needs_alignment(clip: &CalculatedClip) -> bool {
    let CalculatedClip::Rects(rects) = clip else {
        return false;
    };
    rects.iter().any(|rect| {
        if rect.world_to_clip_local.matrix2.determinant() == 0.0 {
            return false;
        }
        let inverse = rect.world_to_clip_local.inverse();
        aligned_bounds(inverse, rect.rect.min, rect.rect.max).is_some_and(|(minimum, maximum)| {
            let next_min = rect.world_to_clip_local.transform_point2(minimum);
            let next_max = rect.world_to_clip_local.transform_point2(maximum);
            next_min != rect.rect.min || next_max != rect.rect.max
        })
    })
}

fn aligned_bounds(transform: Affine2, minimum: Vec2, maximum: Vec2) -> Option<(Vec2, Vec2)> {
    let matrix = transform.matrix2;
    if !transform.is_finite()
        || !minimum.is_finite()
        || !maximum.is_finite()
        || matrix.x_axis.y.abs() > f32::EPSILON
        || matrix.y_axis.x.abs() > f32::EPSILON
        || matrix.x_axis.x <= 0.0
        || matrix.y_axis.y <= 0.0
    {
        return None;
    }
    let minimum = transform.transform_point2(minimum).round();
    let maximum = transform.transform_point2(maximum).round();
    ((maximum - minimum).min_element() > 0.0).then_some((minimum, maximum))
}

type SnapNodes<'w, 's> = Query<
    'w,
    's,
    (
        &'static ComputedNode,
        &'static mut UiGlobalTransform,
        Has<PixelSnap>,
        Option<&'static PixelSnapSize>,
    ),
>;

type SnapLayoutChanges<'w, 's> = Query<
    'w,
    's,
    (),
    Or<(
        Added<PixelSnap>,
        Changed<ComputedNode>,
        Changed<UiGlobalTransform>,
        Changed<PixelSnapSize>,
        Changed<Children>,
    )>,
>;

fn snap_nodes(
    marked: Query<Entity, With<PixelSnap>>,
    parents: Query<&ChildOf>,
    children: Query<&Children>,
    mut queries: ParamSet<(SnapLayoutChanges, SnapNodes)>,
    mut removed_sizes: RemovedComponents<PixelSnapSize>,
    mut pending: Local<Vec<(Entity, Affine2)>>,
) {
    let removed = removed_sizes.read().next().is_some();
    if !removed && queries.p0().is_empty() {
        return;
    }
    let mut nodes = queries.p1();
    for root in &marked {
        if parents
            .iter_ancestors(root)
            .any(|parent| marked.contains(parent))
        {
            continue;
        }
        pending.push((root, Affine2::IDENTITY));
        while let Some((entity, mut correction)) = pending.pop() {
            if let Ok((node, mut transform, snap, target)) = nodes.get_mut(entity) {
                let original = **transform;
                let inherited = correction * original;
                let adjusted = if snap {
                    snapped_transform(inherited, node.size(), target.and_then(|target| target.0))
                } else {
                    inherited
                };
                if adjusted != inherited && original.matrix2.determinant().abs() > f32::EPSILON {
                    correction = adjusted * original.inverse();
                }
                if adjusted != original {
                    *transform = adjusted.into();
                }
            }
            if let Ok(children) = children.get(entity) {
                pending.extend(children.iter().map(|child| (*child, correction)));
            }
        }
    }
}

fn snapped_transform(mut transform: Affine2, size: Vec2, target: Option<Vec2>) -> Affine2 {
    let matrix = transform.matrix2;
    if !transform.is_finite()
        || !size.is_finite()
        || size.min_element() <= 0.0
        || matrix.x_axis.y.abs() > f32::EPSILON
        || matrix.y_axis.x.abs() > f32::EPSILON
        || matrix.x_axis.x <= 0.0
        || matrix.y_axis.y <= 0.0
    {
        return transform;
    }
    let origin = transform.transform_point2(-0.5 * size);
    let extent = transform.transform_vector2(size);
    let snapped_extent = target
        .filter(|target| target.is_finite() && target.min_element() > 0.0)
        .unwrap_or(extent);
    transform.matrix2.x_axis *= snapped_extent.x / extent.x;
    transform.matrix2.y_axis *= snapped_extent.y / extent.y;
    transform.translation = origin.round() + snapped_extent * 0.5;
    transform
}
