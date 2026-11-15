//! Process-wide admission for native resources shared by audio and rendering.

use anyhow::{Context, Result, ensure};
use rustix::process::{Resource, getrlimit};
use std::{fs, sync::Mutex};

// Leave descriptors for protocol dispatch, imports, diagnostics, and cleanup.
const HEADROOM: u64 = 128;
static RESERVED: Mutex<u64> = Mutex::new(0);

/// Admission for a bounded native setup operation. Concurrent operations account
/// for each other's budgets until setup completes. Already opened descriptors
/// are counted too, deliberately overestimating demand while setup is in flight.
///
/// This protects Weld's setup paths; external libraries and client imports still
/// have to handle allocation failures. It neither raises limits nor reserves
/// kernel descriptor numbers.
pub struct DescriptorReservation(u64);

impl DescriptorReservation {
    pub fn new(operation: &str, descriptors: u64) -> Result<Self> {
        let mut reserved = RESERVED
            .lock()
            .map_err(|_| anyhow::anyhow!("descriptor budget unavailable"))?;
        let limit = getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX);
        let mut open = 0u64;
        for entry in fs::read_dir("/proc/self/fd").context("inspecting descriptor budget")? {
            entry.context("counting open descriptors")?;
            open += 1;
        }
        ensure!(
            fits(open, *reserved, descriptors, limit),
            "cannot {operation}: file descriptor budget exhausted ({open} open, {reserved} reserved, {descriptors} requested, limit {limit}, {HEADROOM} kept for host servicing)"
        );
        *reserved += descriptors;
        Ok(Self(descriptors))
    }
}

fn fits(open: u64, reserved: u64, requested: u64, limit: u64) -> bool {
    open.checked_add(reserved)
        .and_then(|total| total.checked_add(requested))
        .and_then(|total| total.checked_add(HEADROOM))
        .is_some_and(|total| total <= limit)
}

impl Drop for DescriptorReservation {
    fn drop(&mut self) {
        if let Ok(mut reserved) = RESERVED.lock() {
            *reserved -= self.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_accounts_for_headroom_concurrency_and_overflow() {
        assert!(fits(800, 32, 64, 1024));
        assert!(!fits(801, 32, 64, 1024));
        assert!(!fits(1023, 0, 1, 1024));
        assert!(!fits(u64::MAX, 0, 1, u64::MAX));
    }
}
