use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsFd, OwnedFd},
};

use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
use weld_media_shm::import_sealed_packet;

#[test]
fn only_fully_sealed_exact_length_packets_can_be_shared() -> io::Result<()> {
    let mut file = File::from(memfd_create(
        "frame",
        MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC,
    )?);
    file.write_all(b"payload")?;
    let duplicate = || file.as_fd().try_clone_to_owned();
    fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::GROW)?;
    assert!(import_sealed_packet(duplicate()?, 7).is_err());
    fcntl_add_seals(&file, SealFlags::WRITE)?;
    assert!(import_sealed_packet(duplicate()?, 6).is_err());
    assert!(import_sealed_packet(duplicate()?, 8).is_err());
    let bytes = import_sealed_packet(OwnedFd::from(file), 7)?;
    assert_eq!(&bytes[..], b"payload");
    Ok(())
}
