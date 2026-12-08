//! Caller-driven adapter registry and device-paced input routing.

mod local_input;

use std::{
    any::Any,
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    time::Instant,
};

use crate::{
    ButtonState, ClientCursor, ClientCursorUpdate, ClientEventQueue, ClientEventSink,
    ClientInputEvent, ClientInputTarget, ClientKeyboardRoute, ClientPointerRoute,
    ClientPointerRouteUpdate, ClientRequest, ClientSourceDescriptor, ClientSourceId,
    ClientSurfaceId, InputEventKind, KeyboardKeyState, LinuxButtonCode, LinuxKeycode,
    PointerGesture, PointerGestureKind, RawScrollFrame, RawScrollPhase, RawScrollSource,
    RuntimeInputEvent, RuntimeInputEventKind,
};

/// Ends local input ownership for one surface before publishing its new routes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientInputRetirement {
    pub surface: ClientSurfaceId,
    pub time: u32,
}

/// One client source driven by the native runtime.
///
/// Implementations are deliberately caller-driven. They must not start their
/// own application loop or assume an async runtime.
pub trait ClientAdapter {
    /// Read-only key-name queries, routed through this adapter's registered input source.
    fn drain_keyboard_queries(&mut self, _queries: &mut Vec<crate::ClientKeyboardQuery>) {}

    fn resolve_keyboard_query(
        &mut self,
        _controller: crate::ClientInputController,
        query: crate::ClientKeyboardQuery,
    ) {
        let _ = query
            .reply
            .send(Err("keyboard name resolution unavailable".into()));
    }
    /// Next caller-driven service deadline, or None when ordinary external
    /// wakes suffice. An overdue deadline requires immediate drain_events work;
    /// servicing must consume it or move it forward, never leave a busy loop.
    fn next_deadline(&self) -> Option<Instant> {
        None
    }
    fn drain_events(&mut self, events: &mut ClientEventQueue);
    fn apply_request(&mut self, request: ClientRequest);
    fn apply_input(&mut self, event: ClientInputEvent);
    fn apply_command(&mut self, command: ClientAdapterCommandEnvelope);
    fn host_focus_lost(&mut self, time: u32);

    /// Releases native grabs and focus after the runtime retires this surface's local sequences.
    fn retire_local_input(&mut self, _surface: ClientSurfaceId, _time: u32) {}

    /// Registration-time authority for an independent remote input controller.
    fn input_source(&self) -> Option<ClientSourceId> {
        None
    }

    /// Delivers peer input using the runtime-assigned controller identity.
    fn apply_remote_input(
        &mut self,
        _controller: crate::ClientInputController,
        _event: ClientInputEvent,
    ) -> bool {
        false
    }

    fn apply_remote_focus(
        &mut self,
        _controller: crate::ClientInputController,
        _focus: crate::ClientFocusRequest,
    ) -> bool {
        false
    }

    /// Retires only this controller's input devices and held state.
    fn retire_remote_input(&mut self, _controller: crate::ClientInputController) {}

    fn connect_remote_input(&mut self, _controller: crate::ClientInputController) {}

    /// Observes one validated event from another local-provenance adapter.
    /// Relocated events are not observed recursively.
    fn observe_event(&mut self, _event: &crate::ClientSurfaceEvent) {}

    /// Drains coalesced cursor feedback without producing surface/render work.
    fn drain_cursor_updates(&mut self, _updates: &mut Vec<ClientCursorUpdate>) {}

    /// Observes validated local-source cursor feedback for an optional relay.
    fn observe_cursor_update(&mut self, _update: &ClientCursorUpdate) {}

    /// Publishes input/request route aliases created by observed events.
    fn drain_route_alias_updates(&mut self, _updates: &mut Vec<ClientRouteAliasUpdate>) {}

    /// Publishes already-addressed work received from an external adapter.
    fn drain_effects(&mut self, _effects: &mut Vec<ClientAdapterEffect>) {}

    /// Effects from multiple connections, each scoped within this adapter.
    fn drain_controller_effects(&mut self, _effects: &mut Vec<(u64, ClientAdapterEffect)>) {}

    /// Publishes adapter-owned allocations that can no longer be reused.
    fn drain_retired_buffers(&mut self, _buffers: &mut Vec<crate::ClientBufferId>) {}

    /// Observes retirement from another local-provenance adapter.
    fn observe_retired_buffer(&mut self, _buffer: crate::ClientBufferId) {}

    /// Trusted registration-time scope for presentation claims from this adapter.
    fn presentation_source(&self) -> Option<ClientSourceId> {
        None
    }

    fn drain_presentation_claims(&mut self, _updates: &mut Vec<crate::ClientPresentationUpdate>) {}

