use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{fs::FileExt, net::UnixStream, process::ExitStatusExt},
    },
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use rustix::process::Signal;
use weld_media_shm::OutputPool;

#[test]
fn sizing_uses_two_seconds_and_rejects_impossible_requests() -> io::Result<()> {
    assert!(OutputPool::new(0, 1, || {}).is_err());
    assert!(OutputPool::new(u64::MAX, 1024, || {}).is_err());
    assert!(OutputPool::new(8_000_001, 2_000_000, || {}).is_err());
    for (rate, expected) in [(8_000_000, 2_000_000), (16_000_000, 4_000_000), (17, 5)] {
        let mut pool = OutputPool::new(rate, expected, || {})?;
        assert_eq!(pool.capacity(), expected);
        assert!(pool.try_reserve(0).is_err());
        assert!(pool.try_reserve(expected + 1).is_err());
        assert_eq!(
            pool.try_reserve(expected)?.expect("full grant").range(),
            0..expected
        );
    }
    Ok(())
}

#[test]
fn pressure_and_fragmentation_wait_for_last_reader_without_growing() -> io::Result<()> {
    let (wake, returned) = mpsc::channel();
    let mut pool = OutputPool::new(48, 128, move || {
        let _ = wake.send(());
    })?;
    let first = pool.try_reserve(4)?.expect("first");
    let middle = pool.try_reserve(4)?.expect("middle").publish();
    let last = pool.try_reserve(4)?.expect("last");
    let held = middle.slice(1..3);
    drop(middle);
    assert!(returned.try_recv().is_err());
    drop(last);
    drop(first);
    assert_eq!(returned.try_iter().count(), 2);
    assert!(pool.try_reserve(5)?.is_none());
    assert_eq!(pool.capacity(), 12);
    thread::spawn(move || drop(held))
        .join()
        .expect("reader exited");
    returned.try_recv().expect("last release woke the host");
    let whole = pool.try_reserve(12)?.expect("coalesced");
    assert_eq!(whole.generation(), 1);
    assert_eq!(whole.range(), 0..12);
    Ok(())
}

#[test]
fn growth_preserves_readers_and_charges_retired_mappings() -> io::Result<()> {
    let mut pool = OutputPool::new(16, 24, || {})?;
    let first = pool.try_reserve(4)?.expect("first grant");
    // SAFETY: The sole duplicate writes only this reservation, synchronously.
    let file = File::from(unsafe { first.writer_descriptor()? });
    assert!(file.set_len(1).is_err());
    assert!(file.set_len(5).is_err());
    file.write_all_at(b"keep", 0)?;
    drop(file);
    let old = first.publish();

    let second = pool.try_reserve(5)?.expect("doubled");
    assert_eq!(second.generation(), 2);
    assert_eq!(pool.capacity(), 8);
    let second = second.publish();
    assert!(pool.try_reserve(13)?.is_none());
    assert_eq!(pool.capacity(), 8);
    assert_eq!(&old[..], b"keep");
    drop(old);

    let third = pool.try_reserve(13)?.expect("retired budget returned");
    assert_eq!(third.generation(), 3);
    assert_eq!(pool.capacity(), 16);
    drop(third);
    drop(second);
    let large = pool.try_reserve(23)?.expect("growth capped by budget");
    assert_eq!(pool.capacity(), 24);
    drop(large);

    let mut small = OutputPool::new(8, 64, || {})?;
    let _large = small.try_reserve(27)?.expect("larger than double");
    assert_eq!(small.capacity(), 27);
    Ok(())
}

const CHILD: &str = "WELD_TEST_SHM_WRITER";

fn write_packets() -> io::Result<()> {
    let output = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut control = UnixStream::from(io::stderr().as_fd().try_clone_to_owned()?);
    let mut grant = [0; 2];
    while control.read_exact(&mut grant).is_ok() {
        let [offset, value] = grant;
        output.write_all_at(&[value; 4], u64::from(offset))?;
        control.write_all(&[value])?;
    }
    Ok(())
}

#[test]
fn published_bytes_survive_writer_death_and_pool_shutdown() -> io::Result<()> {
    if env::var_os(CHILD).is_some() {
        return write_packets();
    }
    let mut pool = OutputPool::new(32, 32, || {})?;
    let first = pool.try_reserve(4)?.expect("first");
    let (mut control, peer) = UnixStream::pair()?;
    control.set_read_timeout(Some(Duration::from_secs(10)))?;
    // SAFETY: The child only receives the offsets of live four-byte grants.
    // Replies follow synchronous writes. Kill and reap before cancelling.
    let writer = unsafe { first.writer_descriptor()? };
    let mut child = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "published_bytes_survive_writer_death_and_pool_shutdown",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::from(writer))
        .stdout(Stdio::null())
        .stderr(Stdio::from(OwnedFd::from(peer)))
        .spawn()?;
    let mut write = |start, value| -> io::Result<()> {
        control.write_all(&[start, value])?;
        let mut ack = [0];
        control.read_exact(&mut ack)?;
        assert_eq!(ack, [value]);
        Ok(())
    };
    write(first.range().start as u8, 11)?;
    let retained = first.publish();
    let second = pool.try_reserve(4)?.expect("second");
    assert_eq!(second.generation(), 1);
    write(second.range().start as u8, 22)?;
    let recent = second.publish();
    assert_eq!(&retained[..], &[11; 4]);
    assert_eq!(&recent[..], &[22; 4]);
    drop(recent);

    let pending = pool.try_reserve(4)?.expect("reuse");
    assert_eq!(pending.range(), 4..8);
    control.write_all(&[4, 33])?;
    child.kill()?;
    let status = child.wait()?;
    assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    drop(pending);
    drop(pool);
    assert_eq!(&retained[..], &[11; 4]);
    Ok(())
}
