//! Unix seqpacket binding for the transport-neutral encoded hoist ports.

use tracing::warn;
use weld_hoist_core::{HoistPortError, HoistPortResult};
use weld_hoist_encoded::{
    EncodedDestinationTransport, EncodedSourceTransport, ReceiveBudget, SendStatus,
    SourceTransportPacket,
};
use weld_hoist_protocol::{DestinationEnvelope, MAX_ENCODED_ACCESS_UNIT_BYTES};

use crate::{
    LocalDestinationPacket, LocalEncodedSourcePacket, LocalMediaPacket, LocalPacketConnection,
    TransportError, import_access_unit, media::export_access_unit,
};

#[derive(Clone)]
pub struct LocalEncodedSourceTransport {
    control: LocalPacketConnection,
    media: LocalPacketConnection,
}

impl LocalEncodedSourceTransport {
    pub(crate) fn new(control: LocalPacketConnection, media: LocalPacketConnection) -> Self {
        Self { control, media }
    }
}

impl weld_hoist_encoded::SourceConnection for LocalEncodedSourceTransport {}
impl weld_hoist_core::session::pairing::ConnectionControl for LocalEncodedSourceTransport {
    fn close(&self) {
        self.disconnect();
    }
    fn is_connected(&self) -> bool {
        !self.control.is_disconnected() && !self.media.is_disconnected()
    }
}

impl EncodedSourceTransport for LocalEncodedSourceTransport {
    fn audio_wake(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
        let connection = self.control.clone();
        Some(std::sync::Arc::new(move || connection.notify()))
    }
    fn try_send(
        &self,
        packet: SourceTransportPacket,
    ) -> HoistPortResult<SendStatus<SourceTransportPacket>> {
        if let SourceTransportPacket::Media(media) = &packet
            && !self
                .media
                .can_queue(1, media.access_unit.payload.len().saturating_add(1024))
        {
            return Ok(SendStatus::Busy(packet));
        }
        let result = match &packet {
            SourceTransportPacket::Control(packet) => self.control.try_queue(packet, Vec::new(), 0),
            SourceTransportPacket::Media(packet) => {
                let (access_unit, descriptors) = export_access_unit(&packet.access_unit)
                    .map_err(|error| TransportError::Protocol(error.to_string()))?;
                self.media.try_queue(
                    &LocalMediaPacket {
                        session: packet.session,
                        access_unit,
                    },
                    descriptors,
                    packet.access_unit.payload.len(),
                )
            }
        };
        match result {
            Ok(()) => Ok(SendStatus::Sent),
            Err(TransportError::SendQueueFull { .. }) => Ok(SendStatus::Busy(packet)),
            Err(error) => Err(transport_error(error)),
        }
    }

    fn media_headroom(&self) -> bool {
        let (records, bytes) = self.media.send_backlog();
        records < 4 && bytes < 8 * 1024 * 1024
    }

    fn drain(&self) -> HoistPortResult<Vec<DestinationEnvelope>> {
        let packets = self
            .control
            .drain::<LocalDestinationPacket>()
            .map_err(transport_error)?;
        packets
            .into_iter()
            .map(|packet| {
                if packet.file_descriptors.is_empty() {
                    Ok(packet.message)
                } else {
                    Err(protocol_error(
                        "destination control packet attached descriptors",
                    ))
                }
            })
            .collect()
    }

    fn disconnect(&self) {
        record_disconnect(
            &self.control,
            "encoded source relay rejected protocol state",
        );
        record_disconnect(&self.media, "encoded source relay rejected protocol state");
    }
}

pub(crate) struct LocalEncodedDestinationTransport {
    control: LocalPacketConnection,
    media: LocalPacketConnection,
}

impl LocalEncodedDestinationTransport {
    pub(crate) fn new(
        control: LocalPacketConnection,
        media: LocalPacketConnection,
    ) -> Result<Self, TransportError> {
        // At most two sealed payload descriptors wait outside decoder admission.
        media.set_receive_limit(2)?;
        Ok(Self { control, media })
    }
}

impl EncodedDestinationTransport for LocalEncodedDestinationTransport {
    fn send(&self, packet: DestinationEnvelope) -> HoistPortResult<()> {
        self.control
            .queue(&packet, Vec::new())
            .map_err(transport_error)
    }

    fn drain(&self, budget: ReceiveBudget) -> HoistPortResult<Vec<SourceTransportPacket>> {
        let control = self
            .control
            .drain_limited::<LocalEncodedSourcePacket>(budget.control_records)
            .map_err(transport_error)?;
        let media = self
            .media
            .drain_limited::<LocalMediaPacket>(
                budget
                    .media_records
                    .min(budget.media_bytes / MAX_ENCODED_ACCESS_UNIT_BYTES),
            )
            .map_err(transport_error)?;
        let mut packets = Vec::with_capacity(control.len() + media.len());
        for packet in control {
            if !packet.file_descriptors.is_empty() {
                return Err(protocol_error(
                    "encoded control packet attached descriptors",
                ));
            }
            packets.push(SourceTransportPacket::Control(packet.message));
        }
        for packet in media {
            let access_unit =
                import_access_unit(packet.message.access_unit, packet.file_descriptors)
                    .map_err(protocol_error)?;
            packets.push(SourceTransportPacket::Media(
                weld_hoist_protocol::MediaEnvelope {
                    session: packet.message.session,
                    access_unit,
                },
            ));
        }
        Ok(packets)
    }

    fn wake_if_readable(&self, budget: ReceiveBudget) -> HoistPortResult<()> {
        if budget.control_records > 0 {
            self.control.wake_buffered().map_err(transport_error)?;
        }
        if budget.media_records > 0 && budget.media_bytes >= MAX_ENCODED_ACCESS_UNIT_BYTES {
            self.media.wake_buffered().map_err(transport_error)?;
        }
        Ok(())
    }

    fn disconnect(&self) {
        record_disconnect(
            &self.control,
            "encoded destination relay rejected protocol state",
        );
        record_disconnect(
            &self.media,
            "encoded destination relay rejected protocol state",
        );
    }
}

fn record_disconnect(connection: &LocalPacketConnection, message: &str) {
    if !connection.is_disconnected() {
        connection.record_failure(TransportError::Protocol(message.to_owned()));
    }
}

fn transport_error(error: TransportError) -> HoistPortError {
    warn!(%error, "encoded local hoist transport failed");
    Box::new(error)
}

fn protocol_error(error: impl std::fmt::Display) -> HoistPortError {
    Box::new(TransportError::Protocol(error.to_string()))
}