    /// Delivered only to the owning local source, with runtime-assigned claimant identity.
    fn apply_presentation(
        &mut self,
        _claimant: ClientSourceId,
        _update: crate::ClientPresentationUpdate,
    ) {
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ClientAdapterEffect {
    Request(ClientRequest),
    Input(ClientInputEvent),
    InputDisconnected { source: ClientSourceId },
    InputConnected { source: ClientSourceId },
}

impl ClientAdapterEffect {
    pub const fn target_source(&self) -> Option<ClientSourceId> {
        match self {
            Self::Request(request) => request.source(),
            Self::Input(event) => Some(event.target.surface().source()),
            Self::InputDisconnected { source } | Self::InputConnected { source } => Some(*source),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientRuntimeEffectError {
    pub adapter: ClientSourceId,
    pub target: Option<ClientSourceId>,
}

impl fmt::Display for ClientRuntimeEffectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "client adapter {} targeted unavailable source {:?}",
            self.adapter.raw(),
            self.target.map(ClientSourceId::raw)
        )
    }
}

impl std::error::Error for ClientRuntimeEffectError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientRouteAliasUpdate {
    pub destination: ClientSurfaceId,
    pub source: Option<ClientSurfaceId>,
}

/// Source-addressed local command whose payload is understood only by its adapter.
///
/// This is a process-local extension seam, not a serialized protocol message.
pub struct ClientAdapterCommandEnvelope {
    source: ClientSourceId,
    payload: Box<dyn Any + Send + Sync>,
}

impl ClientAdapterCommandEnvelope {
    pub fn new<T>(source: ClientSourceId, payload: T) -> Self
    where
        T: Any + Send + Sync,
    {
        Self {
            source,
            payload: Box::new(payload),
        }
    }

    pub const fn source(&self) -> ClientSourceId {
        self.source
    }

    pub fn downcast<T: Any + Send + Sync>(self) -> Result<Box<T>, Self> {
        match self.payload.downcast() {
            Ok(payload) => Ok(payload),
            Err(payload) => Err(Self {
                source: self.source,
                payload,
            }),
        }
    }
}

impl fmt::Debug for ClientAdapterCommandEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientAdapterCommandEnvelope")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// Runtime-owned half of an adapter registration.
pub struct ClientRuntimeAdapter {
    pub descriptor: ClientSourceDescriptor,
    pub driver: Box<dyn ClientAdapter>,
}

impl ClientRuntimeAdapter {
    pub fn new(descriptor: ClientSourceDescriptor, driver: impl ClientAdapter + 'static) -> Self {
        Self {
            descriptor,
            driver: Box::new(driver),
        }
    }
}

/// Pre-run registration split between the native runtime and application ingress.
pub struct ClientAdapterRegistration {
    diagnostics: Option<weld_diagnostics::Recorder>,
    runtime: ClientRuntimeAdapter,
    importer: Box<dyn Any>,
}

impl ClientAdapterRegistration {
    /// Applies adapter-private configuration before runtime registration and ingress.
    pub fn configure(&mut self, payload: impl Any + Send + Sync) {
        self.runtime
            .driver
            .apply_command(ClientAdapterCommandEnvelope::new(
                self.runtime.descriptor.id,
                payload,
            ));
    }
    pub fn new<I>(
        descriptor: ClientSourceDescriptor,
        driver: impl ClientAdapter + 'static,
        importer: I,
    ) -> Self
    where
        I: Any,
    {
        Self {
            runtime: ClientRuntimeAdapter::new(descriptor, driver),
            diagnostics: None,
            importer: Box::new(importer),
        }
    }

    pub fn into_parts(self) -> ClientAdapterRegistrationParts {
        let descriptor = self.runtime.descriptor;
        ClientAdapterRegistrationParts {
            runtime: self.runtime,
            importer: ClientImporterRegistration {
                diagnostics: self.diagnostics,
                descriptor,
                importer: self.importer,
            },
        }
    }
    /// Attach the session recorder consumed by presentation-side observations.
    pub fn with_diagnostics(mut self, diagnostics: Option<weld_diagnostics::Recorder>) -> Self {
        self.diagnostics = diagnostics;
        self
    }
}

pub struct ClientAdapterRegistrationParts {
    pub runtime: ClientRuntimeAdapter,
    pub importer: ClientImporterRegistration,
}

pub struct ClientImporterRegistration {
    pub diagnostics: Option<weld_diagnostics::Recorder>,
    pub descriptor: ClientSourceDescriptor,
    pub importer: Box<dyn Any>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientRuntimeRegistrationError {
    pub source: ClientSourceId,
}

impl fmt::Display for ClientRuntimeRegistrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "client source {} is already registered",
            self.source.raw()
        )
    }
}

impl std::error::Error for ClientRuntimeRegistrationError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientRuntimeEventError {
    pub registered_source: ClientSourceId,
    pub event_surface: ClientSurfaceId,
}

impl fmt::Display for ClientRuntimeEventError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "client source {} published an event for source {}",
            self.registered_source.raw(),
            self.event_surface.source().raw()
        )
    }
}

impl std::error::Error for ClientRuntimeEventError {}

#[derive(Default)]
enum PointerCapture {
    #[default]
    Idle,
    Active {
        route: Option<ClientPointerRoute>,
    },
}

#[derive(Clone, Copy)]
struct GestureCapture {
    kind: PointerGestureKind,
    route: Option<ClientPointerRoute>,
}

#[derive(Clone, Copy)]
struct FingerScrollCapture {
    route: Option<ClientPointerRoute>,
    horizontal_active: bool,
    vertical_active: bool,
}

impl FingerScrollCapture {
    fn new(route: Option<ClientPointerRoute>, axis: RawScrollFrame) -> Self {
        let mut capture = Self {
            route,
            horizontal_active: false,
            vertical_active: false,
        };
        capture.observe(axis);
        capture
    }

    fn observe(&mut self, axis: RawScrollFrame) {
        self.horizontal_active |= axis.horizontal != 0.0;
        self.vertical_active |= axis.vertical != 0.0;
        if axis.horizontal_stop {
            self.horizontal_active = false;
        }
        if axis.vertical_stop {
            self.vertical_active = false;
        }
    }
}

/// Result of routing one unconsumed event through the client runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientInputDispatchResult {
    Delivered,
    NoRoute,
    UnknownAdapter,
    AliasCycle,
    UnsupportedButton,
}

impl ClientInputDispatchResult {
    pub const fn is_delivered(self) -> bool {
        matches!(self, Self::Delivered)
    }
}

const BUTTON_WORDS: usize = 12;

#[derive(Default)]
struct PressedButtons([u64; BUTTON_WORDS]);

impl PressedButtons {
    fn supports(button: LinuxButtonCode) -> bool {
        button.0 as usize / (u64::BITS as usize) < BUTTON_WORDS
    }

    fn insert(&mut self, button: LinuxButtonCode) {
        let bit = button.0 as usize;
        if let Some(word) = self.0.get_mut(bit / u64::BITS as usize) {
            *word |= 1_u64 << (bit % u64::BITS as usize);
        }
    }

    fn remove(&mut self, button: LinuxButtonCode) {
        let bit = button.0 as usize;
        if let Some(word) = self.0.get_mut(bit / u64::BITS as usize) {
            *word &= !(1_u64 << (bit % u64::BITS as usize));
        }
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|word| *word == 0)
    }

    fn clear(&mut self) {
        self.0.fill(0);
    }
}

#[derive(Default)]
struct ClientCursorState {
    mapped: bool,
    cursor: ClientCursor,
}

