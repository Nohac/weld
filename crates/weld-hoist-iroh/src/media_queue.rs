//! Media queue accounting follows record ownership through the complete write.
//! The bounded metadata queue holds no payloads and never outlives their guards.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result};
use iroh::endpoint::SendStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use weld_hoist_encoded::{MediaSendCounters, MediaSendSnapshot};
use weld_hoist_protocol::MediaEnvelope;
use weld_media::EncodedAccessUnit;

use crate::framing::media_chunks;

type MediaPacket = MediaEnvelope<EncodedAccessUnit>;
const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct MediaSender {
    sender: mpsc::Sender<QueuedMedia>,
    accounting: Arc<Mutex<Accounting>>,
    bytes: Arc<Semaphore>,
    records: Arc<Semaphore>,
    maximum: usize,
}

struct PendingRecord {
    ticket: u64,
    bytes: u64,
    admitted_at: Instant,
    writing_at: Option<Instant>,
}

struct Accounting {
    valid: bool,
    next_ticket: Option<u64>,
    maximum: usize,
    pending: VecDeque<PendingRecord>,
    counters: MediaSendCounters,
}

pub(crate) struct QueuedMedia {
    packet: MediaPacket,
    ticket: SendTicket,
    _bytes: OwnedSemaphorePermit,
    _record: OwnedSemaphorePermit,
}

struct SendTicket {
    accounting: Arc<Mutex<Accounting>>,
    id: Option<u64>,
}

impl MediaSender {
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<QueuedMedia>) {
        let (sender, receiver) = mpsc::channel(capacity);
        // One record can be out of the channel while its reliable write blocks.
        let maximum = capacity.saturating_add(1);
        let accounting = Arc::new(Mutex::new(Accounting {
            valid: true,
            next_ticket: Some(1),
            maximum,
            pending: VecDeque::with_capacity(maximum),
            counters: MediaSendCounters::default(),
        }));
        (
            Self {
                sender,
                accounting,
                bytes: Arc::new(Semaphore::new(MAX_PENDING_BYTES)),
                records: Arc::new(Semaphore::new(maximum)),
                maximum,
            },
            receiver,
        )
    }

    pub fn try_send(
        &self,
        packet: MediaPacket,
    ) -> Result<(), mpsc::error::TrySendError<MediaPacket>> {
        // Rejected records never enter accounting. Preserve Full/Closed semantics.
        let permit = match self.sender.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => {
                return Err(mpsc::error::TrySendError::Full(packet));
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                return Err(mpsc::error::TrySendError::Closed(packet));
            }
        };
        let Ok(bytes) = u32::try_from(packet.access_unit.payload.len()) else {
            return Err(mpsc::error::TrySendError::Full(packet));
        };
        let Ok(byte_permit) = self.bytes.clone().try_acquire_many_owned(bytes) else {
            return Err(mpsc::error::TrySendError::Full(packet));
        };
        let Ok(record_permit) = self.records.clone().try_acquire_owned() else {
            return Err(mpsc::error::TrySendError::Full(packet));
        };
        let mut accounting = self.accounting.lock().ok();
        let id = accounting.as_mut().and_then(|state| {
            if !state.valid {
                return None;
            }
            let Some(id) = state.next_ticket else {
                state.valid = false;
                return None;
            };
            if state.pending.len() >= state.maximum {
                state.valid = false;
                return None;
            }
            state.next_ticket = id.checked_add(1);
            let bytes = u64::try_from(packet.access_unit.payload.len()).unwrap_or(u64::MAX);
            state.pending.push_back(PendingRecord {
                ticket: id,
                bytes,
                admitted_at: Instant::now(),
                writing_at: None,
            });
            state.counters.accepted_records = state.counters.accepted_records.saturating_add(1);
            state.counters.accepted_payload_bytes =
                state.counters.accepted_payload_bytes.saturating_add(bytes);
            Some(id)
        });
        // Publication is ordered with admission for cloned producers. A poisoned
        // lock instead sends unaccounted; snapshots remain unavailable thereafter.
        permit.send(QueuedMedia {
            packet,
            _bytes: byte_permit,
            _record: record_permit,
            ticket: SendTicket {
                accounting: self.accounting.clone(),
                id,
            },
        });
        drop(accounting);
        Ok(())
    }

    pub fn headroom(&self) -> bool {
        self.maximum
            .saturating_sub(self.records.available_permits())
            < 4
            && MAX_PENDING_BYTES.saturating_sub(self.bytes.available_permits()) < 8 * 1024 * 1024
    }

    pub fn snapshot(&self, now: Instant) -> Option<MediaSendSnapshot> {
        let state = self.accounting.lock().ok()?;
        if !state.valid {
            return None;
        }
        Some(MediaSendSnapshot {
            counters: state.counters,
            pending_records: state.pending.len(),
            pending_payload_bytes: state
                .pending
                .iter()
                .fold(0_u64, |total, record| total.saturating_add(record.bytes)),
            oldest_pending_age: state
                .pending
                .front()
                .map(|record| now.saturating_duration_since(record.admitted_at))
                .unwrap_or_default(),
            active_write_age: state
                .pending
                .iter()
                .find_map(|record| record.writing_at)
                .map(|start| now.saturating_duration_since(start)),
        })
    }
}

