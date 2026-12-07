//! Transport-neutral records shared by Weld hoist endpoints.
//!
//! Bindings own framing, serialization, native handles, media payload storage,
//! queues, and runtime integration. This crate owns only the records whose
//! meaning must remain identical across those bindings.

use std::fmt;

pub mod bootstrap;
pub mod device;
pub mod gamepad;
pub mod presentation;
pub mod service;
pub mod thumbnail;

use serde::{Deserialize, Serialize};
use weld_client::{
    ClientBufferId, ClientBufferUseId, ClientInputEvent, ClientRequest, ClientSurfaceId,
    WireClientInputEvent, WireClientSurfaceEvent,
};
use weld_media::{EncodedFrameKind, MediaFrameId, VideoCodec};

/// Sanity bound shared by encoded framing and payload admission.
pub const MAX_ENCODED_ACCESS_UNIT_BYTES: usize = 32 * 1024 * 1024;

/// Exact pre-1.0 protocol revision understood by this build.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProtocolRevision(u32);

impl ProtocolRevision {
    // Unreleased development baseline: rebuild peers together. This is not a
    // promise of schema compatibility between arbitrary development builds.
    pub const CURRENT: Self = Self(2);

    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }

    pub const fn ensure_compatible(self, peer: Self) -> Result<(), ProtocolRevisionMismatch> {
        if self.0 == peer.0 {
            Ok(())
        } else {
            Err(ProtocolRevisionMismatch { local: self, peer })
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProtocolRevisionMismatch {
    pub local: ProtocolRevision,
    pub peer: ProtocolRevision,
}

impl fmt::Display for ProtocolRevisionMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "hoist protocol revision {} does not match peer revision {}",
            self.local.raw(),
            self.peer.raw()
        )
    }
}

impl std::error::Error for ProtocolRevisionMismatch {}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct HoistSessionId(u64);

impl HoistSessionId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SurfaceMode {
    Native,
    EncodedOpaque(VideoCodec),
}

/// Source-to-destination semantic envelope.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SourceEnvelope<B> {
    pub session: HoistSessionId,
    pub message: SourceMessage<B>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SourceMessage<B> {
    Surface(WireClientSurfaceEvent<B>),
    BufferRetired {
        buffer: ClientBufferId,
    },
    Withdraw {
        surface: ClientSurfaceId,
    },
    Ended,
    // Added after the original surface messages; retain its wire discriminant.
    Mapped {
        surface: ClientSurfaceId,
    },
    /// Lossless cursor feedback, independent of encoded surface frames.
    Cursor {
        update: weld_client::ClientCursorUpdate,
        sequence: u64,
    },
    Gamepad(gamepad::GamepadStatus),
    /// Application audio authorized by this mapped surface.
    Audio {
        surface: ClientSurfaceId,
        packet: weld_media::audio::AudioPacket,
    },
}

/// Destination-to-source semantic envelope.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DestinationEnvelope {
    pub session: HoistSessionId,
    pub message: DestinationMessage,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum DestinationMessage {
    Request(ClientRequest),
    Input(WireClientInputEvent),
    BufferReleased {
        use_id: ClientBufferUseId,
    },
    Reclaim,
    /// Acknowledges receipt, not visibility or presentation of the cursor.
    CursorReceived {
        surface: ClientSurfaceId,
        sequence: u64,
    },
    Gamepad(gamepad::GamepadRequest),
}

impl DestinationMessage {
    pub fn input(event: ClientInputEvent) -> Self {
        Self::Input(event.into())
    }

    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Gamepad(_) => "gamepad",
            Self::Request(_) => "request",
            Self::Input(_) => "input",
            Self::BufferReleased { .. } => "buffer-released",
            Self::Reclaim => "reclaim",
            Self::CursorReceived { .. } => "cursor-received",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EncodedBuffer {
    pub frame: MediaFrameId,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EncodedAccessUnitHeader {
    pub frame: MediaFrameId,
    pub codec: VideoCodec,
    pub kind: EncodedFrameKind,
    pub timestamp_micros: u64,
    pub payload_bytes: u32,
}

/// Media-flow envelope whose payload binding is selected by the transport.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MediaEnvelope<A> {
    pub session: HoistSessionId,
    pub access_unit: A,
}
