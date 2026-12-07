//! Runtime-independent hoist sessions and same-process loopback client adapter.

pub mod access;
pub mod gamepad;
pub mod input;
mod loopback;
mod relay;
#[cfg(feature = "sessions")]
pub mod session;
mod touch;
pub mod view;
pub mod view_input;

pub use relay::{
    DestinationPortCommand, DestinationPortEvent, DestinationPortRecord, DestinationRelayAdapter,
    HoistDestinationPort, HoistPortError, HoistPortResult, HoistSourcePort, SourceAdmission,
    SourcePortCommand, SourceRelayAdapter,
};
use weld_client::{
    ClientAdapterCommandEnvelope, ClientAdapterRegistration, ClientProvenance,
    ClientSourceDescriptor, ClientSourceId, ClientSurfaceId,
};
pub use weld_hoist_protocol::HoistSessionId;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HoistFamilyId(u64);

impl HoistFamilyId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoistSessionPhase {
    Active,
    Closed,
    Ending,
    Reclaiming,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum HoistSourceMode {
    PreservedSlot,
    Followed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReclaimScope {
    Member,
    Family,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoistEndpointCommand {
    Map {
        session: HoistSessionId,
        source: ClientSurfaceId,
    },
    Unmap {
        source: ClientSurfaceId,
    },
}

pub trait HoistEndpoint: Send + Sync {
    /// Participant identity supplied by the admitting session.
    fn participant(&self) -> Option<&str> {
        None
    }

    fn is_available(&self) -> bool {
        true
    }

    fn has_local_receiver(&self) -> bool {
        true
    }

    fn destination(&self, source: ClientSurfaceId) -> ClientSurfaceId;
    fn map(&self, session: HoistSessionId, source: ClientSurfaceId)
    -> ClientAdapterCommandEnvelope;
    fn unmap(&self, source: ClientSurfaceId) -> ClientAdapterCommandEnvelope;
}

#[derive(Clone, Copy, Debug)]
pub struct LoopbackEndpoint {
    source: ClientSourceId,
}

impl LoopbackEndpoint {
    pub const fn source(self) -> ClientSourceId {
        self.source
    }

    pub fn map(
        self,
        session: HoistSessionId,
        source: ClientSurfaceId,
    ) -> ClientAdapterCommandEnvelope {
        ClientAdapterCommandEnvelope::new(
            self.source,
            HoistEndpointCommand::Map { session, source },
        )
    }

    pub fn unmap(self, source: ClientSurfaceId) -> ClientAdapterCommandEnvelope {
        ClientAdapterCommandEnvelope::new(self.source, HoistEndpointCommand::Unmap { source })
    }

    pub const fn destination(self, source: ClientSurfaceId) -> ClientSurfaceId {
        relocated_surface(self.source, source)
    }
}

impl HoistEndpoint for LoopbackEndpoint {
    fn destination(&self, source: ClientSurfaceId) -> ClientSurfaceId {
        (*self).destination(source)
    }

    fn map(
        &self,
        session: HoistSessionId,
        source: ClientSurfaceId,
    ) -> ClientAdapterCommandEnvelope {
        (*self).map(session, source)
    }

    fn unmap(&self, source: ClientSurfaceId) -> ClientAdapterCommandEnvelope {
        (*self).unmap(source)
    }
}

pub fn loopback_registration(
    upstream: ClientSourceId,
    destination: ClientSourceId,
) -> (ClientAdapterRegistration, LoopbackEndpoint) {
    let descriptor = ClientSourceDescriptor::new(destination, ClientProvenance::Relocated);
    (
        loopback::registration(upstream, descriptor),
        loopback::endpoint(destination),
    )
}

pub const fn relocated_surface(
    destination: ClientSourceId,
    source: ClientSurfaceId,
) -> ClientSurfaceId {
    ClientSurfaceId::new(
        weld_client::ClientId::new(destination, source.client().local()),
        source.local(),
    )
}