#[derive(Clone, Copy)]
struct KeyboardCapture {
    route: ClientKeyboardRoute,
    repeat_allowed: bool,
}

/// Registry above all client adapters in one native backend loop.
///
/// [`Self::dispatch_unconsumed_input`] must be called only after application
/// shortcut and virtual-terminal filters have declined to consume an event.
/// The dispatch step itself does not access Bevy or enqueue input for a later
/// application update.
#[derive(Default)]
pub struct ClientRuntime {
    pub(super) touch: crate::touch::TouchRouting,
    adapters: BTreeMap<ClientSourceId, ClientRuntimeAdapter>,
    scratch_events: ClientEventQueue,
    generated_events: ClientEventQueue,
    scratch_destroyed: Vec<ClientSurfaceId>,
    scratch_alias_updates: Vec<ClientRouteAliasUpdate>,
    sourced_alias_updates: Vec<(ClientSourceId, ClientRouteAliasUpdate)>,
    observed_adapters: Vec<ClientSourceId>,
    scratch_effects: Vec<ClientAdapterEffect>,
    pending_effects: Vec<(crate::ClientInputController, ClientAdapterEffect)>,
    scratch_controller_effects: Vec<(u64, ClientAdapterEffect)>,
    scratch_retired_buffers: Vec<crate::ClientBufferId>,
    retired_buffers: Vec<crate::ClientBufferId>,
    aliases: HashMap<ClientSurfaceId, ClientSurfaceId>,
    retired_aliases: HashSet<ClientSurfaceId>,
    pointer_route: Option<ClientPointerRoute>,
    pending_pointer_route: Option<Option<ClientPointerRoute>>,
    keyboard_route: Option<ClientKeyboardRoute>,
    // Resolve once on press: focus/alias changes must not strand the release.
    keyboard_captures: HashMap<LinuxKeycode, KeyboardCapture>,
    retired_local_keys: HashSet<LinuxKeycode>,
    retired_local_buttons: HashSet<LinuxButtonCode>,
    pointer_capture: PointerCapture,
    gesture_capture: Option<GestureCapture>,
    finger_scroll_capture: Option<FingerScrollCapture>,
    pressed_buttons: PressedButtons,
    pointer_position: Option<crate::InputPosition>,
    cursors: HashMap<ClientSurfaceId, ClientCursorState>,
    scratch_cursor_updates: Vec<ClientCursorUpdate>,
    sourced_cursor_updates: Vec<(ClientSourceId, ClientCursorUpdate)>,
}

