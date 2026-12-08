use super::*;

#[test]
fn encode_geometry_pads_to_minimum_and_rejects_maximum() {
    let geometry = VaapiEncodeGeometry {
        codec: VideoCodec::Av1,
        entrypoint: VaapiEncodeEntrypoint::Slice,
        minimum_width: Some(128),
        minimum_height: Some(128),
        maximum_width: 8192,
        maximum_height: 4352,
    };
    assert_eq!(
        geometry.coded_extent(192, 64).expect("small popup"),
        (192, 128)
    );
    assert_eq!(
        geometry.coded_extent(944, 484).expect("ordinary window"),
        (944, 484)
    );
    assert!(geometry.coded_extent(8193, 484).is_err());
}

#[test]
fn absent_minimum_preserves_visible_extent() {
    let geometry = VaapiEncodeGeometry {
        codec: VideoCodec::H264,
        entrypoint: VaapiEncodeEntrypoint::Slice,
        minimum_width: None,
        minimum_height: None,
        maximum_width: 4096,
        maximum_height: 4096,
    };
    assert_eq!(
        geometry.coded_extent(7, 5).expect("unrestricted minimum"),
        (7, 5)
    );
}

fn av1_geometry() -> VaapiEncodeGeometry {
    VaapiEncodeGeometry {
        codec: VideoCodec::Av1,
        entrypoint: VaapiEncodeEntrypoint::Slice,
        minimum_width: Some(128),
        minimum_height: Some(128),
        maximum_width: 8192,
        maximum_height: 4352,
    }
}

#[test]
fn av1_coded_geometry_rounds_odd_dimensions_without_changing_even_ones() {
    for (visible, expected) in [
        ((1280, 833), (1280, 834)),
        ((1281, 833), (1282, 834)),
        ((960, 637), (960, 638)),
        ((1280, 834), (1280, 834)),
        ((192, 64), (192, 128)),
        ((8192, 4352), (8192, 4352)),
    ] {
        assert_eq!(
            av1_geometry()
                .coded_extent(visible.0, visible.1)
                .expect("extent"),
            expected,
            "visible={visible:?}"
        );
    }
}

#[test]
fn av1_alignment_applies_after_minimum_and_rechecks_maximum() {
    let geometry = VaapiEncodeGeometry {
        minimum_width: Some(129),
        minimum_height: Some(131),
        ..av1_geometry()
    };
    assert_eq!(geometry.coded_extent(1, 1).expect("minimum"), (130, 132));
    for geometry in [
        VaapiEncodeGeometry {
            maximum_width: 1281,
            ..av1_geometry()
        },
        VaapiEncodeGeometry {
            maximum_height: 833,
            ..av1_geometry()
        },
    ] {
        assert!(geometry.coded_extent(1281, 833).is_err());
    }
    assert!(geometry.coded_extent(0, 1).is_err());
    assert!(geometry.coded_extent(1, 0).is_err());
}

#[test]
fn av1_alignment_rejects_overflow_in_either_dimension() {
    let geometry = VaapiEncodeGeometry {
        maximum_width: u32::MAX,
        maximum_height: u32::MAX,
        ..av1_geometry()
    };
    assert!(geometry.coded_extent(u32::MAX, 128).is_err());
    assert!(geometry.coded_extent(128, u32::MAX).is_err());
}

#[test]
fn even_av1_pictures_stay_within_vcn_padding_bounds() {
    for dimension in 128..=1024 {
        let (width, height) = av1_geometry()
            .coded_extent(dimension, dimension)
            .expect("bounded extent");
        for (width_alignment, height_alignment) in [(64, 16), (8, 2)] {
            assert!(width.next_multiple_of(width_alignment) - width <= width_alignment - 2);
            assert!(height.next_multiple_of(height_alignment) - height <= height_alignment - 2);
        }
        // The older VCN special case for h % 16 == 8 uses h+2 instead;
        // its padding is also within the bound. This is not a Mesa emulator.
        let legacy_height = if height % 16 == 8 {
            height + 2
        } else {
            height.next_multiple_of(16)
        };
        assert!(legacy_height - height <= 14);
    }
}

#[test]
fn decode_support_requires_the_codec_and_video_processing() {
    let mut capabilities = VaapiCapabilities {
        vendor: "test".to_owned(),
        h264_decode: true,
        h264_encode: None,
        av1_decode: false,
        av1_encode: None,
        video_processing: true,
    };
    assert!(capabilities.supports_decode(VideoCodec::H264));
    assert!(!capabilities.supports_decode(VideoCodec::Av1));
    capabilities.video_processing = false;
    assert!(!capabilities.supports_decode(VideoCodec::H264));
}

#[test]
fn encoder_support_does_not_require_a_decoder_but_does_require_vpp() {
    let mut capabilities = VaapiCapabilities {
        vendor: "test".to_owned(),
        h264_decode: false,
        av1_decode: false,
        h264_encode: Some(VaapiEncodeEntrypoint::Slice),
        av1_encode: Some(VaapiEncodeEntrypoint::LowPowerSlice),
        video_processing: true,
    };
    for codec in [VideoCodec::H264, VideoCodec::Av1] {
        assert!(capabilities.supports_encode(codec));
        assert!(!capabilities.supports_decode(codec));
    }
    assert!(!capabilities.supports_encode(VideoCodec::Vp9));
    capabilities.video_processing = false;
    assert!(!capabilities.supports_encode(VideoCodec::Av1));
}
