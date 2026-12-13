//! Persistent generation-scoped encoders on the media child's RPC thread.

use crate::{
    EncodedPacket, FfmpegEncodeDevice, FfmpegEncoder, VaapiDevice, VaapiDmabuf,
    VaapiEncodeGeometry, VaapiEncoderSettings, VppConverter,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Instant,
};
use weld_media::{MediaFrameId, MediaStreamId, StreamGeneration};

// The encoded tracer assigns one persistent codec stream per surface-tree layer.
// Sixteen covers the observed Firefox and Blender trees while keeping VA context
// ownership explicitly bounded until capability-driven budgeting exists.
const MAX_ACTIVE_GENERATIONS: usize = 16;

type GenerationKey = (MediaStreamId, StreamGeneration);

/// Owned source pixels accepted by the hardware encoder worker.
pub enum VaapiEncodeInput {
    Dmabuf(VaapiDmabuf),
    PackedBgra {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
}

impl VaapiEncodeInput {
    fn extent(&self) -> (u32, u32) {
        match self {
            Self::Dmabuf(frame) => (frame.width, frame.height),
            Self::PackedBgra { width, height, .. } => (*width, *height),
        }
    }
}

pub struct VaapiEncodeRequest {
    pub token: u64,
    pub frame: MediaFrameId,
    pub timestamp_micros: u64,
    pub settings: VaapiEncoderSettings,
    pub input: VaapiEncodeInput,
}

struct EncoderSession {
    encoder: FfmpegEncoder,
    visible_size: (u32, u32),
    coded_size: (u32, u32),
    settings: VaapiEncoderSettings,
}

#[derive(Default)]
struct EncodeGeometryCache {
    h264: Option<VaapiEncodeGeometry>,
    av1: Option<VaapiEncodeGeometry>,
}

impl EncodeGeometryCache {
    fn get(
        &mut self,
        device: &VaapiDevice,
        codec: weld_media::VideoCodec,
    ) -> Result<VaapiEncodeGeometry> {
        let cached = match codec {
            weld_media::VideoCodec::H264 => &mut self.h264,
            weld_media::VideoCodec::Av1 => &mut self.av1,
            weld_media::VideoCodec::Vp9 => anyhow::bail!("VP9 VA-API encoding is not implemented"),
        };
        if let Some(geometry) = *cached {
            return Ok(geometry);
        }
        let geometry = crate::probe::query_encode_geometry(device, codec)?;
        *cached = Some(geometry);
        Ok(geometry)
    }
}

pub struct Encoder {
    sessions: HashMap<GenerationKey, EncoderSession>,
    geometries: EncodeGeometryCache,
    vpp: Option<VppConverter>,
    ffmpeg_device: FfmpegEncodeDevice,
    device: VaapiDevice,
    dump_directory: Option<PathBuf>,
}

impl Encoder {
    pub fn open(render_node: &Path, dump_directory: Option<PathBuf>) -> Result<Self> {
        let device = VaapiDevice::open(render_node)?;
        let vpp = dump_directory
            .as_ref()
            .map(|_| device.vpp_converter())
            .transpose()?;
        Ok(Self {
            sessions: HashMap::new(),
            geometries: EncodeGeometryCache::default(),
            vpp,
            ffmpeg_device: FfmpegEncodeDevice::open(render_node)?,
            device,
            dump_directory,
        })
    }

    pub fn retire(&mut self, stream: MediaStreamId, generation: StreamGeneration) {
        self.sessions.remove(&(stream, generation));
    }

