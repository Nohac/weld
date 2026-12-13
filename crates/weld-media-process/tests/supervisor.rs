//! Self-exec exercises the same entry point and descriptor bootstrap as weldwm.
use anyhow::{Result, ensure};
use rustix::fs::{MemfdFlags, memfd_create};
use std::{
    fs::{self, File},
    io::{Read, Seek, Write},
    process, thread,
    time::{Duration, Instant},
};
use weld_media_process::{dispatch, inspect};

fn file(data: &[u8]) -> Result<File> {
    let mut file = File::from(memfd_create("worker-test", MemfdFlags::CLOEXEC)?);
    file.write_all(data)?;
    file.rewind()?;
    Ok(file)
}

fn handle(mut operation: File, mut data: File) -> Result<File> {
    let mut action = String::new();
    operation.read_to_string(&mut action)?;
    match action.as_str() {
        "exit" => process::exit(31),
        "stall" => thread::sleep(Duration::from_secs(30)),
        "echo" => {}
        _ => anyhow::bail!("unsupported operation"),
    }
    let mut text = String::new();
    data.read_to_string(&mut text)?;
    file(format!("{text}-{}", process::id()).as_bytes())
}

fn echo() -> Result<()> {
    let mut output = inspect(file(b"echo")?, file(b"hello")?, &|| Ok(()))?;
    let mut text = String::new();
    output.read_to_string(&mut text)?;
    ensure!(text.starts_with("hello-") && text != format!("hello-{}", process::id()));
    Ok(())
}

fn main() -> Result<()> {
    if dispatch(handle)? {
        return Ok(());
    }
    echo()?;
    let descriptors = fs::read_dir("/proc/self/fd")?.count();
    let stalled = thread::spawn(|| -> Result<()> {
        let start = Instant::now();
        let result = inspect(file(b"stall")?, file(b"")?, &|| {
            ensure!(start.elapsed() < Duration::from_millis(500), "revoked");
            Ok(())
        });
        ensure!(result.is_err() && start.elapsed() < Duration::from_secs(5));
        Ok(())
    });
    let result = inspect(file(b"exit")?, file(b"")?, &|| Ok(()));
    ensure!(result.is_err());
    echo()?;
    stalled.join().expect("stall fixture")?;
    echo()?;
    ensure!(
        fs::read_dir("/proc/self/fd")?.count() == descriptors,
        "descriptor leak"
    );
    Ok(())
}
