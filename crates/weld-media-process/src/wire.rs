//! RPC metadata. Descriptors travel on the private sequenced-packet channel.

use std::path::PathBuf;

use crate::encode::{Frame, Grant};
use crate::{buffer::Layout, decode::Decode};
use serde::{Deserialize, Serialize};
use weld_media::{EncodedFrameKind, MediaFrameId, MediaStreamId, StreamGeneration, VideoCodec};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Operation {
    OpenEncoder(PathBuf, Option<PathBuf>),
    Encode(Frame),
    Publish(Grant),
    OpenDecoder(PathBuf, usize),
    Decode(Decode),
    Finish,
    Retire(MediaStreamId, StreamGeneration),
    Probe(PathBuf),
    Inspect,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Ready,
    Encoded(u64, usize, EncodedFrameKind),
    Published(u64),
    Decoded(MediaFrameId, Layout),
    Probed(Capabilities),
    Inspected,
}

/// A worker's validated hardware codec and conversion combinations.
#[derive(Debug, Serialize, Deserialize)]
pub struct Capabilities {
    pub vendor: String,
    pub encode: Vec<VideoCodec>,
    pub decode: Vec<VideoCodec>,
}

#[tarpc::service]
pub(crate) trait Media {
    async fn execute(
        serial: u64,
        descriptors: usize,
        operation: Operation,
    ) -> Result<(Reply, usize), String>;
}