    pub fn encode(&mut self, request: VaapiEncodeRequest) -> Result<EncodedPacket> {
        let Self {
            sessions,
            geometries,
            device,
            ffmpeg_device,
            vpp,
            dump_directory,
        } = self;
        let dump_directory = dump_directory.as_deref();
        let vpp = vpp.as_ref();
        let key = (request.frame.stream, request.frame.generation);
        let (visible_width, visible_height) = request.input.extent();
        let visible_size = (visible_width, visible_height);
        if reserve_generation(sessions, key, "VA-API encoder layer-stream limit reached")? {
            let geometry = geometries.get(device, request.settings.codec())?;
            let coded_size = geometry.coded_extent(visible_width, visible_height)?;
            let encoder = FfmpegEncoder::new(
                request.settings,
                geometry,
                ffmpeg_device,
                visible_width,
                visible_height,
            )?;
            tracing::info!(target: "weld_media_diag",
            stream = request.frame.stream.raw(),
            generation = request.frame.generation.raw(),
            codec = ?request.settings.codec(),
            frame_rate_millihertz = request.settings.frame_rate_millihertz(),
            bitrate_bits = request.settings.bitrate_bits(),
            visible_width, visible_height,
            "opened VA-API encoder generation");
            sessions.insert(
                key,
                EncoderSession {
                    encoder,
                    visible_size,
                    coded_size,
                    settings: request.settings,
                },
            );
        }
        let active_sessions = sessions.len();
        {
            let session = sessions
                .get_mut(&key)
                .context("VA-API encoder session disappeared")?;
            ensure!(
                session.visible_size == visible_size && session.settings == request.settings,
                "encoded stream generation configuration changed without retirement"
            );
            if should_dump_stages(request.frame)
                && let Some(directory) = dump_directory
                && let Some(vpp) = vpp
            {
                let dumped = match &request.input {
                    VaapiEncodeInput::Dmabuf(input) => {
                        dump_encode_source(vpp, directory, request.frame, input, visible_size)
                    }
                    VaapiEncodeInput::PackedBgra {
                        width,
                        height,
                        pixels,
                    } => vpp.upload_bgra(*width, *height, pixels).and_then(|input| {
                        dump_encode_source(vpp, directory, request.frame, &input, visible_size)
                    }),
                };
                if let Err(error) = dumped {
                    tracing::warn!(%error, frame = ?request.frame, "could not record VA-API encode stages");
                }
            }
            let started_at = Instant::now();
            let packet = match request.input {
                VaapiEncodeInput::Dmabuf(input) => {
                    session.encoder.encode(input, request.timestamp_micros)?
                }
                VaapiEncodeInput::PackedBgra {
                    width,
                    height,
                    pixels,
                } => {
                    session
                        .encoder
                        .encode_bgra(width, height, pixels, request.timestamp_micros)?
                }
            };
            tracing::trace!(
                stream = request.frame.stream.raw(),
                generation = request.frame.generation.raw(),
                sequence = request.frame.sequence,
                codec = ?request.settings.codec(),
                visible_width,
                visible_height,
                coded_width = session.coded_size.0,
                coded_height = session.coded_size.1,
                bitrate_bits = request.settings.bitrate_bits(),
                active_sessions,
                payload_bytes = packet.bytes()?.len(),
                encode_micros = started_at.elapsed().as_micros(),
                "encoded VA-API frame"
            );
            ensure!(
                packet.timestamp_micros == request.timestamp_micros,
                "FFmpeg encoder changed the submitted frame timestamp"
            );
            Ok(packet)
        }
    }
}

fn should_dump_stages(frame: MediaFrameId) -> bool {
    frame.sequence <= 300 && frame.sequence.is_multiple_of(30)
}

fn dump_encode_source(
    vpp: &VppConverter,
    directory: &std::path::Path,
    frame: MediaFrameId,
    source: &VaapiDmabuf,
    visible_size: (u32, u32),
) -> Result<()> {
    let directory = directory.join("stages");
    std::fs::create_dir_all(&directory).with_context(|| {
        format!(
            "could not create stage dump directory {}",
            directory.display()
        )
    })?;
    let stem = format!(
        "stream-{}-generation-{}-sequence-{}",
        frame.stream.raw(),
        frame.generation.raw(),
        frame.sequence
    );
    crate::diagnostics::write_xrgb_ppm(
        vpp,
        source,
        visible_size.0,
        visible_size.1,
        &directory.join(format!("{stem}-source.ppm")),
    )?;
    Ok(())
}

fn reserve_generation<T>(
    sessions: &mut HashMap<GenerationKey, T>,
    key: GenerationKey,
    limit_message: &'static str,
) -> Result<bool> {
    if sessions.contains_key(&key) {
        return Ok(false);
    }
    sessions.retain(|(stream, _), _| *stream != key.0);
    ensure!(sessions.len() < MAX_ACTIVE_GENERATIONS, limit_message);
    Ok(true)
}
