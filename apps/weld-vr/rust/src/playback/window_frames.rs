//! Two complete window snapshots, not independent layer FIFOs. Retained layers
//! share an owned pixel slot so discarding a snapshot cannot lose their pixels.
use super::observations::{Discard, micros};
use super::{Shared, frame::Frame, input, lock, session::Pane};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use weld_client::PresentationMailbox as Mailbox;
use weld_client::{InputPosition, SurfaceContentView, SurfaceLayerId};

struct PixelSlot<T> {
    value: Mutex<Option<T>>,
    observer: Weak<Shared>,
    discard: Mutex<Discard>,
}
impl<T> PixelSlot<T> {
    fn new(value: T, observer: &Arc<Shared>) -> Arc<Self> {
        observer.decoded.fetch_add(1, Ordering::Relaxed);
        observer
            .session
            .observations
            .decoded
            .fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            value: Mutex::new(Some(value)),
            observer: Arc::downgrade(observer),
            discard: Mutex::new(Discard::Lifecycle),
        })
    }
    fn take(&self) -> Option<T> {
        lock(&self.value).take()
    }
}
impl<T> Drop for PixelSlot<T> {
    fn drop(&mut self) {
        if lock(&self.value).is_some()
            && let Some(observer) = self.observer.upgrade()
        {
            observer.session.observations.discard(*lock(&self.discard));
            if !observer.session.cancelled.load(Ordering::Acquire) {
                observer.replaced.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Clone, Default)]
struct LayerContent {
    image: Option<Arc<PixelSlot<Frame>>>,
    extent: Option<[u32; 2]>,
    view: Option<SurfaceContentView>,
    input: Option<input::Target>,
}

#[derive(PartialEq)]
struct LayerLayout {
    layer: SurfaceLayerId,
    visible: bool,
    position: [f32; 2],
    size: [f32; 2],
    stack: i32,
    extent: Option<[u32; 2]>,
    view: Option<SurfaceContentView>,
    origin: Option<InputPosition>,
}
#[derive(PartialEq)]
struct Layout {
    mapped: bool,
    root: Option<SurfaceLayerId>,
    layers: Vec<LayerLayout>,
}

type Snapshot = Vec<(Arc<Shared>, LayerContent, u64)>;

struct SelectedSnapshot {
    epoch: u64,
    entries: Snapshot,
    age: Duration,
}

/// Bounded ownership handoff, not shared window inventory. Selection belongs to
/// the display thread. No queue lock may span publication or native/Godot work.
pub(crate) struct WindowChannel {
    epoch: AtomicU64,
    pending: Mutex<Mailbox<(u64, Snapshot)>>,
}
impl Default for WindowChannel {
    fn default() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            pending: Mutex::new(Mailbox::smoothing(Duration::from_nanos(1_000_000_000 / 60))),
        }
    }
}
impl WindowChannel {
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn invalidate(&self, reason: Discard) {
        let discarded = {
            let mut pending = lock(&self.pending);
            self.epoch.fetch_add(1, Ordering::AcqRel);
            pending.drain()
        };
        for (_, snapshot) in discarded {
            discard(snapshot, reason);
        }
    }

    pub fn present(&self, expected_epoch: u64, now: Instant) {
        if let Some(selected) = self.select(expected_epoch, now) {
            self.publish(selected);
        }
    }

    fn select(&self, expected_epoch: u64, now: Instant) -> Option<SelectedSnapshot> {
        let (snapshot, age, expired) = {
            let mut pending = lock(&self.pending);
            if self.epoch() != expected_epoch {
                return None;
            }
            pending.pop(now)
        };
        if let Some((_, snapshot)) = expired {
            discard(snapshot, Discard::Stale);
        }
        snapshot.map(|(epoch, entries)| SelectedSnapshot {
            epoch,
            entries,
            age,
        })
    }

    fn publish(&self, selected: SelectedSnapshot) {
        if self.epoch() != selected.epoch {
            discard(selected.entries, Discard::Lifecycle);
            return;
        }
        if let Some((shared, _, _)) = selected.entries.first() {
            shared.session.observations.selected(selected.age);
        }
        for (shared, content, layer_epoch) in selected.entries {
            if let Some(frame) = content.image.and_then(|slot| slot.take()) {
                shared.publish_input(frame, content.view, content.input, layer_epoch);
            } else if let (Some(view), Some(input)) = (content.view, content.input) {
                shared.set_view(view, input, layer_epoch);
            }
        }
    }
}

