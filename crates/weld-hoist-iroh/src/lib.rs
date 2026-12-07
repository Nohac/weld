//! Encoded hoist transport over authenticated Iroh connections.

mod adb;
mod admission;
mod channel;
mod connection;
mod device;
mod diagnostics;
mod framing;
mod host;
mod inbox;
mod incoming;
mod media_queue;
mod notifier;
pub mod pairing;
mod peer;
mod private_file;
mod rendezvous;
mod reports;

pub use channel::{PacketReader, PacketWriter};
pub use connection::{IrohConnection, IrohConnector};
pub use device::{IrohConnectionProfile, IrohDeviceIdentity, IrohTrustedPeers};
pub use host::{
    IrohDnsPolicy, IrohHost, IrohNetwork, PendingDestinationConnection, PendingSourceAdmission,
};
pub use notifier::IrohNotifier;
pub use peer::{IrohDestinationPeer, IrohSourcePeer};
pub use reports::DiagnosticReports;

/// Authenticated Iroh endpoint identity, kept opaque to Weld policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IrohPeerIdentity(String);

impl IrohPeerIdentity {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
