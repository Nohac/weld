//! Immutable single-packet imports for local encoded hoisting.

use std::{fs::File, io, os::fd::OwnedFd};

use bytes::Bytes;
use memmap2::Mmap;
use rustix::fs::{SealFlags, fcntl_get_seals};

/// Map one sealed packet without an intermediate receive vector. The caller
/// applies its wire size limit before import. The mapping owns its lifetime
/// independently of the descriptor and the sending process.
pub fn import_sealed_packet(descriptor: OwnedFd, length: usize) -> io::Result<Bytes> {
    let file = File::from(descriptor);
    let required = SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE;
    if !fcntl_get_seals(&file)?.contains(required) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "encoded access unit descriptor is not sealed",
        ));
    }
    if length == 0 || length > isize::MAX as usize || file.metadata()?.len() != length as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid sealed packet length",
        ));
    }
    // SAFETY: The kernel-enforced seals exclude writes and resizing, including
    // through other descriptors. Length was checked after verifying the seals.
    let mapping = unsafe { Mmap::map(&file)? };
    Ok(Bytes::from_owner(mapping))
}
