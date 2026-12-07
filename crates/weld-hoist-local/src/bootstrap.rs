use std::os::fd::OwnedFd;

use anyhow::Result;
use weld_hoist_core::session::negotiation;
use weld_hoist_protocol::ProtocolRevision;

use crate::{
    LocalBootstrapAcknowledgement, LocalBootstrapOffer, LocalPacketConnection, LocalPeerRole,
    LocalSurfaceMode, TransportError,
};

pub struct LocalTransportConnections {
    pub mode: LocalSurfaceMode,
    pub control: LocalPacketConnection,
    pub media: Option<LocalPacketConnection>,
}

pub fn bootstrap_source(
    control: LocalPacketConnection,
    mode: LocalSurfaceMode,
) -> Result<LocalTransportConnections, TransportError> {
    let (media, descriptors) = match mode {
        LocalSurfaceMode::Native => (None, Vec::new()),
        LocalSurfaceMode::EncodedOpaque(_) => {
            let (source, destination) = LocalPacketConnection::source_handoff_pair()?;
            (Some(source), vec![destination])
        }
    };
    control.queue(
        &LocalBootstrapOffer {
            revision: ProtocolRevision::CURRENT,
            mode,
            media_descriptor: media.as_ref().map(|_| 0),
        },
        descriptors,
    )?;
    control.flush_blocking()?;
    let acknowledgement = control.receive_blocking::<LocalBootstrapAcknowledgement>()?;
    if !acknowledgement.file_descriptors.is_empty() {
        return Err(TransportError::Protocol(
            "bootstrap acknowledgement attached unexpected descriptors".to_owned(),
        ));
    }
    negotiation::acknowledgement(
        acknowledgement.message.revision,
        acknowledgement.message.rejection.as_deref(),
    )
    .map_err(|error| TransportError::Protocol(error.to_string()))?;
    Ok(LocalTransportConnections {
        mode,
        control,
        media,
    })
}

pub fn bootstrap_destination(
    control: LocalPacketConnection,
    validate: impl FnOnce(LocalSurfaceMode) -> Result<()>,
) -> Result<LocalTransportConnections, TransportError> {
    let offer = control.receive_blocking::<LocalBootstrapOffer>()?;
    let mode = offer.message.mode;
    let result = match ProtocolRevision::CURRENT.ensure_compatible(offer.message.revision) {
        Err(error) => Err(error.to_string()),
        Ok(()) => match validate(mode) {
            Ok(()) => receive_media_connection(
                mode,
                offer.message.media_descriptor,
                offer.file_descriptors,
            )
            .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        },
    };
    control.queue(
        &LocalBootstrapAcknowledgement {
            revision: ProtocolRevision::CURRENT,
            rejection: result.as_ref().err().cloned(),
        },
        Vec::new(),
    )?;
    control.flush_blocking()?;
    let media = result.map_err(TransportError::Protocol)?;
    Ok(LocalTransportConnections {
        mode,
        control,
        media,
    })
}

fn receive_media_connection(
    mode: LocalSurfaceMode,
    descriptor_index: Option<u16>,
    mut descriptors: Vec<OwnedFd>,
) -> Result<Option<LocalPacketConnection>, TransportError> {
    match mode {
        LocalSurfaceMode::Native => {
            if descriptor_index.is_some() || !descriptors.is_empty() {
                return Err(TransportError::Protocol(
                    "native bootstrap attached a media channel".to_owned(),
                ));
            }
            Ok(None)
        }
        LocalSurfaceMode::EncodedOpaque(_) => {
            let index = descriptor_index.ok_or_else(|| {
                TransportError::Protocol("encoded bootstrap omitted its media channel".to_owned())
            })?;
            if descriptors.len() != 1 || index != 0 {
                return Err(TransportError::Protocol(
                    "encoded bootstrap must attach exactly one media channel".to_owned(),
                ));
            }
            let descriptor = descriptors.remove(0);
            LocalPacketConnection::from_received_fd(descriptor, LocalPeerRole::Destination)
                .map(Some)
        }
    }
}
