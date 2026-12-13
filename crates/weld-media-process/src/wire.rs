//! RPC metadata. Descriptors travel on the private sequenced-packet channel.

use std::path::PathBuf;

use crate::encode::{Frame, Grant};
use serde::{Deserialize, Serialize};
use weld_media::{EncodedFrameKind, VideoCodec};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Operation {
    OpenEncoder(PathBuf, Option<PathBuf>),
    Encode(Frame),
    Publish(Grant),
    Probe(PathBuf),
    Inspect,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Ready,
    Encoded(u64, usize, EncodedFrameKind),
    Published(u64),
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
