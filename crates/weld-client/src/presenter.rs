//! Surface lifecycle barriers and bounded frame handoff before GPU import.

use crate::pending_order::{self, Insertion, Kind};
use crate::{
    ClientEventSink, ClientSourceId, ClientSurfaceCommit, ClientSurfaceEvent,
    ClientSurfaceEventKind, ClientSurfaceId, PresentationMailbox, PresentationQueueStats,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

/// Work needed by a presenter after receiving a surface event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PresentationDemand {
    /// An ordinary content update needs one presentation opportunity.
    Content,
    /// Mapping or role changes also need layout and resource preparation.
    Structure,
}

/// Ordered lifecycle records and per-surface frame selection. Local surfaces
/// retain their latest commit; asynchronous sources may enable one jitter slot.
/// Consumers call `drain_ready` once per presentation opportunity and request
/// another opportunity while `has_pending` is true.
#[derive(Default)]
pub struct ClientPresentationInbox {
    mapped: HashSet<ClientSurfaceId>,
    pending: VecDeque<Record>,
    intervals: HashMap<ClientSourceId, Duration>,
    completed: HashMap<ClientSourceId, PresentationQueueStats>,
}

enum Record {
    Event(ClientSurfaceEvent),
    Frames {
        surface: ClientSurfaceId,
        queue: PresentationMailbox<ClientSurfaceCommit>,
        barrier: bool,
    },
}

impl ClientEventSink for ClientPresentationInbox {
    fn push_event(&mut self, event: ClientSurfaceEvent) {
        self.push(event);
    }
}

impl ClientPresentationInbox {
    /// Use the presenter's nominal interval to bound an asynchronous source's
    /// jitter history. Already queued frames adopt the new age limit.
    pub fn smooth_source(&mut self, source: ClientSourceId, interval: Duration) {
        self.intervals.insert(source, interval);
        for record in &mut self.pending {
            if let Record::Frames { surface, queue, .. } = record
                && surface.source() == source
            {
                queue.enable_smoothing(interval);
            }
        }
    }

    /// Refresh the age bound for sources already using asynchronous handoff.
    pub fn set_interval(&mut self, interval: Duration) {
        for value in self.intervals.values_mut() {
            *value = interval;
        }
        for record in &mut self.pending {
            if let Record::Frames { queue, .. } = record {
                queue.set_interval(interval);
            }
        }
    }

    pub fn push(&mut self, event: ClientSurfaceEvent) -> PresentationDemand {
        self.push_at(event, Instant::now())
    }

    pub fn push_at(&mut self, event: ClientSurfaceEvent, now: Instant) -> PresentationDemand {
        let surface = event.surface;
        let demand = match &event.kind {
            ClientSurfaceEventKind::Commit(commit) => {
                let changed = if commit.mapped {
                    self.mapped.insert(surface)
                } else {
                    self.mapped.remove(&surface)
                };
                if changed {
                    PresentationDemand::Structure
                } else {
                    PresentationDemand::Content
                }
            }
            ClientSurfaceEventKind::Destroyed => {
                self.mapped.remove(&surface);
                PresentationDemand::Structure
            }
            ClientSurfaceEventKind::Role(_) => PresentationDemand::Structure,
            _ => PresentationDemand::Content,
        };
        match event.kind {
            ClientSurfaceEventKind::Commit(commit) => self.commit(surface, commit, now),
            ClientSurfaceEventKind::Metadata(_) => {
                // Labels can coalesce through content updates, but never through
                // mapping transitions or controls.
                let replacement = self.plan(surface, Kind::Metadata).replacement;
                if let Some(index) = replacement {
                    self.pending.remove(index);
                }
                self.pending.push_back(Record::Event(event));
            }
            _ => {
                self.collapse_history(now);
                self.pending.push_back(Record::Event(event));
            }
        }
        demand
    }

    fn commit(&mut self, surface: ClientSurfaceId, mut commit: ClientSurfaceCommit, now: Instant) {
        let Insertion {
            replacement,
            barrier,
        } = self.plan(
            surface,
            Kind::Commit {
                mapped: commit.mapped,
            },
        );
        if let Some(index) = replacement
            && let Some(Record::Frames { queue, .. }) = self.pending.get(index)
            && let Some(previous) = queue.newest()
        {
            commit.carry_unobserved_content_from(previous);
        }
        if let Some(index) = replacement {
            // Mapping barriers retain their original position across other
            // surfaces. Ordinary content follows latest arrival order.
            if barrier {
                if let Some(Record::Frames { queue, .. }) = self.pending.get_mut(index) {
                    enqueue_commit(queue, commit, now);
                }
            } else if let Some(Record::Frames { mut queue, .. }) = self.pending.remove(index) {
                enqueue_commit(&mut queue, commit, now);
                self.pending.push_back(Record::Frames {
                    surface,
                    queue,
                    barrier,
                });
            }
            return;
        }
        if barrier {
            self.collapse_history(now);
        }
        let mut queue = self
            .intervals
            .get(&surface.source())
            .map_or_else(PresentationMailbox::default, |interval| {
                PresentationMailbox::smoothing(*interval)
            });
        queue.push(commit, now);
        self.pending.push_back(Record::Frames {
            surface,
            queue,
            barrier,
        });
    }

