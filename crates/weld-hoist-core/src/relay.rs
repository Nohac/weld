//! Shared source and destination relay policy over binding-owned ports.

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    fmt::Display,
    time::{Duration, Instant},
};

use weld_client::{
    ClientAdapter, ClientAdapterCommandEnvelope, ClientAdapterEffect, ClientBufferId,
    ClientEventQueue, ClientInputEvent, ClientInputTarget, ClientPresentationClaim,
    ClientPresentationUpdate, ClientRequest, ClientRouteAliasUpdate, ClientSourceDescriptor,
    ClientSourceId, ClientSurfaceCommit, ClientSurfaceEvent, ClientSurfaceEventKind,
    ClientSurfaceId, ClientSurfaceRequestKind, InputEventKind, InputPosition, KeyboardKeyState,
    LinuxButtonCode, LinuxKeycode, PointerGestureKind, RawScrollPhase, RawScrollSource,
};
use weld_hoist_protocol::{DestinationEnvelope, DestinationMessage, HoistSessionId};

use crate::gamepad::{
    GamepadCaptureState, GamepadController, GamepadProvider, GamepadSource, GamepadStatus,
};
use crate::{HoistEndpointCommand, relocated_surface};
use weld_hoist_protocol::gamepad::GAMEPAD_SESSION;

pub type HoistPortError = Box<dyn Error + Send + Sync>;
pub type HoistPortResult<T> = Result<T, HoistPortError>;

pub enum SourcePortCommand {
    Gamepad(GamepadStatus),
    /// Local observation: a trusted focus request no longer names a mapped target.
    FocusCleared,
    MapSurface {
        session: HoistSessionId,
        surface: ClientSurfaceId,
    },
    Surface {
        session: HoistSessionId,
        event: ClientSurfaceEvent,
    },
    Cursor {
        session: HoistSessionId,
        update: weld_client::ClientCursorUpdate,
        sequence: u64,
    },
    WithdrawSurface {
        session: HoistSessionId,
        surface: ClientSurfaceId,
    },
    RetireUpstreamBuffer(ClientBufferId),
}

/// Source-side binding boundary.
///
/// Implementations own buffer export, codecs, serialization, queues, and
/// binding feedback. The relay owns surface admission and authorization.
pub trait HoistSourcePort {
    /// Optional local service deadline; no transport roundtrip is implied.
    fn next_deadline(&self) -> Option<Instant> {
        None
    }
    /// Apply an authorized presentation preference and return the accepted
    /// upstream callback claim. Encoded ports may lower an explicit rate to
    /// their operating ceiling. Native forwarding uses the claim unchanged.
    fn set_presentation(
        &mut self,
        _surface: ClientSurfaceId,
        claim: ClientPresentationClaim,
    ) -> HoistPortResult<ClientPresentationClaim> {
        Ok(claim)
    }
    /// Whether authorization/bootstrap has completed and mapping may begin.
    fn ready(&self) -> bool {
        true
    }
    fn submit(&mut self, command: SourcePortCommand) -> HoistPortResult<()>;
    fn poll(&mut self) -> HoistPortResult<Vec<DestinationEnvelope>>;
    fn accept_destination(&mut self, envelope: &DestinationEnvelope) -> HoistPortResult<()>;
    /// Admit new work after the complete received control batch was validated.
    fn progress_after_destination(&mut self) -> HoistPortResult<()>;
    fn effects_drained(&mut self);
    fn disconnect(&mut self);
}

pub struct DestinationPortRecord {
    pub session: HoistSessionId,
    pub event: DestinationPortEvent,
}

pub enum DestinationPortEvent {
    Gamepad(GamepadStatus),
    MappedSurface(ClientSurfaceId),
    Surface(ClientSurfaceEvent),
    WithdrawSurface(ClientSurfaceId),
    Ended,
    Cursor {
        update: weld_client::ClientCursorUpdate,
        sequence: u64,
    },
}

pub enum DestinationPortCommand {
    /// Local observation only; do not manufacture a wire request for an absent target.
    FocusCleared,
    Message(DestinationEnvelope),
    RouteMapped {
        source: ClientSurfaceId,
        destination: ClientSurfaceId,
    },
    RouteUnmapped {
        destination: ClientSurfaceId,
    },
}

/// Destination-side binding boundary.
///
/// Implementations own buffer import, decoding, serialization, queues, and
/// optional same-runtime back-routing. The relay owns destination identity and
/// session authorization.
pub trait HoistDestinationPort {
    fn poll(&mut self) -> HoistPortResult<Vec<DestinationPortRecord>>;
    fn submit(&mut self, command: DestinationPortCommand) -> HoistPortResult<()>;
    fn drain_route_alias_updates(&mut self, _updates: &mut Vec<ClientRouteAliasUpdate>) {}
    fn disconnect(&mut self);
}

#[derive(Default)]
struct CachedSurface {
    role: Option<weld_client::ClientSurfaceRole>,
    metadata: Option<weld_client::ClientSurfaceMetadata>,
    sent_metadata: Option<weld_client::ClientSurfaceMetadata>,
    commit: Option<ClientSurfaceCommit>,
    cursor: Option<weld_client::ClientCursor>,
    sent_cursor: Option<weld_client::ClientCursor>,
}

struct CursorInFlight {
    session: HoistSessionId,
    surface: ClientSurfaceId,
    sequence: u64,
    sent_at: Instant,
    warned: bool,
}

/// Constructor-time consent policy; automatic admission cannot be toggled by commands.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SourceAdmission {
    #[default]
    Manual,
    /// Explicit consent to forward every mapped toplevel, including future ones.
    AllToplevels,
}

/// One source-side relay shared by loopback and external bindings.
pub struct SourceRelayAdapter {
    access: Option<weld_access::AccessSession>,
    gamepad: GamepadSource,
    upstream_source: ClientSourceId,
    cache: HashMap<ClientSurfaceId, CachedSurface>,
    mappings: HashMap<ClientSurfaceId, HoistSessionId>,
    effects: Vec<ClientAdapterEffect>,
    failed: bool,
    remote_input: RemoteInputState,
    port: Box<dyn HoistSourcePort>,
    pending_cursors: VecDeque<ClientSurfaceId>,
    pending_maps: HashMap<ClientSurfaceId, HoistSessionId>,
    cursor_in_flight: Option<CursorInFlight>,
    next_cursor_sequence: Option<u64>,
    admission: SourceAdmission,
    next_session: Option<u64>,
    admission_started: bool,
    input_started: bool,
    presentations: HashMap<ClientSurfaceId, ClientPresentationClaim>,
    presentation_updates: Vec<ClientPresentationUpdate>,
}

impl SourceRelayAdapter {
    /// Keyboard target selected by validated destination focus requests.
    pub fn remote_keyboard_target(&self) -> Option<ClientSurfaceId> {
        self.remote_input.keyboard_focus
    }