impl SendTicket {
    fn started(&mut self, now: Instant) {
        let Some(id) = self.id else {
            return;
        };
        let Ok(mut state) = self.accounting.lock() else {
            return;
        };
        let Some(record) = state.pending.iter_mut().find(|record| record.ticket == id) else {
            state.valid = false;
            return;
        };
        record.writing_at = Some(now);
        let wait = now.saturating_duration_since(record.admitted_at);
        state.counters.queue_wait.record(wait);
    }

    fn finish(&mut self, completed_at: Option<Instant>) {
        let Some(id) = self.id.take() else {
            return;
        };
        let Ok(mut state) = self.accounting.lock() else {
            return;
        };
        let Some(index) = state.pending.iter().position(|record| record.ticket == id) else {
            state.valid = false;
            return;
        };
        let Some(record) = state.pending.remove(index) else {
            state.valid = false;
            return;
        };
        if let Some(now) = completed_at {
            let Some(start) = record.writing_at else {
                state.valid = false;
                return;
            };
            state.counters.completed_records = state.counters.completed_records.saturating_add(1);
            state.counters.completed_payload_bytes = state
                .counters
                .completed_payload_bytes
                .saturating_add(record.bytes);
            state
                .counters
                .write_wall
                .record(now.saturating_duration_since(start));
        } else {
            state.counters.cancelled_records = state.counters.cancelled_records.saturating_add(1);
            state.counters.cancelled_payload_bytes = state
                .counters
                .cancelled_payload_bytes
                .saturating_add(record.bytes);
        }
    }
}

impl Drop for SendTicket {
    fn drop(&mut self) {
        self.finish(None);
    }
}

/// Runs after the binding's stream preamble. Cancelling a partially written
/// record is terminal for that stream; the caller must close the peer as before.
pub(crate) async fn write_media_queue(
    writer: &mut SendStream,
    receiver: &mut mpsc::Receiver<QueuedMedia>,
    writable: impl Fn() -> Result<()>,
) -> Result<()> {
    while let Some(QueuedMedia {
        packet,
        mut ticket,
        _bytes,
        _record,
    }) = receiver.recv().await
    {
        ticket.started(Instant::now());
        let mut chunks = media_chunks(packet)?;
        writer
            .write_all_chunks(&mut chunks)
            .await
            .context("could not write Iroh media record")?;
        ticket.finish(Some(Instant::now()));
        drop((_bytes, _record));
        writable()?;
    }
    Ok(())
}
