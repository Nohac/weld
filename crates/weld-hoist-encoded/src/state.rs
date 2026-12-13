//! Encoded hoist state machines, independent from transport and hardware backend.

mod source_budget;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use weld_client::{
    ClientBufferId, ClientBufferLease, ClientBufferMetadata, ClientBufferUseId,
    ClientCommitRevision, ClientPresentationClaim, ClientRequest, ClientSourceDescriptor,
    ClientSurfaceEvent, ClientSurfaceEventKind, ClientSurfaceId, ClientSurfaceRequestKind,
    PendingClientEvents, PendingEventUpdate, PresentationRate, SurfaceAlphaMode,
    SurfaceBufferChange, SurfaceLayerId, WireClientSurfaceCommit, WireClientSurfaceEvent,
    WireClientSurfaceEventKind, WireSurfaceBufferChange,
};
use weld_hoist_core::{
    DestinationPortCommand, DestinationPortEvent, DestinationPortRecord, HoistDestinationPort,
    HoistPortError, HoistPortResult, HoistSessionId, HoistSourcePort, SourcePortCommand,
};
use weld_hoist_protocol::{
    DestinationEnvelope, DestinationMessage, EncodedBuffer, MAX_ENCODED_ACCESS_UNIT_BYTES,
    MediaEnvelope, SourceEnvelope, SourceMessage,
};
use weld_media::{
    EncodedAccessUnit, EncodedFrameKind, MediaFrameId, MediaStreamId, StreamGeneration, VideoCodec,
};

use crate::TransportSnapshot;
use crate::activity::{Activity, ActivitySnapshot, SchedulingPolicy};
use crate::bitrate::{BitrateRequest, EncoderRateApplication, EncoderRates};
use crate::budget::{BudgetMembership, SharedBitrateBudget};
use crate::codec::{
    DecodeBackend, DecodeRequest, DecodedFramePublisher, EncodeBackend, EncodeRequest,
    PreparedEncodeInput, SubmitError,
};
use crate::destination_observations::{
    DestinationGauges, DestinationObservation, DestinationObservations,
};
use crate::observations::{SourceGauges, SourceObservation, SourceObservations};
use crate::output::SourceOutput;
use crate::pacing::SourcePacing;
use crate::scheduling::Scheduler;

/// One packet sent from an encoded source to its destination.
pub enum SourceTransportPacket {
    Control(SourceEnvelope<EncodedBuffer>),
    Media(MediaEnvelope<EncodedAccessUnit>),
}

/// Nonblocking transport half used by the encoded source port.
pub trait EncodedSourceTransport {
    /// Wake native servicing when independently captured audio becomes ready.
    fn audio_wake(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
        None
    }
    /// Agreed during connection setup, before the first surface is admitted.
    fn stream_mode(&self) -> weld_client::SurfaceStreamMode {
        weld_client::SurfaceStreamMode::Independent
    }
    fn diagnostics(&self) -> Option<weld_diagnostics::Recorder> {
        None
    }
    /// Busy returns the exact unsent record; it is not a connection failure.
    fn try_send(
        &self,
        packet: SourceTransportPacket,
    ) -> HoistPortResult<SendStatus<SourceTransportPacket>>;
    /// Local transport room for another batch, not remote presentation feedback.
    fn media_headroom(&self) -> bool;
    fn drain(&self) -> HoistPortResult<Vec<DestinationEnvelope>>;
    fn disconnect(&self);
    /// Return locally measured, owned send state at `now`, or None when unavailable.
    /// Callers must not interpret unavailable observations as zero pressure.
    fn observations(&self, _now: Instant) -> Option<TransportSnapshot> {
        None
    }
}

/// Ownership-preserving nonblocking admission into a transport queue.
pub enum SendStatus<T> {
    Sent,
    Busy(T),
}

/// Nonblocking transport half used by the encoded destination port.
pub trait EncodedDestinationTransport {
    fn diagnostics(&self) -> Option<weld_diagnostics::Recorder> {
        None
    }
    fn send(&self, packet: DestinationEnvelope) -> HoistPortResult<()>;
    fn drain(&self, budget: ReceiveBudget) -> HoistPortResult<Vec<SourceTransportPacket>>;
    /// Rearm buffered work after the consumer advances and recomputes its room.
    /// A zero budget must not repeatedly wake the compositor.
    fn wake_if_readable(&self, budget: ReceiveBudget) -> HoistPortResult<()>;
    fn disconnect(&self);
}

/// Independent local admission limits; these are not credits sent to a peer.
#[derive(Clone, Copy, Debug)]
pub struct ReceiveBudget {
    pub control_records: usize,
    pub media_records: usize,
    pub media_bytes: usize,
}

impl ReceiveBudget {
    /// Drain the binding's already bounded inboxes, useful outside a codec port.
    pub const ALL: Self = Self {
        control_records: usize::MAX,
        media_records: usize::MAX,
        media_bytes: usize::MAX,
    };
}

pub(super) const MAX_PENDING_SOURCE_EVENTS: usize = 128;
const MAX_DESTINATION_EVENTS: usize = 128;
pub(super) const MAX_REPLACEMENTS_PER_COMMIT: usize = 16;
const MAX_PENDING_MEDIA_FRAMES: usize = 128;
// Must admit at least one whole MAX_REPLACEMENTS_PER_COMMIT reference reservation.
const MAX_REFERENCED_FRAMES: usize = 128;
const MAX_PENDING_MEDIA_BYTES: usize = 64 * 1024 * 1024;
// This intentionally mirrors the current VA worker budget. Exceeding it while
// diagnostics are enabled indicates that stream retirement has fallen behind,
// so failing the requested diagnostic session is preferable to leaking files.
const MAX_OPEN_ACCESS_UNIT_DUMPS: usize = 16;

type EncodedGeneration = (MediaStreamId, StreamGeneration);

struct SourceStream {
    stream: MediaStreamId,
    generation: StreamGeneration,
    visible_extent: (u32, u32),
    next_sequence: Option<u64>,
    frozen_rate: Option<BitrateRequest>,
    frozen_frame_rate: Option<PresentationRate>,
}

struct PreparedEncode {
    request: EncodeRequest,
    retained_input_lease: Option<ClientBufferLease>,
    rate: Option<BitrateRequest>,
}

struct ActiveEncode {
    token: u64,
    frame: MediaFrameId,
    retained_input_lease: Option<ClientBufferLease>,
    rate: Option<BitrateRequest>,
}

struct InFlightEncodeBatch {
    session: HoistSessionId,
    surface: ClientSurfaceId,
    event: WireClientSurfaceEvent<EncodedBuffer>,
    active: ActiveEncode,
    pending: VecDeque<PreparedEncode>,
    completed: Vec<weld_media::EncodedAccessUnit>,
    cancelled: bool,
    started_at: Instant,
}

struct AccessUnitDump {
    directory: PathBuf,
    codec: VideoCodec,
    streams: HashMap<(MediaStreamId, StreamGeneration), BufWriter<File>>,
}

impl AccessUnitDump {
    fn new(directory: PathBuf, codec: VideoCodec) -> Result<Self> {
        fs::create_dir_all(&directory).with_context(|| {
            format!(
                "could not create encoded dump directory {}",
                directory.display()
            )
        })?;
        Ok(Self {
            directory,
            codec,
            streams: HashMap::new(),
        })
    }

    fn write(&mut self, access_unit: &weld_media::EncodedAccessUnit) -> Result<()> {
        let key = (access_unit.frame.stream, access_unit.frame.generation);
        ensure!(
            access_unit.codec == self.codec,
            "encoded dump codec changed within one local session"
        );
        if !self.streams.contains_key(&key) {
            ensure!(
                self.streams.len() < MAX_OPEN_ACCESS_UNIT_DUMPS,
                "active encoded dump stream bound exceeded"
            );
            let path = dump_path(&self.directory, key, self.codec);
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&path)
                .with_context(|| format!("could not create encoded dump {}", path.display()))?;
            tracing::info!(path = %path.display(), codec = ?self.codec, "recording source encoded stream generation");
            self.streams.insert(key, BufWriter::new(file));
        }
        self.streams
            .get_mut(&key)
            .context("encoded dump stream disappeared")?
            .write_all(&access_unit.payload)
            .context("could not write encoded access unit")
    }

    fn flush(&mut self) -> Result<()> {
        for writer in self.streams.values_mut() {
            writer.flush().context("could not flush encoded dump")?;
        }
        Ok(())
    }

    fn retire(&mut self, stream: MediaStreamId, generation: StreamGeneration) -> Result<()> {
        if let Some(mut writer) = self.streams.remove(&(stream, generation)) {
            writer
                .flush()
                .context("could not flush retired encoded dump")?;
        }
        Ok(())
    }
}

fn dump_path(
    directory: &Path,
    (stream, generation): (MediaStreamId, StreamGeneration),
    codec: VideoCodec,
) -> PathBuf {
    let extension = match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Av1 => "obu",
        VideoCodec::Vp9 => "vp9",
    };
    directory.join(format!(
        "stream-{}-generation-{}.{}",
        stream.raw(),
        generation.raw(),
        extension,
    ))
}

struct EncodedSourceState {
    // Release numeric reservations before closing the actuator/backend.
    budget: Option<BudgetMembership>,
    budget_activity: ActivitySnapshot,
    budget_preferences_dirty: bool,
    admission_deferred: bool,
    activity: Activity,
    scheduler: Scheduler,
    policy: SchedulingPolicy,
    pacing: SourcePacing,
    backend: Box<dyn EncodeBackend>,
    output: VecDeque<SourceTransportPacket>,
    transport_blocked: bool,
    retained_output_records: usize,
    pending: HashMap<ClientSurfaceId, PendingClientEvents<HoistSessionId>>,
    pending_order: VecDeque<ClientSurfaceId>,
    resizing: HashSet<ClientSurfaceId>,
    streams: HashMap<(ClientSurfaceId, SurfaceLayerId), SourceStream>,
    in_flight: Option<InFlightEncodeBatch>,
    next_stream: Option<u64>,
    next_token: Option<u64>,
    started_at: Instant,
    last_timestamp_micros: u64,
    dump: Option<AccessUnitDump>,
    observations: SourceObservations,
    diagnostics: Option<weld_diagnostics::Recorder>,
    rates: Option<EncoderRates>,
    views: crate::view::SourceViews,
    view_input: crate::view_input::ViewInput,
}

