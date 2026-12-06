//! Hardware DRM scanout and overlay candidate analysis over Bevy's UI stack.

use bevy::{
    camera::{Camera, Camera2d, Camera3d, Hdr, visibility::InheritedVisibility},
    color::Alpha,
    ecs::{
        entity::Entity,
        world::{EntityRef, World},
    },
    math::{Affine2, Rect, Vec2},
    render::{gpu_readback::Readback, view::screenshot::Screenshot},
    text::TextSpan,
    ui::{
        BackgroundColor, BackgroundGradient, BorderColor, BorderGradient, BoxShadow,
        CalculatedClip, ComputedNode, ComputedUiTargetCamera, Outline, UiGlobalTransform, UiStack,
        widget::{ImageNode, Text, ViewportNode},
    },
};
use weld_core::{ScanoutCandidate, surface::Extent};

const RECT_EPSILON: f32 = 0.01;

/// Returns an unoccluded Wayland DMA-BUF surface layer eligible for hardware
/// primary-plane direct scanout or overlay-plane presentation on `camera`.
pub(crate) fn scanout_candidate(
    world: &World,
    camera: Entity,
    output_extent: Extent,
) -> Option<ScanoutCandidate> {
    if output_extent.width == 0 || output_extent.height == 0 {
        return None;
    }
    let camera_ref = world.get_entity(camera).ok()?;
    let cam = camera_ref.get::<Camera>()?;
    if !cam.is_active
        || cam.viewport.is_some()
        || !camera_ref.contains::<Camera2d>()
        || camera_ref.contains::<Hdr>()
    {
        return None;
    }
    if has_blocking_world_feature(world) {
        return None;
    }
    let ui_stack = world.get_resource::<UiStack>()?;
    let output_w = i32::try_from(output_extent.width).ok()?;
    let output_h = i32::try_from(output_extent.height).ok()?;
    let output_rect = Rect::from_corners(Vec2::ZERO, Vec2::new(output_w as f32, output_h as f32));

    let mut occluders: Vec<Rect> = Vec::new();
    let mut best_overlay: Option<ScanoutCandidate> = None;

    for uinodes in ui_stack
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
        if slice_camera != Some(camera) {
            continue;
        }
        for &node_entity in uinodes.iter().rev() {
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
            let Some(transform) = node_ref.get::<UiGlobalTransform>() else {
                continue;
            };
            let clip = node_ref.get::<CalculatedClip>();
            if matches!(clip, Some(CalculatedClip::FullyClipped)) {
                continue;
            }
            let Some(outer_aabb) = outer_node_aabb(node.size(), **transform) else {
                return None;
            };

            if let Some(info) = crate::surface_impl::surface_scanout_info(world, node_entity) {
                let candidate = evaluate_surface_candidate(
                    info,
                    node.size(),
                    **transform,
                    clip,
                    output_rect,
                    output_w,
                    output_h,
                    &occluders,
                );
                if let Some(candidate) = candidate {
                    if candidate.covers_output {
                        return Some(candidate);
                    }
                    if best_overlay.is_none() {
                        best_overlay = Some(candidate);
                    }
                }
                occluders.push(outer_aabb);
                continue;
            }

            if draws_visible_ui(node_ref) {
                occluders.push(outer_aabb);
            }
        }
    }

    best_overlay
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure scanout candidate geometry validator"
)]
fn evaluate_surface_candidate(
    info: crate::surface_impl::SurfaceScanoutInfo,
    size: Vec2,
    transform: Affine2,
    clip: Option<&CalculatedClip>,
    output_rect: Rect,
    output_w: i32,
    output_h: i32,
    occluders: &[Rect],
) -> Option<ScanoutCandidate> {
    if info.surface.source() != weld_core::WAYLAND_CLIENT_SOURCE
        || !info.has_dmabuf
        || !info.opaque
        || info.has_rounded_clip
        || info.y_inverted
    {
        return None;
    }
    let rect = axis_aligned_node_rect(size, transform)?;
    if let Some(clip) = clip
        && !clip_contains_rect(clip, rect)
    {
        return None;
    }
    if rect.min.x < output_rect.min.x - RECT_EPSILON
        || rect.min.y < output_rect.min.y - RECT_EPSILON
        || rect.max.x > output_rect.max.x + RECT_EPSILON
        || rect.max.y > output_rect.max.y + RECT_EPSILON
    {
        return None;
    }
    if occluders
        .iter()
        .any(|occluder| rects_overlap(*occluder, rect))
    {
        return None;
    }
    let dst_x = integer_pixel(rect.min.x)?.clamp(0, output_w);
    let dst_y = integer_pixel(rect.min.y)?.clamp(0, output_h);
    let dst_right = integer_pixel(rect.max.x)?.clamp(0, output_w);
    let dst_bottom = integer_pixel(rect.max.y)?.clamp(0, output_h);
    let dst_width = dst_right.checked_sub(dst_x)?;
    let dst_height = dst_bottom.checked_sub(dst_y)?;
    if dst_width <= 0 || dst_height <= 0 {
        return None;
    }
    let covers_output = dst_x == 0 && dst_y == 0 && dst_width == output_w && dst_height == output_h;
    Some(ScanoutCandidate {
        surface: info.surface,
        layer: info.layer,
        revision: info.revision,
        source_x: info.source_x,
        source_y: info.source_y,
        source_width: info.source_width,
        source_height: info.source_height,
        dst_x,
        dst_y,
        dst_width,
        dst_height,
        covers_output,
        opaque: info.opaque,
    })
}