pub(super) struct WindowFrames {
    content: BTreeMap<SurfaceLayerId, LayerContent>,
    pub channel: Arc<WindowChannel>,
    layout: Option<Layout>,
    last_arrival: Option<Instant>,
}
impl Default for WindowFrames {
    fn default() -> Self {
        Self {
            content: BTreeMap::new(),
            channel: Arc::new(WindowChannel::default()),
            layout: None,
            last_arrival: None,
        }
    }
}
impl WindowFrames {
    pub fn update(
        &mut self,
        layer: SurfaceLayerId,
        shared: &Arc<Shared>,
        frame: Option<Frame>,
        view: Option<SurfaceContentView>,
        input: Option<input::Target>,
    ) {
        let content = self.content.entry(layer).or_default();
        if let Some(frame) = frame {
            content.extent = Some(frame.visible);
            content.image = Some(PixelSlot::new(frame, shared));
        }
        content.view = view;
        content.input = input;
    }
    pub fn enqueue(
        &mut self,
        panes: &BTreeMap<SurfaceLayerId, Pane>,
        mapped: bool,
        root: Option<SurfaceLayerId>,
        interval: Duration,
    ) {
        self.content.retain(|layer, content| {
            if panes.contains_key(layer) {
                return true;
            }
            if let Some(image) = &content.image {
                *lock(&image.discard) = Discard::Lifecycle;
            }
            false
        });
        let layout = Layout {
            mapped,
            root,
            layers: panes
                .iter()
                .map(|(layer, pane)| {
                    let content = self.content.get(layer);
                    LayerLayout {
                        layer: *layer,
                        visible: pane.visible,
                        position: pane.position,
                        size: pane.size,
                        stack: pane.stack,
                        extent: content.and_then(|content| content.extent),
                        view: content.and_then(|content| content.view),
                        origin: content.and_then(|content| {
                            content.input.as_ref().map(|input| input.geometry.origin)
                        }),
                    }
                })
                .collect(),
        };
        // Geometry/lifecycle changes are immediate barriers. Smoothing applies
        // only to pixels in an unchanged window layout and cannot revive a layer.
        if self.layout.as_ref() != Some(&layout) {
            self.channel.invalidate(Discard::Layout);
            self.layout = Some(layout);
        }
        let snapshot: Snapshot = panes
            .iter()
            .filter_map(|(layer, pane)| {
                self.content.get(layer).map(|content| {
                    (
                        pane.shared.clone(),
                        content.clone(),
                        pane.shared.epoch.load(Ordering::Acquire),
                    )
                })
            })
            .collect();
        let now = Instant::now();
        if let Some((shared, _, _)) = snapshot.first()
            && let Some(previous) = self.last_arrival
        {
            let gap = now.duration_since(previous);
            shared
                .session
                .observations
                .commit_gap_max_us
                .fetch_max(micros(gap), Ordering::Relaxed);
            if gap < interval / 2 {
                shared
                    .session
                    .observations
                    .commit_bursts
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        self.last_arrival = Some(now);
        let removed = {
            let mut pending = lock(&self.channel.pending);
            pending.set_interval(interval);
            pending.push((self.channel.epoch(), snapshot), now)
        };
        if let Some((_, snapshot)) = removed {
            discard(snapshot, Discard::Superseded);
        }
    }
}

fn discard(snapshot: Snapshot, reason: Discard) {
    // Retained pixels can survive an evicted snapshot. Count on final Drop only,
    // and count nothing if a surviving snapshot eventually consumes the slot.
    for (_, content, _) in &snapshot {
        if let Some(image) = &content.image {
            *lock(&image.discard) = reason;
        }
    }
}

impl Drop for WindowFrames {
    fn drop(&mut self) {
        self.channel.invalidate(Discard::Lifecycle);
        for content in self.content.values() {
            if let Some(image) = &content.image {
                *lock(&image.discard) = Discard::Lifecycle;
            }
        }
    }
}

