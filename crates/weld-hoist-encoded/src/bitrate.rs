//! Synchronized bitrate intent, applied by the host to live encoder streams.
//! Requests do not schedule pixels or reserve bandwidth. The source freezes a
//! selection into each prepared job and owns generation replacement; confirmed
//! application means a matching codec packet, not receiver display or wire rate.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use weld_client::{ClientSurfaceId, SurfaceLayerId};
use weld_media::{MediaFrameId, MediaStreamId};

const MINIMUM_RATE_DWELL: Duration = Duration::from_secs(2);

/// Backend-accepted numeric settings, not sustainable capacity or a quality floor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncoderBitrateLimits {
    minimum: u64,
    initial: u64,
    maximum: u64,
}

impl EncoderBitrateLimits {
    /// Validate a positive ordered range containing the startup bitrate.
    pub fn try_new(minimum: u64, initial: u64, maximum: u64) -> Result<Self> {
        ensure!(
            minimum > 0 && minimum <= initial && initial <= maximum,
            "invalid encoder bitrate limits"
        );
        Ok(Self {
            minimum,
            initial,
            maximum,
        })
    }

    /// Minimum accepted setting, not an admitted visual-quality floor.
    pub const fn minimum(self) -> u64 {
        self.minimum
    }
    /// Backend's startup target, in bits per second.
    pub const fn initial(self) -> u64 {
        self.initial
    }
    /// Conservative control ceiling, not a measurement of device capacity.
    pub const fn maximum(self) -> u64 {
        self.maximum
    }

    pub(crate) fn validate(self, bitrate: u64) -> Result<()> {
        ensure!(
            (self.minimum..=self.maximum).contains(&bitrate),
            "bitrate is outside the encoder control range"
        );
        Ok(())
    }
}

/// A coalesced rate request, revisioned within one live stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BitrateRequest {
    /// Monotonic within one live stream; identical requests reuse it.
    pub revision: u64,
    /// Requested encoder target, not a transport token allowance.
    pub bits_per_second: u64,
}

/// A request frozen into an encoding job or confirmed by its matching packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncoderRateApplication {
    /// Frozen request associated with this work.
    pub request: BitrateRequest,
    /// Job identity used to confirm a matching codec packet.
    pub frame: MediaFrameId,
}

/// Current intent and last confirmed codec state. Applied is not remote delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncoderStreamStatus {
    /// Never-reused identity within this source port's lifetime.
    pub stream: MediaStreamId,
    /// Authoritative source surface owning the layer.
    pub surface: ClientSurfaceId,
    /// Layer encoded by this stream.
    pub layer: SurfaceLayerId,
    /// Latest desired state, which may not yet be selected or applied.
    pub requested: BitrateRequest,
    /// Frozen submission attempt or in-flight job; rejection clears it.
    pub submitted: Option<EncoderRateApplication>,
    /// Last request confirmed by a matching codec output packet.
    pub applied: Option<EncoderRateApplication>,
}

#[derive(Debug)]
struct StreamRate {
    status: EncoderStreamStatus,
    selected: BitrateRequest,
    last_submitted_bitrate: Option<u64>,
    last_switch: Option<Instant>,
}

impl StreamRate {
    fn select(&mut self, now: Instant) -> BitrateRequest {
        if self.status.requested.bits_per_second == self.selected.bits_per_second
            || self
                .last_switch
                .is_none_or(|last| now.saturating_duration_since(last) >= MINIMUM_RATE_DWELL)
        {
            self.selected = self.status.requested;
        }
        self.selected
    }
}

#[derive(Debug)]
struct Registry {
    limits: EncoderBitrateLimits,
    state: Mutex<RegistryState>,
}

#[derive(Debug)]
struct RegistryState {
    open: bool,
    managed: bool,
    streams: BTreeMap<MediaStreamId, StreamRate>,
}

impl Registry {
    fn state(&self) -> Result<MutexGuard<'_, RegistryState>> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("encoder rate control is unavailable"))?;
        ensure!(state.open, "encoder rate control is disconnected");
        Ok(state)
    }
}

/// Weak handle to one source port's rate actuator, usable after adapter erasure.
///
/// Only live registered streams accept requests. The latest request replaces any
/// unselected request; prepared jobs stay frozen. Changes apply lazily to real
/// replacement pixels, with a minimum dwell between bitrate switches. No wake or
/// synthetic client commit is generated. This is not an aggregate bandwidth cap.
/// Safe to hold across threads; codec selection and application remain host-owned.
#[derive(Clone, Debug)]
pub struct EncoderRateControl {
    registry: Weak<Registry>,
}

impl EncoderRateControl {
    fn registry(&self) -> Result<Arc<Registry>> {
        self.registry
            .upgrade()
            .context("encoder rate control is disconnected")
    }

    /// Read the live backend's validated control range.
    pub fn limits(&self) -> Result<EncoderBitrateLimits> {
        let registry = self.registry()?;
        // Immutable limits still become unavailable atomically with owner closure.
        let _state = registry.state()?;
        Ok(registry.limits)
    }

    /// Snapshot live streams without retaining buffers or registry borrows.
    pub fn streams(&self) -> Result<Vec<EncoderStreamStatus>> {
        let registry = self.registry()?;
        let state = registry.state()?;
        Ok(state.streams.values().map(|entry| entry.status).collect())
    }