impl EncodedSourceState {
    fn new(backend: Box<dyn EncodeBackend>) -> Self {
        let started_at = Instant::now();
        let rates = backend.bitrate_limits().map(EncoderRates::new);
        let pacing = SourcePacing::new(backend.frame_rate_limit(), backend.default_frame_rate());
        Self {
            budget: None,
            budget_activity: ActivitySnapshot::default(),
            budget_preferences_dirty: false,
            backend,
            activity: Activity::default(),
            admission_deferred: false,
            scheduler: Scheduler::default(),
            policy: SchedulingPolicy::default(),
            pacing,
            output: VecDeque::new(),
            transport_blocked: false,
            retained_output_records: 0,
            pending: HashMap::new(),
            pending_order: VecDeque::new(),
            resizing: HashSet::new(),
            streams: HashMap::new(),
            in_flight: None,
            next_stream: Some(1),
            next_token: Some(1),
            started_at,
            last_timestamp_micros: 0,
            dump: None,
            observations: SourceObservations::new(started_at),
            diagnostics: None,
            rates,
            views: crate::view::SourceViews::default(),
            view_input: crate::view_input::ViewInput::default(),
        }
    }

    fn with_access_unit_dump_directory(
        mut self,
        directory: PathBuf,
        codec: VideoCodec,
    ) -> Result<Self> {
        self.dump = Some(AccessUnitDump::new(directory, codec)?);
        Ok(self)
    }

    fn enqueue(&mut self, session: HoistSessionId, event: ClientSurfaceEvent) -> Result<()> {
        self.activity.register(session, event.surface);
        match &event.kind {
            ClientSurfaceEventKind::Role(role) => {
                self.activity.role(event.surface, *role);
                self.update_budget(None, Instant::now())?;
            }
            ClientSurfaceEventKind::Commit(commit) => {
                self.activity.mapped(event.surface, commit.mapped)
            }
            _ => {}
        }
        if matches!(&event.kind, ClientSurfaceEventKind::Commit(_)) {
            self.observations.record(SourceObservation::CommitReceived);
        }
        let surface = event.surface;
        if matches!(&event.kind, ClientSurfaceEventKind::Commit(commit)
            if !commit.mapped && commit.buffers.is_empty())
        {
            // A full unmap supersedes unpublished pixels, even while paused.
            // Preserve intervening control order but never publish an old mapped
            // completion after this unmap. In-flight leases still await completion.
            let mut pending = self.pending.remove(&surface).unwrap_or_default();
            self.cancel_encode(surface)?;
            self.pacing.reset(surface);
            for (session, event) in pending.drain() {
                if !matches!(event.kind, ClientSurfaceEventKind::Commit(_)) {
                    self.send_without_buffer(session, event)?;
                }
            }
            return self.send_without_buffer(session, event);
        }
        let surface_busy = self.pending.contains_key(&surface)
            || self
                .in_flight
                .as_ref()
                .is_some_and(|in_flight| in_flight.surface == surface);
        match &event.kind {
            ClientSurfaceEventKind::Commit(_) => {
                if self.resizing.contains(&surface)
                    || self.admission_deferred
                    || !self.pending.is_empty()
                    || self.transport_blocked
                    || !self.output.is_empty()
                    || self.in_flight.is_some()
                    || (needs_pacing(&event) && !self.pacing.ready(surface, Instant::now()))
                {
                    self.queue_event(session, event)?;
                } else {
                    self.submit_or_send(session, event)?;
                }
            }
            ClientSurfaceEventKind::Destroyed => {
                // Destruction cancels unpublished work but preserves published media.
                self.cancel_surface(surface)?;
                self.send_without_buffer(session, event)?;
            }
            ClientSurfaceEventKind::Role(_)
            | ClientSurfaceEventKind::Interaction(_)
            | ClientSurfaceEventKind::StateRequest(_)
            | ClientSurfaceEventKind::Metadata(_) => {
                if surface_busy {
                    self.queue_event(session, event)?;
                } else {
                    self.send_without_buffer(session, event)?;
                }
            }
        }
        Ok(())
    }

