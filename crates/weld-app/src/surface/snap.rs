//! Supplies native raster dimensions to screen-space surface snapping.

use bevy::{
    asset::Assets,
    ecs::{
        change_detection::{DetectChanges, DetectChangesMut},
        query::{Added, Changed, Or},
        system::{ParamSet, Query, Res},
    },
    math::{Affine2, Vec2, Vec4},
    ui::{ComputedNode, UiGlobalTransform},
    ui_render::ui_material::MaterialNode,
};

use super::SurfaceUiMaterial;
use crate::pixel_snap::PixelSnapSize;

type SurfaceSnapChanged<'w, 's> = Query<
    'w,
    's,
    (),
    (
        Or<(
            Added<PixelSnapSize>,
            Changed<MaterialNode<SurfaceUiMaterial>>,
            Changed<ComputedNode>,
            Changed<UiGlobalTransform>,
        )>,
        bevy::ecs::query::With<PixelSnapSize>,
    ),
>;

type SurfaceSnapTargets<'w, 's> = Query<
    'w,
    's,
    (
        &'static MaterialNode<SurfaceUiMaterial>,
        &'static ComputedNode,
        &'static UiGlobalTransform,
        &'static mut PixelSnapSize,
    ),
>;

pub(super) fn prepare(
    materials: Res<Assets<SurfaceUiMaterial>>,
    mut queries: ParamSet<(SurfaceSnapChanged, SurfaceSnapTargets)>,
) {
    if !materials.is_changed() && queries.p0().is_empty() {
        return;
    }
    for (handle, node, transform, mut target) in &mut queries.p1() {
        let size = materials.get(&handle.0).and_then(|material| {
            native_extent(material.parameters.source_rect, node.size(), **transform)
        });
        target.set_if_neq(PixelSnapSize(size));
    }
}

fn native_extent(source: Vec4, size: Vec2, transform: Affine2) -> Option<Vec2> {
    let matrix = transform.matrix2;
    let unit =
        matrix.x_axis.abs_diff_eq(Vec2::X, 0.0001) && matrix.y_axis.abs_diff_eq(Vec2::Y, 0.0001);
    let native = Vec2::new(source.z, source.w);
    // Fractional-scale clients round their buffer extent independently of UI
    // layout. Reconcile at most one pixel when presenting an integral texel crop.
    (unit
        && source.is_finite()
        && source.abs_diff_eq(source.round(), 0.001)
        && native.min_element() > 0.0
        && (native - size).abs().max_element() <= 1.001)
        .then_some(native)
}
