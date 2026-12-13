use std::{
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use weld_hoist_protocol::HoistSessionId;
use weld_media::{EncodedFrameKind, MediaFrameId, MediaStreamId, StreamGeneration, VideoCodec};

use super::*;

struct RecordingWriter {
    bytes: Vec<u8>,
    calls: usize,
    chunk: usize,
}

impl AsyncWrite for RecordingWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _context: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let count = bytes.len().min(self.chunk);
        self.bytes.extend_from_slice(&bytes[..count]);
        self.calls += 1;
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn buffered_records_preserve_wire_format_and_reuse_storage() {
    let mut writer = RecordingWriter {
        bytes: Vec::new(),
        calls: 0,
        chunk: usize::MAX,
    };
    let mut scratch = Vec::new();
    let mut capacity = None;
    let mut expected = Vec::new();
    for value in [17_u64, 18, 19] {
        let body = postcard::to_allocvec(&value).expect("legacy body");
        expected.extend_from_slice(
            &u32::try_from(body.len())
                .expect("body length")
                .to_le_bytes(),
        );
        expected.extend_from_slice(&body);
        let written = write_record_buffered(&mut writer, &value, &mut scratch)
            .await
            .expect("write");
        assert_eq!(written, body.len() + 4);
        assert_eq!(
            *capacity.get_or_insert(scratch.capacity()),
            scratch.capacity()
        );
    }
    assert_eq!(writer.bytes, expected);
    assert_eq!(
        writer.calls, 3,
        "one write per ready record, not separate header/body calls"
    );
    let mut input = writer.bytes.as_slice();
    let mut scratch = Vec::new();
    let mut capacity = None;
    for value in [17_u64, 18, 19] {
        assert_eq!(
            read_record_buffered::<_, u64>(&mut input, &mut scratch)
                .await
                .expect("read"),
            value
        );
        assert_eq!(
            *capacity.get_or_insert(scratch.capacity()),
            scratch.capacity()
        );
    }
    assert!(input.is_empty());
}

#[tokio::test]
async fn buffered_record_finishes_partial_writes_in_order() {
    let mut writer = RecordingWriter {
        bytes: Vec::new(),
        calls: 0,
        chunk: 2,
    };
    write_record_buffered(&mut writer, &900_u64, &mut Vec::new())
        .await
        .expect("partial writer");
    assert!(writer.calls > 1);
    assert_eq!(
        read_record::<_, u64>(&mut writer.bytes.as_slice())
            .await
            .expect("read"),
        900
    );
}

#[tokio::test]
async fn control_body_limit_excludes_header_and_rejects_before_writing() {
    // At this length Postcard's sequence prefix occupies three bytes.
    let mut value = vec![7_u8; MAX_CONTROL_BYTES - 3];
    assert_eq!(
        postcard::to_allocvec(&value).expect("body").len(),
        MAX_CONTROL_BYTES
    );
    let mut writer = Vec::new();
    let mut scratch = Vec::new();
    assert_eq!(
        write_record_buffered(&mut writer, &value, &mut scratch)
            .await
            .expect("maximum body"),
        MAX_CONTROL_BYTES + 4
    );
    assert_eq!(
        read_record::<_, Vec<u8>>(&mut writer.as_slice())
            .await
            .expect("maximum read"),
        value
    );
    value.push(7);
    let old_length = writer.len();
    let error = write_record_buffered(&mut writer, &value, &mut scratch)
        .await
        .expect_err("oversized body");
    assert_eq!(
        error.to_string(),
        format!("Iroh control record exceeds {MAX_CONTROL_BYTES} bytes")
    );
    assert_eq!(writer.len(), old_length, "oversized record wrote no prefix");
}

#[tokio::test]
async fn buffered_reader_bounds_before_resize_and_rejects_partial_records() {
    let header = u32::MAX.to_le_bytes();
    let mut scratch = vec![0; 16];
    let capacity = scratch.capacity();
    assert!(
        read_record_buffered::<_, u64>(&mut header.as_slice(), &mut scratch)
            .await
            .is_err()
    );
    assert_eq!(scratch.capacity(), capacity);
    assert_eq!(scratch.len(), 16);
    for mut bytes in [&[1_u8, 0][..], &[2, 0, 0, 0, 1][..], &[1, 0, 0, 0, 255][..]] {
        assert!(
            read_record_buffered::<_, u64>(&mut bytes, &mut scratch)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn control_record_roundtrips_and_rejects_oversized_length() {
    let (mut writer, mut reader) = duplex(MAX_CONTROL_BYTES + 16);
    let send =
        tokio::spawn(
            async move { write_record_buffered(&mut writer, &17_u64, &mut Vec::new()).await },
        );
    assert_eq!(
        read_record::<_, u64>(&mut reader).await.expect("record"),
        17
    );
    send.await.expect("writer task").expect("write record");

    let (mut writer, mut reader) = duplex(16);
    writer
        .write_all(&u32::MAX.to_le_bytes())
        .await
        .expect("length");
    assert!(read_record::<_, u64>(&mut reader).await.is_err());
}

#[tokio::test]
async fn media_payload_roundtrips_without_postcard_payload_framing() {
    let expected = MediaEnvelope {
        session: HoistSessionId::new(1),
        access_unit: EncodedAccessUnit {
            frame: MediaFrameId::new(MediaStreamId::new(2), StreamGeneration::new(3), 4),
            codec: VideoCodec::Av1,
            kind: EncodedFrameKind::Keyframe,
            timestamp_micros: 5,
            payload: vec![6, 7, 8].into(),
        },
    };
    let [header, payload] = media_chunks(expected.clone()).expect("frame");
    assert_eq!(payload.as_ptr(), expected.access_unit.payload.as_ptr());
    let mut stream = header.as_ref().chain(payload.as_ref());
    let actual = read_media(&mut stream).await.expect("media");
    assert_eq!(actual.session, expected.session);
    assert_eq!(actual.access_unit, expected.access_unit);
}

#[tokio::test]
async fn truncated_media_payload_is_rejected() {
    let header = MediaEnvelope {
        session: HoistSessionId::new(1),
        access_unit: EncodedAccessUnitHeader {
            frame: MediaFrameId::new(MediaStreamId::new(2), StreamGeneration::new(3), 4),
            codec: VideoCodec::H264,
            kind: EncodedFrameKind::Delta,
            timestamp_micros: 5,
            payload_bytes: 4,
        },
    };
    let (mut writer, mut reader) = duplex(1024);
    write_record_buffered(&mut writer, &header, &mut Vec::new())
        .await
        .expect("header");
    writer.write_all(&[1, 2]).await.expect("partial payload");
    writer.shutdown().await.expect("shutdown");
    assert!(read_media(&mut reader).await.is_err());
}
