use super::*;
#[test]
fn padded_tiny_window_keeps_visible_crop_and_input_size() {
    let display = display_geometry(
        Geometry {
            width: 128,
            height: 128,
            crop: [0, 0, 128, 128],
        },
        [100, 30],
        None,
    )
    .expect("padded window");
    assert_eq!(
        display.crop,
        [0.5 / 128.0, 0.5 / 128.0, 99.5 / 128.0, 29.5 / 128.0]
    );
    assert_eq!(display.logical_size, [100.0, 30.0]);
    assert!((display.aspect - 100.0 / 30.0).abs() < 0.00001);
}
#[test]
fn clipped_logical_underflow_is_rejected() {
    let result = display_geometry(
        Geometry {
            width: 1,
            height: 1,
            crop: [0, 0, 1, 1],
        },
        [1, 1],
        Some(SurfaceContentView {
            source_x: 0.0,
            source_y: 0.0,
            source_width: 1000.0,
            source_height: 1.0,
            logical_width: f32::from_bits(1),
            logical_height: 1.0,
        }),
    );
    assert!(
        result
            .err()
            .expect("underflow must fail")
            .to_string()
            .contains("invalid clipped logical extent")
    );
}
#[test]
fn clipped_video_and_input_use_the_same_source_intersection() {
    let display = display_geometry(
        Geometry {
            width: 100,
            height: 80,
            crop: [0, 0, 100, 80],
        },
        [100, 80],
        Some(SurfaceContentView {
            source_x: 20.0,
            source_y: 10.0,
            source_width: 100.0,
            source_height: 100.0,
            logical_width: 200.0,
            logical_height: 200.0,
        }),
    )
    .expect("display");
    assert_eq!(display.logical_size, [160.0, 140.0]);
    assert!((display.aspect - 160.0 / 140.0).abs() < 1e-6);
    assert_eq!(
        display.crop,
        [20.5 / 100.0, 10.5 / 80.0, 99.5 / 100.0, 79.5 / 80.0]
    );
}
#[test]
fn credits_bound_all_owned_outputs_and_failed_admission_returns_capacity() {
    let budget = FrameBudget::new(std::thread::current());
    let mut credits = (0..7)
        .map(|_| budget.reserve(MediaStreamId::new(1)).expect("credit"))
        .collect::<Vec<_>>();
    assert!(budget.reserve(MediaStreamId::new(1)).is_none());
    credits.pop().expect("reserved").cancel();
    assert!(budget.reserve(MediaStreamId::new(1)).is_some());
    drop(credits);
    assert_eq!(budget.outstanding.load(Ordering::Acquire), 0);
}
#[test]
fn multiple_streams_share_total_budget_without_exhausting_any_reader() {
    let budget = FrameBudget::new(std::thread::current());
    let mut credits = Vec::new();
    for stream in 0..4 {
        for _ in 0..7 {
            credits.push(budget.reserve(MediaStreamId::new(stream)).expect("credit"));
        }
        assert!(budget.reserve(MediaStreamId::new(stream)).is_none());
    }
    for _ in 0..4 {
        credits.push(budget.reserve(MediaStreamId::new(4)).expect("credit"));
    }
    assert!(budget.reserve(MediaStreamId::new(5)).is_none());
    credits.pop().expect("credit").cancel();
    assert!(budget.reserve(MediaStreamId::new(5)).is_some());
    drop(credits);
    assert!(super::super::lock(&budget.streams).is_empty());
}
#[test]
fn odd_visible_height_excludes_av1_padding_and_respects_native_crop_origin() {
    let (uv, _) = crop(
        Geometry {
            width: 1280,
            height: 848,
            crop: [0, 0, 1280, 834],
        },
        [1280, 833],
        None,
    )
    .expect("crop");
    assert!((uv[3] - 832.5 / 848.0).abs() < 0.00001);
    let (uv, _) = crop(
        Geometry {
            width: 100,
            height: 80,
            crop: [4, 8, 96, 72],
        },
        [80, 60],
        None,
    )
    .expect("offset");
    assert_eq!(uv, [4.5 / 100.0, 8.5 / 80.0, 83.5 / 100.0, 67.5 / 80.0]);
    assert!(
        crop(
            Geometry {
                width: 100,
                height: 80,
                crop: [4, 8, 96, 72]
            },
            [100, 80],
            None
        )
        .is_err()
    );
}
