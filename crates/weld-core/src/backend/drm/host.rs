//! Standalone calloop host around Smithay's DRM output compositor.

use crate::host::CompositionOutputFrame;
use crate::runtime::native::{
    HostState, NativeDriver, NativeRuntime, PolicyFrame, RuntimeIntegration, RuntimeSetup,
};

use std::{collections::HashMap, time::Instant};

use anyhow::{Context, Result, anyhow, bail};
use calloop::signals::Signals;
use input::Libinput;
use smithay::backend::{
    drm::{DrmEvent, DrmEventMetadata},
    input::InputEvent,
    libinput::{LibinputInputBackend, LibinputSessionInterface},
    session::{Event as SessionEvent, Session},
};
use tracing::{info, warn};
use weld_client::{ClientRuntime, ClientRuntimeAdapter};

use crate::{
    CompositionDemand, OutputConfiguration, OutputLayout, OutputScale, OutputTopology,
    host::{
        ApplicationHost, CompositionDestination, CompositionOutputRequest, HostPolicy, RunOptions,
    },
    input::{RawSeatEvent, RawSeatEventKind, source::libinput::LibinputAdapter},
    runtime::{FrameState, HostCommandEffect, IterationWork, PendingCapture, iteration_work},
    server::{ServerOptions, ServerState},
};

use super::{
    device::DrmRuntimeBootstrap,
    presentation::{FrameDelivery, PhysicalDesktop, PhysicalRenderOutcome},
    schedule::PresentationSchedule,
};

enum HostEvent {
    Exit,
    Session(SessionEvent),
    Drm {
        event: DrmEvent,
        metadata: Option<DrmEventMetadata>,
    },
    Input(InputEvent<LibinputInputBackend>),
}

