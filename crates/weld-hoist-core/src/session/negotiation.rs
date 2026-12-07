//! Admission checks shared by paired sessions and explicit source connections.

use anyhow::{Result, ensure};
use weld_hoist_protocol::{
    ProtocolRevision, SurfaceMode,
    bootstrap::{BootstrapAnswer, BootstrapOffer, PeerRole},
    presentation::{ReceiverPreferences, SourcePresentation},
};
use weld_media::VideoCodec;

/// Resolve the source's chosen codec against receiver capabilities before attaching media.
pub fn presentation(
    preferences: &ReceiverPreferences,
    codec: VideoCodec,
) -> Result<SourcePresentation> {
    ensure!(
        preferences.codecs.contains(&codec),
        "source selected an unsupported codec"
    );
    Ok(SourcePresentation {
        codec,
        stream_mode: preferences.stream_mode,
    })
}

pub fn encoded_offer(
    offer: &BootstrapOffer,
    preferences: &ReceiverPreferences,
) -> Result<SourcePresentation> {
    ProtocolRevision::CURRENT.ensure_compatible(offer.revision)?;
    ensure!(
        offer.role == PeerRole::Source,
        "bootstrap peer has the wrong role"
    );
    let SurfaceMode::EncodedOpaque(codec) = offer.mode else {
        anyhow::bail!("source selected an unsupported surface mode");
    };
    presentation(preferences, codec)
}

pub fn answer(answer: &BootstrapAnswer) -> Result<()> {
    ensure!(
        answer.role == PeerRole::Destination,
        "bootstrap peer returned the wrong role"
    );
    acknowledgement(answer.revision, answer.rejection.as_deref())
}

/// Verify the exact revision and propagate the receiver's admission failure.
pub fn acknowledgement(revision: ProtocolRevision, rejection: Option<&str>) -> Result<()> {
    ProtocolRevision::CURRENT.ensure_compatible(revision)?;
    if let Some(reason) = rejection {
        anyhow::bail!("destination rejected the session: {reason}");
    }
    Ok(())
}
