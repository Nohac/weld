//! Refresh-aware admission policy for independently paced physical outputs.

use std::time::{Duration, Instant};

use crate::OutputId;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum OutputDemand {
    #[default]
    Clean,
    PresentOnly,
    Composition,
}

impl OutputDemand {
    const fn is_needed(self) -> bool {
        !matches!(self, Self::Clean)
    }

    fn merge(self, incoming: Self) -> Self {
        self.max(incoming)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputPacing {
    Immediate,
    WaitUntil(Instant),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputScheduleState {
    Idle {
        demand: OutputDemand,
        pacing: OutputPacing,
    },
    Admitted {
        deferred: OutputDemand,
    },
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputScheduleEvent {
    Request(OutputDemand),
    Queued,
    CompletedWithoutQueue { now: Instant },
    RetryAfterInterval { now: Instant },
    Retired { deferred: OutputDemand },
    Unavailable,
    Activate,
}

#[derive(Debug)]
struct OutputSchedule {
    id: OutputId,
    interval: Duration,
    state: OutputScheduleState,
}

impl OutputSchedule {
    fn new(id: OutputId, interval: Duration) -> Self {
        Self {
            id,
            interval,
            state: OutputScheduleState::Idle {
                demand: OutputDemand::Composition,
                pacing: OutputPacing::Immediate,
            },
        }
    }

    fn apply(&mut self, event: OutputScheduleEvent) {
        self.state = match (self.state, event) {
            (OutputScheduleState::Unavailable, _) | (_, OutputScheduleEvent::Unavailable) => {
                OutputScheduleState::Unavailable
            }
            (_, OutputScheduleEvent::Activate) => OutputScheduleState::Idle {
                demand: OutputDemand::Composition,
                pacing: OutputPacing::Immediate,
            },
            (OutputScheduleState::Idle { demand, pacing }, OutputScheduleEvent::Request(next)) => {
                OutputScheduleState::Idle {
                    demand: demand.merge(next),
                    pacing,
                }
            }
            (OutputScheduleState::Admitted { deferred }, OutputScheduleEvent::Request(next)) => {
                OutputScheduleState::Admitted {
                    deferred: deferred.merge(next),
                }
            }
            (_, OutputScheduleEvent::Queued) => OutputScheduleState::Admitted {
                deferred: OutputDemand::Clean,
            },
            (
                OutputScheduleState::Idle { .. },
                OutputScheduleEvent::CompletedWithoutQueue { now },
            ) => OutputScheduleState::Idle {
                demand: OutputDemand::Clean,
                pacing: OutputPacing::WaitUntil(now + self.interval),
            },
            (
                OutputScheduleState::Admitted { .. },
                OutputScheduleEvent::CompletedWithoutQueue { .. },
            ) => OutputScheduleState::Admitted {
                deferred: OutputDemand::Clean,
            },
            (
                OutputScheduleState::Idle { demand, .. },
                OutputScheduleEvent::RetryAfterInterval { now },
            ) => OutputScheduleState::Idle {
                demand,
                pacing: OutputPacing::WaitUntil(now + self.interval),
            },
            (
                OutputScheduleState::Admitted { deferred },
                OutputScheduleEvent::RetryAfterInterval { .. },
            ) => OutputScheduleState::Admitted { deferred },
            (
                OutputScheduleState::Admitted { deferred },
                OutputScheduleEvent::Retired { deferred: incoming },
            ) => OutputScheduleState::Idle {
                demand: deferred.merge(incoming),
                pacing: OutputPacing::Immediate,
            },
            (
                OutputScheduleState::Idle { demand, .. },
                OutputScheduleEvent::Retired { deferred: incoming },
            ) => OutputScheduleState::Idle {
                demand: demand.merge(incoming),
                pacing: OutputPacing::Immediate,
            },
        };
    }

    fn is_due(&self, now: Instant) -> bool {
        match self.state {
            OutputScheduleState::Idle { demand, pacing } if demand.is_needed() => match pacing {
                OutputPacing::Immediate => true,
                OutputPacing::WaitUntil(deadline) => deadline <= now,
            },
            OutputScheduleState::Idle { .. }
            | OutputScheduleState::Admitted { .. }
            | OutputScheduleState::Unavailable => false,
        }
    }

    fn timeout(&self, now: Instant) -> Option<Duration> {
        match self.state {
            OutputScheduleState::Idle { demand, pacing } if demand.is_needed() => {
                Some(match pacing {
                    OutputPacing::Immediate => Duration::ZERO,
                    OutputPacing::WaitUntil(deadline) => deadline.saturating_duration_since(now),
                })
            }
            OutputScheduleState::Idle { .. }
            | OutputScheduleState::Admitted { .. }
            | OutputScheduleState::Unavailable => None,
        }
    }
}

#[derive(Debug)]
pub(super) struct PresentationSchedule {
    outputs: Vec<OutputSchedule>,
}

impl PresentationSchedule {
    pub(super) fn new(outputs: impl IntoIterator<Item = (OutputId, Duration)>) -> Self {
        Self {
            outputs: outputs
                .into_iter()
                .map(|(id, interval)| OutputSchedule::new(id, interval))
                .collect(),
        }
    }

    pub(super) fn request_composition_all(&mut self) {
        for output in &mut self.outputs {
            output.apply(OutputScheduleEvent::Request(OutputDemand::Composition));
        }
    }

    pub(super) fn request_present_all(&mut self) {
        for output in &mut self.outputs {
            output.apply(OutputScheduleEvent::Request(OutputDemand::PresentOnly));
        }
    }

    pub(super) fn request_present(&mut self, output_id: OutputId) {
        if let Some(output) = self.output_mut(output_id) {
            output.apply(OutputScheduleEvent::Request(OutputDemand::PresentOnly));
        }
    }

    pub(super) fn due_outputs(&self, now: Instant) -> Vec<OutputId> {
        self.outputs
            .iter()
            .filter(|output| output.is_due(now))
            .map(|output| output.id)
            .collect()
    }

    pub(super) fn queued(&mut self, outputs: &[OutputId]) {
        for id in outputs {
            if let Some(output) = self.output_mut(*id) {
                output.apply(OutputScheduleEvent::Queued);
            }
        }
    }

    pub(super) fn completed_without_queue(&mut self, outputs: &[OutputId], now: Instant) {
        for id in outputs {
            if let Some(output) = self.output_mut(*id) {
                output.apply(OutputScheduleEvent::CompletedWithoutQueue { now });
            }
        }
    }

    pub(super) fn retired(&mut self, output_id: OutputId, deferred: OutputDemand) {
        if let Some(output) = self.output_mut(output_id) {
            output.apply(OutputScheduleEvent::Retired { deferred });
        }
    }

    pub(super) fn retry_after_interval(&mut self, outputs: &[OutputId], now: Instant) {
        for id in outputs {
            if let Some(output) = self.output_mut(*id) {
                output.apply(OutputScheduleEvent::RetryAfterInterval { now });
            }
        }
    }

    pub(super) fn unavailable(&mut self, outputs: &[OutputId]) {
        for id in outputs {
            if let Some(output) = self.output_mut(*id) {
                output.apply(OutputScheduleEvent::Unavailable);
            }
        }
    }

    pub(super) fn activate_all(&mut self) {
        for output in &mut self.outputs {
            output.apply(OutputScheduleEvent::Activate);
        }
    }

    pub(super) fn timeout(&self, now: Instant) -> Option<Duration> {
        self.outputs
            .iter()
            .filter_map(|output| output.timeout(now))
            .min()
    }

    fn output_mut(&mut self, id: OutputId) -> Option<&mut OutputSchedule> {
        self.outputs.iter_mut().find(|output| output.id == id)
    }
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
