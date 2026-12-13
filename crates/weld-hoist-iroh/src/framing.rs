//! Bounded record framing for Iroh streams.

use std::io;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use weld_hoist_protocol::{EncodedAccessUnitHeader, MediaEnvelope};
use weld_media::EncodedAccessUnit;

pub(crate) const MAX_CONTROL_BYTES: usize = 192 * 1024;
pub(crate) const MAX_MEDIA_BYTES: usize = weld_hoist_protocol::MAX_ENCODED_ACCESS_UNIT_BYTES;

/// Writes one unchanged wire record, retaining scratch capacity across calls.
/// A failed/partially completed write is terminal for the owning stream.
pub(crate) async fn write_record_buffered<W: AsyncWrite + Unpin>(
    writer: &mut W,
    value: &impl Serialize,
    scratch: &mut Vec<u8>,
) -> Result<usize> {
    encode_record(value, scratch)?;
    writer
        .write_all(scratch)
        .await
        .context("could not write Iroh control record")?;
    Ok(scratch.len())
}

fn encode_record(value: &impl Serialize, scratch: &mut Vec<u8>) -> Result<()> {
    scratch.clear();
    scratch.extend_from_slice(&[0; 4]);
    // Postcard consumes its Extend destination. On serialization failure the
    // caller retains an empty scratch, and the peer terminates the stream.
    *scratch = postcard::to_extend(value, std::mem::take(scratch))
        .context("could not encode Iroh control record")?;
    // ExtendFlavor only appends, so the four placeholder bytes remain present.
    let body_length = scratch.len() - 4;
    ensure!(
        body_length <= MAX_CONTROL_BYTES,
        "Iroh control record exceeds {MAX_CONTROL_BYTES} bytes"
    );
    let length = u32::try_from(body_length).context("Iroh frame length exceeds wire range")?;
    scratch[..4].copy_from_slice(&length.to_le_bytes());
    Ok(())
}

pub(crate) async fn read_record<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<T> {
    read_record_buffered(reader, &mut Vec::new()).await
}

/// Reuses body storage; decoded records cannot borrow the scratch buffer.
pub(crate) async fn read_record_buffered<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    scratch: &mut Vec<u8>,
) -> Result<T> {
    let length = read_len(reader, MAX_CONTROL_BYTES).await?;
    scratch.resize(length, 0);
    reader
        .read_exact(scratch)
        .await
        .context("Iroh control record was truncated")?;
    postcard::from_bytes(scratch).context("Iroh control record is invalid")
}

/// Preserve the length-prefixed Postcard header followed by the raw payload.
/// Giving QUIC ownership lets it retain the backing lease for retransmissions.
pub(crate) fn media_chunks(packet: MediaEnvelope<EncodedAccessUnit>) -> Result<[Bytes; 2]> {
    ensure!(
        !packet.access_unit.payload.is_empty()
            && packet.access_unit.payload.len() <= MAX_MEDIA_BYTES,
        "Iroh media payload has an invalid length"
    );
    let payload_bytes = u32::try_from(packet.access_unit.payload.len())
        .context("Iroh media payload length exceeds wire range")?;
    let mut header = Vec::new();
    encode_record(
        &MediaEnvelope {
            session: packet.session,
            access_unit: EncodedAccessUnitHeader {
                frame: packet.access_unit.frame,
                codec: packet.access_unit.codec,
                kind: packet.access_unit.kind,
                timestamp_micros: packet.access_unit.timestamp_micros,
                payload_bytes,
            },
        },
        &mut header,
    )?;
    Ok([header.into(), packet.access_unit.payload])
}

pub(crate) async fn read_media<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<MediaEnvelope<EncodedAccessUnit>> {
    let packet: MediaEnvelope<EncodedAccessUnitHeader> = read_record(reader).await?;
    let payload_bytes = usize::try_from(packet.access_unit.payload_bytes)
        .context("Iroh media payload length exceeds address space")?;
    ensure!(
        payload_bytes > 0 && payload_bytes <= MAX_MEDIA_BYTES,
        "Iroh media payload has an invalid length"
    );
    let mut payload = vec![0; payload_bytes];
    reader
        .read_exact(&mut payload)
        .await
        .context("Iroh media payload was truncated")?;
    Ok(MediaEnvelope {
        session: packet.session,
        access_unit: EncodedAccessUnit {
            frame: packet.access_unit.frame,
            codec: packet.access_unit.codec,
            kind: packet.access_unit.kind,
            timestamp_micros: packet.access_unit.timestamp_micros,
            payload: payload.into(),
        },
    })
}

async fn read_len<R: AsyncRead + Unpin>(reader: &mut R, maximum: usize) -> Result<usize> {
    let mut bytes = [0; 4];
    reader
        .read_exact(&mut bytes)
        .await
        .map_err(normalize_eof)
        .context("could not read Iroh frame length")?;
    let length = usize::try_from(u32::from_le_bytes(bytes))
        .context("Iroh frame length exceeds address space")?;
    ensure!(length <= maximum, "Iroh frame exceeds {maximum} bytes");
    Ok(length)
}

fn normalize_eof(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        io::Error::new(io::ErrorKind::UnexpectedEof, "Iroh stream ended")
    } else {
        error
    }
}

#[cfg(test)]
#[path = "framing_tests.rs"]
mod tests;