    fn set_resizing(&mut self, surface: ClientSurfaceId, resizing: bool) -> Result<()> {
        if resizing {
            self.resizing.insert(surface);
        } else {
            self.resizing.remove(&surface);
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        for completion in self.backend.drain() {
            let mut batch = self
                .in_flight
                .take()
                .context("encoder completed without an in-flight source event")?;
            ensure!(
                completion.token == batch.active.token,
                "encoder completed an unexpected source event"
            );
            drop(batch.active.retained_input_lease.take());
            let valid_packet = completion.result.as_ref().is_ok_and(|unit| {
                unit.frame == batch.active.frame
                    && (unit.frame.sequence != 0 || unit.kind == EncodedFrameKind::Keyframe)
            });
            if let (Some(rates), Some(request)) = (&self.rates, batch.active.rate) {
                rates.finished(
                    EncoderRateApplication {
                        request,
                        frame: batch.active.frame,
                    },
                    !batch.cancelled && valid_packet,
                );
            }
            if completion.result.is_err() {
                self.observations.record(SourceObservation::CodecFailed);
            }
            if batch.cancelled {
                self.observations.record(SourceObservation::BatchCancelled);
                if let Err(error) = completion.result {
                    tracing::debug!(frame = ?batch.active.frame, error = %format_args!("{error:#}"),
                        "discarded cancelled encode failure");
                }
                self.retire_generation(batch.active.frame.stream, batch.active.frame.generation)?;
                drop(batch.pending);
                continue;
            }
            let access_unit = completion.result?;
            ensure!(
                !access_unit.payload.is_empty()
                    && access_unit.payload.len() <= MAX_ENCODED_ACCESS_UNIT_BYTES,
                "encoder returned an invalid access-unit length"
            );
            ensure!(
                valid_packet,
                "encoder returned an unexpected frame or a non-keyframe at generation start"
            );
            batch.completed.push(access_unit);
            if let Some(next) = batch.pending.pop_front() {
                batch.active = self.submit_prepared(next)?;
                self.in_flight = Some(batch);
                continue;
            }
            let revision = commit_revision(&batch.event)
                .context("encoded batch control event was not a commit")?;
            let batch_wall_time = batch.started_at.elapsed();
            let payload_bytes = batch.completed.iter().fold(0_u64, |total, unit| {
                total.saturating_add(u64::try_from(unit.payload.len()).unwrap_or(u64::MAX))
            });
            self.observations.record(SourceObservation::BatchCompleted {
                layer_frames: batch.completed.len(),
                payload_bytes,
                wall_time: batch_wall_time,
            });
            tracing::trace!(
                surface = ?batch.surface,
                ?revision,
                frames = batch.completed.len(),
                payload_bytes,
                encode_batch_micros = batch_wall_time.as_micros(),
                pending_events = self.pending.values().map(PendingClientEvents::len).sum::<usize>(),
                "completed encoded source batch"
            );
            if let Some(dump) = &mut self.dump {
                for access_unit in &batch.completed {
                    dump.write(access_unit)?;
                }
                dump.flush()?;
            }
            for access_unit in batch.completed {
                self.output
                    .push_back(SourceTransportPacket::Media(MediaEnvelope {
                        session: batch.session,
                        access_unit,
                    }));
            }
            self.output
                .push_back(SourceTransportPacket::Control(SourceEnvelope {
                    session: batch.session,
                    message: SourceMessage::Surface(batch.event),
                }));
        }
        self.backend.check_health()
    }

    fn report_observations(
        &mut self,
        final_report: bool,
        transport: impl FnOnce(Instant) -> Option<TransportSnapshot>,
    ) {
        let now = Instant::now();
        if !self.observations.report_due(now, final_report) {
            return;
        }
        let gauges = SourceGauges {
            pending_events: self.pending.values().map(PendingClientEvents::len).sum(),
            retained_output_records: self.retained_output_records,
            transport_blocked: self.transport_blocked,
            active_streams: self.streams.len(),
            encode_in_flight: self.in_flight.is_some(),
            active_batch_age: self
                .in_flight
                .as_ref()
                .map(|batch| now.saturating_duration_since(batch.started_at))
                .unwrap_or_default(),
        };
        let report = self.observations.take_report(now, gauges, final_report);
        if let Some(rates) = &self.rates {
            rates.report(report.is_some() || final_report);
        }
        if report.is_some() || final_report {
            self.report_budget();
        }
        if let Some(report) = report {
            report.emit(self.diagnostics.as_ref());
            if let Some(snapshot) = transport(now) {
                if let Some(recorder) = &self.diagnostics {
                    recorder.record(weld_diagnostics::Observation::Stage {
                        stage: weld_diagnostics::Stage::TransportSend,
                        sample: weld_diagnostics::StageSample {
                            pending: snapshot.media.pending_records as u64,
                            oldest_pending_us: weld_diagnostics::micros(
                                snapshot.media.oldest_pending_age,
                            ),
                            work_max_us: snapshot
                                .media
                                .active_write_age
                                .map_or(0, weld_diagnostics::micros),
                            ..Default::default()
                        },
                    });
                }
                snapshot.emit();
            }
        }
    }

    fn cancel_surface(&mut self, surface: ClientSurfaceId) -> Result<()> {
        self.scheduler.forget(&self.activity, surface);
        self.activity.remove(surface);
        self.pacing.forget(surface);
        self.cancel_encode(surface)
    }

    fn cancel_encode(&mut self, surface: ClientSurfaceId) -> Result<()> {
        self.pending.remove(&surface);
        self.pending_order.retain(|candidate| *candidate != surface);
        self.resizing.remove(&surface);
        self.observations
            .record(SourceObservation::SurfaceCancelled);
        if let Some(in_flight) = self.in_flight.as_mut()
            && in_flight.surface == surface
        {
            in_flight.cancelled = true;
            in_flight.pending.clear();
            in_flight.completed.clear();
        }
        self.retire_surface_streams(surface)
    }

    fn queue_event(&mut self, session: HoistSessionId, event: ClientSurfaceEvent) -> Result<()> {
        let surface = event.surface;
        let pending_events = self
            .pending
            .values()
            .map(PendingClientEvents::len)
            .sum::<usize>();
        let first_for_surface = !self.pending.contains_key(&surface);
        let queue = self.pending.entry(surface).or_default();
        let limit = queue.len() + MAX_PENDING_SOURCE_EVENTS.saturating_sub(pending_events);
        let update = queue
            .try_push(session, event, limit)
            .map_err(|_| anyhow::anyhow!("encoded source pending-event bound exceeded"))?;
        if update == PendingEventUpdate::CommitCoalesced {
            self.observations.record(SourceObservation::CommitCoalesced);
            tracing::trace!(?surface, "coalesced an unobserved encoded source commit");
        }
        if first_for_surface {
            self.pending_order.push_back(surface);
        }
        Ok(())
    }

    fn schedule(&mut self) -> Result<()> {
        self.schedule_at(Instant::now())
    }

    fn schedule_at(&mut self, now: Instant) -> Result<()> {
        if self.admission_deferred
            || self.in_flight.is_some()
            || self.transport_blocked
            || !self.output.is_empty()
        {
            return Ok(());
        }
        loop {
            let candidates = self
                .pending_order
                .iter()
                .copied()
                .filter(|surface| {
                    self.pending
                        .get(surface)
                        .and_then(|queue| queue.front())
                        .is_some_and(|(_, event)| {
                            !self.resizing.contains(surface)
                                || !matches!(event.kind, ClientSurfaceEventKind::Commit(_))
                        })
                })
                .collect::<Vec<_>>();
            let excluded = candidates
                .iter()
                .copied()
                .filter(|surface| {
                    self.pending
                        .get(surface)
                        .and_then(|queue| queue.front())
                        .is_some_and(|(_, event)| {
                            needs_pacing(event)
                                && !self.pacing.ready(*surface, now)
                                && !self.has_unmap_barrier(*surface)
                        })
                })
                .collect::<Vec<_>>();
            let Some(selection) =
                self.scheduler
                    .select(&candidates, &excluded, &self.activity, self.policy, now)
            else {
                break;
            };
            let surface = selection.surface;
            let Some(queue) = self.pending.get_mut(&surface) else {
                break;
            };
            let Some((session, _)) = queue.front() else {
                self.pending.remove(&surface);
                continue;
            };
            let session = *session;
            let event = queue
                .pop_front()
                .context("encoded source event queue disappeared")?;
            let event = event.1;
            let queue_empty = queue.is_empty();
            if queue_empty {
                self.pending.remove(&surface);
            }
            self.pending_order.retain(|candidate| *candidate != surface);
            if !queue_empty {
                self.pending_order.push_back(surface);
            }
            self.submit_or_send_at(session, event, now)?;
            if self.in_flight.is_some() {
                self.scheduler.accepted(selection, now);
                return Ok(());
            }
        }
        Ok(())
    }

    fn submit_or_send(&mut self, session: HoistSessionId, event: ClientSurfaceEvent) -> Result<()> {
        self.submit_or_send_at(session, event, Instant::now())
    }

    fn submit_or_send_at(
        &mut self,
        session: HoistSessionId,
        event: ClientSurfaceEvent,
        now: Instant,
    ) -> Result<()> {
        let replaced = replaced_buffer_count(&event);
        ensure!(
            replaced <= MAX_REPLACEMENTS_PER_COMMIT,
            "encoded commit replaces {replaced} buffers, exceeding the {MAX_REPLACEMENTS_PER_COMMIT}-layer batch limit"
        );
        // Reconcile only when this snapshot is scheduled, not while a queued
        // snapshot may still be coalesced or an older encode is using its layers.
        self.prepare_streams(&event)?;
        if replaced == 0 {
            self.send_without_buffer(session, event)
        } else {
            let surface = event.surface;
            self.submit_batch(session, event)?;
            self.pacing.admitted(surface, now);
            Ok(())
        }
    }

    fn has_unmap_barrier(&self, surface: ClientSurfaceId) -> bool {
        // An unmap retaining buffer inventory must preserve those dependencies.
        // Drain its ordered segment without cadence delay rather than discard
        // pixels that a later retained/remapped inventory may still reference.
        self.pending.get(&surface).is_some_and(|queue| {
            queue.iter().any(|(_, event)| {
            matches!(&event.kind, ClientSurfaceEventKind::Commit(commit) if !commit.mapped)
        })
        })
    }

    fn next_deadline(&self) -> Option<Instant> {
        if self.admission_deferred
            || self.in_flight.is_some()
            || self.transport_blocked
            || !self.output.is_empty()
        {
            return None;
        }
        self.pending
            .iter()
            .filter_map(|(surface, queue)| {
                let (_, event) = queue.front()?;
                if !needs_pacing(event)
                    || self.resizing.contains(surface)
                    || self.pacing.paused(*surface)
                {
                    return None;
                }
                // An overdue value is intentional: the next drain can admit it.
                self.pacing.deadline(*surface)
            })
            .min()
    }

    fn send_without_buffer(
        &mut self,
        session: HoistSessionId,
        event: ClientSurfaceEvent,
    ) -> Result<()> {
        let event = encoded_surface_event(event, |_, _| {
            Err::<EncodedBuffer, _>(anyhow::anyhow!(
                "buffer replacement entered the structural encoded path"
            ))
        })?;
        self.output
            .push_back(SourceTransportPacket::Control(SourceEnvelope {
                session,
                message: SourceMessage::Surface(event),
            }));
        Ok(())
    }

    fn submit_batch(&mut self, session: HoistSessionId, event: ClientSurfaceEvent) -> Result<()> {
        let surface = event.surface;
        let frame_rate = self.pacing.rate(surface);
        let mut prepared = VecDeque::new();
        let event = encoded_surface_event(event, |layer, lease| {
            let (frame, rate) =
                self.allocate_frame(surface, layer, lease.metadata(), frame_rate)?;
            let PreparedEncodeInput {
                input,
                retained_lease: retained_input_lease,
            } = self.backend.prepare_input(&lease)?;
            let token = take_counter(&mut self.next_token, "encoded source token")?;
            let timestamp_micros = self.next_timestamp()?;
            prepared.push_back(PreparedEncode {
                request: EncodeRequest {
                    token,
                    frame,
                    timestamp_micros,
                    input,
                    bitrate_bits_per_second: rate.map(|value| value.bits_per_second),
                    frame_rate,
                },
                retained_input_lease,
                rate,
            });
            Ok::<_, anyhow::Error>(EncodedBuffer { frame })
        })?;
        let first = prepared
            .pop_front()
            .context("encoded commit did not expose a replacement")?;
        let active = self.submit_prepared(first)?;
        tracing::trace!(
            ?surface,
            revision = ?commit_revision(&event),
            replacements = prepared.len() + 1,
            pending_events = self.pending.values().map(PendingClientEvents::len).sum::<usize>(),
            "submitted encoded source batch"
        );
        self.in_flight = Some(InFlightEncodeBatch {
            session,
            surface,
            event,
            active,
            pending: prepared,
            completed: Vec::new(),
            cancelled: false,
            started_at: Instant::now(),
        });
        Ok(())
    }

    fn next_timestamp(&mut self) -> Result<u64> {
        let minimum_timestamp = self
            .last_timestamp_micros
            .checked_add(1)
            .context("encoded timestamp space is exhausted")?;
        let elapsed_timestamp = u64::try_from(self.started_at.elapsed().as_micros())
            .context("encoded timestamp exceeds u64")?;
        let timestamp_micros = elapsed_timestamp.max(minimum_timestamp);
        self.last_timestamp_micros = timestamp_micros;
        Ok(timestamp_micros)
    }

    fn submit_prepared(&mut self, prepared: PreparedEncode) -> Result<ActiveEncode> {
        let PreparedEncode {
            request,
            retained_input_lease,
            rate,
        } = prepared;
        let token = request.token;
        let frame = request.frame;
        let application = rate.map(|request| EncoderRateApplication { request, frame });
        if let (Some(rates), Some(application)) = (&self.rates, application) {
            rates.submitted(application, Instant::now());
        }
        let result = self.backend.try_submit(request);
        if result.is_err()
            && let (Some(rates), Some(application)) = (&self.rates, application)
        {
            rates.finished(application, false);
        }
        match result {
            Ok(()) => {
                if let Some(lease) = &retained_input_lease {
                    self.backend.retain_submitted_input(lease);
                }
                Ok(ActiveEncode {
                    token,
                    frame,
                    retained_input_lease,
                    rate,
                })
            }
            Err(SubmitError::Busy(_)) => {
                bail!("encoder queue was busy without an in-flight source frame")
            }
            Err(SubmitError::Stopped(_)) => bail!("encoder worker stopped"),
            Err(SubmitError::Rejected(error)) => Err(error),
        }
    }

    fn allocate_frame(
        &mut self,
        surface: ClientSurfaceId,
        layer: SurfaceLayerId,
        metadata: ClientBufferMetadata,
        frame_rate: Option<PresentationRate>,
    ) -> Result<(MediaFrameId, Option<BitrateRequest>)> {
        let visible_extent = (metadata.extent.width, metadata.extent.height);
        ensure!(
            visible_extent.0 > 0 && visible_extent.1 > 0,
            "encoded extent is zero"
        );
        let key = (surface, layer);
        let (frame, rate, retired) = {
            let stream = self
                .streams
                .get_mut(&key)
                .context("encoded stream disappeared")?;
            let rate = self
                .rates
                .as_ref()
                .and_then(|rates| rates.select(stream.stream, Instant::now()));
            ensure!(
                self.budget.is_none() || rate.is_some(),
                "managed encoder rate registry is unavailable"
            );
            let rate = rate.or(stream.frozen_rate);
            // Scheduling admits a new batch only after every old PreparedEncode
            // has finished. Never rotate by rewriting a job in that old batch.
            // Before the first frame there is no encoder to replace: it will be
            // created directly at the selected rate for sequence zero.
            let retired = if stream.visible_extent != visible_extent
                || (stream.next_sequence != Some(0)
                    && (rate.map(|value| value.bits_per_second)
                        != stream.frozen_rate.map(|value| value.bits_per_second)
                        || frame_rate != stream.frozen_frame_rate))
            {
                let retired = (stream.stream, stream.generation);
                stream.generation = StreamGeneration::new(
                    stream
                        .generation
                        .raw()
                        .checked_add(1)
                        .context("encoded stream generation exhausted")?,
                );
                stream.visible_extent = visible_extent;
                stream.next_sequence = Some(0);
                Some(retired)
            } else {
                None
            };
            stream.frozen_rate = rate;
            stream.frozen_frame_rate = frame_rate;
            let sequence = take_counter(&mut stream.next_sequence, "encoded frame sequence")?;
            (
                MediaFrameId::new(stream.stream, stream.generation, sequence),
                rate,
                retired,
            )
        };
        if let Some((stream, generation)) = retired {
            self.retire_generation(stream, generation)?;
        }
        Ok((frame, rate))
    }

    fn reconcile_streams(&mut self, event: &ClientSurfaceEvent) -> Result<()> {
        // Caller must publish the new budget inventory after this removal, with
        // no intervening coordinator call against the retired registry entries.
        let ClientSurfaceEventKind::Commit(commit) = &event.kind else {
            return Ok(());
        };
        let retired = self
            .streams
            .extract_if(|(surface, layer), _| {
                *surface == event.surface
                    && !commit.buffers.iter().any(|buffer| {
                        buffer.layer == *layer
                            && !matches!(buffer.change, SurfaceBufferChange::Removed)
                    })
            })
            .map(|(_, stream)| stream)
            .collect::<Vec<_>>();
        for stream in retired {
            if let Some(rates) = &self.rates {
                rates.remove(stream.stream);
            }
            self.retire_generation(stream.stream, stream.generation)?;
        }
        Ok(())
    }

    fn retire_surface_streams(&mut self, surface: ClientSurfaceId) -> Result<()> {
        // Keep registry removal and budget inventory publication adjacent: a
        // publication targeting a removed entry is an actuator contract failure.
        let streams = self
            .streams
            .extract_if(|(candidate, _), _| *candidate == surface)
            .map(|(_, stream)| stream)
            .collect::<Vec<_>>();
        for stream in streams {
            if let Some(rates) = &self.rates {
                rates.remove(stream.stream);
            }
            self.retire_generation(stream.stream, stream.generation)?;
        }
        self.update_budget(None, Instant::now())
    }

    fn retire_generation(
        &mut self,
        stream: MediaStreamId,
        generation: StreamGeneration,
    ) -> Result<()> {
        // Retirement must not overtake a submitted job that can still create
        // this codec generation. The matching cancelled completion retires it.
        if self.in_flight.as_ref().is_some_and(|batch| {
            batch.cancelled
                && (batch.active.frame.stream, batch.active.frame.generation)
                    == (stream, generation)
        }) {
            return Ok(());
        }
        self.backend.retire(stream, generation)?;
        if let Some(dump) = &mut self.dump {
            dump.retire(stream, generation)?;
        }
        Ok(())
    }

    fn take_output(&mut self) -> VecDeque<SourceTransportPacket> {
        std::mem::take(&mut self.output)
    }
}

impl Drop for EncodedSourceState {
    fn drop(&mut self) {
        // Best effort before ordinary teardown; process abort/SIGKILL may skip it.
        self.report_observations(true, |_| None);
    }
}

/// Source relay port that schedules encoded commits over a binding-owned transport.
pub struct EncodedSourcePort<T> {
    audio: crate::audio::Source,
    transport: T,
    state: Option<EncodedSourceState>,
    output: SourceOutput,
}

/// Transport-independent source setup, applied before any stream is admitted.
#[derive(Default)]
pub struct EncodedSourceOptions {
    pub bitrate_budget: Option<SharedBitrateBudget>,
    pub access_unit_dump: Option<(PathBuf, VideoCodec)>,
}

impl<T: EncodedSourceTransport> EncodedSourcePort<T> {
    /// Configure a source on any transport. Failure closes the supplied
    /// transport, including failures after a pending peer has been admitted.
    pub fn configured(
        transport: T,
        backend: Box<dyn EncodeBackend>,
        options: EncodedSourceOptions,
    ) -> Result<Self> {
        let mode = transport.stream_mode();
        Self::configure(transport, backend, options, mode)
    }

