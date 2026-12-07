//! Bounded source-port diagnostics, independent of the logging filter.
//!
//! Coalescing and lifecycle cancellation are not congestion drops. Batch wall
//! time includes sequential layer work and host polling, not just GPU time.

use std::{
    mem,
    time::{Duration, Instant},
};

pub(super) const REPORT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
pub(super) enum SourceObservation {
    CommitReceived,
    CommitCoalesced,
    BatchCompleted {
        layer_frames: usize,
        payload_bytes: u64,
        wall_time: Duration,
    },
    BatchCancelled,
    CodecFailed,
    SurfaceCancelled,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
/// Bounded cumulative timing observations, measured on one local clock.
pub struct TimingSummary {
    /// Number of recorded operations.
    pub samples: u64,
    /// Sum of their durations, saturating on overflow.
    pub total: Duration,
    /// Longest recorded duration.
    pub maximum: Duration,
}

impl TimingSummary {
    /// Record an operation without retaining per-operation history.
    pub fn record(&mut self, duration: Duration) {
        self.samples = self.samples.saturating_add(1);
        self.total = self.total.saturating_add(duration);
        self.maximum = self.maximum.max(duration);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct SourceCounters {
    pub commits_received: u64,
    pub commits_coalesced: u64,
    pub batches_completed: u64,
    pub layer_frames_completed: u64,
    pub encoded_payload_bytes: u64,
    pub batches_cancelled: u64,
    pub codec_failures: u64,
    pub surfaces_cancelled: u64,
    pub batch_wall: TimingSummary,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SourceGauges {
    pub pending_events: usize,
    pub retained_output_records: usize,
    pub transport_blocked: bool,
    pub active_streams: usize,
    pub encode_in_flight: bool,
    pub active_batch_age: Duration,
}

impl SourceGauges {
    fn has_work(self) -> bool {
        self.pending_events != 0
            || self.retained_output_records != 0
            || self.transport_blocked
            || self.encode_in_flight
    }
}

pub(super) struct SourceReport {
    pub elapsed: Duration,
    pub counters: SourceCounters,
    pub gauges: SourceGauges,
    pub final_report: bool,
}

impl SourceReport {
    pub fn emit(self, recorder: Option<&weld_diagnostics::Recorder>) {
        let Self {
            elapsed,
            counters,
            gauges,
            final_report,
        } = self;
        if let Some(recorder) = recorder {
            use weld_diagnostics::{Cause, Observation, Operation, Stage, StageSample, micros};
            recorder.record(Observation::Stage {
                stage: Stage::Encode,
                sample: StageSample {
                    interval_us: micros(elapsed),
                    completed: counters.layer_frames_completed,
                    pending: (gauges.pending_events + usize::from(gauges.encode_in_flight)) as u64,
                    oldest_pending_us: micros(gauges.active_batch_age),
                    work_max_us: micros(counters.batch_wall.maximum),
                    superseded: counters.commits_coalesced,
                    ..Default::default()
                },
            });
            if counters.codec_failures > 0 {
                recorder.record(Observation::Failure {
                    operation: Operation::Encode,
                    cause: Cause::Codec,
                });
            }
        }
        tracing::debug!(
            target: "weld_media_diag",
            interval_us = elapsed.as_micros(),
            final_report,
            commits_received = counters.commits_received,
            commits_coalesced = counters.commits_coalesced,
            batches_completed = counters.batches_completed,
            layer_frames_completed = counters.layer_frames_completed,
            encoded_payload_bytes = counters.encoded_payload_bytes,
            batches_cancelled = counters.batches_cancelled,
            codec_failures = counters.codec_failures,
            surfaces_cancelled = counters.surfaces_cancelled,
            batch_wall_samples = counters.batch_wall.samples,
            batch_wall_total_us = counters.batch_wall.total.as_micros(),
            batch_wall_max_us = counters.batch_wall.maximum.as_micros(),
            pending_events = gauges.pending_events,
            retained_output_records = gauges.retained_output_records,
            transport_blocked = gauges.transport_blocked,
            active_streams = gauges.active_streams,
            encode_in_flight = gauges.encode_in_flight,
            active_batch_age_us = gauges.active_batch_age.as_micros(),
            "encoded source observations"
        );
    }
}

/// One fixed-size interval accumulator; taking a report never requests work.
pub(super) struct SourceObservations {
    last_report: Instant,
    counters: SourceCounters,
}

impl SourceObservations {
    pub fn new(now: Instant) -> Self {
        Self {
            last_report: now,
            counters: SourceCounters::default(),
        }
    }

    pub fn record(&mut self, observation: SourceObservation) {
        let counters = &mut self.counters;
        match observation {
            SourceObservation::CommitReceived => {
                counters.commits_received = counters.commits_received.saturating_add(1);
            }
            SourceObservation::CommitCoalesced => {
                counters.commits_coalesced = counters.commits_coalesced.saturating_add(1);
            }
            SourceObservation::BatchCompleted {
                layer_frames,
                payload_bytes,
                wall_time,
            } => {
                counters.batches_completed = counters.batches_completed.saturating_add(1);
                counters.layer_frames_completed = counters
                    .layer_frames_completed
                    .saturating_add(u64::try_from(layer_frames).unwrap_or(u64::MAX));
                counters.encoded_payload_bytes =
                    counters.encoded_payload_bytes.saturating_add(payload_bytes);
                counters.batch_wall.record(wall_time);
            }
            SourceObservation::BatchCancelled => {
                counters.batches_cancelled = counters.batches_cancelled.saturating_add(1);
            }
            SourceObservation::CodecFailed => {
                counters.codec_failures = counters.codec_failures.saturating_add(1);
            }
            SourceObservation::SurfaceCancelled => {
                counters.surfaces_cancelled = counters.surfaces_cancelled.saturating_add(1);
            }
        }
    }

    /// Lets the caller avoid scanning its existing queue maps on every poll.
    pub fn report_due(&self, now: Instant, final_report: bool) -> bool {
        final_report || now.saturating_duration_since(self.last_report) >= REPORT_INTERVAL
    }

    pub fn take_report(
        &mut self,
        now: Instant,
        gauges: SourceGauges,
        final_report: bool,
    ) -> Option<SourceReport> {
        if !self.report_due(now, final_report) {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.last_report);
        let counters = mem::take(&mut self.counters);
        self.last_report = now;
        if counters == SourceCounters::default() && !gauges.has_work() {
            return None;
        }
        Some(SourceReport {
            elapsed,
            counters,
            gauges,
            final_report,
        })
    }
}