    /// Release held input for a set of surfaces while retaining their presentation claims.
    pub fn release_input(&mut self, owns: impl Fn(ClientSurfaceId) -> bool) {
        self.effects.extend(
            self.remote_input
                .release_effects(self.upstream_source, owns),
        );
    }
    /// Starts an independent peer from the latest observed local surface inventory.
    /// Buffer snapshots retain their ordinary shared leases until that peer releases them.
    pub fn fork(&self, port: impl HoistSourcePort + 'static) -> Self {
        let mut peer = Self::new(self.upstream_source, port);
        peer.cache = self
            .cache
            .iter()
            .map(|(surface, cached)| {
                (
                    *surface,
                    CachedSurface {
                        role: cached.role,
                        metadata: cached.metadata.clone(),
                        commit: cached.commit.clone(),
                        cursor: cached.cursor.clone(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        peer
    }
    pub fn new(upstream_source: ClientSourceId, port: impl HoistSourcePort + 'static) -> Self {
        Self::with_admission(upstream_source, port, SourceAdmission::Manual)
    }

    pub fn with_admission(
        upstream_source: ClientSourceId,
        port: impl HoistSourcePort + 'static,
        admission: SourceAdmission,
    ) -> Self {
        Self {
            access: None,
            gamepad: GamepadSource::default(),
            upstream_source,
            cache: HashMap::new(),
            mappings: HashMap::new(),
            effects: Vec::new(),
            failed: false,
            remote_input: RemoteInputState::default(),
            port: Box::new(port),
            pending_cursors: VecDeque::new(),
            pending_maps: HashMap::new(),
            cursor_in_flight: None,
            next_cursor_sequence: Some(1),
            admission,
            next_session: Some(1),
            admission_started: false,
            input_started: false,
            presentations: HashMap::new(),
            presentation_updates: Vec::new(),
        }
    }

    pub fn with_gamepad(mut self, provider: Option<Box<dyn GamepadProvider>>) -> Self {
        self.gamepad = GamepadSource::new(provider);
        self
    }

    /// Binds a newly constructed relay to its authenticated access session.
    pub fn with_access(mut self, access: weld_access::AccessSession) -> Self {
        self.install_access(access);
        self
    }

    fn install_access(&mut self, access: weld_access::AccessSession) {
        if self.access.is_some() || self.input_started || !self.mappings.is_empty() {
            self.fail("access must be installed before source admission");
            return;
        }
        self.access = Some(access);
    }

    fn check_access(&mut self) -> bool {
        if self.failed {
            return false;
        }
        if self
            .access
            .as_ref()
            .is_some_and(|access| !access.is_authorized())
        {
            // Queued ordinary operations lose authority; only retirement releases
            // generated by fail may cross into the native input host afterward.
            self.effects.clear();
            self.presentation_updates.clear();
            self.fail("access session revoked");
            return false;
        }
        true
    }

    fn gamepad_status(&mut self, status: Option<GamepadStatus>) {
        if let Some(status) = status
            && let Err(error) = self.port.submit(SourcePortCommand::Gamepad(status))
        {
            self.fail(error);
        }
    }

    fn map(&mut self, session: HoistSessionId, source: ClientSurfaceId) {
        if !self.check_access()
            || !self.port.ready()
            || source.source() != self.upstream_source
            || self.mappings.contains_key(&source)
        {
            return;
        }
        match self.cache.get(&source).and_then(|cached| cached.role) {
            None => {
                // Preserve the first session reservation, just like duplicate
                // maps of a surface whose role is already known.
                self.pending_maps.entry(source).or_insert(session);
                return;
            }
            Some(weld_client::ClientSurfaceRole::Toplevel(_)) => {}
            Some(weld_client::ClientSurfaceRole::Popup(popup))
                if self.mappings.contains_key(&popup.owner) => {}
            _ => return,
        }
        self.mappings.insert(source, session);
        let claim = self
            .cache
            .get(&source)
            .and_then(|cached| match cached.role {
                Some(weld_client::ClientSurfaceRole::Popup(popup)) => {
                    self.presentations.get(&popup.owner).copied()
                }
                _ => None,
            })
            .unwrap_or(ClientPresentationClaim::Active { rate: None });
        self.set_presentation(source, claim);
        tracing::info!(?source, ?session, "admitted hoist surface");
        if let Err(error) = self.port.submit(SourcePortCommand::MapSurface {
            session,
            surface: source,
        }) {
            self.fail(error);
            return;
        }
        if let Some((role, metadata, commit)) = self
            .cache
            .get(&source)
            .map(|cached| (cached.role, cached.metadata.clone(), cached.commit.clone()))
        {
            if let Some(role) = role {
                self.send_surface(
                    session,
                    ClientSurfaceEvent {
                        surface: source,
                        kind: ClientSurfaceEventKind::Role(role),
                    },
                );
            }
            if let Some(metadata) = metadata {
                if let Some(cached) = self.cache.get_mut(&source) {
                    cached.sent_metadata = Some(metadata.clone());
                }
                self.send_surface(
                    session,
                    ClientSurfaceEvent {
                        surface: source,
                        kind: ClientSurfaceEventKind::Metadata(metadata),
                    },
                );
            }
            if let Some(commit) = commit {
                self.send_surface(
                    session,
                    ClientSurfaceEvent {
                        surface: source,
                        kind: ClientSurfaceEventKind::Commit(commit),
                    },
                );
            }
        }
        self.queue_cursor(source);
        let popups = self
            .cache
            .iter()
            .filter(|(_, cached)| {
                self.admission == SourceAdmission::Manual
                    || cached.commit.as_ref().is_some_and(|commit| commit.mapped)
            })
            .filter_map(|(surface, cached)| match cached.role {
                Some(weld_client::ClientSurfaceRole::Popup(popup)) if popup.owner == source => {
                    Some(*surface)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for popup in popups {
            self.map(session, popup);
        }
    }

    fn admit(&mut self, source: ClientSurfaceId) {
        if self.admission != SourceAdmission::AllToplevels
            || self.failed
            || !self.port.ready()
            || self.mappings.contains_key(&source)
        {
            return;
        }
        let Some(cached) = self.cache.get(&source) else {
            return;
        };
        if !cached.commit.as_ref().is_some_and(|commit| commit.mapped) {
            return;
        }
        let session = match cached.role {
            Some(weld_client::ClientSurfaceRole::Toplevel(_)) => {
                let Some(next) = self.next_session else {
                    self.fail("hoist session identifiers exhausted");
                    return;
                };
                self.next_session = next.checked_add(1);
                HoistSessionId::new(next)
            }
            Some(weld_client::ClientSurfaceRole::Popup(popup)) => {
                let Some(session) = self.mappings.get(&popup.owner) else {
                    return;
                };
                *session
            }
            Some(weld_client::ClientSurfaceRole::Layer(_)) | None => return,
        };
        self.map(session, source);
    }

    fn unmap(&mut self, source: ClientSurfaceId) {
        self.pending_maps.remove(&source);
        let Some(session) = self.mappings.remove(&source) else {
            return;
        };
        self.release_presentation(source);
        self.pending_cursors.retain(|surface| *surface != source);
        if let Some(cached) = self.cache.get_mut(&source) {
            cached.sent_cursor = None;
            cached.sent_metadata = None;
        }
        self.effects.extend(
            self.remote_input
                .release_effects(self.upstream_source, |surface| surface == source),
        );
        self.effects
            .push(ClientAdapterEffect::Request(ClientRequest::Surface(
                weld_client::ClientSurfaceRequest {
                    surface: source,
                    kind: ClientSurfaceRequestKind::SetPreferredScale { scale_120: None },
                },
            )));
        if let Err(error) = self.port.submit(SourcePortCommand::WithdrawSurface {
            session,
            surface: source,
        }) {
            self.fail(error);
            return;
        }
        let popups = self
            .mappings
            .keys()
            .filter(|surface| {
                matches!(
                    self.cache.get(surface).and_then(|cached| cached.role),
                    Some(weld_client::ClientSurfaceRole::Popup(popup)) if popup.owner == source
                )
            })
            .copied()
            .collect::<Vec<_>>();
        for popup in popups {
            self.unmap(popup);
        }
    }

    fn desktop_surface(&self, source: ClientSurfaceId) -> bool {
        match self.cache.get(&source).and_then(|cached| cached.role) {
            Some(weld_client::ClientSurfaceRole::Layer(_)) => true,
            Some(weld_client::ClientSurfaceRole::Popup(popup)) => matches!(
                self.cache.get(&popup.owner).and_then(|cached| cached.role),
                Some(weld_client::ClientSurfaceRole::Layer(_))
            ),
            _ => false,
        }
    }

    fn observe(&mut self, event: &ClientSurfaceEvent) {
        if !self.check_access() || event.surface.source() != self.upstream_source {
            return;
        }
        let source = event.surface;
        match &event.kind {
            ClientSurfaceEventKind::Metadata(metadata) => {
                let cached = self.cache.entry(source).or_default();
                cached.metadata = Some(metadata.clone());
                if let Some(session) = self.mappings.get(&source).copied()
                    && cached.sent_metadata.as_ref() != Some(metadata)
                {
                    cached.sent_metadata = Some(metadata.clone());
                    self.send_surface(session, event.clone());
                }
            }
            ClientSurfaceEventKind::Role(role) => {
                self.cache.entry(source).or_default().role = Some(*role);
                if self.desktop_surface(source) {
                    self.unmap(source);
                    for (id, cached) in &mut self.cache {
                        if *id == source
                            || matches!(cached.role, Some(weld_client::ClientSurfaceRole::Popup(popup)) if popup.owner == source)
                        {
                            cached.commit = None;
                        }
                    }
                    return;
                }
                if let Some(session) = self.pending_maps.remove(&source) {
                    self.map(session, source);
                    return;
                }
                // Already admitted popups still publish position and stack changes.
                // Only the initial map replays the cached role itself.
                if let Some(session) = self.mappings.get(&source).copied() {
                    self.send_surface(session, event.clone());
                } else if self.admission == SourceAdmission::Manual
                    && let weld_client::ClientSurfaceRole::Popup(popup) = role
                    && let Some(session) = self.mappings.get(&popup.owner).copied()
                {
                    self.map(session, source);
                } else {
                    self.admit(source);
                }
            }
            ClientSurfaceEventKind::Commit(commit) => {
                if self.desktop_surface(source) {
                    return;
                }
                let cached = self.cache.entry(source).or_default();
                if !commit.mapped {
                    cached.cursor = None;
                    cached.sent_cursor = None;
                    self.pending_cursors.retain(|surface| *surface != source);
                }
                let mut retained = commit.clone();
                if let Some(previous) = &mut cached.commit {
                    retained.carry_unobserved_content_from(previous);
                }
                cached.commit = Some(retained);
                if let Some(session) = self.mappings.get(&source).copied() {
                    self.send_surface(
                        session,
                        ClientSurfaceEvent {
                            surface: source,
                            kind: ClientSurfaceEventKind::Commit(commit.clone()),
                        },
                    );
                } else {
                    // map() replays the just-cached commit: do not send it twice.
                    self.admit(source);
                }
            }
            ClientSurfaceEventKind::Interaction(_) | ClientSurfaceEventKind::StateRequest(_) => {
                if let Some(session) = self.mappings.get(&source).copied() {
                    self.send_surface(session, event.clone());
                }
            }
            ClientSurfaceEventKind::Destroyed => {
                self.pending_maps.remove(&source);
                let children = self
                    .cache
                    .iter()
                    .filter_map(|(surface, cached)| match cached.role {
                        Some(weld_client::ClientSurfaceRole::Popup(popup))
                            if popup.owner == source =>
                        {
                            Some(*surface)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                for child in children {
                    self.unmap(child);
                }
                self.release_presentation(source);
                self.effects.extend(
                    self.remote_input
                        .release_effects(self.upstream_source, |surface| surface == source),
                );
                if let Some(session) = self.mappings.remove(&source) {
                    self.send_surface(session, event.clone());
                }
                self.cache.remove(&source);
                self.pending_cursors.retain(|surface| *surface != source);
            }
        }
    }

    fn send_surface(&mut self, session: HoistSessionId, event: ClientSurfaceEvent) {
        if !self.check_access() {
            return;
        }
        if let Err(error) = self
            .port
            .submit(SourcePortCommand::Surface { session, event })
        {
            self.fail(error);
        }
    }

    fn poll(&mut self) {
        if !self.check_access() {
            return;
        }
        let expired = self.gamepad.expire(Instant::now());
        self.gamepad_status(expired);
        if self.failed {
            return;
        }
        if let Some(active) = &mut self.cursor_in_flight
            && !active.warned
            && active.sent_at.elapsed() >= Duration::from_secs(2)
        {
            active.warned = true;
            tracing::warn!(surface = ?active.surface, session = ?active.session,
                sequence = active.sequence, "cursor feedback is waiting for peer acknowledgement");
        }
        let envelopes = match self.port.poll() {
            Ok(envelopes) => envelopes,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        if self.port.ready() {
            if !self.input_started {
                self.input_started = true;
                self.effects.push(ClientAdapterEffect::InputConnected {
                    source: self.upstream_source,
                });
            }
            let status = self.gamepad.advertise();
            self.gamepad_status(status);
            if self.failed {
                return;
            }
        }
        if self.admission == SourceAdmission::AllToplevels
            && !self.admission_started
            && self.port.ready()
        {
            self.admission_started = true;
            let surfaces = self.cache.keys().copied().collect::<Vec<_>>();
            for surface in surfaces {
                self.admit(surface);
            }
        }
        for envelope in envelopes {
            if !self.accept_destination(envelope) {
                break;
            }
        }
        if self.check_access()
            && let Err(error) = self.port.progress_after_destination()
        {
            self.fail(error);
        }
    }

    fn accept_destination(&mut self, envelope: DestinationEnvelope) -> bool {
        if !self.check_access() {
            return false;
        }
        if let DestinationMessage::Gamepad(request) = envelope.message {
            if envelope.session != GAMEPAD_SESSION || !self.port.ready() {
                self.fail("gamepad control outside an authorized connection");
                return false;
            }
            let now = Instant::now();
            let expired = self.gamepad.expire(now);
            self.gamepad_status(expired);
            if self.failed {
                return false;
            }
            let status = self.gamepad.accept(request, now);
            self.gamepad_status(status);
            return !self.failed;
        }
        if let DestinationMessage::CursorReceived { surface, sequence } = envelope.message {
            let Some(active) = &self.cursor_in_flight else {
                if self
                    .next_cursor_sequence
                    .is_some_and(|next| sequence >= next)
                {
                    self.fail("cursor acknowledgement precedes transmission");
                    return false;
                }
                return true;
            };
            if sequence < active.sequence {
                return true;
            }
            if (envelope.session, surface, sequence)
                != (active.session, active.surface, active.sequence)
            {
                self.fail("cursor acknowledgement does not match the outstanding update");
                return false;
            }
            self.cursor_in_flight = None;
            self.send_next_cursor();
            return !self.failed;
        }
        let target =
            if let DestinationMessage::Request(ClientRequest::Focus(focus)) = &envelope.message {
                if focus.source != self.upstream_source {
                    // A wrong namespace is a protocol violation, not a stale route.
                    self.fail("destination focus targeted another source");
                    return false;
                }
                let target = focus.surface.or(self.remote_input.keyboard_focus);
                if target.is_none() {
                    return true;
                }
                target
            } else {
                destination_message_surface(&envelope.message)
            };
        if let Some(surface) = target {
            match self.mappings.get(&surface).copied() {
                Some(session) if session == envelope.session => {}
                Some(_) => {
                    self.fail("destination message crossed hoist sessions");
                    return false;
                }
                None => {
                    // A live session on this peer may clear attention even if
                    // its newly requested target is not mapped yet. Unknown
                    // sessions cannot change another session's attention.
                    if matches!(
                        &envelope.message,
                        DestinationMessage::Request(ClientRequest::Focus(_))
                    ) && self
                        .mappings
                        .values()
                        .any(|session| *session == envelope.session)
                        && let Err(error) = self.port.submit(SourcePortCommand::FocusCleared)
                    {
                        self.fail(error);
                        return false;
                    }
                    tracing::debug!(?surface, session = ?envelope.session,
                        message_kind = envelope.message.kind(),
                        "ignored destination message for an unmapped surface");
                    return true;
                }
            }
        }
        if let DestinationMessage::Input(input) = &envelope.message
            && !self.remote_input.accepts_input(&input.target, &input.event)
        {
            return true;
        }
        if let Err(error) = self.port.accept_destination(&envelope) {
            self.fail(error);
            return false;
        }
        match envelope.message {
            DestinationMessage::Request(request) => {
                match &request {
                    ClientRequest::Surface(surface) => match surface.kind {
                        // The authorized port consumes encoded quality preferences.
                        // Native/loopback ports may ignore them; never forward to Wayland.
                        ClientSurfaceRequestKind::SetBitratePreference { .. } => return true,
                        ClientSurfaceRequestKind::SetPresentation { rate } => {
                            self.set_presentation(
                                surface.surface,
                                rate.map_or(ClientPresentationClaim::Paused, |rate| {
                                    ClientPresentationClaim::Active { rate: Some(rate) }
                                }),
                            );
                            return true;
                        }
                        ClientSurfaceRequestKind::Close
                        | ClientSurfaceRequestKind::Configure { .. }
                        | ClientSurfaceRequestKind::SetOutputs { .. }
                        | ClientSurfaceRequestKind::SetPreferredScale { .. } => {}
                    },
                    ClientRequest::Focus(_) | ClientRequest::ClearFocus => {}
                }
                self.remote_input.observe_request(&request);
                self.effects.push(ClientAdapterEffect::Request(request));
            }
            DestinationMessage::Input(input) => {
                let input = input.into_client_event();
                if self.remote_input.observe_input(&input) {
                    self.effects.push(ClientAdapterEffect::Input(input));
                }
            }
            DestinationMessage::BufferReleased { .. } | DestinationMessage::Reclaim => {}
            DestinationMessage::CursorReceived { .. } => {}
            DestinationMessage::Gamepad(_) => {}
        }
        true
    }

    fn fail(&mut self, reason: impl Display) {
        if self.failed {
            return;
        }
        self.failed = true;
        if let Some(access) = &self.access {
            access.end();
        }
        self.gamepad.stop(GamepadCaptureState::Stopped);
        for (surface, _) in self.presentations.drain() {
            self.presentation_updates.push(ClientPresentationUpdate {
                surface,
                claim: ClientPresentationClaim::Release,
            });
        }
        self.cursor_in_flight = None;
        self.pending_cursors.clear();
        self.pending_maps.clear();
        tracing::warn!(source = ?self.upstream_source, error = %reason, "hoist source relay failed");
        self.port.disconnect();
        self.effects.extend(
            self.remote_input
                .release_effects(self.upstream_source, |_| true),
        );
        self.effects.push(ClientAdapterEffect::InputDisconnected {
            source: self.upstream_source,
        });
        self.effects
            .extend(self.mappings.keys().copied().map(|surface| {
                ClientAdapterEffect::Request(ClientRequest::Surface(
                    weld_client::ClientSurfaceRequest {
                        surface,
                        kind: ClientSurfaceRequestKind::SetPreferredScale { scale_120: None },
                    },
                ))
            }));
        self.cache.clear();
    }
}

impl SourceRelayAdapter {
    fn set_presentation(&mut self, source: ClientSurfaceId, claim: ClientPresentationClaim) {
        if !self.check_access() || !self.mappings.contains_key(&source) {
            return;
        }
        let previous = self.presentations.insert(source, claim);
        if previous == Some(claim) {
            return;
        }
        let accepted = match self.port.set_presentation(source, claim) {
            Ok(accepted) => accepted,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        self.presentation_updates.push(ClientPresentationUpdate {
            surface: source,
            claim: accepted,
        });
        if matches!(previous, Some(ClientPresentationClaim::Paused))
            && matches!(claim, ClientPresentationClaim::Active { .. })
            && let Some(session) = self.mappings.get(&source).copied()
            && let Some(commit) = self
                .cache
                .get(&source)
                .and_then(|cached| cached.commit.as_ref())
                .filter(|commit| commit.mapped)
                .cloned()
        {
            self.send_surface(
                session,
                ClientSurfaceEvent {
                    surface: source,
                    kind: ClientSurfaceEventKind::Commit(commit),
                },
            );
        }
        let children = self
            .cache
            .iter()
            .filter_map(|(surface, cached)| match cached.role {
                Some(weld_client::ClientSurfaceRole::Popup(popup)) if popup.owner == source => {
                    Some(*surface)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for child in children {
            self.set_presentation(child, claim);
        }
    }

    fn release_presentation(&mut self, surface: ClientSurfaceId) {
        if self.presentations.remove(&surface).is_some() {
            self.presentation_updates.push(ClientPresentationUpdate {
                surface,
                claim: ClientPresentationClaim::Release,
            });
        }
    }

    fn queue_cursor(&mut self, surface: ClientSurfaceId) {
        if !self.mappings.contains_key(&surface) || self.failed {
            return;
        }
        if !self.pending_cursors.contains(&surface) {
            self.pending_cursors.push_back(surface);
        }
        self.send_next_cursor();
    }

    fn send_next_cursor(&mut self) {
        if !self.check_access() {
            return;
        }
        if self.failed || self.cursor_in_flight.is_some() {
            return;
        }
        while let Some(surface) = self.pending_cursors.pop_front() {
            let Some(session) = self.mappings.get(&surface).copied() else {
                continue;
            };
            let Some(cached) = self.cache.get_mut(&surface) else {
                continue;
            };
            let Some(cursor) = &cached.cursor else {
                continue;
            };
            if cached.sent_cursor.as_ref() == Some(cursor) {
                continue;
            }
            let Some(sequence) = self.next_cursor_sequence else {
                self.fail("cursor sequence space is exhausted");
                return;
            };
            self.next_cursor_sequence = sequence.checked_add(1);
            cached.sent_cursor = Some(cursor.clone());
            let update = weld_client::ClientCursorUpdate {
                surface,
                cursor: cursor.clone(),
            };
            self.cursor_in_flight = Some(CursorInFlight {
                session,
                surface,
                sequence,
                sent_at: Instant::now(),
                warned: false,
            });
            if let Err(error) = self.port.submit(SourcePortCommand::Cursor {
                session,
                update,
                sequence,
            }) {
                self.fail(error);
            }
            return;
        }
    }
}

impl ClientAdapter for SourceRelayAdapter {
    fn input_source(&self) -> Option<ClientSourceId> {
        Some(self.upstream_source)
    }
    fn next_deadline(&self) -> Option<Instant> {
        if self.failed {
            None
        } else {
            self.port
                .next_deadline()
                .into_iter()
                .chain(self.gamepad.deadline())
                .min()
        }
    }
    fn presentation_source(&self) -> Option<ClientSourceId> {
        Some(self.upstream_source)
    }

    fn drain_presentation_claims(&mut self, updates: &mut Vec<ClientPresentationUpdate>) {
        self.check_access();
        updates.append(&mut self.presentation_updates);
    }
    fn observe_cursor_update(&mut self, update: &weld_client::ClientCursorUpdate) {
        if !self.check_access() || update.surface.source() != self.upstream_source {
            return;
        }
        let cached = self.cache.entry(update.surface).or_default();
        if cached.cursor.as_ref() == Some(&update.cursor) {
            return;
        }
        cached.cursor = Some(update.cursor.clone());
        self.queue_cursor(update.surface);
    }
    fn drain_events(&mut self, _events: &mut ClientEventQueue) {
        self.poll();
    }

    fn apply_request(&mut self, _request: ClientRequest) {}
    fn apply_input(&mut self, _event: ClientInputEvent) {}

    fn apply_command(&mut self, command: ClientAdapterCommandEnvelope) {
        let command = match command.downcast::<crate::access::SourceAccess>() {
            Ok(access) => {
                self.install_access(access.0);
                return;
            }
            Err(command) => command,
        };
        if self.admission != SourceAdmission::Manual {
            return;
        }
        let Ok(command) = command.downcast::<HoistEndpointCommand>() else {
            return;
        };
        match *command {
            HoistEndpointCommand::Map { session, source } => self.map(session, source),
            HoistEndpointCommand::Unmap { source } => self.unmap(source),
        }
    }

    fn host_focus_lost(&mut self, _time: u32) {}

    fn observe_event(&mut self, event: &ClientSurfaceEvent) {
        self.observe(event);
    }

    fn drain_effects(&mut self, effects: &mut Vec<ClientAdapterEffect>) {
        self.check_access();
        effects.append(&mut self.effects);
        self.port.effects_drained();
    }

    fn observe_retired_buffer(&mut self, buffer: ClientBufferId) {
        if self.check_access()
            && buffer.source() == self.upstream_source
            && let Err(error) = self
                .port
                .submit(SourcePortCommand::RetireUpstreamBuffer(buffer))
        {
            self.fail(error);
        }
    }
}

/// One destination-side relay shared by loopback and external bindings.
pub struct DestinationRelayAdapter {
    gamepad: Option<GamepadController>,
    upstream_source: ClientSourceId,
    descriptor: ClientSourceDescriptor,
    sessions: HashMap<ClientSurfaceId, HoistSessionId>,
    roles: HashMap<ClientSurfaceId, weld_client::ClientSurfaceRole>,
    events: ClientEventQueue,
    input: RemoteInputState,
    failed: bool,
    port: Box<dyn HoistDestinationPort>,
    cursor_updates: HashMap<ClientSurfaceId, weld_client::ClientCursor>,
}

impl DestinationRelayAdapter {
    pub fn new(
        upstream_source: ClientSourceId,
        descriptor: ClientSourceDescriptor,
        port: impl HoistDestinationPort + 'static,
    ) -> Self {
        Self {
            gamepad: None,
            upstream_source,
            descriptor,
            sessions: HashMap::new(),
            roles: HashMap::new(),
            events: ClientEventQueue::default(),
            input: RemoteInputState::default(),
            failed: false,
            port: Box::new(port),
            cursor_updates: HashMap::new(),
        }
    }

    pub fn with_gamepad(mut self, gamepad: Option<GamepadController>) -> Self {
        self.gamepad = gamepad;
        self
    }

    fn poll(&mut self) {
        if self.failed {
            return;
        }
        let records = match self.port.poll() {
            Ok(records) => records,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        for record in records {
            if !self.apply_record(record) {
                break;
            }
        }
        while !self.failed {
            let Some(request) = self.gamepad.as_ref().and_then(GamepadController::pop) else {
                break;
            };
            self.send_destination(GAMEPAD_SESSION, DestinationMessage::Gamepad(request));
        }
    }

    fn apply_record(&mut self, record: DestinationPortRecord) -> bool {
        match record.event {
            DestinationPortEvent::Gamepad(status) => {
                if record.session != GAMEPAD_SESSION {
                    self.fail("gamepad status crossed into a surface session");
                    return false;
                }
                if let Some(gamepad) = &self.gamepad {
                    gamepad.observe(status);
                }
            }
            DestinationPortEvent::Cursor { update, sequence } => {
                if update.surface.source() != self.upstream_source {
                    self.fail("cursor feedback targeted another source");
                    return false;
                }
                if let Some(session) = self.sessions.get(&update.surface) {
                    if *session != record.session {
                        self.fail("cursor feedback crossed hoist sessions");
                        return false;
                    }
                    self.cursor_updates.insert(
                        relocated_surface(self.descriptor.id, update.surface),
                        update.cursor,
                    );
                }
                // Even withdrawn feedback must release the source's global slot.
                self.send_destination(
                    record.session,
                    DestinationMessage::CursorReceived {
                        surface: update.surface,
                        sequence,
                    },
                );
            }
            DestinationPortEvent::MappedSurface(source) => {
                if !self.map_surface(record.session, source) {
                    return false;
                }
            }
            DestinationPortEvent::Surface(event) => {
                let source = event.surface;
                if source.source() != self.upstream_source {
                    self.fail("source event targeted another source");
                    return false;
                }
                if self.sessions.get(&source).copied() != Some(record.session) {
                    self.fail(
                        "source event targeted an unmapped surface or crossed hoist sessions",
                    );
                    return false;
                }
                if matches!(event.kind, ClientSurfaceEventKind::Destroyed) {
                    self.destroy_surface(source, true);
                    return true;
                }
                // Unlike the source's conservative reset on unmap, the
                // receiver retains cursor preference: newer cursor control can
                // overtake this video-delayed commit. Runtime mapping gates
                // visibility; destruction/withdrawal still discard feedback.
                match event.kind {
                    ClientSurfaceEventKind::Role(role) => {
                        if matches!(role, weld_client::ClientSurfaceRole::Layer(_)) {
                            self.fail("desktop layer surfaces cannot be hoisted");
                            return false;
                        }
                        self.roles.insert(source, role);
                        if let Some(role) = self.relocated_role(role) {
                            self.events.push(ClientSurfaceEvent {
                                surface: relocated_surface(self.descriptor.id, source),
                                kind: ClientSurfaceEventKind::Role(role),
                            });
                        }
                    }
                    kind => self.events.push(ClientSurfaceEvent {
                        surface: relocated_surface(self.descriptor.id, source),
                        kind,
                    }),
                }
            }
            DestinationPortEvent::WithdrawSurface(surface) => self.destroy_surface(surface, true),
            DestinationPortEvent::Ended => self.end_session(record.session),
        }
        true
    }

    fn map_surface(&mut self, session: HoistSessionId, source: ClientSurfaceId) -> bool {
        if source.source() != self.upstream_source {
            self.fail("surface mapping targeted another source");
            return false;
        }
        match self.sessions.get(&source).copied() {
            Some(current) if current == session => return true,
            Some(_) => {
                self.fail("surface mapping crossed hoist sessions");
                return false;
            }
            None => {}
        }
        self.sessions.insert(source, session);
        let destination = relocated_surface(self.descriptor.id, source);
        if let Err(error) = self.port.submit(DestinationPortCommand::RouteMapped {
            source,
            destination,
        }) {
            self.fail(error);
            return false;
        }
        self.refresh_children_of(source);
        true
    }

    fn relocated_role(
        &self,
        role: weld_client::ClientSurfaceRole,
    ) -> Option<weld_client::ClientSurfaceRole> {
        match role {
            weld_client::ClientSurfaceRole::Layer(_) => None,
            weld_client::ClientSurfaceRole::Toplevel(toplevel) => Some(
                weld_client::ClientSurfaceRole::Toplevel(weld_client::ToplevelState {
                    parent: toplevel.parent.and_then(|parent| {
                        self.sessions
                            .contains_key(&parent)
                            .then(|| relocated_surface(self.descriptor.id, parent))
                    }),
                    decoration: toplevel.decoration,
                    hints: toplevel.hints,
                }),
            ),
            weld_client::ClientSurfaceRole::Popup(popup) => {
                let owner = self
                    .sessions
                    .contains_key(&popup.owner)
                    .then(|| relocated_surface(self.descriptor.id, popup.owner))?;
                Some(weld_client::ClientSurfaceRole::Popup(
                    weld_client::PopupState { owner, ..popup },
                ))
            }
        }
    }

    fn refresh_children_of(&mut self, parent: ClientSurfaceId) {
        let children = self
            .roles
            .iter()
            .filter_map(|(surface, role)| match role {
                weld_client::ClientSurfaceRole::Toplevel(weld_client::ToplevelState {
                    parent: Some(candidate),
                    ..
                }) if *candidate == parent && self.sessions.contains_key(surface) => {
                    Some((*surface, *role))
                }
                weld_client::ClientSurfaceRole::Popup(popup)
                    if popup.owner == parent && self.sessions.contains_key(surface) =>
                {
                    Some((*surface, *role))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for (source, role) in children {
            if let Some(role) = self.relocated_role(role) {
                self.events.push(ClientSurfaceEvent {
                    surface: relocated_surface(self.descriptor.id, source),
                    kind: ClientSurfaceEventKind::Role(role),
                });
            }
        }
    }

    fn forward_input(
        &mut self,
        session: HoistSessionId,
        source: ClientSurfaceId,
        mut event: ClientInputEvent,
    ) {
        event.target = match event.target {
            ClientInputTarget::Touch { layer, .. } => ClientInputTarget::Touch {
                surface: source,
                layer,
            },
            ClientInputTarget::Pointer { layer, .. } => ClientInputTarget::Pointer {
                surface: source,
                layer,
            },
            ClientInputTarget::Keyboard { .. } => ClientInputTarget::Keyboard { surface: source },
        };
        self.send_destination(session, DestinationMessage::input(event));
    }

    fn destroy_surface(&mut self, source: ClientSurfaceId, notify_port: bool) {
        self.cursor_updates
            .remove(&relocated_surface(self.descriptor.id, source));
        if self.sessions.remove(&source).is_none() {
            return;
        }
        self.roles.remove(&source);
        let destination = relocated_surface(self.descriptor.id, source);
        // The source settles withdrawn input before removing its mapping;
        // transport failure instead makes its disconnect path settle all input.
        // Forget locally without emitting late packets for the retired route.
        drop(
            self.input
                .release_effects(self.descriptor.id, |surface| surface == destination),
        );
        if notify_port
            && let Err(error) = self
                .port
                .submit(DestinationPortCommand::RouteUnmapped { destination })
        {
            self.fail(error);
        }
        self.events.push(ClientSurfaceEvent {
            surface: destination,
            kind: ClientSurfaceEventKind::Destroyed,
        });
    }

    fn end_session(&mut self, session: HoistSessionId) {
        let surfaces = self
            .sessions
            .iter()
            .filter_map(|(surface, candidate)| (*candidate == session).then_some(*surface))
            .collect::<Vec<_>>();
        for surface in surfaces {
            self.destroy_surface(surface, true);
        }
    }

    fn fail(&mut self, reason: impl Display) {
        if self.failed {
            return;
        }
        self.failed = true;
        tracing::warn!(source = ?self.upstream_source, destination = ?self.descriptor.id,
            error = %reason, "hoist destination relay failed");
        if let Some(gamepad) = &self.gamepad {
            gamepad.disconnect();
        }
        self.port.disconnect();
        let surfaces = self.sessions.keys().copied().collect::<Vec<_>>();
        for surface in surfaces {
            self.destroy_surface(surface, false);
        }
    }

    fn source_surface(&self, destination: ClientSurfaceId) -> Option<ClientSurfaceId> {
        (destination.source() == self.descriptor.id).then(|| {
            ClientSurfaceId::new(
                weld_client::ClientId::new(self.upstream_source, destination.client().local()),
                destination.local(),
            )
        })
    }

    fn send_destination(&mut self, session: HoistSessionId, message: DestinationMessage) {
        if let Err(error) = self
            .port
            .submit(DestinationPortCommand::Message(DestinationEnvelope {
                session,
                message,
            }))
        {
            self.fail(error);
        }
    }
}

impl ClientAdapter for DestinationRelayAdapter {
    fn drain_cursor_updates(&mut self, updates: &mut Vec<weld_client::ClientCursorUpdate>) {
        updates.extend(
            self.cursor_updates
                .drain()
                .map(|(surface, cursor)| weld_client::ClientCursorUpdate { surface, cursor }),
        );
    }
    fn drain_events(&mut self, events: &mut ClientEventQueue) {
        self.poll();
        while let Some(event) = self.events.pop_front() {
            events.push(event);
        }
    }

    fn apply_request(&mut self, mut request: ClientRequest) {
        let destination = match &request {
            ClientRequest::Focus(focus) if focus.surface.is_none() => self.input.keyboard_focus,
            _ => request_surface(&request),
        };
        let Some(destination) = destination else {
            return;
        };
        let Some(source) = self.source_surface(destination) else {
            return;
        };
        let Some(session) = self.sessions.get(&source).copied() else {
            if matches!(&request, ClientRequest::Focus(focus) if focus.source == self.descriptor.id)
                && let Err(error) = self.port.submit(DestinationPortCommand::FocusCleared)
            {
                self.fail(error);
            }
            return;
        };
        self.input.observe_request(&request);
        match &mut request {
            ClientRequest::Focus(focus) if focus.surface.is_none() => {
                focus.source = self.upstream_source;
            }
            ClientRequest::Focus(_) => {
                rewrite_request_surface(&mut request, source);
            }
            ClientRequest::Surface(_) | ClientRequest::ClearFocus => {
                rewrite_request_surface(&mut request, source);
            }
        }
        self.send_destination(session, DestinationMessage::Request(request));
    }

    fn apply_input(&mut self, event: ClientInputEvent) {
        let destination = event.target.surface();
        let Some(source) = self.source_surface(destination) else {
            return;
        };
        let Some(session) = self.sessions.get(&source).copied() else {
            return;
        };
        if !self.input.observe_input(&event) {
            return;
        }
        self.forward_input(session, source, event);
    }

    fn apply_command(&mut self, _command: ClientAdapterCommandEnvelope) {}
    fn host_focus_lost(&mut self, time: u32) {
        self.input.last_time = time;
        let previous_focus = self.input.keyboard_focus;
        let effects = self.input.release_effects(self.descriptor.id, |_| true);
        for effect in effects {
            if self.failed {
                break;
            }
            match effect {
                ClientAdapterEffect::InputDisconnected { .. }
                | ClientAdapterEffect::InputConnected { .. } => {}
                ClientAdapterEffect::Input(input) => {
                    if let Some(source) = self.source_surface(input.target.surface())
                        && let Some(session) = self.sessions.get(&source).copied()
                    {
                        // Teardown already drained the ledger; preserve its admitted cancellation.
                        self.forward_input(session, source, input);
                    }
                }
                ClientAdapterEffect::Request(request) => {
                    // apply_request needs the previous destination to route a
                    // source-qualified focus clear after the ledger is drained.
                    self.input.keyboard_focus = previous_focus;
                    self.apply_request(request);
                }
            }
        }
    }

    fn drain_route_alias_updates(&mut self, updates: &mut Vec<ClientRouteAliasUpdate>) {
        self.port.drain_route_alias_updates(updates);
    }
}

fn destination_message_surface(message: &DestinationMessage) -> Option<ClientSurfaceId> {
    match message {
        DestinationMessage::Request(request) => request_surface(request),
        DestinationMessage::Input(input) => Some(input.target.surface()),
        DestinationMessage::BufferReleased { .. }
        | DestinationMessage::Gamepad(_)
        | DestinationMessage::Reclaim
        | DestinationMessage::CursorReceived { .. } => None,
    }
}

impl Drop for SourceRelayAdapter {
    fn drop(&mut self) {
        if let Some(access) = &self.access {
            access.end();
        }
    }
}

impl Drop for DestinationRelayAdapter {
    fn drop(&mut self) {
        if let Some(gamepad) = &self.gamepad {
            gamepad.disconnect();
        }
    }
}

fn request_surface(request: &ClientRequest) -> Option<ClientSurfaceId> {
    match request {
        ClientRequest::Surface(request) => Some(request.surface),
        ClientRequest::Focus(request) => request.surface,
        ClientRequest::ClearFocus => None,
    }
}

fn rewrite_request_surface(request: &mut ClientRequest, source: ClientSurfaceId) {
    match request {
        ClientRequest::Surface(request) => {
            request.surface = source;
            if let ClientSurfaceRequestKind::SetOutputs {
                preferred_scale_120,
                ..
            } = request.kind
            {
                request.kind = ClientSurfaceRequestKind::SetPreferredScale {
                    scale_120: preferred_scale_120,
                };
            }
        }
        ClientRequest::Focus(request) => {
            request.source = source.source();
            request.surface = Some(source);
        }
        ClientRequest::ClearFocus => {}
    }
}

#[derive(Default)]
struct RemoteInputState {
    touch: crate::touch::TouchLedger,
    keys: HashMap<LinuxKeycode, RemoteKeyCapture>,
    buttons: HashMap<LinuxButtonCode, (ClientInputTarget, Option<InputPosition>)>,
    gestures: Vec<(PointerGestureKind, ClientInputTarget)>,
    finger_scroll: Option<RemoteFingerScroll>,
    keyboard_focus: Option<ClientSurfaceId>,
    last_time: u32,
}

struct RemoteKeyCapture {
    target: ClientInputTarget,
    repeat_allowed: bool,
}

struct RemoteFingerScroll {
    target: ClientInputTarget,
    horizontal_active: bool,
    vertical_active: bool,
}

impl RemoteInputState {
    // Eligibility must not add releases to the teardown ledger before the port
    // accepts delivery. In particular, a failed press was never forwarded.
    fn accepts_input(&self, target: &ClientInputTarget, event: &InputEventKind) -> bool {
        match event {
            InputEventKind::Touch { event } => self.touch.accepts(*target, *event),
            InputEventKind::Keyboard {
                keycode,
                state: KeyboardKeyState::Repeated,
            } => self
                .keys
                .get(keycode)
                .is_some_and(|capture| capture.repeat_allowed && capture.target == *target),
            _ => true,
        }
    }

    fn observe_request(&mut self, request: &ClientRequest) {
        if let ClientRequest::Focus(focus) = request {
            if self.keyboard_focus != focus.surface {
                for capture in self.keys.values_mut() {
                    capture.repeat_allowed = false;
                }
            }
            self.keyboard_focus = focus.surface;
        }
    }

    fn observe_input(&mut self, input: &ClientInputEvent) -> bool {
        if let InputEventKind::Touch { event } = input.event {
            self.last_time = input.time;
            return self.touch.observe(input.target, event);
        }
        if let InputEventKind::Keyboard {
            state: KeyboardKeyState::Repeated,
            ..
        } = input.event
        {
            let eligible = self.accepts_input(&input.target, &input.event);
            if eligible {
                self.last_time = input.time;
            }
            return eligible;
        }
        self.last_time = input.time;
        match &input.event {
            InputEventKind::PointerButton {
                position,
                button,
                state,
            } => match state {
                weld_client::ButtonState::Pressed => {
                    self.buttons.insert(*button, (input.target, *position));
                }
                weld_client::ButtonState::Released => {
                    self.buttons.remove(button);
                }
            },
            InputEventKind::PointerAxis { axis, .. } if axis.source == RawScrollSource::Finger => {
                match axis.phase {
                    RawScrollPhase::Started => {
                        self.finger_scroll = Some(RemoteFingerScroll {
                            target: input.target,
                            horizontal_active: axis.horizontal != 0.0,
                            vertical_active: axis.vertical != 0.0,
                        });
                    }
                    RawScrollPhase::Moved => {
                        if let Some(scroll) = &mut self.finger_scroll {
                            scroll.horizontal_active |= axis.horizontal != 0.0;
                            scroll.vertical_active |= axis.vertical != 0.0;
                            scroll.horizontal_active &= !axis.horizontal_stop;
                            scroll.vertical_active &= !axis.vertical_stop;
                        }
                    }
                    RawScrollPhase::Ended | RawScrollPhase::Cancelled => {
                        self.finger_scroll = None;
                    }
                }
            }
            InputEventKind::PointerGesture { gesture } => {
                if gesture.is_begin() {
                    self.gestures.push((gesture.kind(), input.target));
                } else if gesture.is_end() {
                    self.gestures.retain(|(kind, _)| *kind != gesture.kind());
                }
            }
            InputEventKind::Keyboard { keycode, state } => match state {
                KeyboardKeyState::Pressed => {
                    self.keys.insert(
                        *keycode,
                        RemoteKeyCapture {
                            target: input.target,
                            repeat_allowed: true,
                        },
                    );
                }
                KeyboardKeyState::Released => {
                    self.keys.remove(keycode);
                }
                KeyboardKeyState::Repeated => {}
            },
            InputEventKind::PointerMotion { position, .. } => {
                for (target, last_position) in self.buttons.values_mut() {
                    if *target == input.target {
                        *last_position = Some(*position);
                    }
                }
            }
            InputEventKind::PointerLeft { .. }
            | InputEventKind::PointerAxis { .. }
            | InputEventKind::Text { .. }
            | InputEventKind::Touch { .. } => {}
        }
        true
    }

    fn release_effects(
        &mut self,
        source: ClientSourceId,
        should_release: impl Fn(ClientSurfaceId) -> bool,
    ) -> Vec<ClientAdapterEffect> {
        let mut effects = Vec::new();
        let time = self.last_time;
        effects.extend(
            self.touch
                .retire(&should_release)
                .into_iter()
                .map(|target| {
                    ClientAdapterEffect::Input(ClientInputEvent {
                        target,
                        host_position: None,
                        event: InputEventKind::Touch {
                            event: weld_client::TouchEvent::Cancel,
                        },
                        time,
                    })
                }),
        );
        effects.extend(
            self.buttons
                .extract_if(|_, (target, _)| should_release(target.surface()))
                .map(|(button, (target, position))| {
                    ClientAdapterEffect::Input(ClientInputEvent {
                        target,
                        host_position: None,
                        event: InputEventKind::PointerButton {
                            position,
                            button,
                            state: weld_client::ButtonState::Released,
                        },
                        time,
                    })
                }),
        );
        effects.extend(
            self.keys
                .extract_if(|_, capture| should_release(capture.target.surface()))
                .map(|(keycode, capture)| {
                    ClientAdapterEffect::Input(ClientInputEvent {
                        target: capture.target,
                        host_position: None,
                        event: InputEventKind::Keyboard {
                            keycode,
                            state: KeyboardKeyState::Released,
                        },
                        time,
                    })
                }),
        );
        effects.extend(
            self.gestures
                .extract_if(.., |(_, target)| should_release(target.surface()))
                .map(|(kind, target)| {
                    ClientAdapterEffect::Input(ClientInputEvent {
                        target,
                        host_position: None,
                        event: InputEventKind::PointerGesture {
                            gesture: kind.cancelled(),
                        },
                        time,
                    })
                }),
        );
        if self
            .finger_scroll
            .as_ref()
            .is_some_and(|scroll| should_release(scroll.target.surface()))
            && let Some(scroll) = self.finger_scroll.take()
        {
            effects.push(ClientAdapterEffect::Input(ClientInputEvent {
                target: scroll.target,
                host_position: None,
                event: InputEventKind::PointerAxis {
                    position: None,
                    axis: weld_client::RawScrollFrame::cancelled_finger(
                        scroll.horizontal_active,
                        scroll.vertical_active,
                    ),
                },
                time,
            }));
        }
        if self.keyboard_focus.is_some_and(should_release) {
            self.keyboard_focus = None;
            effects.push(ClientAdapterEffect::Request(ClientRequest::Focus(
                weld_client::ClientFocusRequest {
                    source,
                    surface: None,
                },
            )));
        }
        effects
    }
}