    /// Encode already-composed input through the shared scheduler and codec worker.
    /// The sink receives one viewport stream; its input events retain their caller's revisions.
    pub fn composed_input(transport: T, backend: Box<dyn EncodeBackend>) -> Result<Self> {
        ensure!(
            transport.stream_mode() == weld_client::SurfaceStreamMode::Independent,
            "precomposed input requires an independent sink"
        );
        Self::configure(
            transport,
            backend,
            EncodedSourceOptions::default(),
            weld_client::SurfaceStreamMode::Composited,
        )
    }

    /// All submitted work has completed and reached the sink.
    pub fn is_idle(&self) -> bool {
        self.output.is_empty()
            && self.state.as_ref().is_none_or(|state| {
                state.in_flight.is_none() && state.pending.is_empty() && state.output.is_empty()
            })
    }

    fn configure(
        transport: T,
        backend: Box<dyn EncodeBackend>,
        options: EncodedSourceOptions,
        input_mode: weld_client::SurfaceStreamMode,
    ) -> Result<Self> {
        let mut port = Self::new(transport, backend);
        let configured = (|| -> Result<()> {
            port.state
                .as_mut()
                .context("encoded source state unavailable")?
                .backend
                .configure_stream_mode(input_mode)?;
            if let Some(budget) = options.bitrate_budget {
                port.set_bitrate_budget(budget)?;
            }
            if let Some((directory, codec)) = options.access_unit_dump {
                port.set_access_unit_dump_directory(directory, codec)?;
            }
            Ok(())
        })();
        if let Err(error) = configured {
            port.disconnect();
            return Err(error);
        }
        Ok(port)
    }

    fn new(transport: T, backend: Box<dyn EncodeBackend>) -> Self {
        let mut state = EncodedSourceState::new(backend);
        state.views = crate::view::SourceViews::new(transport.stream_mode());
        state.diagnostics = transport.diagnostics();
        Self {
            audio: crate::audio::Source::new(state.started_at, transport.audio_wake()),
            transport,
            state: Some(state),
            output: SourceOutput::default(),
        }
    }

    fn set_bitrate_budget(&mut self, budget: SharedBitrateBudget) -> Result<()> {
        let state = self
            .state
            .as_mut()
            .context("encoded source is disconnected")?;
        ensure!(
            state.budget.is_none(),
            "encoded source already has a bitrate budget"
        );
        let control = state
            .rates
            .as_ref()
            .context("encoder does not support bitrate control")?
            .control();
        state.budget = Some(budget.attach(control)?);
        Ok(())
    }

    /// Select local queue policy without changing codec or transport budgets.
    pub fn with_scheduling_policy(mut self, policy: SchedulingPolicy) -> Self {
        if let Some(state) = &mut self.state {
            state.policy = policy;
        }
        self
    }

    fn set_access_unit_dump_directory(
        &mut self,
        directory: PathBuf,
        codec: VideoCodec,
    ) -> Result<()> {
        let state = self
            .state
            .take()
            .context("encoded source state disappeared")?;
        self.state = Some(state.with_access_unit_dump_directory(directory, codec)?);
        Ok(())
    }

    fn flush(&mut self) -> HoistPortResult<()> {
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| protocol_error("encoded source port is disconnected"))?;
        for packet in state.take_output() {
            self.output.push(packet).map_err(protocol_error)?;
        }
        self.output.flush(&self.transport)?;
        state.retained_output_records = self.output.pending_records();
        state.transport_blocked = !self.output.is_empty() || !self.transport.media_headroom();
        Ok(())
    }

    fn progress(&mut self) -> HoistPortResult<()> {
        loop {
            self.flush()?;
            let state = self
                .state
                .as_mut()
                .ok_or_else(|| protocol_error("encoded source port is disconnected"))?;
            state.schedule().map_err(protocol_error)?;
            if state.output.is_empty() {
                break;
            }
        }
        Ok(())
    }

    fn refresh_admission(&mut self) {
        if let Some(state) = &mut self.state {
            state.transport_blocked = !self.output.is_empty() || !self.transport.media_headroom();
        }
    }
}

impl<T: EncodedSourceTransport> HoistSourcePort for EncodedSourcePort<T> {
    fn next_deadline(&self) -> Option<Instant> {
        if !self.output.is_empty() || !self.transport.media_headroom() {
            return None;
        }
        self.state
            .as_ref()
            .and_then(EncodedSourceState::next_deadline)
    }

