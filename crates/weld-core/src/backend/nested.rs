//! Nested Winit validation backend for Weld's Smithay, Bevy, and wgpu boundary.

use crate::host::CompositionOutputFrame;
use crate::runtime::native::{
    HostState, NativeDriver, NativeRuntime, PolicyFrame, RuntimeIntegration, RuntimeSetup,
};

use std::{
    os::fd::{BorrowedFd, OwnedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::input::source::nested::NestedAdapter;
use crate::renderer::NestedRenderer;
#[cfg(test)]
use crate::runtime::{BEVY_SETTLE_COMPOSITIONS, FRAME_INTERVAL, IterationWork};
use crate::runtime::{
    ChildProcesses, FrameState, HostCommand, HostCommandEffect, PendingCapture, iteration_work,
};
use crate::server::{
    OutputDescriptor, OutputMetrics, ServerOptions, ServerOutputDefinition, ServerState,
};
use crate::{
    OutputConfiguration, OutputHead, OutputId, OutputScale,
    cursor::CursorImage,
    host::{
        ApplicationHost, CompositionDemand, CompositionDestination, CompositionFrame,
        CompositionOutputRequest, PreparedHost, RenderContext, RunOptions,
    },
    surface::LogicalPoint,
};
use anyhow::{Context, Result, anyhow, bail};
use calloop::signals::Signals;
use smithay::reexports::calloop::{Interest, Mode, PostAction, generic::Generic};
use tracing::{info, warn};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalSize},
    event::{DeviceEvent, DeviceId, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle},
    platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
    raw_window_handle::{HasDisplayHandle, RawDisplayHandle},
    window::{CursorGrabMode, Window, WindowAttributes, WindowId},
};

enum NestedEvent {
    Command(HostCommand),
}

