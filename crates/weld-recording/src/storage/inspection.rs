//! Descriptor handoff for completed recordings. Only the index and request
//! cross the manifest file. Every packet remains in the same anonymous spool.

use std::{
    fs::File,
    io::{BufReader, BufWriter, Seek, Write},
    os::fd::AsRawFd,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use weld_media::EncodedFrameKind;

use super::{AudioFrame, EncodedFrame, Packet, Payload};
use crate::{Clip, FrameOptions, Info, MAX_BYTES, SheetOptions, frame, sheet, video};

#[derive(Serialize, Deserialize)]
pub enum Inspection {
    Frame(FrameOptions),
    Sheet(SheetOptions),
    Video,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    request: Inspection,
    info: Info,
    frames: Vec<(EncodedFrameKind, Location)>,
    audio: Vec<(u64, u64, Location)>,
}

#[derive(Serialize, Deserialize)]
struct Location {
    offset: u64,
    length: usize,
}

impl Location {
    fn from_payload(payload: &Payload, spool: &Arc<File>) -> Result<Self> {
        let Payload::Stored {
            file,
            offset,
            length,
        } = payload
        else {
            anyhow::bail!("inspection requires a spooled recording");
        };
        ensure!(
            Arc::ptr_eq(file, spool),
            "recording includes unrelated spools"
        );
        Ok(Self {
            offset: *offset,
            length: *length,
        })
    }

    fn resolve(self, file: &Arc<File>, size: u64) -> Result<Payload> {
        ensure!(
            self.offset
                .checked_add(self.length as u64)
                .is_some_and(|end| end <= size),
            "packet outside recording"
        );
        Ok(Payload::Stored {
            file: file.clone(),
            offset: self.offset,
            length: self.length,
        })
    }
}

impl Clip {
    /// Snapshot the immutable index and give the worker read-only access to
    /// the packet spool. Neither descriptor shares a seek cursor with storage.
    pub fn inspection_files(&self, request: Inspection) -> Result<(File, File)> {
        let first = self.frames.first().context("recording has no frames")?;
        let Payload::Stored { file, .. } = &first.unit.payload else {
            anyhow::bail!("inspection requires a spooled recording");
        };
        let manifest = Manifest {
            request,
            info: self.info.clone(),
            frames: self
                .frames
                .iter()
                .map(|frame| {
                    Ok((
                        frame.unit.kind,
                        Location::from_payload(&frame.unit.payload, file)?,
                    ))
                })
                .collect::<Result<_>>()?,
            audio: self
                .audio
                .iter()
                .map(|packet| {
                    Ok((
                        packet.stream,
                        packet.timestamp_micros,
                        Location::from_payload(&packet.payload, file)?,
                    ))
                })
                .collect::<Result<_>>()?,
        };
        let mut index = BufWriter::new(tempfile::tempfile()?);
        serde_json::to_writer(&mut index, &manifest)?;
        index.flush()?;
        let mut index = index.into_inner()?;
        index.rewind()?;
        Ok((
            index,
            File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))?,
        ))
    }
}

/// Process entry for a single inspection. The parent supervises authorization
/// while this child holds the recording descriptors.
pub fn inspect(index: File, spool: File) -> Result<File> {
    let Manifest {
        request,
        info,
        frames,
        audio,
    } = serde_json::from_reader(BufReader::new(index))?;
    let size = spool.metadata()?.len();
    ensure!(
        size <= MAX_BYTES as u64 && frames.len() == info.frames.len(),
        "invalid recording index"
    );
    let file = Arc::new(spool);
    let frames = frames
        .into_iter()
        .zip(&info.frames)
        .map(|((kind, location), frame)| {
            Ok(EncodedFrame {
                info: frame.clone(),
                unit: Packet {
                    codec: info.codec.into(),
                    kind,
                    payload: location.resolve(&file, size)?,
                },
            })
        })
        .collect::<Result<_>>()?;
    let audio = audio
        .into_iter()
        .map(|(stream, timestamp_micros, location)| {
            Ok(AudioFrame {
                stream,
                timestamp_micros,
                payload: location.resolve(&file, size)?,
            })
        })
        .collect::<Result<_>>()?;
    let clip = Clip {
        info,
        frames,
        audio,
    };
    let image = match request {
        Inspection::Frame(options) => frame(&clip, options, || Ok(()))?,
        Inspection::Sheet(options) => sheet(&clip, options, || Ok(()))?,
        Inspection::Video => return Ok(video(&clip, || Ok(()))?.0),
    };
    let mut result = tempfile::tempfile()?;
    serde_json::to_writer(&mut result, &image)?;
    result.rewind()?;
    Ok(result)
}
