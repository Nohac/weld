//! Finite local IVF fixture, not a transport framing or playback API.

use anyhow::{Context, Result, ensure};
use weld_media::{DecoderConfig, VideoCodec};

pub struct Clip<'a> {
    pub config: DecoderConfig,
    pub frames: Vec<Frame<'a>>,
    pub rate: u64,
    pub scale: u64,
}
pub struct Frame<'a> {
    pub timestamp: u64,
    pub bytes: &'a [u8],
}

pub fn parse(bytes: &[u8]) -> Result<Clip<'_>> {
    ensure!(
        bytes.len() >= 32 && bytes.len() <= 16 * 1024 * 1024,
        "invalid fixture length"
    );
    ensure!(
        &bytes[..4] == b"DKIF" && &bytes[8..12] == b"AV01",
        "expected AV1 IVF fixture"
    );
    ensure!(
        read16(bytes, 4)? == 0 && read16(bytes, 6)? == 32,
        "unsupported IVF header"
    );
    let config = DecoderConfig::new(
        VideoCodec::Av1,
        u32::from(read16(bytes, 12)?),
        u32::from(read16(bytes, 14)?),
        vec![],
    )?;
    let rate = u64::from(read32(bytes, 16)?);
    let scale = u64::from(read32(bytes, 20)?);
    ensure!(rate > 0 && scale > 0, "invalid fixture time base");
    let expected = usize::try_from(read32(bytes, 24)?)?;
    ensure!(
        (1..=120).contains(&expected),
        "fixture frame count must be 1..=120"
    );
    let mut frames = Vec::with_capacity(expected);
    let mut offset = 32usize;
    while offset < bytes.len() {
        ensure!(frames.len() < expected, "extra fixture frame");
        let length = usize::try_from(read32(bytes, offset)?)?;
        ensure!(
            length > 0 && length <= 1024 * 1024,
            "invalid fixture frame length"
        );
        let pts = u64::from_le_bytes(
            bytes
                .get(offset + 4..offset + 12)
                .context("truncated fixture timestamp")?
                .try_into()?,
        );
        let timestamp = pts
            .checked_mul(scale)
            .and_then(|v| v.checked_mul(1_000_000))
            .context("fixture time overflow")?
            / rate;
        if let Some(previous) = frames.last() {
            let previous: &Frame<'_> = previous;
            ensure!(
                timestamp > previous.timestamp,
                "non-increasing fixture timestamp"
            );
        }
        ensure!(timestamp <= 10_000_000, "fixture exceeds ten seconds");
        offset += 12;
        let end = offset
            .checked_add(length)
            .context("fixture length overflow")?;
        frames.push(Frame {
            timestamp,
            bytes: bytes
                .get(offset..end)
                .context("truncated fixture payload")?,
        });
        offset = end;
    }
    ensure!(frames.len() == expected, "missing fixture frames");
    Ok(Clip {
        config,
        frames,
        rate,
        scale,
    })
}

fn read16(bytes: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        bytes
            .get(offset..offset + 2)
            .context("truncated IVF")?
            .try_into()?,
    ))
}
fn read32(bytes: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        bytes
            .get(offset..offset + 4)
            .context("truncated IVF")?
            .try_into()?,
    ))
}

