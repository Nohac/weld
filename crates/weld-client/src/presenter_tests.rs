use super::*;
use crate::{ClientCommitRevision, ClientId, ClientSourceId, ClientSurfaceState};

fn event(mapped: bool, revision: u64) -> ClientSurfaceEvent {
    ClientSurfaceEvent {
        surface: ClientSurfaceId::new(ClientId::new(ClientSourceId::new(1), 1), 1),
        kind: ClientSurfaceEventKind::Commit(
            ClientSurfaceState {
                revision: ClientCommitRevision::new(revision),
                mapped,
                alpha_mode: Default::default(),
                root: None,
                window_geometry: None,
                overlays: Vec::new(),
                inputs: Vec::new(),
                buffers: Vec::new(),
            }
            .into(),
        ),
    }
}

fn revisions(events: impl Iterator<Item = ClientSurfaceEvent>) -> Vec<u64> {
    events
        .map(|event| match event.kind {
            ClientSurfaceEventKind::Commit(commit) => commit.revision.raw(),
            _ => 0,
        })
        .collect()
}

#[test]
fn source_statistics_stay_separate_across_queue_drains() {
    let first = ClientSourceId::new(1);
    let second = ClientSourceId::new(2);
    let mut inbox = ClientPresentationInbox::default();
    let now = Instant::now();
    inbox.push_at(event(true, 1), now);
    inbox.push_at(event(true, 2), now);
    let mut other = event(true, 1);
    other.surface = ClientSurfaceId::new(ClientId::new(second, 1), 1);
    inbox.push_at(other, now);
    assert_eq!(inbox.stats_for_source(first).superseded, 1);
    assert_eq!(inbox.stats_for_source(second).superseded, 0);
    assert_eq!(inbox.drain_ready(now).count(), 2);
    assert_eq!(inbox.stats_for_source(first).superseded, 1);
    assert_eq!(inbox.stats_for_source(second).superseded, 0);
    assert_eq!(inbox.stats_for_source(first).selected, 1);
    assert_eq!(inbox.stats_for_source(second).selected, 1);
    assert_eq!(inbox.stats().selected, 2);
}

#[test]
fn remote_jitter_is_selected_once_per_opportunity_and_final_frame_is_kept() {
    let now = Instant::now();
    let mut inbox = ClientPresentationInbox::default();
    inbox.smooth_source(ClientSourceId::new(1), Duration::from_millis(11));
    inbox.push_at(event(true, 1), now);
    inbox.push_at(event(true, 2), now);
    assert_eq!(revisions(inbox.drain_ready(now)), [1]);
    assert!(inbox.has_pending());
    assert_eq!(
        revisions(inbox.drain_ready(now + Duration::from_secs(1))),
        [2]
    );
    assert!(!inbox.has_pending());
    for revision in 3..=5 {
        inbox.push_at(event(true, revision), now);
    }
    assert_eq!(
        revisions(inbox.drain_ready(now + Duration::from_millis(30))),
        [5]
    );
    assert!(!inbox.has_pending());
}

#[test]
fn unmap_and_destroy_collapse_jitter_before_the_lifecycle_barrier() {
    let now = Instant::now();
    let mut inbox = ClientPresentationInbox::default();
    inbox.smooth_source(ClientSourceId::new(1), Duration::from_millis(11));
    for revision in 1..=2 {
        inbox.push_at(event(true, revision), now);
    }
    inbox.push_at(event(false, 3), now);
    inbox.push_at(event(true, 4), now);
    let surface = event(true, 1).surface;
    inbox.push_at(
        ClientSurfaceEvent {
            surface,
            kind: ClientSurfaceEventKind::Destroyed,
        },
        now,
    );
    assert_eq!(revisions(inbox.drain_ready(now)), [2, 3, 4, 0]);
    assert!(!inbox.has_pending());
    assert_eq!(
        inbox.push_at(event(true, 5), now),
        PresentationDemand::Structure
    );
}

