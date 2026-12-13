use std::os::fd::{AsFd, OwnedFd};

use anyhow::{Context, Result, ensure};
use smithay::utils::SealedFile;
use weld_hoist_protocol::{EncodedAccessUnitHeader, MAX_ENCODED_ACCESS_UNIT_BYTES};
use weld_media::EncodedAccessUnit;
use weld_media_shm::import_sealed_packet;

use crate::{LocalEncodedAccessUnit, ensure_descriptors_consumed};

pub(crate) fn export_access_unit(
    access_unit: &EncodedAccessUnit,
) -> Result<(LocalEncodedAccessUnit, Vec<OwnedFd>)> {
    ensure!(
        !access_unit.payload.is_empty()
            && access_unit.payload.len() <= MAX_ENCODED_ACCESS_UNIT_BYTES,
        "encoded access unit has an invalid length"
    );
    let payload_bytes = u32::try_from(access_unit.payload.len())
        .context("encoded access unit length exceeds wire range")?;
    let sealed = SealedFile::with_data(c"weld-encoded-frame", &access_unit.payload)
        .context("failed to seal encoded access unit")?;
    let descriptor = sealed
        .as_fd()
        .try_clone_to_owned()
        .context("failed to duplicate encoded access unit descriptor")?;
    Ok((
        LocalEncodedAccessUnit {
            header: EncodedAccessUnitHeader {
                frame: access_unit.frame,
                codec: access_unit.codec,
                kind: access_unit.kind,
                timestamp_micros: access_unit.timestamp_micros,
                payload_bytes,
            },
            payload_descriptor: 0,
        },
        vec![descriptor],
    ))
}

pub(crate) fn import_access_unit(
    access_unit: LocalEncodedAccessUnit,
    descriptors: Vec<OwnedFd>,
) -> Result<EncodedAccessUnit> {
    let mut descriptors = descriptors.into_iter().map(Some).collect::<Vec<_>>();
    let descriptor = descriptors
        .get_mut(usize::from(access_unit.payload_descriptor))
        .context("encoded payload descriptor index is out of bounds")?
        .take()
        .context("encoded payload descriptor index was reused")?;
    ensure_descriptors_consumed(&descriptors)?;
    let payload_bytes = usize::try_from(access_unit.header.payload_bytes)
        .context("encoded access unit length exceeds address space")?;
    ensure!(
        payload_bytes > 0 && payload_bytes <= MAX_ENCODED_ACCESS_UNIT_BYTES,
        "encoded access unit has an invalid length"
    );
    Ok(EncodedAccessUnit {
        frame: access_unit.header.frame,
        codec: access_unit.header.codec,
        kind: access_unit.header.kind,
        timestamp_micros: access_unit.header.timestamp_micros,
        payload: import_sealed_packet(descriptor, payload_bytes)?,
    })
}
