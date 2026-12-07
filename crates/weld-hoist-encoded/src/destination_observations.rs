//! Bounded receiver measurements collected independently from tracing.
//!
//! Ingress is entry into the encoded port, not socket receipt. `media_wait`
//! includes waiting for control metadata and earlier work. `decode_wall` includes
//! worker processing and host completion polling. `commit_wall` runs from control
//! ingress through import and queuing the adapter event, not presentation. These
//! intervals overlap and must not be added or treated as network/GPU-only time.
//! Lifecycle cancellation and late cancelled media are not congestion drops.

use std::{
    mem,
    time::{Duration, Instant},
};

use crate::observations::{REPORT_INTERVAL, TimingSummary};

#[derive(Clone, Copy, Debug)]
pub(super) enum DestinationObservation {
    CommitReceived,
    MediaReceived {
        payload_bytes: u64,
    },
    DecodeSubmitted {
        media_wait: Duration,
    },
    DecodeCompleted {
        wall_time: Duration,
    },
    WorkerTiming {
        queue_wait: Duration,
        residence: Duration,
        handoff: Duration,
    },
    PipelineTiming {
        submission: Duration,
        pending: Duration,
        finish: Duration,
        overlapped: bool,
    },
    DecodeCancelled,
    CodecFailed,
    CommitApplied {
        wall_time: Duration,
    },
    CommitCancelled,
    LateCancelledMedia,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct DestinationCounters {
    pub commits_received: u64,
    pub media_received: u64,
    pub payload_bytes_received: u64,
    pub decodes_cancelled: u64,
    pub codec_failures: u64,
    pub commits_cancelled: u64,
    pub late_cancelled_media: u64,
    pub media_wait: TimingSummary,
    pub decode_wall: TimingSummary,
    pub worker_queue: TimingSummary,
    pub worker_residence: TimingSummary,
    pub worker_submission: TimingSummary,
    pub worker_pending: TimingSummary,
    pub worker_finish: TimingSummary,
    pub overlapped_submissions: u64,
    pub completion_handoff: TimingSummary,
    pub commit_wall: TimingSummary,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DestinationGauges {
    pub pending_events: usize,
    pub pending_media_frames: usize,
    pub pending_media_bytes: u64,
    pub decoded_frames: usize,
    pub active_streams: usize,
    pub decode_in_flight: bool,
    pub decode_jobs_in_flight: usize,
    pub oldest_control_age: Duration,
    pub oldest_media_age: Duration,
    pub active_decode_age: Duration,
}

impl DestinationGauges {
    fn has_work(self) -> bool {
        self.pending_events != 0
            || self.pending_media_frames != 0
            || self.decoded_frames != 0
            || self.decode_in_flight
    }
}

pub(super) struct DestinationReport {
    pub elapsed: Duration,
    pub counters: DestinationCounters,
    pub gauges: DestinationGauges,
    pub final_report: bool,
}

impl DestinationReport {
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
                stage: Stage::Receive,
                sample: StageSample {
                    interval_us: micros(elapsed),
                    completed: counters.media_received,
                    pending: gauges.pending_events as u64,
                    oldest_pending_us: micros(gauges.oldest_control_age),
                    ..Default::default()
                },
            });
            recorder.record(Observation::Stage {
                stage: Stage::Decode,
                sample: StageSample {
                    interval_us: micros(elapsed),
                    completed: counters.decode_wall.samples,
                    pending: gauges.decode_jobs_in_flight as u64,
                    oldest_pending_us: micros(gauges.active_decode_age),
                    work_max_us: micros(counters.worker_residence.maximum),
                    ..Default::default()
                },
            });
            if counters.codec_failures > 0 {
                recorder.record(Observation::Failure {
                    operation: Operation::Decode,
                    cause: Cause::Codec,
                });
            }
        }
        tracing::debug!(
            target: "weld_media_diag",
            interval_us = elapsed.as_micros(),
            final_report,
            commits_received = counters.commits_received,
            media_received = counters.media_received,
            payload_bytes_received = counters.payload_bytes_received,
            decodes_submitted = counters.media_wait.samples,
            decodes_completed = counters.decode_wall.samples,
            decodes_cancelled = counters.decodes_cancelled,
            codec_failures = counters.codec_failures,
            commits_applied = counters.commit_wall.samples,
            commits_cancelled = counters.commits_cancelled,
            late_cancelled_media = counters.late_cancelled_media,
            media_wait_total_us = counters.media_wait.total.as_micros(),
            media_wait_max_us = counters.media_wait.maximum.as_micros(),
            decode_wall_total_us = counters.decode_wall.total.as_micros(),
            decode_wall_max_us = counters.decode_wall.maximum.as_micros(),
            worker_timing_samples = counters.worker_residence.samples,
            worker_queue_total_us = counters.worker_queue.total.as_micros(),
            worker_queue_max_us = counters.worker_queue.maximum.as_micros(),
            worker_residence_total_us = counters.worker_residence.total.as_micros(),
            worker_residence_max_us = counters.worker_residence.maximum.as_micros(),
            pipeline_samples = counters.worker_submission.samples,
            overlapped_submissions = counters.overlapped_submissions,
            worker_submission_total_us = counters.worker_submission.total.as_micros(),
            worker_submission_max_us = counters.worker_submission.maximum.as_micros(),
            worker_pending_total_us = counters.worker_pending.total.as_micros(),
            worker_pending_max_us = counters.worker_pending.maximum.as_micros(),
            worker_finish_total_us = counters.worker_finish.total.as_micros(),
            worker_finish_max_us = counters.worker_finish.maximum.as_micros(),
            completion_handoff_total_us = counters.completion_handoff.total.as_micros(),
            completion_handoff_max_us = counters.completion_handoff.maximum.as_micros(),
            commit_wall_total_us = counters.commit_wall.total.as_micros(),
            commit_wall_max_us = counters.commit_wall.maximum.as_micros(),
            pending_events = gauges.pending_events,
            pending_media_frames = gauges.pending_media_frames,
            pending_media_bytes = gauges.pending_media_bytes,
            decoded_frames = gauges.decoded_frames,
            active_streams = gauges.active_streams,
            decode_in_flight = gauges.decode_in_flight,
            decode_jobs_in_flight = gauges.decode_jobs_in_flight,
            oldest_control_age_us = gauges.oldest_control_age.as_micros(),
            oldest_media_age_us = gauges.oldest_media_age.as_micros(),
            active_decode_age_us = gauges.active_decode_age.as_micros(),
            "encoded destination observations"
        );
    }
}

