//! RPC metadata. Descriptors travel on the private sequenced-packet channel.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use weld_media::VideoCodec;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Operation {
    Probe(PathBuf),
    Inspect,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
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