fn has_blocking_world_feature(world: &World) -> bool {
    let blocking = [
        world.components().component_id::<Screenshot>(),
        world.components().component_id::<Readback>(),
        world.components().component_id::<Camera3d>(),
        world
            .components()
            .component_id::<crate::retained_ui::ContinuousUiPreparation>(),
    ];
    blocking.into_iter().flatten().any(|component_id| {
        world
            .archetypes()
            .iter()
            .any(|archetype| !archetype.is_empty() && archetype.contains(component_id))
    })
}

fn draws_visible_ui(entity: EntityRef<'_>) -> bool {
    if entity
        .get::<BackgroundColor>()
        .is_some_and(|bg| bg.0.alpha() > 0.0)
    {
        return true;
    }
    if entity.get::<BorderColor>().is_some_and(|border| {
        border.top.alpha() > 0.0
            || border.right.alpha() > 0.0
            || border.bottom.alpha() > 0.0
            || border.left.alpha() > 0.0
    }) {
        return true;
    }
    entity.contains::<ImageNode>()
        || entity.contains::<Text>()
        || entity.contains::<TextSpan>()
        || entity.contains::<BoxShadow>()
        || entity.contains::<BackgroundGradient>()
        || entity.contains::<BorderGradient>()
        || entity.contains::<Outline>()
        || entity.contains::<ViewportNode>()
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
    (min.x < max.x && min.y < max.y).then_some(Rect { min, max })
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

fn clip_contains_rect(clip: &CalculatedClip, rect: Rect) -> bool {
    let CalculatedClip::Rects(rects) = clip else {
        return false;
    };
    rects.iter().all(|clip_rect| {
        if clip_rect.world_to_clip_local.matrix2.determinant().abs() <= f32::EPSILON {
            return false;
        }
        let clip_to_world = clip_rect.world_to_clip_local.inverse();
        if !is_positive_axis_aligned(clip_to_world) {
            return false;
        }
        let min = clip_to_world.transform_point2(clip_rect.rect.min);
        let max = clip_to_world.transform_point2(clip_rect.rect.max);
        min.x <= rect.min.x + RECT_EPSILON
            && min.y <= rect.min.y + RECT_EPSILON
            && max.x >= rect.max.x - RECT_EPSILON
            && max.y >= rect.max.y - RECT_EPSILON
    })
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.min.x < b.max.x && a.max.x > b.min.x && a.min.y < b.max.y && a.max.y > b.min.y
}

fn integer_pixel(value: f32) -> Option<i32> {
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round();
    ((value - rounded).abs() <= RECT_EPSILON).then_some(rounded as i32)
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_4;

    use super::*;
    use crate::surface::{SurfaceId, SurfaceLayerId};

    fn info(opaque: bool, rounded: bool, dmabuf: bool) -> crate::surface_impl::SurfaceScanoutInfo {
        crate::surface_impl::SurfaceScanoutInfo {
            surface: SurfaceId::for_test(1),
            layer: SurfaceLayerId::new(1),
            revision: 9,
            source_x: 0.0,
            source_y: 0.0,
            source_width: 1920.0,
            source_height: 1080.0,
            opaque,
            has_rounded_clip: rounded,
            y_inverted: false,
            has_dmabuf: dmabuf,
        }
    }

    #[test]
    fn unoccluded_fullscreen_dmabuf_qualifies_for_primary_scanout() {
        let output = Rect::from_corners(Vec2::ZERO, Vec2::new(1920.0, 1080.0));
        let candidate = evaluate_surface_candidate(
            info(true, false, true),
            Vec2::new(1920.0, 1080.0),
            Affine2::from_translation(Vec2::new(960.0, 540.0)),
            None,
            output,
            1920,
            1080,
            &[],
        )
        .expect("fullscreen scanout candidate");
        assert!(candidate.covers_output);
        assert_eq!(candidate.dst_x, 0);
        assert_eq!(candidate.dst_y, 0);
        assert_eq!(candidate.dst_width, 1920);
        assert_eq!(candidate.dst_height, 1080);
    }

    #[test]
    fn windowed_unoccluded_dmabuf_qualifies_as_overlay_candidate() {
        let output = Rect::from_corners(Vec2::ZERO, Vec2::new(1920.0, 1080.0));
        let candidate = evaluate_surface_candidate(
            info(true, false, true),
            Vec2::new(960.0, 540.0),
            Affine2::from_translation(Vec2::new(500.0, 300.0)),
            None,
            output,
            1920,
            1080,
            &[Rect::from_corners(
                Vec2::new(1200.0, 0.0),
                Vec2::new(1920.0, 1080.0),
            )],
        )
        .expect("overlay scanout candidate");
        assert!(!candidate.covers_output);
        assert_eq!(candidate.dst_x, 20);
        assert_eq!(candidate.dst_y, 30);
        assert_eq!(candidate.dst_width, 960);
        assert_eq!(candidate.dst_height, 540);
    }

    #[test]
    fn rounded_clip_rotation_occlusion_or_shm_rejects_scanout() {
        let output = Rect::from_corners(Vec2::ZERO, Vec2::new(1920.0, 1080.0));
        let center = Affine2::from_translation(Vec2::new(960.0, 540.0));
        assert!(
            evaluate_surface_candidate(
                info(true, true, true),
                Vec2::new(1920.0, 1080.0),
                center,
                None,
                output,
                1920,
                1080,
                &[],
            )
            .is_none(),
            "rounded clips must composite"
        );
        assert!(
            evaluate_surface_candidate(
                info(true, false, false),
                Vec2::new(1920.0, 1080.0),
                center,
                None,
                output,
                1920,
                1080,
                &[],
            )
            .is_none(),
            "SHM buffers are not direct-scanout DMA-BUFs"
        );
        assert!(
            evaluate_surface_candidate(
                info(true, false, true),
                Vec2::new(1920.0, 1080.0),
                Affine2::from_angle_translation(FRAC_PI_4, Vec2::new(960.0, 540.0)),
                None,
                output,
                1920,
                1080,
                &[],
            )
            .is_none(),
            "rotated surfaces must composite"
        );
        assert!(
            evaluate_surface_candidate(
                info(true, false, true),
                Vec2::new(1920.0, 1080.0),
                center,
                None,
                output,
                1920,
                1080,
                &[Rect::from_corners(
                    Vec2::new(100.0, 100.0),
                    Vec2::new(200.0, 200.0),
                )],
            )
            .is_none(),
            "occluded surfaces must composite"
        );
    }
}