pub(crate) fn prepare(options: RunOptions, signals: Signals) -> Result<PreparedHost> {
    let _prepare_span =
        tracing::trace_span!(target: crate::PROFILE_TARGET, "nested_backend_prepare").entered();

    let started_at = Instant::now();
    let mut host_event_loop =
        EventLoop::new().context("failed to create the nested host event loop")?;
    host_event_loop.set_control_flow(ControlFlow::Poll);
    let mut host = NestedHost::new(started_at);
    let initial_status = host_event_loop.pump_app_events(None, &mut host);
    if matches!(initial_status, PumpStatus::Exit(_)) {
        if options.screenshot.is_some() {
            bail!("nested host exited before the startup screenshot could be captured");
        }
        bail!("nested host exited during preparation");
    }
    let window = host
        .window
        .clone()
        .context("nested host did not create a window")?;
    if let Some(error) = host.creation_error.take() {
        bail!("failed to create the nested window: {error}");
    }

    let initial_size = nonzero_size(
        host.pending_size
            .take()
            .unwrap_or_else(|| window.inner_size()),
    );
    let initial_scale_factor = host
        .pending_scale_factor
        .take()
        .unwrap_or_else(|| window.scale_factor());
    let output_metrics = OutputMetrics::new(
        initial_size.width,
        initial_size.height,
        OutputScale::new(initial_scale_factor)?,
    )?;
    let display_handle = host_event_loop.owned_display_handle();
    let host_wake_fd = host_display_wake_fd(&display_handle)?;
    let renderer = NestedRenderer::new(window, display_handle, initial_size)?;
    let (dmabuf, dmabuf_release_source) = crate::runtime::gpu::import_channel(
        renderer.dmabuf_sources(),
        renderer.dmabuf_capabilities().cloned(),
    );
    let initial_extent = crate::surface::Extent::new(initial_size.width, initial_size.height);
    let nested_output = OutputConfiguration::new(
        OutputId::new(1),
        initial_extent,
        OutputScale::new(initial_scale_factor)?,
        LogicalPoint::ZERO,
        true,
        None,
    )?;
    let context = RenderContext {
        instance: renderer.instance().clone(),
        adapter: renderer.adapter().clone(),
        device: renderer.device().clone(),
        queue: renderer.queue().clone(),
        dmabuf,
        output_heads: vec![OutputHead::new(OutputId::new(1), "weld-nested", None)],
        outputs: vec![nested_output],
        composition_format: wgpu::TextureFormat::Rgba8UnormSrgb,
    };

    let client_bridge = crate::server::WaylandClientBridge::default();
    let client_registration =
        crate::server::client_registration(client_bridge.clone(), context.dmabuf.clone());
    Ok(PreparedHost::new(
        context,
        vec![client_registration],
        move |mut application, adapters, wake_sources| {
            let mut runtime = NativeRuntime::prepare(RuntimeSetup {
                xwayland: options.xwayland,
                server: ServerOptions {
                    initial_toplevel_size: None,
                    started_at,
                    seat_name: "weld-seat0",
                    outputs: vec![ServerOutputDefinition {
                        id: OutputId::new(1),
                        descriptor: OutputDescriptor::nested(),
                        metrics: output_metrics,
                        logical_position: (0, 0),
                        primary: true,
                    }],
                    dmabuf_capabilities: renderer.dmabuf_capabilities(),
                    dmabuf_sources: renderer.dmabuf_sources(),
                    socket_name: options.socket_name.as_deref(),
                    keyboard_repeat_mode: options
                        .keyboard_repeat_mode
                        .unwrap_or(crate::input::KeyboardRepeatMode::Compositor),
                },
                releases: dmabuf_release_source,
                bridge: client_bridge,
                adapters,
                wakes: wake_sources,
                signals,
                shutdown_event: || NestedEvent::Command(HostCommand::Exit),
            })?;
            // The parent supports whole-window locking. Surface-region
            // confinement cannot be mirrored through Winit's Wayland API.
            runtime
                .state
                .data
                .server
                .configure_local_pointer_constraints(true, false);
            if let Some(host_wake_fd) = host_wake_fd {
                // Winit remains the sole reader. The duplicate descriptor only wakes
                // calloop so the next outer-loop iteration can pump host events.
                runtime
                    .event_loop
                    .handle()
                    .insert_source(
                        // Edge mode prevents an unread backend-internal Wayland event
                        // from turning the observer into a busy loop. The ordinary
                        // frame timeout remains a bounded polling fallback.
                        Generic::new(host_wake_fd, Interest::READ, Mode::Edge),
                        |_, _, _| Ok(PostAction::Continue),
                    )
                    .context("failed to register the nested host display wake source")?;
            }
            if let Some(configuration) = runtime
                .state
                .data
                .server
                .apply_cursor_update(application.take_cursor_update())
            {
                host.cursor_configuration = configuration;
                host.cursor_dirty = true;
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
            let driver = NestedDriver {
                host_event_loop,
                host,
                renderer,
                output_metrics,
                started_at,
                frame_state: FrameState::default(),
                pending_capture: options
                    .screenshot
                    .map(|path| PendingCapture::startup(path, child_requested)),
                remote_debug_enabled: options.remote_debug_enabled,
                completed_composition: None,
                composition_requests: [CompositionOutputRequest {
                    output: OutputId::new(1),
                    destination: CompositionDestination::Owned,
                }],
                composition_frames: Vec::with_capacity(1),
                next_remote_service: Instant::now(),
                pending_presentation_id: None,
                pending_feedback: None,
                host_work_drained: false,
            };
            info!(socket = ?runtime.state.data.server.socket_name, "Weld nested compositor is ready");
            runtime.run(
                RuntimeIntegration::Native {
                    application,
                    driver: Box::new(driver),
                },
                crate::runtime::FRAME_INTERVAL,
            )
        },
    ))
}

struct NestedDriver {
    host_event_loop: EventLoop<()>,
    host: NestedHost,
    renderer: NestedRenderer,
    output_metrics: OutputMetrics,
    started_at: Instant,
    frame_state: FrameState,
    pending_capture: Option<PendingCapture>,
    remote_debug_enabled: bool,
    completed_composition: Option<CompositionFrame>,
    composition_requests: [CompositionOutputRequest; 1],
    composition_frames: Vec<CompositionOutputFrame>,
    next_remote_service: Instant,
    pending_presentation_id: Option<u64>,
    pending_feedback: Option<crate::server::presentation_time::OutputFeedback>,
    host_work_drained: bool,
}

impl NativeDriver<NestedEvent> for NestedDriver {
    fn prepare_dispatch(
        &mut self,
        state: &mut HostState<NestedEvent>,
        shell: &mut dyn ApplicationHost,
    ) -> Result<bool> {
        if !crate::runtime::finish_capture(&mut self.pending_capture, shell)? {
            return Ok(false);
        }
        self.host.sync_pointer_grab(&mut state.data.server);
        if let Some(event) = state
            .data
            .server
            .take_pointer_warp(state.clients.active_pointer_route())
            && let crate::input::RawSeatEventKind::PointerMotion { position, .. } = event.event
        {
            self.host.input.warp(position, event.time);
            if let Some(window) = &self.host.window {
                let _ = window
                    .set_cursor_position(winit::dpi::LogicalPosition::new(position.x, position.y));
            }
        }
        let pump_status = {
            let _pump_span =
                tracing::trace_span!(target: crate::PROFILE_TARGET, "winit_pump_events").entered();
            self.host_event_loop
                .pump_app_events(Some(Duration::ZERO), &mut self.host)
        };
        let host_exited = matches!(pump_status, PumpStatus::Exit(_)) || self.host.close_requested;
        self.host.refresh_scale_factor();
        if host_exited {
            if self
                .pending_capture
                .as_ref()
                .is_some_and(PendingCapture::is_startup)
            {
                bail!("nested host closed before the startup screenshot completed");
            }
            return Ok(false);
        }

        let input_pending = self.host.input.has_pending();
        self.host_work_drained = host_work_drained(
            input_pending,
            self.host.pending_size.is_some(),
            self.host.pending_scale_factor.is_some(),
        );
        if std::mem::take(&mut self.host.redraw_requested) {
            self.frame_state.request_present();
        }
        if input_pending {
            let _input_span = tracing::trace_span!(
                target: crate::PROFILE_TARGET,
                "nested_host_input_ingress"
            )
            .entered();
            let mut event_count = 0_usize;
            let mut wake_policy = false;
            for event in self.host.input.drain() {
                let event = state.data.server.resolve_input(event);
                let event = state
                    .data
                    .server
                    .constrain_local_input(event, state.clients.active_pointer_route());
                if state.data.server.dispatch_desktop_drag_input(&event) {
                    wake_policy = true;
                    continue;
                }
                let disposition = shell.enqueue_input_event(event.clone());
                wake_policy |= disposition.wake_policy;
                state
                    .data
                    .server
                    .suppress_local_modifiers(shell.suppressed_local_modifiers());
                if disposition.forward {
                    state
                        .clients
                        .dispatch_unconsumed_input(event.into_runtime());
                    state.data.server.apply_pending_client_work();
                }
                event_count += 1;
            }
            if wake_policy {
                self.frame_state.request_update();
            }
            tracing::trace!(
                target: crate::PROFILE_TARGET,
                event_count,
                wake_policy,
                "host input batch"
            );
        }
        let pending_size = self.host.pending_size.take();
        let pending_scale_factor = self.host.pending_scale_factor.take();
        let mut metrics_changed = false;
        let mut physical_size = PhysicalSize::new(
            self.output_metrics.physical_width(),
            self.output_metrics.physical_height(),
        );
        let mut scale_factor = self.output_metrics.scale_factor();
        if let Some(size) = pending_size
            && size.width > 0
            && size.height > 0
            && size != physical_size
        {
            physical_size = size;
            metrics_changed = true;
        }
        if let Some(pending_scale_factor) = pending_scale_factor
            && pending_scale_factor != scale_factor
        {
            scale_factor = pending_scale_factor;
            metrics_changed = true;
        }
        if metrics_changed {
            let candidate = OutputScale::new(scale_factor).and_then(|scale| {
                OutputMetrics::new(physical_size.width, physical_size.height, scale)
            });
            match candidate {
                Ok(candidate) => {
                    if physical_size.width != self.output_metrics.physical_width()
                        || physical_size.height != self.output_metrics.physical_height()
                    {
                        self.renderer.resize(physical_size);
                    }
                    self.output_metrics = candidate;
                    state.data.server.update_output_metrics(
                        OutputId::new(1),
                        self.output_metrics,
                        (0, 0),
                    );
                    let configuration = OutputConfiguration::new(
                        OutputId::new(1),
                        crate::surface::Extent::new(physical_size.width, physical_size.height),
                        OutputScale::new(scale_factor)?,
                        LogicalPoint::ZERO,
                        true,
                        None,
                    )?;
                    shell.update_output_topology(&[configuration]);
                    self.frame_state.request_composition();
                }
                Err(error) => warn!(
                    width = physical_size.width,
                    height = physical_size.height,
                    scale_factor,
                    %error,
                    "ignored invalid nested output geometry"
                ),
            }
        }

        Ok(true)
    }
    fn timeout(&self, now: Instant) -> Duration {
        dispatch_timeout(self.host_work_drained, &self.frame_state, now)
    }
    fn dispatched(
        &mut self,
        _: &mut HostState<NestedEvent>,
        _: &mut dyn ApplicationHost,
    ) -> Result<()> {
        Ok(())
    }
    fn client_demand(&mut self, demand: CompositionDemand) {
        match demand {
            CompositionDemand::Deferred => {}
            CompositionDemand::Content => self.frame_state.request_content(),
            CompositionDemand::Ordinary => self.frame_state.request_composition(),
            CompositionDemand::Settle => self.frame_state.request_settled_composition(),
        }
    }
    fn policy_frame(
        &mut self,
        state: &mut HostState<NestedEvent>,
        shell: &mut dyn ApplicationHost,
    ) -> PolicyFrame {
        if state.data.server.output_capture_requested()
            && let Some(frame) = &self.completed_composition
        {
            state.data.server.capture_output_frame(
                OutputId::new(1),
                frame,
                self.renderer.device(),
                self.renderer.queue(),
                &state.capture_worker,
            );
        }
        if state.data.server.output_capture_needs_composition() {
            self.frame_state.request_composition();
        }
        if state.data.server.presentation_requested() {
            self.frame_state.request_present();
        }

        let update_now = Instant::now();
        if self.remote_debug_enabled && update_now >= self.next_remote_service {
            shell.service_remote_debug();
            self.next_remote_service =
                update_now + crate::runtime::REMOTE_DEBUG_MAINTENANCE_INTERVAL;
        }

        PolicyFrame {
            now: update_now,
            work: iteration_work(
                self.frame_state.update_due(update_now),
                self.frame_state.composition_due(update_now),
            ),
            redraw: false,
            input_time: self.started_at.elapsed().as_millis() as u32,
        }
    }
    fn apply_native_effects(
        &mut self,
        state: &mut HostState<NestedEvent>,
        shell: &mut dyn ApplicationHost,
        frame: &mut PolicyFrame,
    ) -> Result<bool> {
        let mut command_exit_requested = false;
        if frame.redraw {
            self.frame_state.request_composition();
            frame.work.render_composition = true;
        }
        if let Some(settings) = shell.take_output_settings()
            && !settings.scales.is_empty()
        {
            warn!("ignored configured output scales because nested scale is host-owned");
        }
        if let Some(configuration) = state
            .data
            .server
            .apply_cursor_update(shell.take_cursor_update())
        {
            self.host.cursor_configuration = configuration;
            self.host.cursor_dirty = true;
        }
        for command in shell.take_host_commands() {
            command_exit_requested |=
                apply_host_command(&mut state.children, &mut state.data.server, command)?;
        }
        if shell.should_exit() {
            if self
                .pending_capture
                .as_ref()
                .is_some_and(PendingCapture::is_startup)
            {
                bail!("Bevy exited before the startup screenshot completed");
            }
            return Ok(false);
        }
        if command_exit_requested {
            return Ok(false);
        }
        state.data.server.flush_pending_resizes();
        Ok(true)
    }
    fn present(
        &mut self,
        state: &mut HostState<NestedEvent>,
        shell: &mut dyn ApplicationHost,
        frame: PolicyFrame,
    ) -> Result<bool> {
        let mut request_next_composition = false;
        apply_nested_cursor(
            &mut self.host,
            &self.host_event_loop,
            state.data.server.take_cursor_image(&state.clients),
        );
        if frame.work.advance_main || frame.work.render_composition {
            if frame.work.render_composition {
                shell
                    .composition()
                    .context("native presenter requires local composition")?
                    .render_outputs(&self.composition_requests, &mut self.composition_frames)?;
                let composition = self
                    .composition_frames
                    .pop()
                    .context("nested composition returned no output frame")?;
                tracing::trace!(target: "weld_capture", output = ?composition.output, "completed output composition");
                debug_assert!(self.composition_frames.is_empty());
                state.data.server.capture_output_frame(
                    composition.output,
                    &composition.frame,
                    self.renderer.device(),
                    self.renderer.queue(),
                    &state.capture_worker,
                );
                self.completed_composition = Some(composition.frame);
                self.pending_feedback = state
                    .data
                    .server
                    .take_presentation_feedback(composition.output, &composition.surfaces);
                self.pending_presentation_id =
                    Some(crate::runtime::callbacks::stage_composition_callbacks(
                        &mut state.callbacks,
                        &mut state.data.server,
                        [OutputId::new(1)],
                    ));
                self.frame_state.composition_rendered(frame.now);
                request_next_composition = frame.redraw;
            } else {
                self.frame_state.application_advanced(frame.now);
            }
        }

        if self.pending_capture.is_none()
            && let Some(request) = shell
                .composition()
                .context("native presenter requires local composition")?
                .take_capture_request()
        {
            self.pending_capture = Some(PendingCapture::remote(request.request_id, request.path));
            self.frame_state.request_present();
        }
        if self
            .pending_capture
            .as_ref()
            .is_some_and(|capture| capture.deadline <= Instant::now())
            && let Some(capture) = self.pending_capture.take()
        {
            let error = "screenshot timed out before a presentable frame was available".to_owned();
            if let Some(request_id) = capture.remote_request_id {
                shell
                    .composition()
                    .context("native presenter requires local composition")?
                    .complete_capture(request_id, Err(error));
            } else {
                bail!("startup {error}");
            }
        }

        let capture_path = self.pending_capture.as_ref().and_then(|capture| {
            if capture.task.is_some() {
                return None;
            }
            let client_ready = !capture.wait_for_client
                || shell
                    .composition()
                    .is_some_and(|composition| composition.has_surface_frame());
            client_ready.then_some(capture.path.as_path())
        });
        if capture_path.is_some() {
            self.frame_state.request_present();
        }
        if self.frame_state.presentation_due()
            && let Some(composition) = self.completed_composition.as_ref()
        {
            let frame = self.renderer.render(
                composition.target().view(),
                capture_path,
                &state.capture_worker,
            )?;
            if frame.presented {
                if let Some(feedback) = self.pending_feedback.take() {
                    feedback
                        .presented(crate::server::presentation_time::PresentationTiming::nested());
                }
                self.frame_state.presented();
                if let Some(presentation_id) = self.pending_presentation_id.take() {
                    let completed = state
                        .callbacks
                        .retire_through(presentation_id, OutputId::new(1));
                    crate::runtime::callbacks::complete_callback_batches(
                        &mut state.data.server,
                        completed,
                    );
                }
            }
            if let Some(task) = frame.capture
                && let Some(capture) = self.pending_capture.as_mut()
            {
                capture.task = Some(task);
            }
        }
        // Keep this below presentation: a redraw requested while producing the
        // current frame schedules the next frame, but must not make the current
        // completed composition ineligible to present.
        if request_next_composition {
            self.frame_state.request_composition();
        }
        Ok(true)
    }
    fn reap_before_flush(&self) -> bool {
        false
    }
    fn after_flush(&mut self, state: &mut HostState<NestedEvent>) -> Result<bool> {
        let mut exit_requested = false;
        while let Some(event) = state.data.events.pop_front() {
            match event {
                NestedEvent::Command(command) => {
                    exit_requested |=
                        apply_host_command(&mut state.children, &mut state.data.server, command)?;
                }
            }
        }
        Ok(!exit_requested)
    }
    fn shutdown(&mut self) {}
}

fn apply_host_command(
    children: &mut ChildProcesses,
    server: &mut ServerState,
    command: HostCommand,
) -> Result<bool> {
    match children.apply(server, command)? {
        HostCommandEffect::Continue => Ok(false),
        HostCommandEffect::Exit => Ok(true),
        HostCommandEffect::AdjustOutputScale(adjustment) => {
            warn!(
                ?adjustment,
                "ignored output-scale shortcut because nested scale is host-owned"
            );
            Ok(false)
        }
        HostCommandEffect::MatchOutputPhysicalScale => {
            warn!("ignored physical-scale match because nested scale is host-owned");
            Ok(false)
        }
    }
}

fn host_display_wake_fd(display: &OwnedDisplayHandle) -> Result<Option<OwnedFd>> {
    let raw_display = display
        .display_handle()
        .context("nested host did not expose a raw display handle")?
        .as_raw();
    let raw_fd = match raw_display {
        RawDisplayHandle::Wayland(handle) => {
            // SAFETY: Winit owns this live wl_display for at least as long as
            // `display`. The function only queries its connection descriptor.
            unsafe {
                (wayland_sys::client::wayland_client_handle().wl_display_get_fd)(
                    handle.display.as_ptr().cast(),
                )
            }
        }
        RawDisplayHandle::Xlib(handle) => {
            let Some(display) = handle.display else {
                warn!("Xlib host display has no connection pointer; using timer polling");
                return Ok(None);
            };
            let xlib = x11_dl::xlib::Xlib::open()
                .map_err(|error| anyhow!("failed to load Xlib for its connection fd: {error}"))?;
            // Winit's X11 backend retains its own libX11 reference for the
            // display lifetime, so this temporary lookup handle may drop.
            // SAFETY: The raw display pointer belongs to Winit and is live for
            // the duration of this call. XConnectionNumber does not take ownership.
            unsafe { (xlib.XConnectionNumber)(display.as_ptr().cast()) }
        }
        _ => {
            warn!(
                ?raw_display,
                "host display cannot wake calloop; using timer polling"
            );
            return Ok(None);
        }
    };
    if raw_fd < 0 {
        warn!(
            raw_fd,
            "host display returned an invalid connection fd; using timer polling"
        );
        return Ok(None);
    }
    // SAFETY: The descriptor is owned by Winit and valid at this point. It is
    // borrowed only long enough to duplicate it into an independently owned fd.
    let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
    borrowed
        .try_clone_to_owned()
        .map(Some)
        .context("failed to duplicate the nested host display connection fd")
}

const fn host_work_drained(input_pending: bool, resize_pending: bool, scale_pending: bool) -> bool {
    // A minimized 0x0 resize still counts: pending_size is consumed even when
    // the renderer resize is skipped. RedrawRequested only asks for a present
    // and deliberately retains the ordinary bounded dispatch timeout.
    input_pending || resize_pending || scale_pending
}

fn dispatch_timeout(host_work_drained: bool, frame_state: &FrameState, now: Instant) -> Duration {
    if host_work_drained {
        Duration::ZERO
    } else {
        // Nested winit pumps host window/input events in prepare_dispatch rather
        // than via a calloop fd, so cap idle sleeps at one frame interval.
        frame_state
            .composition_timeout(now)
            .min(crate::runtime::FRAME_INTERVAL)
    }
}

fn nonzero_size(size: PhysicalSize<u32>) -> PhysicalSize<u32> {
    PhysicalSize::new(size.width.max(1), size.height.max(1))
}

fn apply_nested_cursor(
    host: &mut NestedHost,
    event_loop: &EventLoop<()>,
    image: Option<CursorImage>,
) {
    if let Some(image) = image {
        host.cursor_image = image;
        host.cursor_dirty = true;
    }
    if host.cursor_scale != host.scale_factor {
        host.cursor_scale = host.scale_factor;
        host.cursor_dirty = true;
    }
    let Some(window) = &host.window else {
        return;
    };
    if !std::mem::take(&mut host.cursor_dirty) {
        return;
    }
    match &host.cursor_image {
        CursorImage::Hidden => window.set_cursor_visible(false),
        CursorImage::Named(icon) => {
            window.set_cursor(*icon);
            window.set_cursor_visible(true);
        }
        CursorImage::Image(image) => {
            let custom = crate::cursor::raster::destination_raster(
                image,
                host.cursor_configuration.size(),
                host.scale_factor,
            )
            .and_then(|raster| {
                Ok(winit::window::CustomCursor::from_rgba(
                    raster.rgba,
                    u16::try_from(raster.width)?,
                    u16::try_from(raster.height)?,
                    u16::try_from(raster.hotspot.0)?,
                    u16::try_from(raster.hotspot.1)?,
                )?)
            });
            match custom {
                Ok(source) => window.set_cursor(event_loop.create_custom_cursor(source)),
                Err(error) => {
                    warn!(%error, "could not present a custom nested cursor");
                    window.set_cursor(crate::cursor::CursorIcon::Default);
                }
            }
            window.set_cursor_visible(true);
        }
    }
}

struct NestedHost {
    pointer_grabbed: bool,
    cursor_image: CursorImage,
    cursor_configuration: crate::cursor::CursorConfiguration,
    cursor_scale: f64,
    cursor_dirty: bool,
    window: Option<Arc<Window>>,
    pending_size: Option<PhysicalSize<u32>>,
    pending_scale_factor: Option<f64>,
    input: NestedAdapter,
    scale_factor: f64,
    redraw_requested: bool,
    creation_error: Option<String>,
    close_requested: bool,
    started_at: Instant,
}

impl NestedHost {
    fn new(started_at: Instant) -> Self {
        Self {
            pointer_grabbed: false,
            cursor_image: CursorImage::default(),
            cursor_configuration: crate::cursor::CursorConfiguration::default(),
            cursor_scale: 1.0,
            cursor_dirty: true,
            window: None,
            pending_size: None,
            pending_scale_factor: None,
            input: NestedAdapter::default(),
            scale_factor: 1.0,
            redraw_requested: false,
            creation_error: None,
            close_requested: false,
            started_at,
        }
    }

    fn event_time(&self) -> u32 {
        self.started_at.elapsed().as_millis() as u32
    }

    fn sync_pointer_grab(&mut self, server: &mut ServerState) {
        let locked =
            server.local_pointer_constraint() == Some(crate::server::PointerConstraintMode::Locked);
        if locked == self.pointer_grabbed {
            return;
        }
        let Some(window) = &self.window else {
            return;
        };
        let mode = if locked {
            CursorGrabMode::Locked
        } else {
            CursorGrabMode::None
        };
        match window.set_cursor_grab(mode) {
            Ok(()) => {
                self.pointer_grabbed = locked;
                self.input.set_relative_mode(locked);
            }
            Err(error) => {
                warn!(%error, "parent desktop could not change pointer lock");
                self.pointer_grabbed = false;
                self.input.set_relative_mode(false);
                server.configure_local_pointer_constraints(false, false);
            }
        }
    }

    fn refresh_scale_factor(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let scale_factor = window.scale_factor();
        if scale_factor != self.scale_factor {
            self.scale_factor = scale_factor;
            self.pending_scale_factor = Some(scale_factor);
        }
    }
}

impl ApplicationHandler for NestedHost {
    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        self.input.handle_device_event(event, self.event_time());
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() || self.creation_error.is_some() {
            return;
        }
        let attributes = WindowAttributes::default()
            .with_title("Weld nested compositor")
            .with_inner_size(LogicalSize::new(960.0, 640.0));
        match event_loop.create_window(attributes) {
            Ok(window) => {
                let window = Arc::new(window);
                self.pending_size = Some(window.inner_size());
                self.scale_factor = window.scale_factor();
                self.pending_scale_factor = Some(self.scale_factor);
                self.window = Some(window);
            }
            Err(error) => self.creation_error = Some(error.to_string()),
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.close_requested = true;
                event_loop.exit();
            }
            WindowEvent::Resized(size) => self.pending_size = Some(size),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.scale_factor = scale_factor;
                self.pending_scale_factor = Some(scale_factor);
            }
            WindowEvent::RedrawRequested => self.redraw_requested = true,
            event => self
                .input
                .handle_window_event(event, self.scale_factor, self.event_time()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BEVY_SETTLE_COMPOSITIONS, FRAME_INTERVAL, FrameState, IterationWork, dispatch_timeout,
        host_work_drained, iteration_work,
    };
    use std::time::Instant;

    fn finish_initial_settle(frame: &mut FrameState, now: Instant) {
        for _ in 0..BEVY_SETTLE_COMPOSITIONS {
            frame.composition_rendered(now);
        }
    }

    #[test]
    fn input_or_resize_work_gets_one_nonblocking_smithay_dispatch() {
        let frame = FrameState::default();
        let now = Instant::now();
        assert_eq!(
            dispatch_timeout(host_work_drained(true, false, false), &frame, now),
            std::time::Duration::ZERO
        );
        assert_eq!(
            dispatch_timeout(host_work_drained(false, true, false), &frame, now),
            std::time::Duration::ZERO
        );
        assert_eq!(
            dispatch_timeout(host_work_drained(false, false, true), &frame, now),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn iterations_without_input_or_resize_keep_the_idle_timeout() {
        let now = Instant::now();
        let mut frame = FrameState::default();
        finish_initial_settle(&mut frame, now);
        frame.presented();
        assert_eq!(
            dispatch_timeout(host_work_drained(false, false, false), &frame, now),
            FRAME_INTERVAL
        );
    }

    #[test]
    fn iteration_work_distinguishes_updates_from_compositions() {
        assert_eq!(
            iteration_work(true, false),
            IterationWork {
                advance_main: true,
                render_composition: false,
            }
        );
        assert_eq!(
            iteration_work(false, true),
            IterationWork {
                advance_main: false,
                render_composition: true,
            }
        );
        assert_eq!(
            iteration_work(false, false),
            IterationWork {
                advance_main: false,
                render_composition: false,
            }
        );
    }

    #[test]
    fn content_frames_preserve_policy_sleep_after_startup_settles() {
        let now = Instant::now();
        let mut frame = FrameState::default();
        for _ in 0..8 {
            frame.composition_rendered(now);
            frame.physical_frame_retired();
        }
        frame.request_content();
        assert!(frame.composition_due(now));
        assert!(!frame.update_due(now));
        frame.request_update();
        assert!(frame.update_due(now));
        frame.request_settled_composition();
        frame.composition_rendered(now);
        frame.physical_frame_retired();
        assert!(
            frame.update_due(now),
            "deferred structural work still advances policy"
        );
    }

    #[test]
    fn initial_frame_requires_composition_and_presentation() {
        let frame = FrameState::default();

        assert!(frame.composition_dirty());
        assert!(frame.present_needed());
    }

    #[test]
    fn host_redraw_reuses_the_cached_composition() {
        let now = Instant::now();
        let mut frame = FrameState::default();
        finish_initial_settle(&mut frame, now);
        frame.presented();

        frame.request_present();

        assert!(!frame.composition_dirty());
        assert!(frame.present_needed());
    }

    #[test]
    fn application_update_demand_does_not_dirty_the_cached_composition() {
        let now = Instant::now();
        let mut frame = FrameState::default();
        finish_initial_settle(&mut frame, now);
        frame.presented();

        frame.request_update();

        assert!(frame.update_dirty());
        assert!(!frame.composition_dirty());
        assert!(!frame.update_due(now + FRAME_INTERVAL / 2));
        assert!(frame.update_due(now + FRAME_INTERVAL));

        frame.application_advanced(now + FRAME_INTERVAL);
        assert!(!frame.update_dirty());
        assert!(!frame.composition_dirty());
    }

    #[test]
    fn rendered_composition_remains_pending_until_presented() {
        let now = Instant::now();
        let mut frame = FrameState::default();

        finish_initial_settle(&mut frame, now);

        assert!(!frame.composition_dirty());
        assert!(frame.present_needed());
        assert!(frame.presentation_due());
    }

    #[test]
    fn completed_intermediate_settle_composition_is_presentable() {
        let now = Instant::now();
        let mut frame = FrameState::default();

        assert!(frame.present_needed());
        assert!(!frame.presentation_due());

        frame.composition_rendered(now);

        assert!(frame.presentation_due());
        assert!(frame.settle_compositions_remaining() > 0);
    }

    #[test]
    fn ordinary_demand_does_not_extend_or_cancel_settling() {
        let now = Instant::now();
        let mut frame = FrameState::default();
        frame.composition_rendered(now);
        let remaining = frame.settle_compositions_remaining();

        frame.request_composition();

        assert_eq!(frame.settle_compositions_remaining(), remaining);
        frame.composition_rendered(now);
        assert_eq!(
            frame.settle_compositions_remaining(),
            remaining.saturating_sub(1)
        );
    }

    #[test]
    fn settle_requests_replace_instead_of_accumulating_the_budget() {
        let mut frame = FrameState::default();

        frame.request_settled_composition();
        frame.request_settled_composition();

        assert_eq!(
            frame.settle_compositions_remaining(),
            BEVY_SETTLE_COMPOSITIONS
        );
    }

    #[test]
    fn next_frame_request_survives_presenting_the_current_composition() {
        let now = Instant::now();
        let mut frame = FrameState::default();
        finish_initial_settle(&mut frame, now);

        assert!(frame.presentation_due());
        frame.presented();
        frame.request_composition();

        assert!(frame.composition_dirty());
        assert!(!frame.present_needed());
        assert!(!frame.presentation_due());
    }

    #[test]
    fn successful_presentation_clears_only_the_pending_present() {
        let now = Instant::now();
        let mut frame = FrameState::default();
        finish_initial_settle(&mut frame, now);

        frame.presented();
        assert!(!frame.composition_dirty());
        assert!(!frame.present_needed());

        frame.request_composition();
        assert!(frame.composition_dirty());
        assert!(!frame.present_needed());
    }

    #[test]
    fn dirty_compositions_wait_for_the_next_frame_deadline() {
        let start = Instant::now();
        let mut frame = FrameState::default();
        finish_initial_settle(&mut frame, start);
        frame.presented();
        frame.request_composition();
        let before_deadline = start + FRAME_INTERVAL / 2;

        assert!(!frame.composition_due(before_deadline));
        assert_eq!(
            dispatch_timeout(false, &frame, before_deadline),
            FRAME_INTERVAL / 2
        );
        assert!(frame.composition_due(start + FRAME_INTERVAL));
        assert_eq!(
            dispatch_timeout(false, &frame, start + FRAME_INTERVAL),
            std::time::Duration::ZERO
        );
    }
}