#[test]
fn changed_layout_invalidates_history_and_retained_buffers_survive_eviction() {
    use crate::{
        ClientBufferId, ClientBufferLease, ClientBufferMetadata, ClientBufferUseId, Extent,
        SurfaceBufferChange, SurfaceBufferUpdate, SurfaceLayerId,
    };
    use std::{cell::Cell, rc::Rc};
    let completed = Rc::new(Cell::new(0));
    let mut first = event(true, 1);
    let source = first.surface.source();
    let metadata = ClientBufferMetadata::new(Extent::new(10, 10), true);
    let released = completed.clone();
    let buffer = ClientBufferLease::new(
        ClientBufferId::new(source, 1),
        ClientBufferUseId::new(source, 1),
        metadata,
        Rc::new(()),
        move |_| released.set(released.get() + 1),
    )
    .expect("buffer");
    if let ClientSurfaceEventKind::Commit(commit) = &mut first.kind {
        commit.make_mut().buffers.push(SurfaceBufferUpdate {
            layer: SurfaceLayerId::new(1),
            change: SurfaceBufferChange::Replaced { metadata, buffer },
        });
    }
    let mut inbox = ClientPresentationInbox::default();
    inbox.smooth_source(source, Duration::from_millis(11));
    let now = Instant::now();
    inbox.push_at(first, now);
    for revision in 2..=4 {
        let mut next = event(true, revision);
        if let ClientSurfaceEventKind::Commit(commit) = &mut next.kind {
            commit.make_mut().buffers.push(SurfaceBufferUpdate {
                layer: SurfaceLayerId::new(1),
                change: SurfaceBufferChange::Retained { metadata },
            });
        }
        inbox.push_at(next, now);
    }
    assert_eq!(completed.get(), 0);
    let frames = inbox.drain_ready(now).collect::<Vec<_>>();
    assert_eq!(revisions(frames.iter().cloned()), [3]);
    drop(frames);
    assert_eq!(
        completed.get(),
        0,
        "final queued snapshot owns the retained buffer"
    );
    // Removing a layer is a layout barrier; no old pixels can reappear.
    inbox.push_at(event(true, 5), now);
    assert_eq!(completed.get(), 1);
    assert_eq!(revisions(inbox.drain_ready(now)), [5]);
    assert!(!inbox.has_pending());
}

#[test]
fn local_interleaving_matches_the_existing_coalescer() {
    use crate::PendingClientEvents;
    let mut inbox = ClientPresentationInbox::default();
    let mut old = PendingClientEvents::default();
    for (surface, revision, mapped) in [
        (1, 1, true),
        (1, 2, false),
        (2, 1, true),
        (1, 3, false),
        (1, 4, true),
        (2, 2, true),
        (1, 5, true),
    ] {
        let mut event = event(mapped, revision);
        event.surface = ClientSurfaceId::for_test(surface);
        old.push((), event.clone());
        inbox.push(event);
    }
    assert_eq!(
        revisions(inbox.drain()),
        revisions(old.drain().map(|(_, event)| event))
    );
}

#[test]
fn content_coalesces_but_mapping_transitions_keep_order_and_request_layout() {
    let mut inbox = ClientPresentationInbox::default();
    assert_eq!(inbox.push(event(true, 1)), PresentationDemand::Structure);
    assert_eq!(inbox.push(event(true, 2)), PresentationDemand::Content);
    assert_eq!(inbox.push(event(false, 3)), PresentationDemand::Structure);
    assert_eq!(inbox.push(event(true, 4)), PresentationDemand::Structure);
    let commits = inbox
        .drain()
        .map(|event| match event.kind {
            ClientSurfaceEventKind::Commit(commit) => (commit.mapped, commit.revision),
            _ => panic!("expected commit"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        commits,
        [
            (true, ClientCommitRevision::new(2)),
            (false, ClientCommitRevision::new(3)),
            (true, ClientCommitRevision::new(4))
        ]
    );
    assert!(inbox.pop_front().is_none());
}