    fn plan(&self, surface: ClientSurfaceId, kind: Kind) -> Insertion {
        pending_order::plan(
            surface,
            kind,
            self.pending.iter().enumerate().map(|(index, record)| {
                let (surface, kind, barrier) = match record {
                    Record::Event(event) => (event.surface, Kind::of(event), false),
                    Record::Frames {
                        surface,
                        queue,
                        barrier,
                    } => (
                        *surface,
                        Kind::Commit {
                            mapped: queue.newest().is_some_and(|commit| commit.mapped),
                        },
                        *barrier,
                    ),
                };
                (
                    index,
                    pending_order::Record {
                        surface,
                        kind,
                        barrier,
                        same_scope: true,
                    },
                )
            }),
        )
    }

    fn collapse_history(&mut self, _now: Instant) {
        // A control consumes the latest preceding state in order. Older jitter
        // slots must never reappear after unmap, destruction, or interaction.
        for record in &mut self.pending {
            if let Record::Frames { queue, .. } = record {
                queue.keep_latest();
            }
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn stats(&self) -> PresentationQueueStats {
        let mut result = PresentationQueueStats::default();
        for stats in self.completed.values() {
            result += *stats;
        }
        for record in &self.pending {
            if let Record::Frames { queue, .. } = record {
                result += queue.stats();
            }
        }
        result
    }

    pub fn stats_for_source(&self, source: ClientSourceId) -> PresentationQueueStats {
        let mut result = self.completed.get(&source).copied().unwrap_or_default();
        for record in &self.pending {
            if let Record::Frames { surface, queue, .. } = record
                && surface.source() == source
            {
                result += queue.stats();
            }
        }
        result
    }

    /// One selection per surface segment at this display opportunity.
    pub fn drain_ready(&mut self, now: Instant) -> impl Iterator<Item = ClientSurfaceEvent> + '_ {
        let count = self.pending.len();
        (0..count).filter_map(move |_| self.pop_at(now))
    }

    pub fn pop_front(&mut self) -> Option<ClientSurfaceEvent> {
        self.pop_at(Instant::now())
    }

    fn pop_at(&mut self, now: Instant) -> Option<ClientSurfaceEvent> {
        match self.pending.pop_front()? {
            Record::Event(event) => Some(event),
            Record::Frames {
                surface,
                mut queue,
                barrier,
            } => {
                let (commit, _, discarded) = queue.pop(now);
                drop(discarded);
                if !queue.is_empty() {
                    self.pending.push_back(Record::Frames {
                        surface,
                        queue,
                        barrier,
                    });
                } else {
                    *self.completed.entry(surface.source()).or_default() += queue.stats();
                }
                commit.map(|commit| ClientSurfaceEvent {
                    surface,
                    kind: ClientSurfaceEventKind::Commit(commit),
                })
            }
        }
    }

    pub fn drain(&mut self) -> impl Iterator<Item = ClientSurfaceEvent> + '_ {
        self.drain_ready(Instant::now())
    }
}

fn enqueue_commit(
    queue: &mut PresentationMailbox<ClientSurfaceCommit>,
    commit: ClientSurfaceCommit,
    now: Instant,
) {
    // Geometry and buffer inventory form one atomic display transaction.
    // A resize/crop/layout change replaces prior jitter history immediately.
    if queue
        .newest()
        .is_some_and(|previous| !same_layout(previous, &commit))
    {
        queue.clear();
    }
    queue.push(commit, now);
}

fn same_layout(previous: &ClientSurfaceCommit, current: &ClientSurfaceCommit) -> bool {
    previous.mapped == current.mapped
        && previous.alpha_mode == current.alpha_mode
        && previous.root == current.root
        && previous.window_geometry == current.window_geometry
        && previous.overlays == current.overlays
        && previous.inputs == current.inputs
        && previous.buffers.len() == current.buffers.len()
        && previous
            .buffers
            .iter()
            .zip(&current.buffers)
            .all(|(old, new)| {
                old.layer == new.layer && old.change.metadata() == new.change.metadata()
            })
}

#[cfg(test)]
#[path = "presenter_tests.rs"]
mod tests;