    fn set_presentation(
        &mut self,
        surface: ClientSurfaceId,
        claim: ClientPresentationClaim,
    ) -> HoistPortResult<ClientPresentationClaim> {
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| protocol_error("encoded source is disconnected"))?;
        let accepted = state.pacing.set(surface, claim);
        if matches!(claim, ClientPresentationClaim::Active { .. }) {
            self.progress()?;
        }
        Ok(accepted)
    }
    fn submit(&mut self, command: SourcePortCommand) -> HoistPortResult<()> {
        self.refresh_admission();
        match command {
            SourcePortCommand::FocusCleared => {
                if let Some(state) = &mut self.state {
                    state.activity.clear_focus();
                    state
                        .refresh_budget_attention(Instant::now())
                        .map_err(protocol_error)?;
                }
                Ok(())
            }
            SourcePortCommand::Gamepad(status) => {
                self.output
                    .push(SourceTransportPacket::Control(SourceEnvelope {
                        session: weld_hoist_protocol::gamepad::GAMEPAD_SESSION,
                        message: SourceMessage::Gamepad(status),
                    }))
                    .map_err(protocol_error)?;
                self.progress()
            }
            SourcePortCommand::MapSurface { session, surface } => {
                if let Some(state) = &mut self.state {
                    state.activity.register(session, surface);
                }
                self.output
                    .push(SourceTransportPacket::Control(SourceEnvelope {
                        session,
                        message: SourceMessage::Mapped { surface },
                    }))
                    .map_err(protocol_error)?;
                self.progress()
            }
            SourcePortCommand::Surface { session, event } => {
                match &event.kind {
                    ClientSurfaceEventKind::Metadata(metadata) => {
                        self.audio.observe(session, event.surface, metadata)
                    }
                    ClientSurfaceEventKind::Destroyed => self.audio.remove(event.surface),
                    ClientSurfaceEventKind::Commit(commit) if !commit.mapped => {
                        self.audio.remove(event.surface)
                    }
                    _ => {}
                }
                if self.transport.stream_mode() == weld_client::SurfaceStreamMode::Independent {
                    self.state
                        .as_mut()
                        .ok_or_else(|| protocol_error("encoded source port is disconnected"))?
                        .enqueue(session, event)
                        .map_err(protocol_error)?;
                    return self.progress();
                }
                let state = self
                    .state
                    .as_mut()
                    .ok_or_else(|| protocol_error("encoded source port is disconnected"))?;
                if matches!(event.kind, ClientSurfaceEventKind::Destroyed)
                    || matches!(&event.kind, ClientSurfaceEventKind::Commit(commit) if !commit.mapped)
                {
                    state.view_input.remove(event.surface);
                }
                for (session, event) in state
                    .views
                    .observe(session, event)
                    .map_err(protocol_error)?
                {
                    state.enqueue(session, event).map_err(protocol_error)?;
                }
                self.progress()
            }
            SourcePortCommand::WithdrawSurface { session, surface } => {
                self.audio.remove(surface);
                self.output
                    .push(SourceTransportPacket::Control(SourceEnvelope {
                        session,
                        message: SourceMessage::Withdraw { surface },
                    }))
                    .map_err(protocol_error)?;
                let state = self
                    .state
                    .as_mut()
                    .ok_or_else(|| protocol_error("encoded source port is disconnected"))?;
                state.cancel_surface(surface).map_err(protocol_error)?;
                state.view_input.remove(surface);
                if let Some((session, event)) =
                    state.views.withdraw(surface).map_err(protocol_error)?
                {
                    state.enqueue(session, event).map_err(protocol_error)?;
                }
                self.progress()
            }
            SourcePortCommand::RetireUpstreamBuffer(_) => Ok(()),
            SourcePortCommand::Cursor {
                session,
                update,
                sequence,
            } => {
                self.output
                    .push(SourceTransportPacket::Control(SourceEnvelope {
                        session,
                        message: SourceMessage::Cursor { update, sequence },
                    }))
                    .map_err(protocol_error)?;
                self.progress()
            }
        }
    }

    fn poll(&mut self) -> HoistPortResult<Vec<DestinationEnvelope>> {
        for packet in self.audio.drain() {
            // Live audio never waits behind retained video or control output.
            let _ = self
                .transport
                .try_send(SourceTransportPacket::Control(packet))?;
        }
        self.refresh_admission();
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| protocol_error("encoded source port is disconnected"))?;
        // Cursor acknowledgements can submit another cursor during relay input
        // processing. Even those output flushes must not select a new batch.
        state.admission_deferred = true;
        state.drain().map_err(protocol_error)?;
        state.report_observations(false, |now| self.transport.observations(now));
        self.flush()?;
        let incoming = self.transport.drain()?;
        if self.transport.stream_mode() == weld_client::SurfaceStreamMode::Independent {
            return Ok(incoming);
        }
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| protocol_error("encoded source port is disconnected"))?;
        Ok(incoming
            .into_iter()
            .flat_map(|envelope| state.view_input.route(&state.views, envelope))
            .collect())
    }

    fn accept_destination(&mut self, envelope: &DestinationEnvelope) -> HoistPortResult<()> {
        if let Some(state) = &mut self.state {
            state.activity.observe(
                envelope.session,
                &envelope.message,
                Instant::now(),
                state.policy,
            );
        }
        match &envelope.message {
            DestinationMessage::Request(ClientRequest::Surface(request))
                if matches!(
                    request.kind,
                    ClientSurfaceRequestKind::SetBitratePreference { .. }
                ) =>
            {
                if let Some(state) = &mut self.state
                    && let ClientSurfaceRequestKind::SetBitratePreference { preference } =
                        request.kind
                {
                    state.budget_preferences_dirty |= state.activity.set_bitrate_preference(
                        envelope.session,
                        request.surface,
                        preference,
                    );
                }
            }
            DestinationMessage::Request(ClientRequest::Surface(request))
                if matches!(request.kind, ClientSurfaceRequestKind::Configure { .. }) =>
            {
                if let ClientSurfaceRequestKind::Configure { resizing, .. } = request.kind {
                    self.state
                        .as_mut()
                        .ok_or_else(|| protocol_error("encoded source port is disconnected"))?
                        .set_resizing(request.surface, resizing)
                        .map_err(protocol_error)?;
                }
            }
            DestinationMessage::BufferReleased { .. } => {
                return Err(protocol_error(
                    "encoded peer sent a native buffer-release record",
                ));
            }
            DestinationMessage::Request(_)
            | DestinationMessage::Gamepad(_)
            | DestinationMessage::Input(_)
            | DestinationMessage::Reclaim
            | DestinationMessage::CursorReceived { .. } => {}
        }
        self.flush()
    }

    fn effects_drained(&mut self) {}

    fn progress_after_destination(&mut self) -> HoistPortResult<()> {
        if let Some(state) = &mut self.state {
            // Observe the entire validated input batch before reallocating, just
            // as admission waits for it before selecting another encode batch.
            if state.budget_preferences_dirty {
                state
                    .update_budget(None, Instant::now())
                    .map_err(protocol_error)?;
            } else {
                state
                    .refresh_budget_attention(Instant::now())
                    .map_err(protocol_error)?;
            }
            state.admission_deferred = false;
        }
        self.progress()?;
        if let Some(state) = &mut self.state {
            state.scheduler.report("source", Instant::now());
        }
        Ok(())
    }

    fn disconnect(&mut self) {
        self.audio = Default::default();
        self.transport.disconnect();
        self.state = None;
        self.output = SourceOutput::default();
    }
}

struct QueuedDestinationEvent {
    session: HoistSessionId,
    source_surface: ClientSurfaceId,
    event: WireClientSurfaceEvent<EncodedBuffer>,
    received_at: Instant,
}

struct PendingMedia {
    session: HoistSessionId,
    access_unit: EncodedAccessUnit,
    received_at: Instant,
}

struct EncodedDestinationEvent {
    session: HoistSessionId,
    event: ClientSurfaceEvent,
}

struct InFlightDecode {
    frame: MediaFrameId,
    cancelled: bool,
    submitted_at: Instant,
}

struct EncodedDestinationState<P: DecodedFramePublisher> {
    activity: Activity,
    scheduler: Scheduler,
    policy: SchedulingPolicy,
    backend: Box<dyn DecodeBackend<Output = P::Buffer>>,
    descriptor: ClientSourceDescriptor,
    publisher: P,
    queues: HashMap<ClientSurfaceId, VecDeque<QueuedDestinationEvent>>,
    media_frames: HashMap<MediaFrameId, PendingMedia>,
    decoded: HashMap<MediaFrameId, P::Buffer>,
    decode_in_flight: HashMap<u64, InFlightDecode>,
    ready_surfaces: VecDeque<ClientSurfaceId>,
    cancelled_frames: HashMap<MediaFrameId, HoistSessionId>,
    streams: HashMap<(ClientSurfaceId, SurfaceLayerId), EncodedGeneration>,
    pending_retirement: HashSet<EncodedGeneration>,
    next_token: Option<u64>,
    next_buffer: Option<u64>,
    next_use: Option<u64>,
    observations: DestinationObservations,
    diagnostics: Option<weld_diagnostics::Recorder>,
}

impl<P: DecodedFramePublisher> EncodedDestinationState<P> {
    fn new(
        backend: Box<dyn DecodeBackend<Output = P::Buffer>>,
        descriptor: ClientSourceDescriptor,
        publisher: P,
    ) -> Self {
        Self {
            backend,
            descriptor,
            activity: Activity::default(),
            scheduler: Scheduler::default(),
            policy: SchedulingPolicy::default(),
            publisher,
            queues: HashMap::new(),
            media_frames: HashMap::new(),
            decoded: HashMap::new(),
            decode_in_flight: HashMap::new(),
            ready_surfaces: VecDeque::new(),
            cancelled_frames: HashMap::new(),
            streams: HashMap::new(),
            pending_retirement: HashSet::new(),
            next_token: Some(1),
            next_buffer: Some(1),
            next_use: Some(1),
            observations: DestinationObservations::new(Instant::now()),
            diagnostics: None,
        }
    }

    fn enqueue(
        &mut self,
        session: HoistSessionId,
        mut event: WireClientSurfaceEvent<EncodedBuffer>,
        output: &mut Vec<EncodedDestinationEvent>,
    ) -> Result<()> {
        let source_surface = event.surface;
        self.activity.register(session, source_surface);
        match &event.kind {
            WireClientSurfaceEventKind::Role(role) => self.activity.role(source_surface, *role),
            WireClientSurfaceEventKind::Commit(commit) => {
                self.activity.mapped(source_surface, commit.mapped)
            }
            _ => {}
        }
        ensure!(
            encoded_frames(&event).len() <= MAX_REPLACEMENTS_PER_COMMIT,
            "encoded commit exceeds the replacement-frame limit"
        );
        if let WireClientSurfaceEventKind::Commit(commit) = &event.kind {
            ensure!(
                commit.alpha_mode == SurfaceAlphaMode::Discarded,
                "opaque encoded commit must declare discarded alpha"
            );
        }
        if matches!(event.kind, WireClientSurfaceEventKind::Destroyed) {
            self.cancel_surface(source_surface)?;
            output.push(EncodedDestinationEvent {
                session,
                event: event.try_into_client(|_, _| {
                    Err::<ClientBufferLease, _>(anyhow::anyhow!(
                        "destroy event unexpectedly carried a buffer"
                    ))
                })?,
            });
            return Ok(());
        }
        mark_encoded_buffers_opaque(&mut event);
        self.update_stream_generations(&event)?;
        tracing::trace!(
            ?source_surface,
            revision = ?commit_revision(&event),
            frames = encoded_frames(&event).len(),
            queued_events = self.queues.values().map(VecDeque::len).sum::<usize>(),
            "queued encoded destination control event"
        );
        let queued = self.queues.values().map(VecDeque::len).sum::<usize>();
        if matches!(event.kind, WireClientSurfaceEventKind::Commit(_)) {
            self.observations
                .record(DestinationObservation::CommitReceived);
        }
        let queue = self.queues.entry(source_surface).or_default();
        let was_empty = queue.is_empty();
        let before = queue.len();
        if matches!(event.kind, WireClientSurfaceEventKind::Metadata(_)) {
            queue.retain(|queued| {
                queued.session != session
                    || !matches!(queued.event.kind, WireClientSurfaceEventKind::Metadata(_))
            });
        }
        ensure!(
            queued - (before - queue.len()) < MAX_DESTINATION_EVENTS,
            "encoded destination event bound exceeded"
        );
        if was_empty {
            self.ready_surfaces.push_back(source_surface);
        }
        queue.push_back(QueuedDestinationEvent {
            session,
            source_surface,
            event,
            received_at: Instant::now(),
        });
        self.publish_ready(output)
    }

