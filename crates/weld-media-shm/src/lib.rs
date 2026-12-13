//! Linux shared storage for encoded frames. A local hoist imports immutable
//! packets. A trusted worker can write reusable ranges owned by its parent.
//! Readers can outlive both the pool and the writer process.

mod sealed;

pub use sealed::import_sealed_packet;

use std::{
    collections::BTreeMap,
    fs::File,
    io,
    ops::Range,
    os::fd::OwnedFd,
    slice,
    sync::{Arc, Mutex, Weak},
};

use bytes::Bytes;
use memmap2::{MmapOptions, MmapRaw};
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};

/// One active allocation and a budget covering it and all retained generations.
/// Each new worker gets a fresh pool, even when restarting the same stream.
pub struct OutputPool {
    active: Arc<Mapping>,
    retired: Vec<Weak<Mapping>>,
    budget: usize,
    wake: Arc<dyn Fn() + Send + Sync>,
}

struct Mapping {
    generation: u64,
    file: File,
    memory: MmapRaw,
    // Disjoint free ranges indexed by start, with adjacent ranges coalesced.
    free: Mutex<BTreeMap<usize, usize>>,
}

impl Mapping {
    fn new(generation: u64, capacity: usize) -> io::Result<Self> {
        let file = File::from(memfd_create(
            "weld-encoder-output",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?);
        file.set_len(capacity as u64)?;
        fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
        // Keep a raw mapping. An &[u8] spanning the entire file would alias
        // writes to other ranges while the transport holds published bytes.
        let memory = MmapOptions::new().len(capacity).map_raw_read_only(&file)?;
        Ok(Self {
            generation,
            file,
            memory,
            free: Mutex::new(BTreeMap::from([(0, capacity)])),
        })
    }

    fn take(&self, length: usize) -> Option<Range<usize>> {
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (&start, &end) = free.iter().find(|&(&start, &end)| end - start >= length)?;
        free.remove(&start);
        let limit = start + length;
        if limit < end {
            free.insert(limit, end);
        }
        Some(start..limit)
    }

    fn release(&self, mut range: Range<usize>) {
        let mut free = self
            .free
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((&start, &end)) = free.range(..range.start).next_back()
            && end == range.start
        {
            free.remove(&start);
            range.start = start;
        }
        if let Some(end) = free.remove(&range.end) {
            range.end = end;
        }
        free.insert(range.start, range.end);
    }
}

impl OutputPool {
    /// Start with two seconds of the configured bit rate, rounded up to bytes.
    /// The independent byte budget must cover at least that initial allocation.
    /// The nonblocking wake callback runs on whichever thread returns capacity.
    pub fn new(
        bitrate_bits_per_second: u64,
        budget: usize,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        // Two seconds / eight bits per byte, without an overflowing multiply.
        let initial = usize::try_from(bitrate_bits_per_second.div_ceil(4))
            .map_err(|_| io::Error::other("initial output size exceeds address space"))?;
        if initial == 0 || initial > budget || budget > isize::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid encoder output budget or bitrate",
            ));
        }
        Ok(Self {
            active: Arc::new(Mapping::new(1, initial)?),
            retired: Vec::new(),
            budget,
            wake: Arc::new(wake),
        })
    }

    /// Size in bytes of the allocation used for new packets.
    pub fn capacity(&self) -> usize {
        self.active.memory.len()
    }

    /// Reserve space for one complete packet. Occupancy, fragmentation and
    /// retained generations apply backpressure (`Ok(None)`). A packet that
    /// could never fit in the budget returns an error immediately.
    pub fn try_reserve(&mut self, length: usize) -> io::Result<Option<Reservation>> {
        if length == 0 || length > self.budget {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid encoder output length",
            ));
        }
        if length > self.capacity() {
            self.retired.retain(|mapping| mapping.strong_count() != 0);
            let mut available = self.budget;
            for mapping in self.retired.iter().filter_map(Weak::upgrade) {
                available -= mapping.memory.len();
            }
            let retain_active = Arc::strong_count(&self.active) > 1;
            if retain_active {
                available -= self.capacity();
            }
            if length > available {
                return Ok(None);
            }
            let capacity = self.capacity().saturating_mul(2).max(length).min(available);
            let generation = self
                .active
                .generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("output generation exhausted"))?;
            let replacement = Arc::new(Mapping::new(generation, capacity)?);
            if retain_active {
                self.retired.push(Arc::downgrade(&self.active));
            }
            self.active = replacement;
        }
        Ok(self.active.take(length).map(|range| {
            Reservation(Lease {
                mapping: self.active.clone(),
                range,
                _wake: WakeOnRelease(self.wake.clone()),
            })
        }))
    }
}

/// Exclusive permission for one write. Keep this value until the matching
/// completion arrives or the worker has stopped, including during cancellation.
#[must_use]
pub struct Reservation(Lease);

impl Reservation {
    /// Registration identity scoped to the lifetime of the originating pool.
    pub fn generation(&self) -> u64 {
        self.0.mapping.generation
    }

    /// Byte offsets within this generation, with an exclusive upper bound.
    pub fn range(&self) -> Range<usize> {
        self.0.range.clone()
    }

    /// Duplicate the descriptor for registration once per generation.
    ///
    /// # Safety
    /// Give this descriptor only to a trusted writer. All copies must write
    /// exclusively within live reservations and finish before publication or
    /// cancellation. Synchronize completion before exposing bytes to readers.
    /// Never reuse a grant after returning it, including across worker restarts.
    pub unsafe fn writer_descriptor(&self) -> io::Result<OwnedFd> {
        self.0.mapping.file.try_clone().map(Into::into)
    }

    /// Transfer a completed write to readers. Clones and nonempty slices keep
    /// the entire range reserved until the final reference disappears.
    pub fn publish(self) -> Bytes {
        Bytes::from_owner(self.0)
    }
}

struct Lease {
    mapping: Arc<Mapping>,
    range: Range<usize>,
    // Field order matters. Wake after dropping our mapping reference so a
    // waiter can immediately reclaim the budget of a retired generation.
    _wake: WakeOnRelease,
}

impl AsRef<[u8]> for Lease {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: The size-sealed mapping covers this range and lives with
        // the lease. Only published leases reach this method. The contract of
        // Reservation::writer_descriptor excludes concurrent writes here.
        unsafe {
            slice::from_raw_parts(
                self.mapping.memory.as_ptr().add(self.range.start),
                self.range.len(),
            )
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.mapping.release(self.range.clone());
    }
}

struct WakeOnRelease(Arc<dyn Fn() + Send + Sync>);

impl Drop for WakeOnRelease {
    fn drop(&mut self) {
        (self.0)();
    }
}