    /// Request a validated rate for an existing stream. Duplicates reuse a revision.
    /// Invalid targets, retired streams and exhausted revisions leave intent intact.
    /// A shared-budget-managed port rejects manual requests, including old handles.
    pub fn request(&self, stream: MediaStreamId, bits_per_second: u64) -> Result<BitrateRequest> {
        self.request_inner(stream, bits_per_second, false)
    }

    pub(crate) fn manage(&self) -> Result<()> {
        let registry = self.registry()?;
        let mut state = registry.state()?;
        ensure!(
            !state.managed,
            "encoder rate control already has a budget owner"
        );
        ensure!(
            state.streams.is_empty(),
            "attach bitrate budget before registering streams"
        );
        state.managed = true;
        Ok(())
    }

    pub(crate) fn request_managed(
        &self,
        stream: MediaStreamId,
        bitrate: u64,
    ) -> Result<BitrateRequest> {
        self.request_inner(stream, bitrate, true)
    }

    fn request_inner(
        &self,
        stream: MediaStreamId,
        bits_per_second: u64,
        managed: bool,
    ) -> Result<BitrateRequest> {
        let registry = self.registry()?;
        registry.limits.validate(bits_per_second)?;
        let mut state = registry.state()?;
        ensure!(
            state.managed == managed,
            "encoder rate requests belong to the shared bitrate budget"
        );
        let entry = state
            .streams
            .get_mut(&stream)
            .context("encoder stream is no longer registered")?;
        if entry.status.requested.bits_per_second != bits_per_second {
            let revision = entry
                .status
                .requested
                .revision
                .checked_add(1)
                .context("encoder rate revision exhausted")?;
            entry.status.requested = BitrateRequest {
                revision,
                bits_per_second,
            };
        }
        Ok(entry.status.requested)
    }
}

/// The source owns the registry; external handles cannot keep retired state alive.
pub(super) struct EncoderRates(Arc<Registry>);

impl EncoderRates {
    pub fn new(limits: EncoderBitrateLimits) -> Self {
        Self(Arc::new(Registry {
            limits,
            state: Mutex::new(RegistryState {
                open: true,
                managed: false,
                streams: BTreeMap::new(),
            }),
        }))
    }

    pub fn control(&self) -> EncoderRateControl {
        EncoderRateControl {
            registry: Arc::downgrade(&self.0),
        }
    }

    fn update<T>(
        &self,
        operation: impl FnOnce(&mut BTreeMap<MediaStreamId, StreamRate>) -> T,
    ) -> Option<T> {
        let mut state = self.0.state().ok()?;
        Some(operation(&mut state.streams))
    }

    pub fn register(
        &self,
        stream: MediaStreamId,
        surface: ClientSurfaceId,
        layer: SurfaceLayerId,
    ) -> Option<BitrateRequest> {
        let initial = BitrateRequest {
            revision: 0,
            bits_per_second: self.0.limits.initial,
        };
        self.update(|streams| {
            streams.insert(
                stream,
                StreamRate {
                    status: EncoderStreamStatus {
                        stream,
                        surface,
                        layer,
                        requested: initial,
                        submitted: None,
                        applied: None,
                    },
                    selected: initial,
                    last_submitted_bitrate: None,
                    last_switch: None,
                },
            );
            initial
        })
    }

    /// None means retain the source stream's frozen configuration, never default it.
    pub fn select(&self, stream: MediaStreamId, now: Instant) -> Option<BitrateRequest> {
        self.update(|streams| streams.get_mut(&stream).map(|entry| entry.select(now)))
            .flatten()
    }

    pub fn submitted(&self, application: EncoderRateApplication, now: Instant) {
        self.update(|streams| {
            if let Some(entry) = streams.get_mut(&application.frame.stream) {
                if entry
                    .last_submitted_bitrate
                    .is_some_and(|rate| rate != application.request.bits_per_second)
                {
                    entry.last_switch = Some(now);
                }
                entry.last_submitted_bitrate = Some(application.request.bits_per_second);
                entry.status.submitted = Some(application);
            }
        });
    }

    pub fn finished(&self, application: EncoderRateApplication, applied: bool) {
        self.update(|streams| {
            if let Some(entry) = streams.get_mut(&application.frame.stream)
                && entry.status.submitted == Some(application)
            {
                entry.status.submitted = None;
                if applied {
                    entry.status.applied = Some(application);
                }
            }
        });
    }

    pub fn remove(&self, stream: MediaStreamId) {
        self.update(|streams| {
            streams.remove(&stream);
        });
    }

    pub fn report(&self, force: bool) {
        let Ok(statuses) = self.control().streams() else {
            return;
        };
        let requested = statuses.iter().fold(0_u64, |sum, state| {
            sum.saturating_add(state.requested.bits_per_second)
        });
        let applied = statuses
            .iter()
            .filter_map(|state| state.applied)
            .fold(0_u64, |sum, state| {
                sum.saturating_add(state.request.bits_per_second)
            });
        let pending = statuses
            .iter()
            .filter(|state| state.applied.map(|value| value.request) != Some(state.requested))
            .count();
        if !force && pending == 0 {
            return;
        }
        tracing::debug!(target: "weld_media_diag", streams = statuses.len(), requested_bitrate_sum = requested,
            applied_bitrate_sum = applied, pending_rate_streams = pending, "encoded bitrate state");
    }
}

impl Drop for EncoderRates {
    fn drop(&mut self) {
        // Linearize closure against requests that already upgraded their Weak.
        // Under poison, every accessor is already unavailable; do not recover it.
        if let Ok(mut state) = self.0.state.lock() {
            state.open = false;
            state.streams.clear();
        }
    }
}