    fn receive_budget(&self) -> ReceiveBudget {
        let mut referenced = self.cancelled_frames.len();
        let mut events = 0_usize;
        for queued in self.queues.values().flatten() {
            events += 1;
            if let WireClientSurfaceEventKind::Commit(commit) = &queued.event.kind {
                referenced = referenced.saturating_add(
                    commit
                        .buffers
                        .iter()
                        .filter(|buffer| {
                            matches!(buffer.change, WireSurfaceBufferChange::Replaced { .. })
                        })
                        .count(),
                );
            }
        }
        let media_bytes = self.media_frames.values().fold(0_usize, |total, packet| {
            total.saturating_add(packet.access_unit.payload.len())
        });
        // Admit a prefix of control and media independently. Every control slot
        // reserves a whole maximum-sized commit, so no deferred record is needed.
        // Needed media precedes any media for unadmitted control; tombstones must
        // never subtract from MEDIA room, since their late media frees reference room.
        ReceiveBudget {
            control_records: (MAX_REFERENCED_FRAMES.saturating_sub(referenced)
                / MAX_REPLACEMENTS_PER_COMMIT)
                .min(MAX_DESTINATION_EVENTS.saturating_sub(events)),
            media_records: MAX_PENDING_MEDIA_FRAMES.saturating_sub(self.media_frames.len()),
            media_bytes: MAX_PENDING_MEDIA_BYTES.saturating_sub(media_bytes),
        }
    }

    fn enqueue_media(&mut self, packet: MediaEnvelope<EncodedAccessUnit>) -> Result<()> {
        let frame = packet.access_unit.frame;
        if let Some(session) = self.cancelled_frames.get(&frame) {
            ensure!(
                *session == packet.session,
                "cancelled encoded media crossed hoist sessions"
            );
            self.cancelled_frames.remove(&frame);
            self.observations
                .record(DestinationObservation::LateCancelledMedia);
            return Ok(());
        }
        ensure!(
            self.media_frames.len() < MAX_PENDING_MEDIA_FRAMES,
            "encoded destination media-frame bound exceeded"
        );
        ensure!(
            packet.access_unit.payload.len() <= self.receive_budget().media_bytes,
            "encoded destination payload-byte bound exceeded"
        );
        let payload_bytes = u64::try_from(packet.access_unit.payload.len()).unwrap_or(u64::MAX);
        ensure!(
            self.media_frames
                .insert(
                    frame,
                    PendingMedia {
                        session: packet.session,
                        access_unit: packet.access_unit,
                        received_at: Instant::now(),
                    }
                )
                .is_none(),
            "encoded media frame was delivered more than once"
        );
        self.observations
            .record(DestinationObservation::MediaReceived { payload_bytes });
        Ok(())
    }

