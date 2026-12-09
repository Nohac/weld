//! Bounded thumbnail fetcher and cache per connected host peer.
use std::{
    collections::{BTreeMap, HashSet},
    time::{Duration, Instant},
};
use weld_hoist_core::session::{
    services::{PendingThumbnail, ServiceClient},
    thumbnail::{ThumbnailRequest, ThumbnailRevision, ThumbnailStatus, ThumbnailTarget},
};
use weld_hoist_protocol::device::ApplicationInfo;

const RETRY_PENDING: Duration = Duration::from_millis(350);
const REFRESH_READY: Duration = Duration::from_secs(30);
const RETRY_UNAVAILABLE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThumbnailView {
    Ready {
        data_uri: String,
        width: u32,
        height: u32,
    },
    Pending,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Allowed,
    Denied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollState {
    Scheduled { at: Instant, priority: bool },
    Pinned,
}

struct Entry {
    target: ThumbnailTarget,
    revision: Option<ThumbnailRevision>,
    view: ThumbnailView,
    parked: bool,
    poll: PollState,
}

struct InFlight {
    window: u64,
    pending: PendingThumbnail,
}

pub struct ThumbnailCache {
    access: Access,
    entries: BTreeMap<u64, Entry>,
    in_flight: Option<InFlight>,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self {
            access: Access::Allowed,
            entries: BTreeMap::new(),
            in_flight: None,
        }
    }
}

impl ThumbnailCache {
    pub fn reset(&mut self) {
        self.access = Access::Allowed;
        self.entries.clear();
        self.in_flight = None;
    }