/// Constant-size interval state; no history, timer, or scheduling side effects.
pub(super) struct DestinationObservations {
    last_report: Instant,
    counters: DestinationCounters,
}

impl DestinationObservations {
    pub fn new(now: Instant) -> Self {
        Self {
            last_report: now,
            counters: DestinationCounters::default(),
        }
    }

    pub fn record(&mut self, observation: DestinationObservation) {
        let counters = &mut self.counters;
        match observation {
            DestinationObservation::CommitReceived => {
                counters.commits_received = counters.commits_received.saturating_add(1);
            }
            DestinationObservation::MediaReceived { payload_bytes } => {
                counters.media_received = counters.media_received.saturating_add(1);
                counters.payload_bytes_received = counters
                    .payload_bytes_received
                    .saturating_add(payload_bytes);
            }
            DestinationObservation::DecodeSubmitted { media_wait } => {
                counters.media_wait.record(media_wait)
            }
            DestinationObservation::DecodeCompleted { wall_time } => {
                counters.decode_wall.record(wall_time)
            }
            DestinationObservation::WorkerTiming {
                queue_wait,
                residence,
                handoff,
            } => {
                counters.worker_queue.record(queue_wait);
                counters.worker_residence.record(residence);
                counters.completion_handoff.record(handoff);
            }
            DestinationObservation::PipelineTiming {
                submission,
                pending,
                finish,
                overlapped,
            } => {
                counters.worker_submission.record(submission);
                counters.worker_pending.record(pending);
                counters.worker_finish.record(finish);
                counters.overlapped_submissions = counters
                    .overlapped_submissions
                    .saturating_add(u64::from(overlapped));
            }
            DestinationObservation::DecodeCancelled => {
                counters.decodes_cancelled = counters.decodes_cancelled.saturating_add(1);
            }
            DestinationObservation::CodecFailed => {
                counters.codec_failures = counters.codec_failures.saturating_add(1);
            }
            DestinationObservation::CommitApplied { wall_time } => {
                counters.commit_wall.record(wall_time)
            }
            DestinationObservation::CommitCancelled => {
                counters.commits_cancelled = counters.commits_cancelled.saturating_add(1);
            }
            DestinationObservation::LateCancelledMedia => {
                counters.late_cancelled_media = counters.late_cancelled_media.saturating_add(1);
            }
        }
    }

    /// Avoid scans of the existing queue maps on every poll.
    pub fn report_due(&self, now: Instant, final_report: bool) -> bool {
        final_report || now.saturating_duration_since(self.last_report) >= REPORT_INTERVAL
    }

    pub fn take_report(
        &mut self,
        now: Instant,
        gauges: DestinationGauges,
        final_report: bool,
    ) -> Option<DestinationReport> {
        if !self.report_due(now, final_report) {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.last_report);
        let counters = mem::take(&mut self.counters);
        self.last_report = now;
        // Quiet intervals still advance the window; there are no counters to lose.
        if counters == DestinationCounters::default() && !gauges.has_work() {
            return None;
        }
        Some(DestinationReport {
            elapsed,
            counters,
            gauges,
            final_report,
        })
    }
}