    fn drain(&mut self, output: &mut Vec<EncodedDestinationEvent>) -> Result<()> {
        let (completions, mut failure) = self.backend.drain();
        for completion in completions {
            let Some(in_flight) = self.decode_in_flight.remove(&completion.token) else {
                failure.get_or_insert_with(|| {
                    anyhow::anyhow!("decoder completed an unexpected token")
                });
                continue;
            };
            if completion.result.is_err() {
                self.observations
                    .record(DestinationObservation::CodecFailed);
            }
            if in_flight.cancelled {
                self.observations
                    .record(DestinationObservation::DecodeCancelled);
                if let Err(error) = completion.result {
                    tracing::debug!(frame = ?in_flight.frame, error = %format_args!("{error:#}"),
                        "discarded cancelled decode failure");
                }
                self.pending_retirement
                    .insert((in_flight.frame.stream, in_flight.frame.generation));
                continue;
            }
            let result = (|| -> Result<()> {
                let frames = completion.result?;
                ensure!(
                    frames.len() == 1,
                    "low-delay decoder did not return exactly one frame"
                );
                let frame = frames
                    .into_iter()
                    .next()
                    .context("low-delay decoder returned no frame")?;
                ensure!(
                    frame.frame == in_flight.frame,
                    "low-delay decoder returned another frame"
                );
                let now = Instant::now();
                let wall_time = now.saturating_duration_since(in_flight.submitted_at);
                self.observations
                    .record(DestinationObservation::DecodeCompleted { wall_time });
                if let Some(timing) = completion.timing {
                    self.observations
                        .record(DestinationObservation::WorkerTiming {
                            queue_wait: timing
                                .started_at
                                .saturating_duration_since(timing.queued_at),
                            residence: timing
                                .completed_at
                                .saturating_duration_since(timing.started_at),
                            handoff: now.saturating_duration_since(timing.completed_at),
                        });
                    if let Some(pipeline) = timing.pipeline {
                        self.observations
                            .record(DestinationObservation::PipelineTiming {
                                submission: pipeline
                                    .submitted_at
                                    .saturating_duration_since(timing.started_at),
                                pending: pipeline
                                    .finishing_at
                                    .saturating_duration_since(pipeline.submitted_at),
                                finish: timing
                                    .completed_at
                                    .saturating_duration_since(pipeline.finishing_at),
                                overlapped: pipeline.had_pending_frame,
                            });
                    }
                }
                tracing::trace!(frame = ?frame.frame, decode_micros = wall_time.as_micros(),
                    "completed encoded destination decode");
                self.decoded.insert(frame.frame, frame.buffer);
                Ok(())
            })();
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        self.advance(output)
    }

    fn cancel_surface(&mut self, surface: ClientSurfaceId) -> Result<()> {
        self.ready_surfaces
            .retain(|candidate| *candidate != surface);
        self.scheduler.forget(&self.activity, surface);
        self.activity.remove(surface);
        if let Some(queue) = self.queues.remove(&surface) {
            for event in queue {
                let frames = encoded_frames(&event.event);
                for frame in &frames {
                    self.pending_retirement
                        .insert((frame.stream, frame.generation));
                    let media_was_pending = self.media_frames.remove(frame).is_some();
                    let was_decoded = self.decoded.remove(frame).is_some();
                    let in_flight = self
                        .decode_in_flight
                        .values_mut()
                        .find(|submitted| submitted.frame == *frame);
                    if let Some(in_flight) = in_flight {
                        in_flight.cancelled = true;
                    } else if !media_was_pending && !was_decoded {
                        // Only media that has never arrived needs a tombstone.
                        ensure!(
                            self.cancelled_frames.len() < MAX_REFERENCED_FRAMES,
                            "encoded destination cancelled-frame bound exceeded"
                        );
                        self.cancelled_frames.insert(*frame, event.session);
                    }
                }
                if !frames.is_empty() {
                    self.observations
                        .record(DestinationObservation::CommitCancelled);
                }
            }
        }
        self.retire_surface_generations(surface)?;
        self.sweep_retirement()
    }

    fn update_stream_generations(
        &mut self,
        event: &WireClientSurfaceEvent<EncodedBuffer>,
    ) -> Result<()> {
        let WireClientSurfaceEventKind::Commit(commit) = &event.kind else {
            return Ok(());
        };
        // Inventories may advance ahead of decode. Retirement waits for all
        // references to the previous generation, not just the latest inventory.
        let retired = self
            .streams
            .extract_if(|(surface, layer), _| {
                *surface == event.surface
                    && !commit.buffers.iter().any(|buffer| {
                        buffer.layer == *layer
                            && !matches!(buffer.change, WireSurfaceBufferChange::Removed)
                    })
            })
            .map(|(_, generation)| generation)
            .collect::<Vec<_>>();
        for (stream, generation) in retired {
            self.pending_retirement.insert((stream, generation));
        }
        for update in &commit.buffers {
            let key = (event.surface, update.layer);
            let next = match &update.change {
                WireSurfaceBufferChange::Replaced { buffer, .. } => {
                    Some((buffer.frame.stream, buffer.frame.generation))
                }
                WireSurfaceBufferChange::Removed => None,
                WireSurfaceBufferChange::Retained { .. } => continue,
            };
            if let Some(previous) = self.streams.remove(&key)
                && Some(previous) != next
            {
                self.pending_retirement.insert(previous);
            }
            if let Some(next) = next {
                self.streams.insert(key, next);
            }
        }
        Ok(())
    }

    fn retire_surface_generations(&mut self, surface: ClientSurfaceId) -> Result<()> {
        let generations = self
            .streams
            .extract_if(|(candidate, _), _| *candidate == surface)
            .map(|(_, generation)| generation)
            .collect::<Vec<_>>();
        for (stream, generation) in generations {
            self.pending_retirement.insert((stream, generation));
        }
        Ok(())
    }

    fn sweep_retirement(&mut self) -> Result<()> {
        if self.pending_retirement.is_empty() {
            return Ok(());
        }
        let mut referenced = self.streams.values().copied().collect::<HashSet<_>>();
        // Converted XRGB allocations outlive their decoder context. Only an
        // undecoded queued reference needs that context kept alive; otherwise
        // a multilayer resize can pin all old generations until it deadlocks.
        referenced.extend(
            self.queues
                .values()
                .flatten()
                .flat_map(|queued| encoded_frames(&queued.event))
                .filter(|frame| !self.decoded.contains_key(frame))
                .map(|frame| (frame.stream, frame.generation)),
        );
        referenced.extend(
            self.media_frames
                .keys()
                .map(|frame| (frame.stream, frame.generation)),
        );
        for active in self.decode_in_flight.values() {
            referenced.insert((active.frame.stream, active.frame.generation));
        }
        let ready = self
            .pending_retirement
            .difference(&referenced)
            .copied()
            .collect::<Vec<_>>();
        for (stream, generation) in ready {
            self.backend.retire(stream, generation)?;
            self.pending_retirement.remove(&(stream, generation));
        }
        Ok(())
    }

    fn publish_ready(&mut self, output: &mut Vec<EncodedDestinationEvent>) -> Result<()> {
        self.sweep_retirement()?;
        loop {
            let surfaces = self.ready_surfaces.iter().copied().collect::<Vec<_>>();
            let mut progressed = false;
            for surface in surfaces {
                let Some(front) = self.queues.get(&surface).and_then(|queue| queue.front()) else {
                    continue;
                };
                let frames = encoded_frames(&front.event);
                if frames.is_empty() {
                    let event = self.pop_event(surface)?;
                    output.push(EncodedDestinationEvent {
                        session: event.session,
                        event: event.event.try_into_client(|_, _| {
                            Err::<ClientBufferLease, _>(anyhow::anyhow!(
                                "encoded destination received native buffer content"
                            ))
                        })?,
                    });
                    progressed = true;
                    continue;
                }
                if frames.iter().all(|frame| self.decoded.contains_key(frame)) {
                    let queued = self.pop_event(surface)?;
                    let revision = commit_revision(&queued.event)
                        .context("decoded destination event was not a commit")?;
                    let event = queued.event.try_into_client(|buffer, _| {
                        let decoded = self
                            .decoded
                            .remove(&buffer.frame)
                            .context("decoded layer frame disappeared")?;
                        self.publish_decoded(decoded)
                    })?;
                    output.push(EncodedDestinationEvent {
                        session: queued.session,
                        event,
                    });
                    self.observations
                        .record(DestinationObservation::CommitApplied {
                            wall_time: queued.received_at.elapsed(),
                        });
                    tracing::trace!(
                        source_surface = ?queued.source_surface,
                        ?revision,
                        frames = frames.len(),
                        queued_events = self.queues.values().map(VecDeque::len).sum::<usize>(),
                        "applied encoded destination commit"
                    );
                    progressed = true;
                    continue;
                }
            }
            self.queues.retain(|_, queue| !queue.is_empty());
            self.ready_surfaces
                .retain(|surface| self.queues.contains_key(surface));
            if !progressed {
                break;
            }
        }
        self.sweep_retirement()
    }

    fn decode_candidate(&self, surface: ClientSurfaceId) -> Option<(HoistSessionId, MediaFrameId)> {
        let queue = self.queues.get(&surface)?;
        let front = queue.front()?;
        let frames = encoded_frames(&front.event);
        let submitted = |frame: &MediaFrameId| {
            self.decoded.contains_key(frame)
                || self
                    .decode_in_flight
                    .values()
                    .any(|job| job.frame == *frame)
        };
        // A successor can decode ahead only after every front replacement was
        // submitted. It never publishes ahead or crosses a structural boundary.
        let frames = if !frames.is_empty()
            && frames.iter().all(submitted)
            && let Some(next) = queue.get(1)
            && next.session == front.session
            && compatible_decode_lookahead(&front.event, &next.event)
        {
            encoded_frames(&next.event)
        } else {
            frames
        };
        frames
            .into_iter()
            .find(|frame| !submitted(frame) && self.media_frames.contains_key(frame))
            .map(|frame| (front.session, frame))
    }

    fn advance(&mut self, output: &mut Vec<EncodedDestinationEvent>) -> Result<()> {
        self.publish_ready(output)?;
        let mut busy = Vec::new();
        loop {
            let candidates = self
                .ready_surfaces
                .iter()
                .copied()
                .filter(|surface| self.decode_candidate(*surface).is_some())
                .collect::<Vec<_>>();
            let now = Instant::now();
            let Some(selection) =
                self.scheduler
                    .select(&candidates, &busy, &self.activity, self.policy, now)
            else {
                break;
            };
            let surface = selection.surface;
            let Some((session, frame)) = self.decode_candidate(surface) else {
                break;
            };
            if self.schedule_decode(frame, session)? {
                self.scheduler.accepted(selection, now);
                if let Some(index) = self
                    .ready_surfaces
                    .iter()
                    .position(|candidate| *candidate == surface)
                {
                    self.ready_surfaces.rotate_left(index + 1);
                }
            } else {
                busy.push(surface);
            }
        }
        self.sweep_retirement()
    }

    fn schedule_decode(&mut self, frame: MediaFrameId, session: HoistSessionId) -> Result<bool> {
        let Some(media) = self.media_frames.remove(&frame) else {
            return Ok(false);
        };
        ensure!(
            media.session == session,
            "encoded media crossed hoist sessions"
        );
        let metadata = self
            .queues
            .values()
            .flat_map(|queue| queue.iter())
            .find_map(|event| encoded_metadata(&event.event, frame))
            .context("encoded control metadata disappeared")?;
        let token = take_counter(&mut self.next_token, "encoded decode token")?;
        let request = DecodeRequest {
            token,
            access_unit: media.access_unit,
            visible_width: metadata.extent.width,
            visible_height: metadata.extent.height,
        };
        let submitted_at = Instant::now();
        match self.backend.try_submit(request) {
            Ok(()) => {
                self.observations
                    .record(DestinationObservation::DecodeSubmitted {
                        media_wait: submitted_at.saturating_duration_since(media.received_at),
                    });
                self.decode_in_flight.insert(
                    token,
                    InFlightDecode {
                        frame,
                        cancelled: false,
                        submitted_at,
                    },
                );
                Ok(true)
            }
            Err(SubmitError::Busy(request)) => {
                ensure!(
                    request.token == token && request.access_unit.frame == frame,
                    "decoder returned a different Busy request"
                );
                self.media_frames.insert(
                    frame,
                    PendingMedia {
                        session,
                        access_unit: request.access_unit,
                        received_at: media.received_at,
                    },
                );
                Ok(false)
            }
            Err(SubmitError::Stopped(_)) => bail!("decoder worker stopped"),
            Err(SubmitError::Rejected(error)) => Err(error),
        }
    }

    fn pop_event(&mut self, surface: ClientSurfaceId) -> Result<QueuedDestinationEvent> {
        self.queues
            .get_mut(&surface)
            .and_then(VecDeque::pop_front)
            .context("encoded destination queue disappeared")
    }

    fn observation_gauges(&self, now: Instant) -> DestinationGauges {
        DestinationGauges {
            pending_events: self.queues.values().map(VecDeque::len).sum(),
            pending_media_frames: self.media_frames.len(),
            pending_media_bytes: self.media_frames.values().fold(0_u64, |total, media| {
                total.saturating_add(
                    u64::try_from(media.access_unit.payload.len()).unwrap_or(u64::MAX),
                )
            }),
            decoded_frames: self.decoded.len(),
            active_streams: self.streams.len(),
            decode_in_flight: !self.decode_in_flight.is_empty(),
            decode_jobs_in_flight: self.decode_in_flight.len(),
            oldest_control_age: self
                .queues
                .values()
                .filter_map(|queue| queue.front())
                .map(|event| now.saturating_duration_since(event.received_at))
                .max()
                .unwrap_or_default(),
            oldest_media_age: self
                .media_frames
                .values()
                .map(|media| now.saturating_duration_since(media.received_at))
                .max()
                .unwrap_or_default(),
            active_decode_age: self
                .decode_in_flight
                .values()
                .map(|active| now.saturating_duration_since(active.submitted_at))
                .max()
                .unwrap_or_default(),
        }
    }

    fn report_observations(&mut self, final_report: bool) {
        let now = Instant::now();
        if !self.observations.report_due(now, final_report) {
            return;
        }
        let gauges = self.observation_gauges(now);
        if let Some(report) = self.observations.take_report(now, gauges, final_report) {
            report.emit(self.diagnostics.as_ref());
        }
    }

    fn publish_decoded(&mut self, decoded: P::Buffer) -> Result<ClientBufferLease> {
        // IDs remain monotonic even when publication fails. The relay treats
        // failure as terminal; no renderer allocation precedes ID exhaustion.
        let buffer = ClientBufferId::new(
            self.descriptor.id,
            take_counter(&mut self.next_buffer, "decoded buffer")?,
        );
        let use_id = ClientBufferUseId::new(
            self.descriptor.id,
            take_counter(&mut self.next_use, "decoded buffer use")?,
        );
        self.publisher.publish(decoded, buffer, use_id)
    }
}

impl<P: DecodedFramePublisher> Drop for EncodedDestinationState<P> {
    fn drop(&mut self) {
        // Best effort before ordinary teardown; process abort/SIGKILL may skip it.
        self.report_observations(true);
    }
}

/// Destination relay port that reconstructs decoded client commits.
pub struct EncodedDestinationPort<T, P: DecodedFramePublisher> {
    audio: crate::audio::Destination,
    transport: T,
    state: Option<EncodedDestinationState<P>>,
}

impl<T: EncodedDestinationTransport, P: DecodedFramePublisher> EncodedDestinationPort<T, P> {
    pub fn new(
        transport: T,
        backend: Box<dyn DecodeBackend<Output = P::Buffer>>,
        descriptor: ClientSourceDescriptor,
        publisher: P,
    ) -> Self {
        let mut state = EncodedDestinationState::new(backend, descriptor, publisher);
        state.diagnostics = transport.diagnostics();
        Self {
            audio: Default::default(),
            transport,
            state: Some(state),
        }
    }

    /// Select local admission policy; accepted worker jobs retain FIFO ownership.
    pub fn with_scheduling_policy(mut self, policy: SchedulingPolicy) -> Self {
        if let Some(state) = &mut self.state {
            state.policy = policy;
        }
        self
    }

