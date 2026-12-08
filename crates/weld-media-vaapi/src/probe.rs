use std::{error::Error, fmt, path::Path};

use anyhow::{Context, ensure};
use weld_media::VideoCodec;
pub use weld_vaapi::EncodeEntrypoint as VaapiEncodeEntrypoint;
use weld_vaapi::{Profile, VaapiDevice};

/// Queried encoder limits plus Weld's conservative coded-geometry policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VaapiEncodeGeometry {
    codec: VideoCodec,
    entrypoint: VaapiEncodeEntrypoint,
    minimum_width: Option<u32>,
    minimum_height: Option<u32>,
    maximum_width: u32,
    maximum_height: u32,
}

impl VaapiEncodeGeometry {
    pub fn coded_extent(
        self,
        visible_width: u32,
        visible_height: u32,
    ) -> anyhow::Result<(u32, u32)> {
        ensure!(
            visible_width > 0 && visible_height > 0,
            "VA-API encoder visible extent is empty"
        );
        ensure!(
            visible_width <= self.maximum_width && visible_height <= self.maximum_height,
            "visible extent {visible_width}x{visible_height} exceeds VA-API encoder maximum {}x{}",
            self.maximum_width,
            self.maximum_height
        );
        let mut coded_width = self
            .minimum_width
            .map_or(visible_width, |minimum| visible_width.max(minimum));
        let mut coded_height = self
            .minimum_height
            .map_or(visible_height, |minimum| visible_height.max(minimum));
        if self.codec == VideoCodec::Av1 {
            // Mesa can re-raise AV1 padding beyond its checked align-2 bound.
            // Even NV12 picture dimensions avoid that path on both VCN4 and
            // VCN5. This is backend policy, not an AV1 bitstream restriction.
            // pad_vaapi preserves the visible rectangle; see docs/vaapi-workarounds.md.
            coded_width = coded_width
                .checked_next_multiple_of(2)
                .context("AV1 coded width alignment overflow")?;
            coded_height = coded_height
                .checked_next_multiple_of(2)
                .context("AV1 coded height alignment overflow")?;
        }
        ensure!(
            coded_width <= self.maximum_width && coded_height <= self.maximum_height,
            "coded extent {coded_width}x{coded_height} exceeds VA-API encoder maximum {}x{}",
            self.maximum_width,
            self.maximum_height
        );
        Ok((coded_width, coded_height))
    }

    pub const fn entrypoint(self) -> VaapiEncodeEntrypoint {
        self.entrypoint
    }

    pub const fn minimum(self) -> (Option<u32>, Option<u32>) {
        (self.minimum_width, self.minimum_height)
    }

    pub const fn maximum(self) -> (u32, u32) {
        (self.maximum_width, self.maximum_height)
    }
}

/// Hardware capabilities used by Weld's initial FFmpeg VA-API backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaapiCapabilities {
    pub vendor: String,
    pub h264_decode: bool,
    pub h264_encode: Option<VaapiEncodeEntrypoint>,
    pub av1_decode: bool,
    pub av1_encode: Option<VaapiEncodeEntrypoint>,
    pub video_processing: bool,
}

impl VaapiCapabilities {
    pub const fn supports_encode(&self, codec: VideoCodec) -> bool {
        let encoder = match codec {
            VideoCodec::H264 => self.h264_encode.is_some(),
            VideoCodec::Av1 => self.av1_encode.is_some(),
            VideoCodec::Vp9 => false,
        };
        encoder && self.video_processing
    }
    pub const fn supports_decode(&self, codec: VideoCodec) -> bool {
        let decoder = match codec {
            VideoCodec::H264 => self.h264_decode,
            VideoCodec::Av1 => self.av1_decode,
            VideoCodec::Vp9 => false,
        };
        decoder && self.video_processing
    }

    pub const fn supports_round_trip(&self, codec: VideoCodec) -> bool {
        let codec = match codec {
            VideoCodec::H264 => self.h264_decode && self.h264_encode.is_some(),
            VideoCodec::Av1 => self.av1_decode && self.av1_encode.is_some(),
            VideoCodec::Vp9 => false,
        };
        codec && self.video_processing
    }
}

/// Failure category used to keep environment errors distinct from unsupported hardware.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VaapiProbeError {
    Environment(String),
    Operation(String),
}

impl fmt::Display for VaapiProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Environment(message) => {
                write!(formatter, "VA-API environment unavailable: {message}")
            }
            Self::Operation(message) => {
                write!(formatter, "VA-API capability query failed: {message}")
            }
        }
    }
}

impl Error for VaapiProbeError {}

/// Opens the exact DRM render node selected by Weld and queries the first tracer path.
pub fn probe_vaapi_device(
    render_node: impl AsRef<Path>,
) -> Result<VaapiCapabilities, VaapiProbeError> {
    let device = VaapiDevice::open(render_node.as_ref()).map_err(|error| {
        VaapiProbeError::Environment(format!(
            "could not open {}: {error:#}",
            render_node.as_ref().display()
        ))
    })?;
    let query = || -> anyhow::Result<_> {
        Ok((
            device.vendor()?,
            device.profile(Profile::H264ConstrainedBaseline)?,
            device.profile(Profile::Av1Main)?,
            device.supports_processing()?,
        ))
    };
    let (vendor, h264, av1, video_processing) =
        query().map_err(|error| VaapiProbeError::Operation(format!("{error:#}")))?;
    Ok(VaapiCapabilities {
        vendor,
        h264_decode: h264.decode,
        h264_encode: h264.encode,
        av1_decode: av1.decode,
        av1_encode: av1.encode,
        video_processing,
    })
}

pub(crate) fn query_encode_geometry(
    device: &VaapiDevice,
    codec: VideoCodec,
) -> anyhow::Result<VaapiEncodeGeometry> {
    let profile = match codec {
        VideoCodec::H264 => Profile::H264ConstrainedBaseline,
        VideoCodec::Av1 => Profile::Av1Main,
        VideoCodec::Vp9 => anyhow::bail!("VP9 VA-API encoding is not implemented"),
    };
    let entrypoint = device
        .profile(profile)?
        .encode
        .context("VA-API exposes no supported encode entrypoint")?;
    let limits = device.encode_limits(profile, entrypoint)?;
    let mut minimum_width = limits.minimum_width;
    let mut minimum_height = limits.minimum_height;
    let maximum_width = limits.maximum_width.unwrap_or(i32::MAX as u32);
    let maximum_height = limits.maximum_height.unwrap_or(i32::MAX as u32);
    if codec == VideoCodec::Av1 {
        minimum_width.get_or_insert(128);
        minimum_height.get_or_insert(128);
    }
    if let Some(minimum) = minimum_width {
        ensure!(
            minimum <= maximum_width,
            "VA-API encoder minimum width exceeds its maximum"
        );
    }
    if let Some(minimum) = minimum_height {
        ensure!(
            minimum <= maximum_height,
            "VA-API encoder minimum height exceeds its maximum"
        );
    }
    Ok(VaapiEncodeGeometry {
        codec,
        entrypoint,
        minimum_width,
        minimum_height,
        maximum_width,
        maximum_height,
    })
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
