//! Consumer-owned pending surface state, shared by presentation and media admission.

use std::collections::VecDeque;

use crate::pending_order::{self, Insertion, Kind, Record};
use crate::{ClientSurfaceEvent, ClientSurfaceEventKind};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingEventUpdate {
    Queued,
    CommitCoalesced,
    MetadataReplaced,
}

/// Latest unconsumed commits between ordered lifecycle/control records.
///
/// Each consumer owns a queue and advances it at its own readiness/cadence.
/// `Scope` separates caller-owned generations such as hoist sessions. Metadata
/// is independently coalesced and does not obstruct buffer-history merging.
/// Dropping superseded snapshots releases only this consumer's buffer references.
pub struct PendingClientEvents<Scope = ()> {
    events: VecDeque<PendingEvent<Scope>>,
}

struct PendingEvent<Scope> {
    record: (Scope, ClientSurfaceEvent),
    barrier: bool,
}

impl<Scope> Default for PendingClientEvents<Scope> {
    fn default() -> Self {
        Self {
            events: VecDeque::new(),
        }
    }
}

impl<Scope: Eq> PendingClientEvents<Scope> {
    /// Append an event or replace its superseded pending state. Controls and
    /// mapping/scope transitions preserve ordering; snapshots remain atomic.
    pub fn push(&mut self, scope: Scope, event: ClientSurfaceEvent) -> PendingEventUpdate {
        let insertion = self.plan(&scope, &event);
        self.insert(scope, event, insertion)
    }

    /// Enforce a caller's remaining event budget without changing pending state
    /// on rejection. Replacements remain admissible at capacity.
    pub fn try_push(
        &mut self,
        scope: Scope,
        event: ClientSurfaceEvent,
        limit: usize,
    ) -> Result<PendingEventUpdate, (Scope, ClientSurfaceEvent)> {
        let insertion = self.plan(&scope, &event);
        if insertion.replacement.is_none() && self.len() >= limit {
            return Err((scope, event));
        }
        Ok(self.insert(scope, event, insertion))
    }

    fn plan(&self, scope: &Scope, event: &ClientSurfaceEvent) -> Insertion {
        pending_order::plan(
            event.surface,
            Kind::of(event),
            self.events.iter().enumerate().map(|(index, pending)| {
                let (previous_scope, previous) = &pending.record;
                (
                    index,
                    Record {
                        surface: previous.surface,
                        kind: Kind::of(previous),
                        same_scope: previous_scope == scope,
                        barrier: pending.barrier,
                    },
                )
            }),
        )
    }

    fn insert(
        &mut self,
        scope: Scope,
        mut event: ClientSurfaceEvent,
        insertion: Insertion,
    ) -> PendingEventUpdate {
        if let Some(index) = insertion.replacement
            && let Some(previous) = self.events.get_mut(index)
            && previous.barrier
            && let (ClientSurfaceEventKind::Commit(current), ClientSurfaceEventKind::Commit(old)) =
                (&mut event.kind, &previous.record.1.kind)
        {
            current.carry_unobserved_content_from(old);
            previous.record = (scope, event);
            return PendingEventUpdate::CommitCoalesced;
        }
        let mut outcome = PendingEventUpdate::Queued;
        if let Some(index) = insertion.replacement
            && let Some(previous) = self.events.remove(index)
        {
            outcome = PendingEventUpdate::MetadataReplaced;
            if let (
                ClientSurfaceEventKind::Commit(current),
                ClientSurfaceEventKind::Commit(previous),
            ) = (&mut event.kind, &previous.record.1.kind)
            {
                current.carry_unobserved_content_from(previous);
                outcome = PendingEventUpdate::CommitCoalesced;
            }
        }
        self.events.push_back(PendingEvent {
            record: (scope, event),
            barrier: insertion.barrier,
        });
        outcome
    }
}

impl<Scope> PendingClientEvents<Scope> {
    pub fn len(&self) -> usize {
        self.events.len()
    }
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
    pub fn front(&self) -> Option<&(Scope, ClientSurfaceEvent)> {
        self.events.front().map(|event| &event.record)
    }
    pub fn pop_front(&mut self) -> Option<(Scope, ClientSurfaceEvent)> {
        self.events.pop_front().map(|event| event.record)
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &(Scope, ClientSurfaceEvent)> {
        self.events.iter().map(|event| &event.record)
    }
    pub fn drain(&mut self) -> impl Iterator<Item = (Scope, ClientSurfaceEvent)> + '_ {
        self.events.drain(..).map(|event| event.record)
    }
}

#[cfg(test)]
#[path = "pending_tests.rs"]
mod tests;