    fn apply_source_packet(
        &mut self,
        packet: SourceTransportPacket,
        records: &mut Vec<DestinationPortRecord>,
    ) -> HoistPortResult<()> {
        match packet {
            SourceTransportPacket::Media(media) => {
                self.state
                    .as_mut()
                    .ok_or_else(|| protocol_error("encoded destination port is disconnected"))?
                    .enqueue_media(media)
                    .map_err(protocol_error)?;
            }
            SourceTransportPacket::Control(packet) => match packet.message {
                SourceMessage::Audio {
                    surface,
                    packet: audio,
                } => {
                    if !audio.is_valid() {
                        return Err(protocol_error("invalid remote audio packet"));
                    }
                    if let Err(error) = self.audio.receive(packet.session, surface, audio) {
                        tracing::warn!(%error, "remote audio unavailable");
                    }
                }
                SourceMessage::Gamepad(status) => records.push(DestinationPortRecord {
                    session: packet.session,
                    event: DestinationPortEvent::Gamepad(status),
                }),
                SourceMessage::Cursor { update, sequence } => records.push(DestinationPortRecord {
                    session: packet.session,
                    event: DestinationPortEvent::Cursor { update, sequence },
                }),
                SourceMessage::Mapped { surface } => {
                    self.audio.map(packet.session, surface);
                    records.push(DestinationPortRecord {
                        session: packet.session,
                        event: DestinationPortEvent::MappedSurface(surface),
                    });
                }
                SourceMessage::Surface(event) => {
                    if matches!(event.kind, WireClientSurfaceEventKind::Destroyed) {
                        self.audio.remove(event.surface);
                    }
                    let mut decoded = Vec::new();
                    self.state
                        .as_mut()
                        .ok_or_else(|| protocol_error("encoded destination port is disconnected"))?
                        .enqueue(packet.session, event, &mut decoded)
                        .map_err(protocol_error)?;
                    extend_encoded_records(records, decoded);
                }
                SourceMessage::Withdraw { surface } => {
                    self.audio.remove(surface);
                    self.state
                        .as_mut()
                        .ok_or_else(|| protocol_error("encoded destination port is disconnected"))?
                        .cancel_surface(surface)
                        .map_err(protocol_error)?;
                    records.push(DestinationPortRecord {
                        session: packet.session,
                        event: DestinationPortEvent::WithdrawSurface(surface),
                    });
                }
                SourceMessage::Ended => {
                    self.audio = Default::default();
                    records.push(DestinationPortRecord {
                        session: packet.session,
                        event: DestinationPortEvent::Ended,
                    });
                }
                SourceMessage::BufferRetired { .. } => {
                    return Err(protocol_error(
                        "encoded peer sent a native buffer-retirement record",
                    ));
                }
            },
        }
        Ok(())
    }
}

impl<T: EncodedDestinationTransport, P: DecodedFramePublisher> HoistDestinationPort
    for EncodedDestinationPort<T, P>
{
    fn poll(&mut self) -> HoistPortResult<Vec<DestinationPortRecord>> {
        let budget = self
            .state
            .as_ref()
            .ok_or_else(|| protocol_error("encoded destination port is disconnected"))?
            .receive_budget();
        let mut records = Vec::new();
        for packet in self.transport.drain(budget)? {
            self.apply_source_packet(packet, &mut records)?;
        }
        let mut decoded = Vec::new();
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| protocol_error("encoded destination port is disconnected"))?;
        let result = state.drain(&mut decoded);
        state.report_observations(result.is_err());
        state.scheduler.report("destination", Instant::now());
        result.map_err(protocol_error)?;
        extend_encoded_records(&mut records, decoded);
        self.transport.wake_if_readable(state.receive_budget())?;
        Ok(records)
    }

    fn submit(&mut self, command: DestinationPortCommand) -> HoistPortResult<()> {
        match command {
            DestinationPortCommand::FocusCleared => {
                if let Some(state) = &mut self.state {
                    state.activity.clear_focus();
                }
                Ok(())
            }
            DestinationPortCommand::Message(envelope) => {
                if let Some(state) = &mut self.state {
                    state.activity.observe(
                        envelope.session,
                        &envelope.message,
                        Instant::now(),
                        state.policy,
                    );
                }
                self.transport.send(envelope)
            }
            DestinationPortCommand::RouteMapped { .. }
            | DestinationPortCommand::RouteUnmapped { .. } => Ok(()),
        }
    }

    fn disconnect(&mut self) {
        self.audio = Default::default();
        self.transport.disconnect();
        self.state = None;
    }
}

fn extend_encoded_records(
    records: &mut Vec<DestinationPortRecord>,
    decoded: Vec<EncodedDestinationEvent>,
) {
    records.extend(decoded.into_iter().map(|decoded| DestinationPortRecord {
        session: decoded.session,
        event: DestinationPortEvent::Surface(decoded.event),
    }));
}

fn needs_pacing(event: &ClientSurfaceEvent) -> bool {
    matches!(&event.kind, ClientSurfaceEventKind::Commit(commit) if commit.mapped)
        && replaced_buffer_count(event) > 0
}

fn protocol_error(error: impl std::fmt::Display) -> HoistPortError {
    Box::new(EncodedPortError(format!("{error:#}")))
}

#[derive(Debug)]
struct EncodedPortError(String);

impl std::fmt::Display for EncodedPortError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for EncodedPortError {}

fn replaced_buffer_count(event: &ClientSurfaceEvent) -> usize {
    match &event.kind {
        ClientSurfaceEventKind::Commit(commit) => commit
            .buffers
            .iter()
            .filter(|update| matches!(update.change, SurfaceBufferChange::Replaced { .. }))
            .count(),
        _ => 0,
    }
}

fn commit_revision(event: &WireClientSurfaceEvent<EncodedBuffer>) -> Option<ClientCommitRevision> {
    match &event.kind {
        WireClientSurfaceEventKind::Commit(commit) => Some(commit.revision),
        WireClientSurfaceEventKind::Role(_)
        | WireClientSurfaceEventKind::Metadata(_)
        | WireClientSurfaceEventKind::Interaction(_)
        | WireClientSurfaceEventKind::StateRequest(_)
        | WireClientSurfaceEventKind::Destroyed => None,
    }
}

fn encoded_frames(event: &WireClientSurfaceEvent<EncodedBuffer>) -> Vec<MediaFrameId> {
    let WireClientSurfaceEventKind::Commit(commit) = &event.kind else {
        return Vec::new();
    };
    commit
        .buffers
        .iter()
        .filter_map(|update| match &update.change {
            WireSurfaceBufferChange::Replaced { buffer, .. } => Some(buffer.frame),
            WireSurfaceBufferChange::Retained { .. } | WireSurfaceBufferChange::Removed => None,
        })
        .collect()
}

fn encoded_metadata(
    event: &WireClientSurfaceEvent<EncodedBuffer>,
    frame: MediaFrameId,
) -> Option<ClientBufferMetadata> {
    let WireClientSurfaceEventKind::Commit(commit) = &event.kind else {
        return None;
    };
    commit
        .buffers
        .iter()
        .find_map(|update| match &update.change {
            WireSurfaceBufferChange::Replaced { metadata, buffer } if buffer.frame == frame => {
                Some(*metadata)
            }
            _ => None,
        })
}

fn encoded_surface_event(
    event: ClientSurfaceEvent,
    export: impl FnMut(SurfaceLayerId, ClientBufferLease) -> Result<EncodedBuffer>,
) -> Result<WireClientSurfaceEvent<EncodedBuffer>> {
    let mut event = WireClientSurfaceEvent::try_from_client_with_layer(event, export)?;
    if let WireClientSurfaceEventKind::Commit(commit) = &mut event.kind {
        commit.alpha_mode = SurfaceAlphaMode::Discarded;
    }
    Ok(event)
}

fn mark_encoded_buffers_opaque(event: &mut WireClientSurfaceEvent<EncodedBuffer>) {
    let WireClientSurfaceEventKind::Commit(commit) = &mut event.kind else {
        return;
    };
    for update in &mut commit.buffers {
        if let WireSurfaceBufferChange::Replaced { metadata, .. }
        | WireSurfaceBufferChange::Retained { metadata } = &mut update.change
        {
            metadata.opaque = true;
        }
    }
}

fn compatible_decode_lookahead(
    first: &WireClientSurfaceEvent<EncodedBuffer>,
    next: &WireClientSurfaceEvent<EncodedBuffer>,
) -> bool {
    let (WireClientSurfaceEventKind::Commit(first), WireClientSurfaceEventKind::Commit(next)) =
        (&first.kind, &next.kind)
    else {
        return false;
    };
    // Exhaustive bindings force new wire fields to receive a policy decision.
    // enqueue already requires Discarded alpha; revision changes are expected.
    let WireClientSurfaceCommit {
        revision: _,
        alpha_mode: _,
        mapped,
        root,
        window_geometry,
        overlays,
        inputs,
        buffers,
    } = first;
    let WireClientSurfaceCommit {
        revision: _,
        alpha_mode: _,
        mapped: next_mapped,
        root: next_root,
        window_geometry: next_geometry,
        overlays: next_overlays,
        inputs: next_inputs,
        buffers: next_buffers,
    } = next;
    *mapped
        && *next_mapped
        && root == next_root
        && window_geometry == next_geometry
        && overlays == next_overlays
        && inputs == next_inputs
        && buffers.len() == next_buffers.len()
        && buffers.iter().zip(next_buffers).all(|(first, next)| {
            first.layer == next.layer
                && match (&first.change, &next.change) {
                    (
                        WireSurfaceBufferChange::Replaced {
                            metadata: old,
                            buffer: old_frame,
                        },
                        WireSurfaceBufferChange::Replaced {
                            metadata: new,
                            buffer: new_frame,
                        },
                    ) => {
                        old == new
                            && old_frame.frame.stream == new_frame.frame.stream
                            && old_frame.frame.generation == new_frame.frame.generation
                    }
                    (
                        WireSurfaceBufferChange::Replaced { metadata: old, .. }
                        | WireSurfaceBufferChange::Retained { metadata: old },
                        WireSurfaceBufferChange::Retained { metadata: new },
                    ) => old == new,
                    _ => false,
                }
        })
}

fn take_counter(counter: &mut Option<u64>, name: &str) -> Result<u64> {
    let value = counter.context(format!("{name} space is exhausted"))?;
    *counter = value.checked_add(1);
    Ok(value)
}
