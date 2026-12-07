//! One-shot public identity exchange through a trusted local user's private directory.
//!
//! This is local launch authorization, not device attestation or protection from
//! the same OS user. Stale publications are never replaced.

use crate::private_file::PrivateDirectory;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    io::Read,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const MAX_PUBLICATION_BYTES: usize = 4096;

pub(crate) fn publish(path: &Path, value: &str) -> Result<()> {
    ensure!(
        value.len() < MAX_PUBLICATION_BYTES,
        "Iroh publication is too large"
    );
    let (directory, name) = PrivateDirectory::for_file(path)?;
    let bytes = format!("{value}\n");
    ensure!(
        directory.create_new(&name, bytes.as_bytes())?,
        "could not publish {}; use fresh paths (existing publications are not overwritten)",
        path.display()
    );
    Ok(())
}

/// A checked, pinned directory and publication name shared by blocking and
/// nonblocking admission. Only an absent file is retryable.
pub(crate) struct PublicationReader {
    directory: PrivateDirectory,
    name: OsString,
    path: PathBuf,
}
impl PublicationReader {
    pub fn new(path: &Path) -> Result<Self> {
        let (directory, name) = PrivateDirectory::for_file(path)?;
        Ok(Self {
            directory,
            name,
            path: path.to_owned(),
        })
    }
    pub fn try_read(&self) -> Result<Option<String>> {
        let Some(file) = self
            .directory
            .open_file(&self.name)
            .with_context(|| format!("could not read Iroh publication {}", self.path.display()))?
        else {
            return Ok(None);
        };
        let mut value = String::new();
        file.take(u64::try_from(MAX_PUBLICATION_BYTES + 1)?)
            .read_to_string(&mut value)
            .context("could not read UTF-8 Iroh publication")?;
        ensure!(
            value.len() <= MAX_PUBLICATION_BYTES,
            "Iroh publication exceeds 4096 bytes"
        );
        ensure!(!value.trim().is_empty(), "Iroh publication is empty");
        Ok(Some(value))
    }
}

/// Wait only for an absent file. Invalid permissions, type, or contents fail immediately.
pub(crate) fn read(path: &Path, deadline: Instant) -> Result<String> {
    let reader = PublicationReader::new(path)?;
    loop {
        if let Some(value) = reader.try_read()? {
            return Ok(value);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "timed out waiting for Iroh publication {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20).min(remaining));
    }
}

#[cfg(test)]
#[path = "rendezvous_tests.rs"]
pub(crate) mod tests;