impl ClientRuntime {
    /// Earliest deadline across registered adapters, independent of presentation.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.adapters
            .values()
            .filter_map(|adapter| adapter.driver.next_deadline())
            .min()
    }
    pub fn register(
        &mut self,
        adapter: ClientRuntimeAdapter,
    ) -> Result<(), ClientRuntimeRegistrationError> {
        let source = adapter.descriptor.id;
        if self.adapters.contains_key(&source) {
            return Err(ClientRuntimeRegistrationError { source });
        }
        self.adapters.insert(source, adapter);
        Ok(())
    }

    pub fn descriptor(&self, source: ClientSourceId) -> Option<ClientSourceDescriptor> {
        self.adapters.get(&source).map(|adapter| adapter.descriptor)
    }

    pub fn set_route_alias(&mut self, destination: ClientSurfaceId, source: ClientSurfaceId) {
        if destination != source {
            let previous = self.resolved_keyboard_route(self.keyboard_route);
            self.aliases.insert(destination, source);
            self.retired_aliases.remove(&destination);
            if previous != self.resolved_keyboard_route(self.keyboard_route) {
                self.invalidate_keyboard_repeats();
            }
        }
    }

    pub fn remove_route_alias(&mut self, destination: ClientSurfaceId) {
        let previous = self.resolved_keyboard_route(self.keyboard_route);
        if self.aliases.remove(&destination).is_some() {
            self.retired_aliases.insert(destination);
            if previous != self.resolved_keyboard_route(self.keyboard_route) {
                self.invalidate_keyboard_repeats();
            }
        }
    }

    pub fn set_pointer_route(&mut self, route: Option<ClientPointerRoute>) {
        if matches!(self.pointer_capture, PointerCapture::Active { .. }) {
            self.pending_pointer_route = Some(route);
        } else {
            self.pointer_route = route;
        }
    }

    /// Current resolved route, including an ordinary button capture.
    /// Native hosts use its mapping to enforce surface-local pointer constraints
    /// before publishing desktop motion to application hit testing.
    pub fn active_pointer_route(&self) -> Option<ClientPointerRoute> {
        self.captured_or_current_pointer_route().ok().flatten()
    }

    /// Publishes application pointer policy and settles adapter focus immediately.
    pub fn publish_pointer_route(
        &mut self,
        update: ClientPointerRouteUpdate,
    ) -> ClientInputDispatchResult {
        let ClientPointerRouteUpdate {
            route,
            position,
            time,
        } = update;
        match route {
            Some(route) => {
                let capturing = matches!(self.pointer_capture, PointerCapture::Active { .. });
                let previous = match self.captured_or_current_pointer_route() {
                    Ok(route) => route,
                    Err(error) => return error,
                };
                let next = match self.resolved_pointer_route(Some(route)) {
                    Ok(route) => route,
                    Err(error) => return error,
                };
                if !capturing
                    && previous.zip(next).is_some_and(|(previous, next)| {
                        previous.surface.source() != next.surface.source()
                    })
                {
                    let _ = self.dispatch_pointer_to(
                        previous,
                        InputEventKind::PointerLeft { position },
                        Some(position),
                        time,
                    );
                }
                self.set_pointer_route(Some(route));
                self.dispatch_unconsumed_input(RuntimeInputEvent::new(
                    RuntimeInputEventKind::Input(InputEventKind::PointerMotion {
                        position,
                        relative: None,
                    }),
                    time,
                ))
            }
            None => self.dispatch_unconsumed_input(RuntimeInputEvent::new(
                RuntimeInputEventKind::Input(InputEventKind::PointerLeft { position }),
                time,
            )),
        }
    }

    pub fn set_keyboard_route(&mut self, route: Option<ClientKeyboardRoute>) {
        if self.keyboard_route != route {
            self.invalidate_keyboard_repeats();
        }
        self.keyboard_route = route;
    }

    fn invalidate_keyboard_repeats(&mut self) {
        for capture in self.keyboard_captures.values_mut() {
            capture.repeat_allowed = false;
        }
    }

    pub fn drain_events(
        &mut self,
        events: &mut impl ClientEventSink,
        invalid: &mut Vec<ClientRuntimeEventError>,
    ) {
        // Retirement rejects aliases removed during this drain. Destroyed-event
        // route cleanup below is the durable protection after the next drain.
        self.retired_aliases.clear();
        for (source, adapter) in &mut self.adapters {
            adapter.driver.drain_events(&mut self.scratch_events);
            while let Some(event) = self.scratch_events.pop_front() {
                if event.surface.source() == *source {
                    self.generated_events.push(event);
                } else {
                    invalid.push(ClientRuntimeEventError {
                        registered_source: *source,
                        event_surface: event.surface,
                    });
                }
            }
        }
        while let Some(event) = self.generated_events.pop_front() {
            track_cursor_surface(&mut self.cursors, &event);
            let event_source = event.surface.source();
            let relayable = self.adapters.get(&event_source).is_some_and(|adapter| {
                adapter.descriptor.provenance == crate::ClientProvenance::Local
            });
            if relayable {
                for (source, adapter) in &mut self.adapters {
                    if *source != event_source {
                        adapter.driver.observe_event(&event);
                        if !self.observed_adapters.contains(source) {
                            self.observed_adapters.push(*source);
                        }
                    }
                }
            }
            if matches!(&event.kind, crate::ClientSurfaceEventKind::Destroyed) {
                self.scratch_destroyed.push(event.surface);
            }
            events.push_event(event);
        }
        for index in 0..self.scratch_destroyed.len() {
            let surface = self.scratch_destroyed[index];
            self.forget_surface(surface);
        }
        self.scratch_destroyed.clear();

        for (source, adapter) in &mut self.adapters {
            adapter
                .driver
                .drain_route_alias_updates(&mut self.scratch_alias_updates);
            for update in self.scratch_alias_updates.drain(..) {
                self.sourced_alias_updates.push((*source, update));
            }
        }
        for index in 0..self.sourced_alias_updates.len() {
            let (source, update) = self.sourced_alias_updates[index];
            if update.destination.source() != source {
                continue;
            }
            match update.source {
                Some(target) if self.adapters.contains_key(&target.source()) => {
                    self.set_route_alias(update.destination, target);
                }
                Some(_) => {}
                None => self.remove_route_alias(update.destination),
            }
        }
        self.sourced_alias_updates.clear();

        for index in 0..self.observed_adapters.len() {
            let source = self.observed_adapters[index];
            let Some(adapter) = self.adapters.get_mut(&source) else {
                continue;
            };
            adapter.driver.drain_events(&mut self.scratch_events);
            while let Some(event) = self.scratch_events.pop_front() {
                if event.surface.source() == source {
                    track_cursor_surface(&mut self.cursors, &event);
                    if matches!(&event.kind, crate::ClientSurfaceEventKind::Destroyed) {
                        self.scratch_destroyed.push(event.surface);
                    }
                    events.push_event(event);
                } else {
                    invalid.push(ClientRuntimeEventError {
                        registered_source: source,
                        event_surface: event.surface,
                    });
                }
            }
        }
        self.observed_adapters.clear();
        for index in 0..self.scratch_destroyed.len() {
            let surface = self.scratch_destroyed[index];
            self.forget_surface(surface);
        }
        self.scratch_destroyed.clear();

        self.drain_cursor_feedback(invalid);

        for (source, adapter) in &mut self.adapters {
            adapter.driver.drain_effects(&mut self.scratch_effects);
            self.pending_effects
                .extend(self.scratch_effects.drain(..).map(|effect| {
                    (
                        crate::ClientInputController {
                            adapter: *source,
                            connection: 0,
                        },
                        effect,
                    )
                }));
        }

        for (source, adapter) in &mut self.adapters {
            adapter
                .driver
                .drain_controller_effects(&mut self.scratch_controller_effects);
            self.pending_effects
                .extend(
                    self.scratch_controller_effects
                        .drain(..)
                        .map(|(connection, effect)| {
                            (
                                crate::ClientInputController {
                                    adapter: *source,
                                    connection,
                                },
                                effect,
                            )
                        }),
                );
            adapter
                .driver
                .drain_retired_buffers(&mut self.scratch_retired_buffers);
            self.retired_buffers.extend(
                self.scratch_retired_buffers
                    .drain(..)
                    .filter(|buffer| buffer.source() == *source),
            );
        }
        for buffer in self.retired_buffers.drain(..) {
            for (source, adapter) in &mut self.adapters {
                if *source != buffer.source() {
                    adapter.driver.observe_retired_buffer(buffer);
                }
            }
        }
    }

    /// The client under the current pointer/capture, resolved through aliases.
    /// A newly mapped surface starts with the default arrow until feedback arrives.
    pub fn pointer_cursor(&self) -> Option<(ClientSurfaceId, ClientCursor)> {
        let route = self.captured_or_current_pointer_route().ok()??;
        let state = self.cursors.get(&route.surface)?;
        state.mapped.then(|| (route.surface, state.cursor.clone()))
    }

    fn drain_cursor_feedback(&mut self, invalid: &mut Vec<ClientRuntimeEventError>) {
        // The second pass picks up loopback feedback created by observation.
        // Relocated feedback is never observed recursively.
        for pass in 0..2 {
            for (source, adapter) in &mut self.adapters {
                adapter
                    .driver
                    .drain_cursor_updates(&mut self.scratch_cursor_updates);
                self.sourced_cursor_updates.extend(
                    self.scratch_cursor_updates
                        .drain(..)
                        .map(|update| (*source, update)),
                );
            }
            for (source, update) in self.sourced_cursor_updates.drain(..) {
                if update.surface.source() != source {
                    invalid.push(ClientRuntimeEventError {
                        registered_source: source,
                        event_surface: update.surface,
                    });
                    continue;
                }
                let Some(cursor) = self.cursors.get_mut(&update.surface) else {
                    continue;
                };
                cursor.cursor = update.cursor.clone();
                if pass == 0
                    && self.adapters.get(&source).is_some_and(|adapter| {
                        adapter.descriptor.provenance == crate::ClientProvenance::Local
                    })
                {
                    for (observer, adapter) in &mut self.adapters {
                        if *observer != source {
                            adapter.driver.observe_cursor_update(&update);
                        }
                    }
                }
            }
        }
    }

    /// Applies external adapter work immediately after one event drain.
    pub fn apply_pending_effects(&mut self, invalid: &mut Vec<ClientRuntimeEffectError>) {
        let mut queries = Vec::new();
        for (adapter, entry) in &mut self.adapters {
            let mut pending = Vec::new();
            entry.driver.drain_keyboard_queries(&mut pending);
            queries.extend(
                pending
                    .into_iter()
                    .map(|query| (*adapter, entry.driver.input_source(), query)),
            );
        }
        for (adapter, source, query) in queries {
            if let Some(destination) = source.and_then(|source| self.adapters.get_mut(&source)) {
                destination.driver.resolve_keyboard_query(
                    crate::ClientInputController {
                        adapter,
                        connection: query.connection,
                    },
                    query,
                );
            } else {
                let _ = query.reply.send(Err("keyboard source unavailable".into()));
            }
        }
        let effects = std::mem::take(&mut self.pending_effects);
        for (controller, effect) in effects {
            let adapter = controller.adapter;
            let target = effect.target_source();
            let scope = self
                .adapters
                .get(&adapter)
                .and_then(|entry| entry.driver.input_source());
            let applied = if let Some(scope) = scope {
                if target != Some(scope) {
                    false
                } else if let Some(destination) = self.adapters.get_mut(&scope) {
                    match effect {
                        ClientAdapterEffect::Input(event) => {
                            destination.driver.apply_remote_input(controller, event)
                        }
                        ClientAdapterEffect::Request(ClientRequest::Focus(focus)) => {
                            focus
                                .surface
                                .is_none_or(|surface| surface.source() == scope)
                                && destination.driver.apply_remote_focus(controller, focus)
                        }
                        ClientAdapterEffect::InputDisconnected { .. } => {
                            destination.driver.retire_remote_input(controller);
                            true
                        }
                        ClientAdapterEffect::InputConnected { .. } => {
                            destination.driver.connect_remote_input(controller);
                            true
                        }
                        ClientAdapterEffect::Request(request) => {
                            destination.driver.apply_request(request);
                            true
                        }
                    }
                } else {
                    false
                }
            } else {
                match effect {
                    ClientAdapterEffect::Request(request) => self.apply_request(request),
                    ClientAdapterEffect::Input(event) => self.apply_targeted_input(event),
                    ClientAdapterEffect::InputDisconnected { .. }
                    | ClientAdapterEffect::InputConnected { .. } => false,
                }
            };
            if !applied {
                invalid.push(ClientRuntimeEffectError { adapter, target });
            }
        }
    }

    /// Also called after policy commands, before any local callback staging.
    /// Kept separate from effects so this cannot advance codec/input admission.
    pub fn apply_pending_presentations(&mut self, invalid: &mut Vec<ClientRuntimeEffectError>) {
        let mut updates = Vec::new();
        let mut sourced = Vec::new();
        for (claimant, adapter) in &mut self.adapters {
            let scope = adapter.driver.presentation_source();
            adapter.driver.drain_presentation_claims(&mut updates);
            sourced.extend(updates.drain(..).map(|update| (*claimant, scope, update)));
        }
        for (claimant, scope, update) in sourced {
            let target = update.surface.source();
            let valid = scope == Some(target)
                && self.adapters.get(&target).is_some_and(|adapter| {
                    adapter.descriptor.provenance == crate::ClientProvenance::Local
                });
            if valid && let Some(adapter) = self.adapters.get_mut(&target) {
                adapter.driver.apply_presentation(claimant, update);
            } else {
                invalid.push(ClientRuntimeEffectError {
                    adapter: claimant,
                    target: Some(target),
                });
            }
        }
    }

    fn apply_targeted_input(&mut self, event: ClientInputEvent) -> bool {
        let source = event.target.surface().source();
        let Some(adapter) = self.adapters.get_mut(&source) else {
            return false;
        };
        adapter.driver.apply_input(event);
        true
    }

    pub fn apply_request(&mut self, request: ClientRequest) -> bool {
        if matches!(&request, ClientRequest::ClearFocus) {
            let Some(route) = self.keyboard_route else {
                return true;
            };
            let source = route.surface.source();
            if !self.adapters.contains_key(&source) {
                return false;
            }
            self.set_keyboard_route(None);
            let Some(adapter) = self.adapters.get_mut(&source) else {
                return false;
            };
            adapter
                .driver
                .apply_request(ClientRequest::Focus(crate::ClientFocusRequest {
                    source,
                    surface: None,
                }));
            return true;
        }
        let Some(request) = self.resolve_request(request) else {
            return false;
        };
        let Some(source) = request.source() else {
            return false;
        };
        if !self.adapters.contains_key(&source) {
            return false;
        }
        if let ClientRequest::Focus(focus) = request {
            if let Some(previous) = self.keyboard_route
                && previous.surface.source() != source
                && let Some(adapter) = self.adapters.get_mut(&previous.surface.source())
            {
                adapter
                    .driver
                    .apply_request(ClientRequest::Focus(crate::ClientFocusRequest {
                        source: previous.surface.source(),
                        surface: None,
                    }));
            }
            let Some(adapter) = self.adapters.get_mut(&source) else {
                return false;
            };
            adapter.driver.apply_request(ClientRequest::Focus(focus));
            if focus.surface.is_some()
                || self
                    .keyboard_route
                    .is_some_and(|route| route.surface.source() == source)
            {
                self.set_keyboard_route(
                    focus.surface.map(|surface| ClientKeyboardRoute { surface }),
                );
            }
        } else {
            let Some(adapter) = self.adapters.get_mut(&source) else {
                return false;
            };
            adapter.driver.apply_request(request);
        }
        true
    }

    pub fn apply_command(&mut self, command: ClientAdapterCommandEnvelope) -> bool {
        let Some(adapter) = self.adapters.get_mut(&command.source()) else {
            return false;
        };
        adapter.driver.apply_command(command);
        true
    }

    /// Delivers one input event that application policy did not consume.
    pub fn dispatch_unconsumed_input(
        &mut self,
        event: RuntimeInputEvent,
    ) -> ClientInputDispatchResult {
        let RuntimeInputEvent { event, time } = event;
        if self.consume_retired_local_edge(&event) {
            return ClientInputDispatchResult::NoRoute;
        }
        match event {
            RuntimeInputEventKind::Input(InputEventKind::Touch { event }) => {
                self.dispatch_touch(self.pointer_route, event, time)
            }
            RuntimeInputEventKind::Input(InputEventKind::PointerMotion { position, relative }) => {
                self.pointer_position = Some(position);
                self.dispatch_pointer(
                    InputEventKind::PointerMotion { position, relative },
                    Some(position),
                    time,
                )
            }
            RuntimeInputEventKind::Input(InputEventKind::PointerLeft { position }) => {
                self.pointer_position = Some(position);
                let result = self.dispatch_pointer(
                    InputEventKind::PointerLeft { position },
                    Some(position),
                    time,
                );
                if matches!(self.pointer_capture, PointerCapture::Active { .. }) {
                    self.pending_pointer_route = Some(None);
                } else {
                    self.pointer_route = None;
                }
                result
            }
            RuntimeInputEventKind::Input(InputEventKind::PointerButton {
                position,
                button,
                state,
            }) => {
                if let Some(position) = position {
                    self.pointer_position = Some(position);
                }
                let position = position.or(self.pointer_position);
                if !PressedButtons::supports(button) {
                    return ClientInputDispatchResult::UnsupportedButton;
                }
                if state == ButtonState::Pressed && self.pressed_buttons.is_empty() {
                    let route = match self.resolved_pointer_route(self.pointer_route) {
                        Ok(route) => route,
                        Err(error) => return error,
                    };
                    self.pointer_capture = PointerCapture::Active { route };
                }
                let route = match self.captured_or_current_pointer_route() {
                    Ok(route) => route,
                    Err(error) => return error,
                };
                let result = self.dispatch_pointer_to(
                    route,
                    InputEventKind::PointerButton {
                        position,
                        button,
                        state,
                    },
                    position,
                    time,
                );
                match state {
                    ButtonState::Pressed => self.pressed_buttons.insert(button),
                    ButtonState::Released => self.pressed_buttons.remove(button),
                }
                if self.pressed_buttons.is_empty()
                    && matches!(self.pointer_capture, PointerCapture::Active { .. })
                {
                    self.pointer_capture = PointerCapture::Idle;
                    if let Some(route) = self.pending_pointer_route.take() {
                        self.pointer_route = route;
                    }
                }
                result
            }
            RuntimeInputEventKind::Input(InputEventKind::PointerAxis { position, axis }) => {
                if let Some(position) = position {
                    self.pointer_position = Some(position);
                }
                let position = position.or(self.pointer_position);
                self.dispatch_axis(position, axis, time)
            }
            RuntimeInputEventKind::Input(InputEventKind::PointerGesture { gesture }) => {
                self.dispatch_gesture(gesture, time)
            }
            RuntimeInputEventKind::Input(InputEventKind::Keyboard { keycode, state }) => {
                let captured = match state {
                    KeyboardKeyState::Repeated => {
                        let Some(capture) = self.keyboard_captures.get(&keycode).copied() else {
                            return ClientInputDispatchResult::NoRoute;
                        };
                        if !capture.repeat_allowed
                            || self.resolved_keyboard_route(self.keyboard_route)
                                != Ok(Some(capture.route))
                        {
                            return ClientInputDispatchResult::NoRoute;
                        }
                        Some(capture.route)
                    }
                    KeyboardKeyState::Pressed => {
                        if let Some(previous) = self.keyboard_captures.remove(&keycode) {
                            self.dispatch_to(
                                previous.route.surface.source(),
                                ClientInputEvent {
                                    target: ClientInputTarget::Keyboard {
                                        surface: previous.route.surface,
                                    },
                                    host_position: None,
                                    event: InputEventKind::Keyboard {
                                        keycode,
                                        state: KeyboardKeyState::Released,
                                    },
                                    time,
                                },
                            );
                        }
                        None
                    }
                    KeyboardKeyState::Released => self
                        .keyboard_captures
                        .remove(&keycode)
                        .map(|capture| capture.route),
                };
                let route = if let Some(route) = captured {
                    route
                } else {
                    match self.resolved_keyboard_route(self.keyboard_route) {
                        Ok(Some(route)) => route,
                        Ok(None) => return ClientInputDispatchResult::NoRoute,
                        Err(error) => return error,
                    }
                };
                let result = self.dispatch_to(
                    route.surface.source(),
                    ClientInputEvent {
                        target: ClientInputTarget::Keyboard {
                            surface: route.surface,
                        },
                        host_position: None,
                        event: InputEventKind::Keyboard { keycode, state },
                        time,
                    },
                );
                if state == KeyboardKeyState::Pressed
                    && result == ClientInputDispatchResult::Delivered
                {
                    self.keyboard_captures.insert(
                        keycode,
                        KeyboardCapture {
                            route,
                            repeat_allowed: true,
                        },
                    );
                }
                result
            }
            RuntimeInputEventKind::Input(InputEventKind::Text { text }) => {
                let route = match self.resolved_keyboard_route(self.keyboard_route) {
                    Ok(Some(route)) => route,
                    Ok(None) => return ClientInputDispatchResult::NoRoute,
                    Err(error) => return error,
                };
                self.dispatch_to(
                    route.surface.source(),
                    ClientInputEvent {
                        target: ClientInputTarget::Keyboard {
                            surface: route.surface,
                        },
                        host_position: None,
                        event: InputEventKind::Text { text },
                        time,
                    },
                )
            }
            RuntimeInputEventKind::HostFocusLost => self.host_focus_lost(time),
        }
    }

    pub fn host_focus_lost(&mut self, time: u32) -> ClientInputDispatchResult {
        self.dispatch_touch(None, crate::TouchEvent::Cancel, time);
        let delivered = !self.adapters.is_empty();
        for adapter in self.adapters.values_mut() {
            adapter.driver.host_focus_lost(time);
        }
        // Host input sources synthesize gesture and finger-scroll cancellations
        // before this event, while their pinned routes are still available.
        self.pointer_route = None;
        self.pending_pointer_route = None;
        self.keyboard_route = None;
        self.pointer_capture = PointerCapture::Idle;
        self.keyboard_captures.clear();
        self.retired_local_keys.clear();
        self.retired_local_buttons.clear();
        self.gesture_capture = None;
        self.finger_scroll_capture = None;
        self.pressed_buttons.clear();
        self.pointer_position = None;
        if delivered {
            ClientInputDispatchResult::Delivered
        } else {
            ClientInputDispatchResult::NoRoute
        }
    }

    fn dispatch_pointer(
        &mut self,
        event: InputEventKind,
        position: Option<crate::InputPosition>,
        time: u32,
    ) -> ClientInputDispatchResult {
        let route = match self.captured_or_current_pointer_route() {
            Ok(route) => route,
            Err(error) => return error,
        };
        self.dispatch_pointer_to(route, event, position, time)
    }

    fn dispatch_pointer_to(
        &mut self,
        route: Option<ClientPointerRoute>,
        mut event: InputEventKind,
        position: Option<crate::InputPosition>,
        time: u32,
    ) -> ClientInputDispatchResult {
        let Some(route) = route else {
            return ClientInputDispatchResult::NoRoute;
        };
        let local = position.map(|position| route.transform.transform(position));
        match &mut event {
            InputEventKind::PointerMotion { position, .. }
            | InputEventKind::PointerLeft { position } => {
                if let Some(local) = local {
                    *position = local;
                }
            }
            InputEventKind::PointerButton { position, .. }
            | InputEventKind::PointerAxis { position, .. } => {
                *position = local;
            }
            InputEventKind::PointerGesture { .. }
            | InputEventKind::Text { .. }
            | InputEventKind::Keyboard { .. }
            | InputEventKind::Touch { .. } => {}
        }
        self.dispatch_to(
            route.surface.source(),
            ClientInputEvent {
                target: ClientInputTarget::Pointer {
                    surface: route.surface,
                    layer: route.layer,
                },
                host_position: position,
                event,
                time,
            },
        )
    }

    fn dispatch_axis(
        &mut self,
        position: Option<crate::InputPosition>,
        axis: RawScrollFrame,
        time: u32,
    ) -> ClientInputDispatchResult {
        if axis.source != RawScrollSource::Finger {
            return self.dispatch_pointer(
                InputEventKind::PointerAxis { position, axis },
                position,
                time,
            );
        }
        match axis.phase {
            RawScrollPhase::Started => {
                if let Some(capture) = self.finger_scroll_capture.take()
                    && (capture.horizontal_active || capture.vertical_active)
                {
                    let _ = self.dispatch_pointer_to(
                        capture.route,
                        InputEventKind::PointerAxis {
                            position,
                            axis: RawScrollFrame::cancelled_finger(
                                capture.horizontal_active,
                                capture.vertical_active,
                            ),
                        },
                        position,
                        time,
                    );
                }
                let route = match self.captured_or_current_pointer_route() {
                    Ok(route) => route,
                    Err(error) => return error,
                };
                self.finger_scroll_capture = Some(FingerScrollCapture::new(route, axis));
                self.dispatch_pointer_to(
                    route,
                    InputEventKind::PointerAxis { position, axis },
                    position,
                    time,
                )
            }
            RawScrollPhase::Moved => {
                let Some(mut capture) = self.finger_scroll_capture else {
                    return ClientInputDispatchResult::NoRoute;
                };
                capture.observe(axis);
                self.finger_scroll_capture = Some(capture);
                self.dispatch_pointer_to(
                    capture.route,
                    InputEventKind::PointerAxis { position, axis },
                    position,
                    time,
                )
            }
            RawScrollPhase::Ended | RawScrollPhase::Cancelled => {
                let Some(capture) = self.finger_scroll_capture.take() else {
                    return ClientInputDispatchResult::NoRoute;
                };
                self.dispatch_pointer_to(
                    capture.route,
                    InputEventKind::PointerAxis { position, axis },
                    position,
                    time,
                )
            }
        }
    }

    fn dispatch_gesture(
        &mut self,
        gesture: PointerGesture,
        time: u32,
    ) -> ClientInputDispatchResult {
        if gesture.is_begin() {
            if let Some(capture) = self.gesture_capture.take() {
                let _ = self.dispatch_pointer_to(
                    capture.route,
                    InputEventKind::PointerGesture {
                        gesture: capture.kind.cancelled(),
                    },
                    None,
                    time,
                );
            }
            let route = match self.captured_or_current_pointer_route() {
                Ok(route) => route,
                Err(error) => return error,
            };
            self.gesture_capture = Some(GestureCapture {
                kind: gesture.kind(),
                route,
            });
            return self.dispatch_pointer_to(
                route,
                InputEventKind::PointerGesture { gesture },
                None,
                time,
            );
        }
        // Input sources repair stale begins and drop unpaired updates or ends;
        // this layer only preserves the route of the validated sequence.
        let Some(capture) = self.gesture_capture else {
            return ClientInputDispatchResult::NoRoute;
        };
        let result = self.dispatch_pointer_to(
            capture.route,
            InputEventKind::PointerGesture { gesture },
            None,
            time,
        );
        if gesture.is_end() {
            self.gesture_capture = None;
        }
        result
    }

    pub(super) fn dispatch_to(
        &mut self,
        source: ClientSourceId,
        event: ClientInputEvent,
    ) -> ClientInputDispatchResult {
        let Some(adapter) = self.adapters.get_mut(&source) else {
            return ClientInputDispatchResult::UnknownAdapter;
        };
        adapter.driver.apply_input(event);
        ClientInputDispatchResult::Delivered
    }

    fn captured_or_current_pointer_route(
        &self,
    ) -> Result<Option<ClientPointerRoute>, ClientInputDispatchResult> {
        match self.pointer_capture {
            PointerCapture::Idle => self.resolved_pointer_route(self.pointer_route),
            PointerCapture::Active { route } => Ok(route),
        }
    }

    pub(super) fn resolved_pointer_route(
        &self,
        route: Option<ClientPointerRoute>,
    ) -> Result<Option<ClientPointerRoute>, ClientInputDispatchResult> {
        let Some(mut route) = route else {
            return Ok(None);
        };
        route.surface = self.resolve_alias(route.surface)?;
        Ok(Some(route))
    }

    fn resolved_keyboard_route(
        &self,
        route: Option<ClientKeyboardRoute>,
    ) -> Result<Option<ClientKeyboardRoute>, ClientInputDispatchResult> {
        let Some(mut route) = route else {
            return Ok(None);
        };
        route.surface = self.resolve_alias(route.surface)?;
        Ok(Some(route))
    }

    fn resolve_request(&self, request: ClientRequest) -> Option<ClientRequest> {
        match request {
            ClientRequest::Surface(mut request) => {
                // Presentation demand belongs to the addressed viewer. A local
                // loopback's input alias must not overwrite the source viewer.
                if !matches!(
                    request.kind,
                    crate::ClientSurfaceRequestKind::SetPresentation { .. }
                ) {
                    request.surface = self.resolve_alias(request.surface).ok()?;
                } else if self.retired_aliases.contains(&request.surface) {
                    return None;
                }
                Some(ClientRequest::Surface(request))
            }
            ClientRequest::Focus(mut request) => {
                if let Some(surface) = request.surface {
                    if surface.source() != request.source {
                        return None;
                    }
                    let surface = self.resolve_alias(surface).ok()?;
                    request.source = surface.source();
                    request.surface = Some(surface);
                }
                Some(ClientRequest::Focus(request))
            }
            ClientRequest::ClearFocus => Some(ClientRequest::ClearFocus),
        }
    }

    fn resolve_alias(
        &self,
        surface: ClientSurfaceId,
    ) -> Result<ClientSurfaceId, ClientInputDispatchResult> {
        if self.retired_aliases.contains(&surface) {
            return Err(ClientInputDispatchResult::NoRoute);
        }
        let mut current = surface;
        for _ in 0..=self.aliases.len() {
            let Some(next) = self.aliases.get(&current).copied() else {
                return Ok(current);
            };
            current = next;
        }
        Err(ClientInputDispatchResult::AliasCycle)
    }

    fn forget_surface(&mut self, surface: ClientSurfaceId) {
        self.cancel_surface_touch(surface);
        self.cursors.remove(&surface);
        let destroyed_keys = self
            .keyboard_captures
            .iter()
            .filter_map(|(key, capture)| {
                self.surface_resolves_to(capture.route.surface, surface)
                    .then_some(*key)
            })
            .collect::<Vec<_>>();
        for key in destroyed_keys {
            self.keyboard_captures.remove(&key);
        }
        let pointer_destroyed = self.route_resolves_to(self.pointer_route, surface);
        let pending_destroyed = self
            .pending_pointer_route
            .is_some_and(|route| self.route_resolves_to(route, surface));
        let keyboard_destroyed = self.keyboard_route.is_some_and(|route| {
            route.surface == surface || self.resolve_alias(route.surface) == Ok(surface)
        });
        let capture_destroyed = matches!(
            self.pointer_capture,
            PointerCapture::Active { route } if self.route_resolves_to(route, surface)
        );
        let gesture_destroyed = self
            .gesture_capture
            .is_some_and(|capture| self.route_resolves_to(capture.route, surface));
        let finger_scroll_destroyed = self
            .finger_scroll_capture
            .is_some_and(|capture| self.route_resolves_to(capture.route, surface));
        let aliases = &mut self.aliases;
        let retired = &mut self.retired_aliases;
        aliases.retain(|destination, source| {
            let retain = *destination != surface && *source != surface;
            if !retain {
                retired.insert(*destination);
            }
            retain
        });
        if pointer_destroyed {
            self.pointer_route = None;
        }
        if pending_destroyed {
            self.pending_pointer_route = Some(None);
        }
        if keyboard_destroyed {
            self.keyboard_route = None;
        }
        if capture_destroyed {
            self.pointer_capture = PointerCapture::Idle;
            self.pressed_buttons.clear();
            if let Some(route) = self.pending_pointer_route.take() {
                self.pointer_route = route;
            }
        }
        if gesture_destroyed {
            self.gesture_capture = None;
        }
        if finger_scroll_destroyed {
            self.finger_scroll_capture = None;
        }
    }

    fn route_resolves_to(
        &self,
        route: Option<ClientPointerRoute>,
        surface: ClientSurfaceId,
    ) -> bool {
        route.is_some_and(|route| self.surface_resolves_to(route.surface, surface))
    }

    fn surface_resolves_to(&self, candidate: ClientSurfaceId, surface: ClientSurfaceId) -> bool {
        candidate == surface || self.resolve_alias(candidate) == Ok(surface)
    }
}

fn track_cursor_surface(
    cursors: &mut HashMap<ClientSurfaceId, ClientCursorState>,
    event: &crate::ClientSurfaceEvent,
) {
    match &event.kind {
        crate::ClientSurfaceEventKind::Role(_) => {
            cursors.entry(event.surface).or_default();
        }
        crate::ClientSurfaceEventKind::Commit(commit) => {
            // Authority follows the locally displayed mapping timeline, but
            // newer cursor feedback can overtake video-delayed unmap/remap.
            // Hiding must not erase that newer preference.
            cursors.entry(event.surface).or_default().mapped = commit.mapped;
        }
        crate::ClientSurfaceEventKind::Destroyed => {
            cursors.remove(&event.surface);
        }
        crate::ClientSurfaceEventKind::Interaction(_)
        | crate::ClientSurfaceEventKind::StateRequest(_)
        | crate::ClientSurfaceEventKind::Metadata(_) => {}
    }
}
