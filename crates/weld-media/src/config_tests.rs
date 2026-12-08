use super::*;

#[test]
fn h264_configuration_preserves_all_parameter_sets_and_mixed_start_codes() {
    let sps = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 3, 1, 0x80];
    let pps = [0, 0, 1, 0x68, 0x80];
    let packet = [
        &[0, 0, 1, 0x09, 0x10][..],
        &sps,
        &pps,
        &[0, 0, 0, 1, 0x65, 0x80],
        &sps,
        &pps,
    ]
    .concat();
    assert_eq!(
        h264_annex_b_headers(&packet).unwrap(),
        [&sps[..], &pps, &sps, &pps].concat()
    );
}

#[test]
fn h264_configuration_rejects_missing_and_truncated_headers() {
    for packet in [
        &[][..],
        &[0, 0, 1],
        &[0, 0, 1, 0x67],
        &[0, 0, 1, 0x67, 0x80],
        &[0, 0, 1, 0x68, 0x80],
        &[0, 0, 1, 0xe7, 0x80],
        &[1, 0, 0, 1, 0x67, 0x80],
        &[0, 0, 1, 0x67, 0, 0, 1, 0x68, 0x80],
    ] {
        assert!(h264_annex_b_headers(packet).is_err(), "accepted {packet:?}");
    }
}

#[test]
fn h264_configuration_bounds_only_parameter_sets_not_slice_payloads() {
    let headers = [0, 0, 1, 0x67, 0x80, 0, 0, 1, 0x68, 0x80];
    let mut packet = headers.to_vec();
    packet.extend_from_slice(&[0, 0, 1, 0x65]);
    packet.resize(MAX_CONFIGURATION_BYTES + 100, 0x55);
    assert_eq!(h264_annex_b_headers(&packet).unwrap(), headers);
    packet[headers.len() + 3] = 0x67;
    assert!(h264_annex_b_headers(&packet).is_err());
}

#[test]
fn configuration_rejects_unbounded_allocations_but_allows_in_band_headers() {
    assert!(DecoderConfig::new(VideoCodec::Av1, 0, 180, vec![]).is_err());
    assert!(DecoderConfig::new(VideoCodec::Av1, 320, 8193, vec![]).is_err());
    assert!(DecoderConfig::new(VideoCodec::Av1, 320, 180, vec![0; 1024 * 1024 + 1]).is_err());
    let config = DecoderConfig::new(VideoCodec::Av1, 320, 180, vec![]).unwrap();
    assert_eq!(config.extent(), (320, 180));
    assert_eq!(config.codec(), VideoCodec::Av1);
    assert!(config.extra().is_empty());
}
