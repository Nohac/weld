use smithay::{
    reexports::wayland_server::protocol::{wl_output, wl_shm},
    utils::{Logical, Rectangle, Size},
    wayland::viewporter::ViewportCachedState,
};

use super::*;

fn metadata(width: u32, height: u32, scale: u32) -> SurfaceBufferMetadata {
    SurfaceBufferMetadata {
        width,
        height,
        scale,
        transform: wl_output::Transform::Normal,
    }
}

#[test]
fn client_buffer_scale_must_be_positive() {
    assert_eq!(checked_buffer_scale(2).expect("valid scale"), 2);
    assert!(checked_buffer_scale(0).is_err());
    assert!(checked_buffer_scale(-1).is_err());
}

#[test]
fn scale_only_surface_view_uses_the_full_buffer() {
    let view = translate_surface_content_view(
        metadata(1280, 960, 2),
        Size::<i32, Logical>::from((640, 480)),
        ViewportCachedState::default(),
    )
    .expect("valid scaled buffer");

    assert_eq!(
        view,
        SurfaceContentView {
            source_x: 0.0,
            source_y: 0.0,
            source_width: 1280.0,
            source_height: 960.0,
            logical_width: 640.0,
            logical_height: 480.0,
        }
    );
}

#[test]
fn viewport_destination_defines_surface_logical_size() {
    let view = translate_surface_content_view(
        metadata(800, 600, 1),
        Size::<i32, Logical>::from((800, 600)),
        ViewportCachedState {
            src: None,
            dst: Some((640, 480).into()),
        },
    )
    .expect("valid fractional-scale viewport");

    assert_eq!(view.logical_width, 640.0);
    assert_eq!(view.logical_height, 480.0);
    assert_eq!(view.source_width, 800.0);
    assert_eq!(view.source_height, 600.0);
}

#[test]
fn viewport_source_is_converted_from_logical_to_physical_pixels() {
    let view = translate_surface_content_view(
        metadata(1280, 960, 2),
        Size::<i32, Logical>::from((640, 480)),
        ViewportCachedState {
            src: Some(Rectangle::new((10.0, 20.0).into(), (100.0, 50.0).into())),
            dst: Some((200, 100).into()),
        },
    )
    .expect("valid cropped viewport");

    assert_eq!(view.source_x, 20.0);
    assert_eq!(view.source_y, 40.0);
    assert_eq!(view.source_width, 200.0);
    assert_eq!(view.source_height, 100.0);
    assert_eq!(view.logical_width, 200.0);
    assert_eq!(view.logical_height, 100.0);
}

#[test]
fn rejects_out_of_bounds_viewport_sources() {
    let result = translate_surface_content_view(
        metadata(1280, 960, 2),
        Size::<i32, Logical>::from((640, 480)),
        ViewportCachedState {
            src: Some(Rectangle::new((600.0, 0.0).into(), (100.0, 50.0).into())),
            dst: Some((100, 50).into()),
        },
    );
    assert!(result.is_err());
}

#[test]
fn rejects_non_normal_buffer_transforms() {
    let result = translate_surface_content_view(
        SurfaceBufferMetadata {
            transform: wl_output::Transform::_90,
            ..metadata(640, 480, 1)
        },
        Size::<i32, Logical>::from((480, 640)),
        ViewportCachedState::default(),
    );
    assert!(result.is_err());
}

#[test]
fn strips_row_padding() {
    let source = [
        1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 9, 10, 11, 12, 13, 14, 15, 16, 88, 88,
    ];
    let pixels = normalize_bgra_rows(&source, 2, 2, 10, wl_shm::Format::Argb8888)
        .expect("valid padded pixels");
    assert_eq!(
        pixels,
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );
}

#[test]
fn preserves_argb_alpha() {
    let pixels = normalize_bgra_rows(&[3, 2, 1, 17], 1, 1, 4, wl_shm::Format::Argb8888)
        .expect("valid ARGB pixel");
    assert_eq!(pixels, [3, 2, 1, 17]);
}

#[test]
fn forces_xrgb_alpha_opaque() {
    let pixels = normalize_bgra_rows(&[3, 2, 1, 0], 1, 1, 4, wl_shm::Format::Xrgb8888)
        .expect("valid XRGB pixel");
    assert_eq!(pixels, [3, 2, 1, 255]);
}

#[test]
fn shm_damage_translation_clips_scales_and_coalesces_large_updates() {
    let meta = metadata(200, 100, 2);
    assert_eq!(buffer_damage_rects(&[], meta, false), None);

    let clipped = buffer_damage_rects(
        &[Damage::Buffer(Rectangle::new(
            (-5, 10).into(),
            (25, 20).into(),
        ))],
        meta,
        false,
    );
    assert_eq!(
        clipped,
        Some(vec![ShmDamageRect {
            x: 0,
            y: 10,
            width: 20,
            height: 20,
        }])
    );

    let scaled = buffer_damage_rects(
        &[Damage::Surface(Rectangle::new(
            (5, 10).into(),
            (10, 5).into(),
        ))],
        meta,
        false,
    );
    assert_eq!(
        scaled,
        Some(vec![ShmDamageRect {
            x: 10,
            y: 20,
            width: 20,
            height: 10,
        }])
    );

    assert_eq!(
        buffer_damage_rects(
            &[Damage::Surface(Rectangle::new(
                (0, 0).into(),
                (10, 10).into()
            ))],
            meta,
            true,
        ),
        None,
        "surface-space damage with active viewport falls back to full upload"
    );

    assert_eq!(
        buffer_damage_rects(
            &[Damage::Buffer(Rectangle::new(
                (0, 0).into(),
                (150, 100).into()
            ))],
            meta,
            false,
        ),
        None,
        "damage covering at least half the buffer falls back to full upload"
    );
}

#[test]
fn rejects_short_rows() {
    assert!(normalize_bgra_rows(&[0; 7], 2, 1, 7, wl_shm::Format::Argb8888).is_err());
}