    /// Prioritize capturing the final frame of a window the user just left,
    /// then freeze that snapshot while the window stays parked.
    pub fn mark_parked(&mut self, window: u64, now: Instant) {
        if let Some(entry) = self.entries.get_mut(&window) {
            entry.parked = true;
            entry.poll = PollState::Scheduled {
                at: now,
                priority: true,
            };
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        if self.access == Access::Denied || self.in_flight.is_some() {
            return None;
        }
        self.entries
            .values()
            .filter_map(|entry| match entry.poll {
                PollState::Scheduled { at, .. } => Some(at),
                PollState::Pinned => None,
            })
            .min()
    }

    pub fn poll(
        &mut self,
        services: &ServiceClient,
        applications: &[ApplicationInfo],
        now: Instant,
    ) {
        let live: HashSet<(u64, _)> = applications
            .iter()
            .map(|app| (app.window, app.surface))
            .collect();
        self.entries
            .retain(|window, entry| live.contains(&(*window, entry.target.surface)));
        for app in applications {
            let target = ThumbnailTarget {
                window: app.window,
                surface: app.surface,
            };
            let entry = self.entries.entry(app.window).or_insert_with(|| Entry {
                target,
                revision: None,
                view: match self.access {
                    Access::Allowed => ThumbnailView::Pending,
                    Access::Denied => ThumbnailView::Unavailable,
                },
                parked: app.hoisted_here,
                poll: PollState::Scheduled {
                    at: now,
                    priority: app.hoisted_here,
                },
            });
            if entry.parked && !app.hoisted_here {
                entry.parked = false;
                if entry.poll == PollState::Pinned {
                    entry.poll = PollState::Scheduled {
                        at: now,
                        priority: false,
                    };
                }
            } else if !entry.parked && app.hoisted_here {
                entry.parked = true;
            }
        }

        if let Some(mut active) = self.in_flight.take() {
            match active.pending.poll() {
                Ok(None) => {
                    self.in_flight = Some(active);
                    return;
                }
                Ok(Some(response)) => {
                    self.apply_response(active.window, response.reply.status, response.image, now);
                }
                Err(_) => {
                    if let Some(entry) = self.entries.get_mut(&active.window) {
                        entry.poll = PollState::Scheduled {
                            at: now + RETRY_UNAVAILABLE,
                            priority: false,
                        };
                    }
                }
            }
        }

        if self.access == Access::Denied {
            return;
        }

        let due = self
            .entries
            .iter()
            .filter_map(|(&window, entry)| match entry.poll {
                PollState::Scheduled { at, priority } if at <= now => {
                    Some((!priority, at, window, entry.target, entry.revision))
                }
                _ => None,
            })
            .min_by_key(|&(rank, at, window, _, _)| (rank, at, window))
            .map(|(_, _, window, target, revision)| (window, target, revision));

        if let Some((window, target, if_revision)) = due {
            match services.thumbnail(ThumbnailRequest {
                target,
                if_revision,
            }) {
                Ok(pending) => {
                    self.in_flight = Some(InFlight { window, pending });
                }
                Err(_) => {
                    if let Some(entry) = self.entries.get_mut(&window) {
                        entry.poll = PollState::Scheduled {
                            at: now + RETRY_UNAVAILABLE,
                            priority: false,
                        };
                    }
                }
            }
        }
    }

    fn apply_response(
        &mut self,
        window: u64,
        status: ThumbnailStatus,
        image: Option<weld_hoist_core::session::thumbnail::ThumbnailImage>,
        now: Instant,
    ) {
        match status {
            ThumbnailStatus::Image {
                revision,
                freshness,
                ..
            } => {
                if let Some(image) = image
                    && let Some(entry) = self.entries.get_mut(&window)
                {
                    let header = image.header();
                    let data_uri = format!("data:image/png;base64,{}", encode_base64(image.png()));
                    entry.revision = Some(revision);
                    entry.view = ThumbnailView::Ready {
                        data_uri,
                        width: header.width,
                        height: header.height,
                    };
                    entry.poll = if freshness.stale {
                        PollState::Scheduled {
                            at: now + RETRY_PENDING,
                            priority: entry.parked,
                        }
                    } else if entry.parked {
                        PollState::Pinned
                    } else {
                        PollState::Scheduled {
                            at: now + REFRESH_READY,
                            priority: false,
                        }
                    };
                }
            }
            ThumbnailStatus::Unchanged {
                revision,
                freshness,
            } => {
                if let Some(entry) = self.entries.get_mut(&window) {
                    entry.revision = Some(revision);
                    entry.poll = if freshness.stale {
                        PollState::Scheduled {
                            at: now + RETRY_PENDING,
                            priority: entry.parked,
                        }
                    } else if entry.parked {
                        PollState::Pinned
                    } else {
                        PollState::Scheduled {
                            at: now + REFRESH_READY,
                            priority: false,
                        }
                    };
                }
            }
            ThumbnailStatus::Pending => {
                if let Some(entry) = self.entries.get_mut(&window) {
                    if !matches!(entry.view, ThumbnailView::Ready { .. }) {
                        entry.view = ThumbnailView::Pending;
                    }
                    entry.poll = PollState::Scheduled {
                        at: now + RETRY_PENDING,
                        priority: entry.parked,
                    };
                }
            }
            ThumbnailStatus::Unavailable => {
                if let Some(entry) = self.entries.get_mut(&window) {
                    if !entry.parked || !matches!(entry.view, ThumbnailView::Ready { .. }) {
                        entry.revision = None;
                        entry.view = ThumbnailView::Unavailable;
                    }
                    entry.poll = PollState::Scheduled {
                        at: now + RETRY_UNAVAILABLE,
                        priority: false,
                    };
                }
            }
            ThumbnailStatus::Denied => {
                self.access = Access::Denied;
                for entry in self.entries.values_mut() {
                    entry.revision = None;
                    entry.view = ThumbnailView::Unavailable;
                    entry.poll = PollState::Pinned;
                }
            }
        }
    }

    pub fn snapshot(&self) -> BTreeMap<u64, ThumbnailView> {
        self.entries
            .iter()
            .map(|(&window, entry)| (window, entry.view.clone()))
            .collect()
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        output.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        output.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            output.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}