fn lock_terminal_switch(event: &RawSeatEvent) -> Option<i32> {
    let RawSeatEventKind::Keyboard {
        keycode,
        state: crate::input::KeyboardKeyState::Pressed,
        ..
    } = event.event
    else {
        return None;
    };
    let modifiers = event.modifiers?;
    if !modifiers.control || !modifiers.alt {
        return None;
    }
    match keycode.0 {
        59..=68 => i32::try_from(keycode.0 - 58).ok(),
        87 => Some(11),
        88 => Some(12),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionTarget {
    ActivePhysical,
    InactiveOwned,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompositionRoute {
    Physical,
    Owned {
        complete_callbacks: bool,
        capture: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum FrameCallbackState {
    #[default]
    Idle,
    ReadyToStage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrameCallbackEvent {
    CompositionScheduled(crate::server::PresentationDemand),
    FrameSettled(crate::server::PresentationDemand),
}

impl FrameCallbackState {
    fn apply(&mut self, event: FrameCallbackEvent) {
        use crate::server::PresentationDemand;
        *self = match (*self, event) {
            (_, FrameCallbackEvent::CompositionScheduled(PresentationDemand::Requested)) => {
                Self::ReadyToStage
            }
            (state, FrameCallbackEvent::CompositionScheduled(PresentationDemand::Idle)) => state,
            (_, FrameCallbackEvent::FrameSettled(PresentationDemand::Idle)) => Self::Idle,
            (state, FrameCallbackEvent::FrameSettled(PresentationDemand::Requested)) => state,
        };
    }

    const fn can_stage(self) -> bool {
        matches!(self, Self::ReadyToStage)
    }
}

const fn composition_route(target: SessionTarget, capture_ready: bool) -> CompositionRoute {
    match (target, capture_ready) {
        (SessionTarget::ActivePhysical, false) => CompositionRoute::Physical,
        (SessionTarget::ActivePhysical, true) => CompositionRoute::Owned {
            complete_callbacks: false,
            capture: true,
        },
        (SessionTarget::InactiveOwned, capture) => CompositionRoute::Owned {
            complete_callbacks: true,
            capture,
        },
    }
}

fn apply_physical_outcome(
    outcome: PhysicalRenderOutcome,
    work: IterationWork,
    now: Instant,
    frame_state: &mut FrameState,
    target: &mut SessionTarget,
) {
    if outcome.inactive {
        *target = SessionTarget::InactiveOwned;
        if work.advance_main {
            frame_state.application_advanced(now);
        }
        frame_state.request_composition();
    } else if !outcome.queued.is_empty() {
        if work.render_composition {
            // This deadline remains a no-vblank fallback. Physical frame
            // retirement replaces it with the DRM vblank clock.
            frame_state.composition_rendered(now);
        }
    } else if !outcome.retry.is_empty() || !outcome.busy.is_empty() {
        if work.advance_main {
            frame_state.application_advanced(now);
        }
    } else {
        if work.render_composition {
            frame_state.composition_rendered(now);
        }
        frame_state.presented();
    }
}

fn primary_output_index(
    outputs: impl IntoIterator<Item = crate::OutputId>,
    primary: crate::OutputId,
) -> Option<usize> {
    outputs.into_iter().position(|output| output == primary)
}

fn physical_scene_ready(frame_state: &FrameState, now: Instant) -> bool {
    // Smithay can request Bevy composition for swapchain repair or a software
    // cursor, even without new composition damage. Pending surface snapshots
    // must pass ingress before that render consumes staged DMA-BUFs.
    (!frame_state.update_dirty() || frame_state.update_due(now))
        && (!frame_state.composition_dirty() || frame_state.composition_due(now))
}

pub(super) fn run(
    bootstrap: DrmRuntimeBootstrap,
    options: RunOptions,
    signals: Signals,
    mut application: Box<dyn ApplicationHost>,
    client_bridge: crate::server::WaylandClientBridge,
    adapters: Vec<ClientRuntimeAdapter>,
    wake_sources: Vec<crate::host::ClientRuntimeWakeSource>,
) -> Result<()> {
    let DrmRuntimeBootstrap {
        session,
        session_notifier,
        drm_notifier,
        output_manager,
        render_state,
        selected_outputs,
        dmabuf_capabilities,
        dmabuf_sources,
        dmabuf_release_source,
    } = bootstrap;
    let started_at = Instant::now();
    let mut runtime = NativeRuntime::prepare(RuntimeSetup {
        xwayland: options.xwayland,
        server: ServerOptions {
            initial_toplevel_size: None,
            started_at,
            seat_name: "weld-seat0",
            outputs: selected_outputs
                .iter()
                .map(|output| output.definition.clone())
                .collect(),
            dmabuf_capabilities: dmabuf_capabilities.as_ref(),
            dmabuf_sources,
            socket_name: options.socket_name.as_deref(),
            keyboard_repeat_mode: options
                .keyboard_repeat_mode
                .unwrap_or(crate::input::KeyboardRepeatMode::Client),
        },
        releases: dmabuf_release_source,
        bridge: client_bridge,
        adapters,
        wakes: wake_sources,
        signals,
        shutdown_event: || HostEvent::Exit,
    })?;
    let mut desktop = PhysicalDesktop::new(
        output_manager,
        render_state,
        &selected_outputs,
        &runtime.state.data.server,
    )?;
    runtime.state.data.server.enable_session_lock();
    runtime
        .state
        .data
        .server
        .enable_gamma_control(desktop.gamma_capabilities());

    let session_events = runtime.state.data.events.clone();
    runtime
        .event_loop
        .handle()
        .insert_source(session_notifier, move |event, _, _| {
            session_events.push_back(HostEvent::Session(event));
        })
        .map_err(|_| anyhow!("failed to register libseat notifications"))?;
    let drm_events = runtime.state.data.events.clone();
    runtime
        .event_loop
        .handle()
        .insert_source(drm_notifier, move |event, metadata, _| {
            drm_events.push_back(HostEvent::Drm {
                event,
                metadata: *metadata,
            });
        })
        .map_err(|_| anyhow!("failed to register DRM notifications"))?;

    let seat_name = session.seat();
    let mut libinput_context =
        Libinput::new_with_udev::<LibinputSessionInterface<_>>(session.clone().into());
    libinput_context
        .udev_assign_seat(&seat_name)
        .map_err(|_| anyhow!("failed to assign libinput to seat {seat_name}"))?;
    let input_events = runtime.state.data.events.clone();
    runtime
        .event_loop
        .handle()
        .insert_source(
            LibinputInputBackend::new(libinput_context.clone()),
            move |event, _, _| input_events.push_back(HostEvent::Input(event)),
        )
        .map_err(|_| anyhow!("failed to register libinput"))?;

    let current_configurations = selected_outputs
        .iter()
        .map(|output| output.configuration)
        .collect::<Vec<_>>();
    let topology = OutputTopology::new(OutputLayout::new(1, current_configurations.clone())?);
    let input = LibinputAdapter::new(topology);
    let initial_input = input.initial_event();
    runtime
        .state
        .data
        .server
        .dispatch_desktop_drag_input(&initial_input);
    if application
        .enqueue_input_event(initial_input.clone())
        .forward
    {
        runtime
            .state
            .clients
            .dispatch_unconsumed_input(initial_input.into_runtime());
        runtime.state.data.server.apply_pending_client_work();
    }
    desktop.set_cursor_position(input.pointer_position());

    if let Some(configuration) = runtime
        .state
        .data
        .server
        .apply_cursor_update(application.take_cursor_update())
    {
        desktop.set_cursor_configuration(configuration)?;
    }
    runtime.state.children.environment = options.client_environment;
    if let Some(requests) = options.launch_requests {
        runtime.add_launch_requests(requests)?;
    }
    if let Some(requests) = options.drag_requests {
        runtime.add_drag_requests(requests)?;
    }
    let child_requested = runtime
        .state
        .children
        .spawn_requested(&runtime.state.data.server, &options.client)?;
    let pending_capture = options
        .screenshot
        .map(|path| PendingCapture::startup(path, child_requested));
    let fastest_interval = selected_outputs
        .iter()
        .map(|output| output.frame_interval)
        .min()
        .context("DRM startup contains no output frame interval")?;
    let frame_state = FrameState::with_interval(fastest_interval);
    let presentation_schedule = PresentationSchedule::new(
        selected_outputs
            .iter()
            .map(|output| (output.id, output.frame_interval)),
    );
    let output_layout_revision = 1_u64;
    let target = if session.is_active() {
        SessionTarget::ActivePhysical
    } else {
        SessionTarget::InactiveOwned
    };
    let owned_request = selected_outputs
        .iter()
        .map(|output| CompositionOutputRequest {
            output: output.id,
            destination: CompositionDestination::Owned,
        })
        .collect::<Vec<_>>();
    let owned_frames = Vec::with_capacity(selected_outputs.len());
    let input_pending = false;
    let next_input_update = Instant::now();
    let next_remote_service = Instant::now();
    let last_vblank_at = None;
    let output_vblank_at = HashMap::new();
    let output_vblank_sequence = HashMap::new();
    let frame_callbacks = FrameCallbackState::default();
    let exit_requested = false;

    info!(
        socket = ?runtime.state.data.server.socket_name,
        outputs = selected_outputs.len(),
        primary = %selected_outputs[0].head.name(),
        "Weld DRM compositor is ready"
    );
    let driver = DrmDriver {
        session,
        desktop,
        selected_outputs,
        libinput_context,
        current_configurations,
        input,
        pending_capture,
        fastest_interval,
        frame_state,
        presentation_schedule,
        output_layout_revision,
        target,
        owned_request,
        owned_frames,
        input_pending,
        next_input_update,
        next_remote_service,
        last_vblank_at,
        output_vblank_at,
        output_vblank_sequence,
        frame_callbacks,
        exit_requested,
        started_at,
        remote_debug_enabled: options.remote_debug_enabled,
        session_locked: false,
    };
    runtime.run(
        RuntimeIntegration::Native {
            application,
            driver: Box::new(driver),
        },
        fastest_interval,
    )
}

struct DrmDriver {
    session: smithay::backend::session::libseat::LibSeatSession,
    desktop: PhysicalDesktop,
    selected_outputs: Vec<super::output::SelectedOutput>,
    libinput_context: Libinput,
    current_configurations: Vec<OutputConfiguration>,
    input: LibinputAdapter,
    pending_capture: Option<PendingCapture>,
    fastest_interval: std::time::Duration,
    frame_state: FrameState,
    presentation_schedule: PresentationSchedule,
    output_layout_revision: u64,
    target: SessionTarget,
    owned_request: Vec<CompositionOutputRequest>,
    owned_frames: Vec<CompositionOutputFrame>,
    input_pending: bool,
    next_input_update: Instant,
    next_remote_service: Instant,
    last_vblank_at: Option<Instant>,
    output_vblank_at: HashMap<crate::OutputId, Instant>,
    output_vblank_sequence: HashMap<crate::OutputId, u32>,
    frame_callbacks: FrameCallbackState,
    exit_requested: bool,
    started_at: Instant,
    remote_debug_enabled: bool,
    session_locked: bool,
}

impl DrmDriver {
    fn dispatch_desktop_input(
        &mut self,
        state: &mut HostState<HostEvent>,
        app: &mut dyn ApplicationHost,
        event: RawSeatEvent,
    ) {
        let route = state.clients.active_pointer_route();
        let mut event = state.data.server.constrain_local_input(event, route);
        if state.data.server.dispatch_desktop_drag_input(&event) {
            self.input_pending |= state.data.server.kill_selection_pending();
            return;
        }
        if let RawSeatEventKind::PointerMotion { position, .. } = &mut event.event {
            *position = self.input.set_pointer_position(*position);
            let touched = self.desktop.set_cursor_position(*position);
            for output_id in touched {
                self.presentation_schedule.request_present(output_id);
            }
            self.frame_state.request_present();
        }
        let disposition = app.enqueue_input_event(event.clone());
        state
            .data
            .server
            .suppress_local_modifiers(app.suppressed_local_modifiers());
        if disposition.forward {
            state
                .clients
                .dispatch_unconsumed_input(event.into_runtime());
            state.data.server.apply_pending_client_work();
        }
        if disposition.wake_policy {
            self.input_pending = true;
        }
    }
}

impl NativeDriver<HostEvent> for DrmDriver {
    fn prepare_dispatch(
        &mut self,
        state: &mut HostState<HostEvent>,
        app: &mut dyn ApplicationHost,
    ) -> Result<bool> {
        self.input
            .update_keyboard_leds(state.data.server.keyboard_leds());
        if let Some(event) = state
            .data
            .server
            .take_pointer_warp(state.clients.active_pointer_route())
        {
            self.dispatch_desktop_input(state, app, event);
        }
        if !crate::runtime::finish_capture(&mut self.pending_capture, app)? {
            return Ok(false);
        }
        if let Some(settings) = app.take_pointer_device_settings() {
            self.input.configure_devices(settings);
        }
        let now = Instant::now();
        if self.input_pending && now >= self.next_input_update {
            self.frame_state.request_update();
        }
        Ok(!self.exit_requested)
    }
    fn timeout(&self, now: Instant) -> std::time::Duration {
        let mut timeout = drm_input_timeout(
            &self.frame_state,
            self.input_pending,
            self.next_input_update,
            now,
        );
        if self.target == SessionTarget::ActivePhysical
            && physical_scene_ready(&self.frame_state, now)
            && let Some(presentation_timeout) = self.presentation_schedule.timeout(now)
        {
            timeout = timeout.min(presentation_timeout);
        }
        timeout
    }
    fn dispatched(
        &mut self,
        state: &mut HostState<HostEvent>,
        application: &mut dyn ApplicationHost,
    ) -> Result<()> {
        while let Some(event) = state.data.events.pop_front() {
            match event {
                HostEvent::Exit => self.exit_requested = true,
                HostEvent::Session(SessionEvent::PauseSession) => {
                    tracing::debug!(target: "weld_render_state", "DRM session paused; composing to owned targets");
                    self.target = SessionTarget::InactiveOwned;
                    state.data.server.cancel_file_drag();
                    for event in self.input.cancel_active_input().into_iter().flatten() {
                        let event = state.data.server.resolve_input(event);
                        if state.data.server.dispatch_lock_input(&event) {
                            continue;
                        }
                        if state.data.server.dispatch_desktop_drag_input(&event) {
                            continue;
                        }
                        let disposition = application.enqueue_input_event(event.clone());
                        state
                            .data
                            .server
                            .suppress_local_modifiers(application.suppressed_local_modifiers());
                        if disposition.forward {
                            state
                                .clients
                                .dispatch_unconsumed_input(event.into_runtime());
                            state.data.server.apply_pending_client_work();
                        }
                    }
                    let focus_lost = RawSeatEvent::new(
                        RawSeatEventKind::HostFocusLost,
                        self.input.last_event_time_msec(),
                    );
                    let focus_lost = state.data.server.resolve_input(focus_lost);
                    state.data.server.dispatch_desktop_drag_input(&focus_lost);
                    if !state.data.server.dispatch_lock_input(&focus_lost) {
                        let _ = application.enqueue_input_event(focus_lost.clone());
                        state
                            .clients
                            .dispatch_unconsumed_input(focus_lost.into_runtime());
                    }
                    state.data.server.apply_pending_client_work();
                    self.libinput_context.suspend();
                    self.desktop.restore_gamma();
                    let releases = self.desktop.pause();
                    state.data.server.complete_scanout_releases(releases);
                }
                HostEvent::Session(SessionEvent::ActivateSession) => {
                    tracing::debug!(target: "weld_render_state", "DRM session activated; restoring physical presentation");
                    self.libinput_context
                        .resume()
                        .map_err(|_| anyhow!("failed to resume libinput after VT activation"))?;
                    self.desktop.activate()?;
                    state.data.server.reapply_gamma();
                    self.presentation_schedule.activate_all();
                    self.target = SessionTarget::ActivePhysical;
                    state
                        .data
                        .server
                        .dispatch_desktop_drag_input(&self.input.initial_event());
                    if !state.data.server.session_locked() {
                        application.restore_input_focus();
                    }
                    self.frame_state.request_composition();
                }
                HostEvent::Drm {
                    event: DrmEvent::VBlank(crtc),
                    metadata,
                } => {
                    let vblank_at = Instant::now();
                    let sequence = metadata.as_ref().map(|event| event.sequence);
                    let retired = self
                        .desktop
                        .retire(crtc, metadata, &mut state.data.server)?;
                    if let Some((output, retired)) = retired {
                        state
                            .data
                            .server
                            .lock_frame_presented(output, retired.lock_generation);
                        let sequence_delta = sequence
                            .zip(self.output_vblank_sequence.get(&output).copied())
                            .map(|(current, previous)| current.wrapping_sub(previous));
                        let wall_interval = self
                            .output_vblank_at
                            .get(&output)
                            .map(|previous| vblank_at.saturating_duration_since(*previous));
                        self.presentation_schedule
                            .retired(output, retired.deferred_present);
                        match self.target {
                            SessionTarget::ActivePhysical => {
                                self.frame_state.physical_frame_retired();
                                if self.input_pending {
                                    self.frame_state.request_update();
                                    self.next_input_update = vblank_at + self.fastest_interval;
                                }
                            }
                            SessionTarget::InactiveOwned => self.frame_state.presented(),
                        }
                        if retired.deferred_present {
                            self.frame_state.request_present();
                        }
                        tracing::trace!(
                            target: "weld_drm_pacing",
                            ?output,
                            ?sequence,
                            ?sequence_delta,
                            wall_interval_micros = ?wall_interval.map(|interval| interval.as_micros()),
                            deferred_present = retired.deferred_present,
                            "retired physical frame"
                        );
                        self.output_vblank_at.insert(output, vblank_at);
                        if let Some(sequence) = sequence {
                            self.output_vblank_sequence.insert(output, sequence);
                        }
                    } else {
                        tracing::trace!(
                            target: "weld_drm_pacing",
                            ?crtc,
                            ?sequence,
                            "ignored vblank for an unknown or stale CRTC"
                        );
                    }
                    self.last_vblank_at = Some(vblank_at);
                }
                HostEvent::Drm {
                    event: DrmEvent::Error(error),
                    ..
                } => return Err(error).context("Smithay DRM notifier failed"),
                HostEvent::Input(event) => {
                    for event in self.input.convert(event).into_iter().flatten() {
                        let event = state.data.server.resolve_input(event);
                        if state.data.server.session_locked()
                            && let Some(vt) = lock_terminal_switch(&event)
                        {
                            if let Err(error) = self.session.change_vt(vt) {
                                warn!(%error, vt, "could not switch terminal; retaining session lock");
                            }
                            continue;
                        }
                        if state.data.server.dispatch_lock_input(&event) {
                            continue;
                        }
                        self.dispatch_desktop_input(state, application, event);
                    }
                }
            }
        }

        if self.target == SessionTarget::ActivePhysical {
            self.desktop.service_gamma(&mut state.data.server);
        }
        Ok(())
    }
    fn client_demand(&mut self, demand: CompositionDemand) {
        match demand {
            CompositionDemand::Deferred => return,
            CompositionDemand::Content => self.frame_state.request_content(),
            CompositionDemand::Ordinary => self.frame_state.request_composition(),
            CompositionDemand::Settle => self.frame_state.request_settled_composition(),
        }
        self.presentation_schedule.request_composition_all();
    }
    fn policy_frame(
        &mut self,
        state: &mut HostState<HostEvent>,
        application: &mut dyn ApplicationHost,
    ) -> PolicyFrame {
        let locked = state.data.server.session_locked();
        if locked && !self.session_locked {
            // Clear shell-held shortcuts and interactions before password input.
            let _ = application.enqueue_input_event(RawSeatEvent::new(
                RawSeatEventKind::HostFocusLost,
                self.input.last_event_time_msec(),
            ));
        }
        self.session_locked = locked;
        if state.data.server.take_lock_redraw() {
            self.frame_state.request_composition();
            self.presentation_schedule.request_composition_all();
            self.desktop.request_all_compositions();
        }
        if state.data.server.take_lock_focus_restore() {
            self.desktop
                .set_cursor_position(self.input.pointer_position());
            application.restore_input_focus();
        }
        self.desktop
            .capture_cached_outputs(&mut state.data.server, &state.capture_worker);
        if state.data.server.output_capture_needs_composition() {
            self.frame_state.request_composition();
        }
        if !locked && state.data.server.presentation_requested() {
            match self.target {
                SessionTarget::ActivePhysical => {
                    self.frame_state.request_present();
                    self.presentation_schedule.request_present_all();
                }
                SessionTarget::InactiveOwned => self.frame_state.request_composition(),
            }
        }
        let now = Instant::now();
        if self.remote_debug_enabled && now >= self.next_remote_service {
            application.service_remote_debug();
            self.next_remote_service = now + crate::runtime::REMOTE_DEBUG_MAINTENANCE_INTERVAL;
        }
        PolicyFrame {
            now,
            work: iteration_work(
                self.frame_state.update_due(now),
                self.frame_state.composition_due(now),
            ),
            redraw: false,
            input_time: self.started_at.elapsed().as_millis() as u32,
        }
    }
    fn apply_native_effects(
        &mut self,
        state: &mut HostState<HostEvent>,
        application: &mut dyn ApplicationHost,
        frame: &mut PolicyFrame,
    ) -> Result<bool> {
        let now = frame.now;
        self.input_pending = false;
        self.next_input_update = match self.target {
            SessionTarget::ActivePhysical => self
                .last_vblank_at
                .map(|vblank| (vblank + self.fastest_interval).max(now))
                .unwrap_or(now + self.fastest_interval),
            SessionTarget::InactiveOwned => now + self.fastest_interval,
        };
        if let Some(settings) = application.take_output_settings() {
            super::output::warn_unmatched_outputs(
                &settings,
                self.selected_outputs.iter().map(|output| &output.head),
            );
            let scales = self.selected_outputs.iter().map(|output| {
                (
                    output.id,
                    settings
                        .scale_for(output.head.name(), output.head.monitor_identifier())
                        .unwrap_or(output.default_scale),
                )
            });
            match super::output::rescale_outputs(&self.current_configurations, scales) {
                Ok(candidate) if candidate != self.current_configurations => {
                    self.output_layout_revision = self.output_layout_revision.saturating_add(1);
                    let result = OutputScaleUpdate {
                        selected: &self.selected_outputs,
                        current: &mut self.current_configurations,
                        layout_revision: self.output_layout_revision,
                        desktop: &mut self.desktop,
                        server: &mut state.data.server,
                        application,
                        input: &mut self.input,
                        clients: &mut state.clients,
                    }
                    .publish(candidate);
                    match result {
                        Ok(()) => {
                            self.frame_state.request_composition();
                            self.presentation_schedule.request_composition_all();
                        }
                        Err(error) => {
                            warn!(%error, "output preferences rejected; retaining current output geometry")
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(%error, "output preferences rejected; retaining current output geometry")
                }
            }
        }
        if let Some(configuration) = state
            .data
            .server
            .apply_cursor_update(application.take_cursor_update())
        {
            self.desktop.set_cursor_configuration(configuration)?;
            self.presentation_schedule.request_present_all();
            self.frame_state.request_present();
        }
        for command in application.take_host_commands() {
            match state.children.apply(&state.data.server, command)? {
                HostCommandEffect::Continue => {}
                HostCommandEffect::Exit => self.exit_requested = true,
                HostCommandEffect::AdjustOutputScale(adjustment) => {
                    let output = self.input.output_at_pointer().or_else(|| {
                        self.current_configurations
                            .iter()
                            .find(|output| output.is_primary())
                            .map(|output| output.id())
                    });
                    let scale = output.and_then(|output| {
                        self.current_configurations
                            .iter()
                            .find(|configuration| configuration.id() == output)
                            .and_then(|configuration| configuration.scale().adjust(adjustment))
                            .map(|scale| (output, scale))
                    });
                    if let Some((output, scale)) = scale {
                        self.output_layout_revision = self.output_layout_revision.saturating_add(1);
                        OutputScaleUpdate {
                            selected: &self.selected_outputs,
                            current: &mut self.current_configurations,
                            layout_revision: self.output_layout_revision,
                            desktop: &mut self.desktop,
                            server: &mut state.data.server,
                            application,
                            input: &mut self.input,
                            clients: &mut state.clients,
                        }
                        .apply(output, scale)?;
                        self.frame_state.request_composition();
                        self.presentation_schedule.request_composition_all();
                    }
                }
                HostCommandEffect::MatchOutputPhysicalScale => {
                    let target_configuration = self
                        .input
                        .output_at_pointer()
                        .and_then(|id| {
                            self.current_configurations
                                .iter()
                                .copied()
                                .find(|output| output.id() == id)
                        })
                        .or_else(|| {
                            self.current_configurations
                                .iter()
                                .copied()
                                .find(|output| output.is_primary())
                        });
                    let matched = target_configuration.and_then(|target_configuration| {
                        self.current_configurations
                            .iter()
                            .copied()
                            .filter(|reference| reference.id() != target_configuration.id())
                            .find_map(|reference| {
                                super::output::scale_matching_physical_density(
                                    target_configuration,
                                    reference,
                                )
                                .map(|scale| (target_configuration.id(), scale))
                            })
                    });
                    if let Some((output, scale)) = matched {
                        self.output_layout_revision = self.output_layout_revision.saturating_add(1);
                        OutputScaleUpdate {
                            selected: &self.selected_outputs,
                            current: &mut self.current_configurations,
                            layout_revision: self.output_layout_revision,
                            desktop: &mut self.desktop,
                            server: &mut state.data.server,
                            application,
                            input: &mut self.input,
                            clients: &mut state.clients,
                        }
                        .apply(output, scale)?;
                        self.frame_state.request_composition();
                        self.presentation_schedule.request_composition_all();
                    } else {
                        warn!("physical scale matching needs two measured outputs");
                    }
                }
            }
        }
        if let Some(vt) = application.take_virtual_terminal_switch_request() {
            self.target = SessionTarget::InactiveOwned;
            self.session
                .change_vt(vt)
                .with_context(|| format!("failed to switch to VT {vt}"))?;
        }
        state.data.server.flush_pending_resizes();
        if application.should_exit() {
            self.exit_requested = true;
        }
        Ok(true)
    }
    fn present(
        &mut self,
        state: &mut HostState<HostEvent>,
        application: &mut dyn ApplicationHost,
        frame: PolicyFrame,
    ) -> Result<bool> {
        let now = frame.now;
        // Client feedback is device/transport paced, independent of Bevy ticks.
        if !state.data.server.session_locked()
            && let Some(image) = state.data.server.take_cursor_image(&state.clients)
        {
            self.desktop.set_cursor_image(image)?;
            self.presentation_schedule.request_present_all();
            self.frame_state.request_present();
        }

        let capture_ready = self.pending_capture.as_ref().is_some_and(|capture| {
            capture.task.is_none()
                && (!capture.wait_for_client
                    || application
                        .composition()
                        .is_some_and(|composition| composition.has_surface_frame()))
        });
        let mut capture_forced_owned = false;
        if state.data.server.session_locked() {
            if let Some(capture) = self.pending_capture.take()
                && let Some(id) = capture.remote_request_id
                && let Some(composition) = application.composition()
            {
                composition.complete_capture(id, Err("session is locked".to_owned()));
            }
            if frame.work.render_composition {
                self.desktop.request_all_compositions();
                self.presentation_schedule.request_composition_all();
            }
        } else if frame.work.render_composition {
            self.frame_callbacks
                .apply(FrameCallbackEvent::CompositionScheduled(
                    state.data.server.presentation_demand(),
                ));
            match composition_route(self.target, capture_ready) {
                CompositionRoute::Owned {
                    complete_callbacks,
                    capture,
                } => {
                    application
                        .composition()
                        .context("native presenter requires local composition")?
                        .render_outputs(&self.owned_request, &mut self.owned_frames)?;
                    let primary = self.selected_outputs[0].id;
                    let frame_index = primary_output_index(
                        self.owned_frames.iter().map(|frame| frame.output),
                        primary,
                    )
                    .context("owned DRM composition returned no primary frame")?;
                    let frame = &self.owned_frames[frame_index];
                    if complete_callbacks && state.data.server.presentation_requested() {
                        crate::runtime::callbacks::stage_callback_batch(
                            &mut state.callbacks,
                            &mut state.data.server,
                            [],
                        );
                    }
                    for output in &self.owned_frames {
                        self.desktop.capture_protocol_output(
                            &mut state.data.server,
                            output,
                            &state.capture_worker,
                        );
                    }
                    if capture && capture_ready {
                        let capture = self
                            .pending_capture
                            .as_mut()
                            .context("ready capture request disappeared")?;
                        let result = self.desktop.capture_owned(
                            &frame.frame,
                            &capture.path,
                            &state.capture_worker,
                        )?;
                        capture.task = Some(result);
                    }
                    capture_forced_owned = capture && self.target == SessionTarget::ActivePhysical;
                }
                CompositionRoute::Physical => {
                    let sole_committed = if frame.work.advance_main {
                        state.data.server.clear_committed_surfaces();
                        None
                    } else {
                        state.data.server.take_sole_committed_surface()
                    };
                    self.desktop
                        .request_compositions_for_content(sole_committed);
                    self.presentation_schedule.request_composition_all();
                }
            }
        }
        let due_outputs = self.presentation_schedule.due_outputs(now);
        let physical_due = self.target == SessionTarget::ActivePhysical
            && !capture_forced_owned
            && physical_scene_ready(&self.frame_state, now)
            && !due_outputs.is_empty();
        if capture_forced_owned {
            self.frame_state.composition_rendered(now);
            self.frame_state.presented();
            self.frame_state.request_composition();
        } else if physical_due {
            let stage_callbacks = self.frame_callbacks.can_stage();
            let vblank_phases = due_outputs
                .iter()
                .filter_map(|output| {
                    self.output_vblank_at
                        .get(output)
                        .map(|vblank| (*output, now.saturating_duration_since(*vblank)))
                })
                .collect::<HashMap<_, _>>();
            let outcome = self.desktop.render(
                &due_outputs,
                application
                    .composition()
                    .context("DRM presenter requires local composition")?,
                FrameDelivery {
                    server: &mut state.data.server,
                    callbacks: &mut state.callbacks,
                    capture_worker: &state.capture_worker,
                },
                &vblank_phases,
                stage_callbacks,
            )?;
            let unavailable_outputs = self.desktop.unavailable_output_ids().collect::<Vec<_>>();
            self.presentation_schedule.unavailable(&unavailable_outputs);
            self.presentation_schedule.queued(&outcome.queued);
            self.presentation_schedule
                .completed_without_queue(&outcome.empty, now);
            self.presentation_schedule
                .retry_after_interval(&outcome.retry, now);
            apply_physical_outcome(
                outcome,
                frame.work,
                now,
                &mut self.frame_state,
                &mut self.target,
            );
        } else if frame.work.render_composition {
            self.frame_state.composition_rendered(now);
            self.frame_state.presented();
        } else if frame.work.advance_main {
            self.frame_state.application_advanced(now);
        }
        self.frame_callbacks.apply(FrameCallbackEvent::FrameSettled(
            state.data.server.presentation_demand(),
        ));

        if frame.redraw {
            self.frame_state.request_composition();
            self.presentation_schedule.request_composition_all();
        }
        if self.pending_capture.is_none()
            && let Some(request) = application
                .composition()
                .context("native presenter requires local composition")?
                .take_capture_request()
        {
            if state.data.server.session_locked() {
                if let Some(composition) = application.composition() {
                    composition
                        .complete_capture(request.request_id, Err("session is locked".to_owned()));
                }
            } else {
                self.pending_capture =
                    Some(PendingCapture::remote(request.request_id, request.path));
                self.frame_state.request_composition();
            }
        }
        if self
            .pending_capture
            .as_ref()
            .is_some_and(|capture| capture.deadline <= Instant::now())
        {
            let capture = self
                .pending_capture
                .take()
                .context("pending capture disappeared")?;
            let error = "screenshot timed out before an owned frame was available".to_owned();
            if let Some(request_id) = capture.remote_request_id {
                application
                    .composition()
                    .context("native presenter requires local composition")?
                    .complete_capture(request_id, Err(error));
            } else {
                bail!("startup {error}");
            }
        }
        Ok(true)
    }
    fn reap_before_flush(&self) -> bool {
        true
    }
    fn after_flush(&mut self, _: &mut HostState<HostEvent>) -> Result<bool> {
        Ok(!self.exit_requested)
    }
    fn shutdown(&mut self) {
        if self.target == SessionTarget::ActivePhysical {
            self.desktop.restore_gamma();
        }
        let _ = self.desktop.pause();
    }
}

struct OutputScaleUpdate<'a> {
    selected: &'a [super::output::SelectedOutput],
    current: &'a mut Vec<OutputConfiguration>,
    layout_revision: u64,
    desktop: &'a mut PhysicalDesktop,
    server: &'a mut ServerState,
    application: &'a mut dyn HostPolicy,
    input: &'a mut LibinputAdapter,
    clients: &'a mut ClientRuntime,
}

impl OutputScaleUpdate<'_> {
    fn apply(self, output_id: crate::OutputId, scale: OutputScale) -> Result<()> {
        let candidate = super::output::rescale_outputs(self.current, [(output_id, scale)])?;
        self.publish(candidate)
    }

    fn publish(self, candidate: Vec<OutputConfiguration>) -> Result<()> {
        let topology =
            OutputTopology::new(OutputLayout::new(self.layout_revision, candidate.clone())?);
        let metrics = candidate
            .iter()
            .copied()
            .map(|configuration| {
                let selected = self
                    .selected
                    .iter()
                    .find(|selected| selected.id == configuration.id())
                    .context("configured output is not backed by DRM")?;
                let metrics =
                    super::output::metrics_for_configuration(configuration, selected.mode)?;
                Ok((
                    configuration.id(),
                    metrics,
                    (
                        super::output::logical_coordinate(configuration.position().x)?,
                        super::output::logical_coordinate(configuration.position().y)?,
                    ),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        self.desktop.update_configurations(&candidate)?;
        for (id, metrics, position) in metrics {
            self.server.update_output_metrics(id, metrics, position);
        }
        *self.current = candidate;
        self.application.update_output_topology(self.current);
        if let Some(event) = self.input.update_output_topology(topology)
            && !self.server.dispatch_lock_input(&event)
            && !self.server.dispatch_desktop_drag_input(&event)
            && self.application.enqueue_input_event(event.clone()).forward
        {
            self.clients.dispatch_unconsumed_input(event.into_runtime());
            self.server.apply_pending_client_work();
        }
        self.desktop
            .set_cursor_position(self.input.pointer_position());
        self.desktop.request_all_compositions();
        info!(scales = ?self.current.iter().map(|output| (output.id(), output.scale().value())).collect::<Vec<_>>(), "updated output scales");
        Ok(())
    }
}

fn drm_input_timeout(
    frame_state: &FrameState,
    input_pending: bool,
    next_input_update: Instant,
    now: Instant,
) -> std::time::Duration {
    let mut timeout = frame_state.composition_timeout(now);
    // Only cap the timeout while waiting for `next_input_update` to arrive so
    // `prepare_dispatch` can mark `frame_state` dirty. Once `now >= next_input_update`,
    // `frame_state.composition_timeout(now)` already sleeps until `next_composition`
    // without busy-spinning at `Duration::ZERO`.
    if input_pending && now < next_input_update {
        timeout = timeout.min(next_input_update.saturating_duration_since(now));
    }
    timeout
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crate::runtime::{FrameState, IterationWork};

    use super::{
        CompositionRoute, FrameCallbackEvent, FrameCallbackState, PhysicalRenderOutcome,
        PresentationSchedule, SessionTarget, apply_physical_outcome, composition_route,
        physical_scene_ready, primary_output_index,
    };

    #[test]
    fn lock_preserves_only_ctrl_alt_function_key_terminal_switches() {
        use crate::input::{KeyboardKeyState, LinuxKeycode, RawSeatEvent, RawSeatEventKind};
        let event = |code, state, control, alt| {
            RawSeatEvent::new(
                RawSeatEventKind::Keyboard {
                    keycode: LinuxKeycode(code),
                    logical_key: None,
                    state,
                },
                1,
            )
            .with_modifiers(weld_input::SeatModifiers {
                control,
                alt,
                shift: false,
                super_key: false,
            })
        };
        for (code, tty) in (59..=68).zip(1..=10).chain([(87, 11), (88, 12)]) {
            assert_eq!(
                super::lock_terminal_switch(&event(code, KeyboardKeyState::Pressed, true, true)),
                Some(tty)
            );
            assert_eq!(
                super::lock_terminal_switch(&event(code, KeyboardKeyState::Released, true, true)),
                None
            );
            assert_eq!(
                super::lock_terminal_switch(&event(code, KeyboardKeyState::Pressed, false, true)),
                None
            );
        }
        assert_eq!(
            super::lock_terminal_switch(&event(30, KeyboardKeyState::Pressed, true, true)),
            None
        );
    }

    #[test]
    fn physical_redraw_waits_for_queued_surface_ingress() {
        let now = Instant::now();
        let interval = Duration::from_millis(16);
        let mut frame_state = FrameState::with_interval(interval);
        frame_state.composition_rendered(now);
        frame_state.presented();
        let output = crate::OutputId::new(1);
        let mut schedule = PresentationSchedule::new([(output, interval)]);

        // A client commit stages a new buffer before the next application tick.
        frame_state.request_composition();
        schedule.request_composition_all();
        let early = now + Duration::from_millis(1);
        assert_eq!(schedule.due_outputs(early), [output]);
        assert!(!frame_state.update_due(early));
        assert!(!physical_scene_ready(&frame_state, early));
        assert_eq!(
            frame_state.composition_timeout(early),
            Duration::from_millis(15)
        );

        // The same demand remains pending until policy can apply its snapshot.
        let due = now + interval;
        assert!(frame_state.update_due(due));
        assert!(physical_scene_ready(&frame_state, due));
        assert_eq!(schedule.due_outputs(due), [output]);

        // An earlier vblank opens the policy tick immediately.
        frame_state.physical_frame_retired();
        assert!(frame_state.update_due(early));
        assert!(physical_scene_ready(&frame_state, early));
    }

    #[test]
    fn clean_scene_allows_cursor_presentation_between_application_ticks() {
        let now = Instant::now();
        let mut frame_state = FrameState::with_interval(Duration::from_millis(16));
        frame_state.composition_rendered(now);
        frame_state.presented();
        frame_state.request_present();

        assert!(!frame_state.update_due(now + Duration::from_millis(1)));
        assert!(physical_scene_ready(
            &frame_state,
            now + Duration::from_millis(1)
        ));
    }

    #[test]
    fn composition_route_keeps_physical_presentation_except_for_owned_work() {
        assert_eq!(
            composition_route(SessionTarget::ActivePhysical, false),
            CompositionRoute::Physical
        );
        assert_eq!(
            composition_route(SessionTarget::ActivePhysical, true),
            CompositionRoute::Owned {
                complete_callbacks: false,
                capture: true,
            }
        );
        assert_eq!(
            composition_route(SessionTarget::InactiveOwned, false),
            CompositionRoute::Owned {
                complete_callbacks: true,
                capture: false,
            }
        );
    }

    #[test]
    fn primary_capture_selection_does_not_depend_on_frame_order() {
        let primary = crate::OutputId::new(1);
        let outputs = [crate::OutputId::new(2), primary];
        assert_eq!(primary_output_index(outputs, primary), Some(1));
    }

    #[test]
    fn frame_callbacks_wait_for_composition_and_remain_ready_until_staged() {
        use crate::server::PresentationDemand;

        let mut state = FrameCallbackState::default();
        state.apply(FrameCallbackEvent::FrameSettled(
            PresentationDemand::Requested,
        ));
        assert!(!state.can_stage());

        state.apply(FrameCallbackEvent::CompositionScheduled(
            PresentationDemand::Requested,
        ));
        assert!(state.can_stage());
        state.apply(FrameCallbackEvent::FrameSettled(
            PresentationDemand::Requested,
        ));
        assert!(state.can_stage());

        state.apply(FrameCallbackEvent::FrameSettled(PresentationDemand::Idle));
        assert!(!state.can_stage());
    }

    #[test]
    fn busy_physical_output_paces_main_without_discarding_composition() {
        let mut frame_state = FrameState::with_interval(Duration::from_millis(16));
        let mut target = SessionTarget::ActivePhysical;
        apply_physical_outcome(
            PhysicalRenderOutcome {
                busy: vec![crate::OutputId::new(1)],
                ..Default::default()
            },
            IterationWork {
                advance_main: true,
                render_composition: true,
            },
            Instant::now(),
            &mut frame_state,
            &mut target,
        );

        assert_eq!(target, SessionTarget::ActivePhysical);
        assert!(!frame_state.update_dirty());
        assert!(frame_state.composition_dirty());
        assert!(frame_state.present_needed());
    }

    #[test]
    fn inactive_physical_output_routes_pending_work_to_owned_composition() {
        let mut frame_state = FrameState::with_interval(Duration::from_millis(16));
        let mut target = SessionTarget::ActivePhysical;
        apply_physical_outcome(
            PhysicalRenderOutcome {
                inactive: true,
                ..Default::default()
            },
            IterationWork {
                advance_main: true,
                render_composition: true,
            },
            Instant::now(),
            &mut frame_state,
            &mut target,
        );

        assert_eq!(target, SessionTarget::InactiveOwned);
        assert!(frame_state.update_dirty());
        assert!(frame_state.composition_dirty());
        assert!(frame_state.present_needed());
    }

    #[test]
    fn pending_input_after_next_input_update_waits_for_frame_deadline_without_spinning() {
        let interval = Duration::from_millis(16);
        let mut frame_state = FrameState::with_interval(interval);
        let t0 = Instant::now();
        frame_state.application_advanced(t0);
        // Simulate prepare_dispatch marking update_dirty once now >= next_input_update.
        frame_state.request_update();

        let now = t0 + Duration::from_millis(5);
        let stale_next_input = t0;
        let timeout = super::drm_input_timeout(&frame_state, true, stale_next_input, now);
        assert_eq!(
            timeout,
            Duration::from_millis(11),
            "stale next_input_update must not clamp timeout to zero while waiting for next_composition"
        );

        let future_next_input = now + Duration::from_millis(4);
        let capped = super::drm_input_timeout(&frame_state, true, future_next_input, now);
        assert_eq!(
            capped,
            Duration::from_millis(4),
            "future next_input_update still caps dispatch sleep"
        );
    }
}
