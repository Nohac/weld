//! Bounded async admission into the compositor's synchronously drained inbox.
//! Each channel owns its capacity; draining never waits on a codec.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

use crate::{IrohNotifier, peer::QUEUE_CAPACITY};

pub(super) struct IncomingQueue<T> {
    available: AtomicBool,
    capacity: Arc<Semaphore>,
    values: Mutex<QueueState<T>>,
    notifier: IrohNotifier,
    pressure: Pressure,
}

/// Reserves storage before a stream reader allocates its next bounded payload.
pub(super) struct Admission<'a, T> {
    queue: &'a IncomingQueue<T>,
    permit: OwnedSemaphorePermit,
}

impl<T> Admission<'_, T> {
    pub fn send(self, value: T) -> Result<()> {
        {
            let mut values = self
                .queue
                .values
                .lock()
                .map_err(|_| anyhow::anyhow!("Iroh peer input queue lock is poisoned"))?;
            ensure!(self.queue.is_available(), "Iroh peer is unavailable");
            values.records.push_back((value, self.permit));
        }
        self.queue
            .notifier
            .notify()
            .context("could not wake Weld for Iroh input")
    }
}

struct QueueState<T> {
    records: VecDeque<(T, OwnedSemaphorePermit)>,
    last_report: Instant,
    reported_admissions: u64,
}

#[derive(Default)]
struct Pressure {
    parked: AtomicUsize,
    admissions: AtomicU64,
    longest_completed_wait_us: AtomicU64,
}

struct Parked<'a> {
    pressure: &'a Pressure,
    started: Instant,
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        let micros = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.pressure
            .longest_completed_wait_us
            .fetch_max(micros, Ordering::Relaxed);
        self.pressure.parked.fetch_sub(1, Ordering::Relaxed);
    }
}

impl<T> IncomingQueue<T> {
    pub fn new(notifier: IrohNotifier) -> Self {
        Self::with_capacity(notifier, QUEUE_CAPACITY)
    }

    pub fn with_capacity(notifier: IrohNotifier, capacity: usize) -> Self {
        Self {
            available: AtomicBool::new(true),
            capacity: Arc::new(Semaphore::new(capacity)),
            values: Mutex::new(QueueState {
                records: VecDeque::new(),
                last_report: Instant::now(),
                reported_admissions: 0,
            }),
            notifier,
            pressure: Pressure::default(),
        }
    }

    pub fn try_push(&self, value: T) -> Result<bool> {
        match self.capacity.clone().try_acquire_owned() {
            Ok(permit) => {
                Admission {
                    queue: self,
                    permit,
                }
                .send(value)?;
                Ok(true)
            }
            Err(TryAcquireError::NoPermits) => Ok(false),
            Err(TryAcquireError::Closed) => anyhow::bail!("Iroh peer is unavailable"),
        }
    }

    pub async fn push(&self, value: T) -> Result<()> {
        self.reserve().await?.send(value)
    }

    pub async fn reserve(&self) -> Result<Admission<'_, T>> {
        let permit = match self.capacity.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::Closed) => anyhow::bail!("Iroh peer is unavailable"),
            Err(TryAcquireError::NoPermits) => {
                self.pressure.parked.fetch_add(1, Ordering::Relaxed);
                self.pressure.admissions.fetch_add(1, Ordering::Relaxed);
                let _parked = Parked {
                    pressure: &self.pressure,
                    started: Instant::now(),
                };
                self.capacity
                    .clone()
                    .acquire_owned()
                    .await
                    .context("Iroh peer is unavailable")?
            }
        };
        Ok(Admission {
            queue: self,
            permit,
        })
    }

    pub fn drain(&self) -> Result<Vec<T>> {
        self.drain_matching(usize::MAX, |_| true)
    }

    pub fn drain_matching(&self, limit: usize, mut fits: impl FnMut(&T) -> bool) -> Result<Vec<T>> {
        let (records, report) = {
            let mut values = self
                .values
                .lock()
                .map_err(|_| anyhow::anyhow!("Iroh peer input queue lock is poisoned"))?;
            ensure!(
                !values.records.is_empty() || self.is_available(),
                "Iroh peer is unavailable"
            );
            let admissions = self.pressure.admissions.load(Ordering::Relaxed);
            let parked = self.pressure.parked.load(Ordering::Relaxed);
            let report = if (admissions != values.reported_admissions || parked != 0)
                && values.last_report.elapsed() >= Duration::from_secs(1)
            {
                values.last_report = Instant::now();
                values.reported_admissions = admissions;
                Some((
                    admissions,
                    parked,
                    self.pressure
                        .longest_completed_wait_us
                        .load(Ordering::Relaxed),
                ))
            } else {
                None
            };
            // This is the only owner that releases admitted records' permits.
            // Cancelled admission futures release their unqueued permits by RAII.
            let mut records = Vec::new();
            while records.len() < limit
                && values
                    .records
                    .front()
                    .is_some_and(|(record, _)| fits(record))
            {
                if let Some((record, _permit)) = values.records.pop_front() {
                    records.push(record);
                }
            }
            (records, report)
        };
        if let Some((parked_admissions, currently_parked, longest_completed_wait_us)) = report {
            tracing::debug!(target: "weld_network_diag", parked_admissions, currently_parked,
                longest_completed_wait_us, "Iroh incoming queue pressure");
        }
        Ok(records)
    }

    pub fn wake_if(&self, fits: impl FnOnce(&T) -> bool) -> Result<()> {
        let ready = self
            .values
            .lock()
            .map_err(|_| anyhow::anyhow!("Iroh peer input queue lock is poisoned"))?
            .records
            .front()
            .is_some_and(|(record, _)| fits(record));
        if ready {
            self.notifier.notify()?;
        }
        Ok(())
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    pub fn fail(&self) -> bool {
        if self.available.swap(false, Ordering::AcqRel) {
            self.capacity.close();
            let _ = self.notifier.notify();
            true
        } else {
            false
        }
    }
}
