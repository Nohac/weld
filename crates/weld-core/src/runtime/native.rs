//! The native host lifecycle. Drivers supply platform events and presentation,
//! not a second Wayland/client service loop.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use calloop::{EventLoop, channel::Channel, signals::Signals};
use smithay::reexports::wayland_server::Display;
use weld_client::{ClientEventQueue, ClientRuntime, ClientRuntimeAdapter};

use crate::{
    dmabuf::DmabufEvent,
    host::{
        ApplicationHost, ClientRuntimeWakeSource, CompositionDemand, HostPolicy,
        register_client_wake_sources,
    },
    server::{ServerOptions, ServerState, WaylandClientBridge},
};

use super::callbacks::CallbackLedger;
use super::{BackendEvents, ChildProcesses, HostCommandEffect, LoopData, service_client_adapters};

pub(crate) struct RuntimeSetup<'a, Event> {
    pub xwayland: bool,
    pub server: ServerOptions<'a>,
    pub releases: Channel<DmabufEvent>,
    pub bridge: WaylandClientBridge,
    pub adapters: Vec<ClientRuntimeAdapter>,
    pub wakes: Vec<ClientRuntimeWakeSource>,
    pub signals: Signals,
    pub shutdown_event: fn() -> Event,
}

/// Disjoint fields let a driver apply native effects (notably output scaling)
/// while borrowing server, client runtime and application policy together.
pub(crate) struct HostState<Event> {
    pub data: LoopData<Event>,
    pub clients: ClientRuntime,
    pub children: ChildProcesses,
    pub callbacks: CallbackLedger,
    pub capture_worker: crate::renderer::capture_task::CaptureWorker,
}

pub(crate) struct PolicyFrame {
    pub now: Instant,
    pub work: super::IterationWork,
    pub redraw: bool,
    pub input_time: u32,
}

/// Native timing and event order remain driver-owned. False ends the loop;
/// errors still execute native shutdown before the host drops its display.
pub(crate) trait NativeDriver<Event> {
    fn prepare_dispatch(
        &mut self,
        state: &mut HostState<Event>,
        app: &mut dyn ApplicationHost,
    ) -> Result<bool>;
    fn timeout(&self, now: Instant) -> Duration;
    fn dispatched(
        &mut self,
        state: &mut HostState<Event>,
        app: &mut dyn ApplicationHost,
    ) -> Result<()>;
    fn client_demand(&mut self, demand: CompositionDemand);
    fn policy_frame(
        &mut self,
        state: &mut HostState<Event>,
        app: &mut dyn ApplicationHost,
    ) -> PolicyFrame;
    fn apply_native_effects(
        &mut self,
        state: &mut HostState<Event>,
        app: &mut dyn ApplicationHost,
        frame: &mut PolicyFrame,
    ) -> Result<bool>;
    fn present(
        &mut self,
        state: &mut HostState<Event>,
        app: &mut dyn ApplicationHost,
        frame: PolicyFrame,
    ) -> Result<bool>;
    /// DRM historically reaps before flushing, nested after native exit effects.
    fn reap_before_flush(&self) -> bool;
    fn after_flush(&mut self, state: &mut HostState<Event>) -> Result<bool>;
    fn shutdown(&mut self);
}

/// Assembly makes the driver/application pairing explicit. Policy without a
/// presenter is valid; a native driver without application policy is not.
pub(crate) enum RuntimeIntegration<Event> {
    Native {
        application: Box<dyn ApplicationHost>,
        driver: Box<dyn NativeDriver<Event>>,
    },
    Unpresented {
        application: Option<Box<dyn ApplicationHost>>,
    },
}

impl<Event> RuntimeIntegration<Event> {
    fn application(&mut self) -> Option<&mut (dyn ApplicationHost + 'static)> {
        match self {
            Self::Native { application, .. } => Some(application.as_mut()),
            Self::Unpresented { application } => application.as_deref_mut(),
        }
    }
    fn native(&mut self) -> Option<(&mut dyn NativeDriver<Event>, &mut dyn ApplicationHost)> {
        match self {
            Self::Native {
                application,
                driver,
            } => Some((driver.as_mut(), application.as_mut())),
            Self::Unpresented { .. } => None,
        }
    }
    fn driver(&self) -> Option<&dyn NativeDriver<Event>> {
        match self {
            Self::Native { driver, .. } => Some(driver.as_ref()),
            Self::Unpresented { .. } => None,
        }
    }
}

pub(crate) struct NativeRuntime<Event: 'static> {
    pub event_loop: EventLoop<'static, ServerState>,
    pub state: HostState<Event>,
    launches: Option<super::launch::LaunchQueue>,
    drags: Option<super::drag::DragQueue>,
}

impl<Event: 'static> NativeRuntime<Event> {
    pub fn prepare(mut setup: RuntimeSetup<'_, Event>) -> Result<Self> {
        let event_loop = EventLoop::try_new().context("failed to create native host event loop")?;
        let (capture_wake, capture_source) = crate::host::client_runtime_notifier()?;
        setup.wakes.push(capture_source);
        let capture_worker = crate::renderer::capture_task::CaptureWorker::new(capture_wake)?;
        register_client_wake_sources(&event_loop.handle(), setup.wakes)?;
        let mut clients = ClientRuntime::default();
        for adapter in setup.adapters {
            clients.register(adapter)?;
        }
        let display = Display::<ServerState>::new().context("failed to create Wayland display")?;
        let mut server = ServerState::new(
            &event_loop.handle(),
            display,
            setup.releases,
            setup.bridge,
            setup.server,
        )?;
        if setup.xwayland {
            server.start_xwayland(event_loop.handle())?;
        }
        let shutdown_event = setup.shutdown_event;
        let events = BackendEvents::default();
        let shutdown_events = events.clone();
        event_loop
            .handle()
            .insert_source(setup.signals, move |event, _, _| {
                shutdown_events.push_back(shutdown_event());
                tracing::debug!(signal = ?event.signal(), "received shutdown signal");
            })
            .context("failed to register process signals")?;
        Ok(Self {
            event_loop,
            launches: None,
            drags: None,
            state: HostState {
                data: LoopData { server, events },
                clients,
                children: ChildProcesses::default(),
                callbacks: CallbackLedger::default(),
                capture_worker,
            },
        })
    }

    pub(crate) fn add_launch_requests(
        &mut self,
        requests: super::launch::LaunchRequests,
    ) -> Result<()> {
        anyhow::ensure!(
            self.launches.is_none(),
            "host launch service already installed"
        );
        let (queue, source) = requests.into_parts();
        register_client_wake_sources(&self.event_loop.handle(), vec![source])?;
        self.launches = Some(queue);
        Ok(())
    }

    pub(crate) fn add_drag_requests(&mut self, requests: super::drag::DragRequests) -> Result<()> {
        anyhow::ensure!(
            self.drags.is_none(),
            "native drag service already installed"
        );
        let (queue, source) = requests.into_parts();
        register_client_wake_sources(&self.event_loop.handle(), vec![source])?;
        self.drags = Some(queue);
        Ok(())
    }

    /// Absence of a native driver is ordinary hosting, not a no-op presenter.
    pub fn run(
        mut self,
        mut integration: RuntimeIntegration<Event>,
        interval: Duration,
    ) -> Result<()> {
        if integration.driver().is_some() {
            self.state.data.server.enable_capture();
        }
        let result = self.serve(&mut integration, interval);
        if let Some(launches) = &mut self.launches {
            launches.shutdown(&self.event_loop.handle());
        }
        if let Some((driver, _)) = integration.native() {
            driver.shutdown();
        }
        result
    }

    fn serve(
        &mut self,
        integration: &mut RuntimeIntegration<Event>,
        interval: Duration,
    ) -> Result<()> {
        let mut events = ClientEventQueue::default();
        let mut invalid_events = Vec::new();
        let mut invalid_effects = Vec::new();
        let mut policy_clock = PolicyClock::new(interval);
        let mut previous_drag = None;
        let mut policy_dirty = integration.application().is_some();
        let started_at = Instant::now();
        loop {
            let settings = integration
                .application()
                .and_then(|app| app.take_keyboard_settings());
            self.state
                .data
                .server
                .synchronize_keyboard_settings(settings)?;
            let local_callback_demand = self.state.data.server.take_local_callback_demand();
            if local_callback_demand && let Some((driver, _)) = integration.native() {
                driver.client_demand(CompositionDemand::Ordinary);
            }
            if let Some((driver, app)) = integration.native()
                && !driver.prepare_dispatch(&mut self.state, app)?
            {
                break;
            }
            let mut timeout = integration.driver().map_or_else(
                || super::MAINTENANCE_INTERVAL,
                |driver| driver.timeout(Instant::now()),
            );
            if let Some(maintenance) = self
                .launches
                .as_ref()
                .and_then(|launches| launches.maintenance_timeout())
            {
                timeout = timeout.min(maintenance);
            }
            timeout = adapter_dispatch_timeout(&self.state.clients, timeout, Instant::now());
            if let Some(deadline) = self.state.data.server.file_drag_timeout(Instant::now()) {
                timeout = timeout.min(deadline);
            }
            if let Some(deadline) = self.state.data.server.capture_timeout(Instant::now()) {
                timeout = timeout.min(deadline);
            }
            if let Some(deadline) = self
                .state
                .data
                .server
                .independent_callback_timeout(Instant::now())
            {
                timeout = timeout.min(deadline);
            }
            if integration.driver().is_none() && integration.application().is_some() {
                timeout = timeout.min(policy_clock.timeout(Instant::now(), policy_dirty));
            }
            {
                let _span = tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_calloop_wait_and_dispatch").entered();
                self.event_loop
                    .dispatch(Some(timeout), &mut self.state.data.server)
                    .context("native calloop dispatch failed")?;
            }
            if let Some((driver, app)) = integration.native() {
                driver.dispatched(&mut self.state, app)?;
            } else if !self.state.data.events.is_empty() {
                break;
            }
            self.state
                .data
                .server
                .capture_windows(&self.state.capture_worker);
            self.state.data.server.poll_captures();
            if let Some(drags) = &self.drags {
                drags.service(&mut self.state.data.server);
            }
            if let Some(launches) = &mut self.launches {
                launches.service(
                    &mut self.state.children,
                    &self.state.data.server,
                    &self.event_loop.handle(),
                );
            }

            {
                let _span =
                    tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_host_client_ingress")
                        .entered();
                service_client_adapters(
                    &mut self.state.data.server,
                    &mut self.state.clients,
                    &mut events,
                    &mut invalid_events,
                    &mut invalid_effects,
                    |uses| {
                        if let Some(app) = integration.application()
                            && let Some(composition) = app.composition()
                        {
                            composition.complete_dmabuf_uses(uses);
                        }
                    },
                );
                while let Some(event) = events.pop_front() {
                    // Adapters already observed the event during drain. No local
                    // integration means no extra consumer retaining its buffer.
                    if let Some(app) = integration.application() {
                        let demand = app.enqueue_client_event(event);
                        policy_dirty |= demand != CompositionDemand::Deferred;
                        if let Some((driver, _)) = integration.native() {
                            driver.client_demand(demand);
                        }
                    }
                }
            }
            if integration
                .application()
                .is_some_and(|app| app.take_policy_wake())
            {
                policy_dirty = true;
                if let Some((driver, _)) = integration.native() {
                    driver.client_demand(CompositionDemand::Settle);
                }
            }
            let drag = self.state.data.server.toplevel_drag();
            if drag != previous_drag {
                previous_drag = drag;
                if let Some(app) = integration.application() {
                    app.update_toplevel_drag(drag);
                    policy_dirty = true;
                }
                if let Some((driver, _)) = integration.native() {
                    driver.client_demand(CompositionDemand::Settle);
                }
            }
            for (output, area) in self.state.data.server.take_output_work_areas() {
                if let Some(app) = integration.application() {
                    app.update_output_work_area(output, area);
                    policy_dirty = true;
                }
            }
            let requests = self.state.data.server.take_desktop_window_requests();
            if !requests.is_empty() {
                if let Some(app) = integration.application() {
                    app.request_desktop_windows(requests);
                    policy_dirty = true;
                }
                if let Some((driver, _)) = integration.native() {
                    driver.client_demand(CompositionDemand::Settle);
                }
            }
            for batch in self.state.data.server.take_workspace_activations() {
                if let Some(app) = integration.application() {
                    app.activate_desktop_workspaces(batch);
                    policy_dirty = true;
                }
                if let Some((driver, _)) = integration.native() {
                    driver.client_demand(CompositionDemand::Settle);
                }
            }
            self.state
                .data
                .server
                .service_independent_callbacks(Instant::now());
            if let Some((driver, app)) = integration.native() {
                let mut frame = driver.policy_frame(&mut self.state, app);
                if frame.work.advance_main || frame.work.render_composition {
                    frame.work.advance_main |= app.prepare_presentation();
                }
                if frame.work.advance_main {
                    frame.redraw = app.advance_main(frame.input_time);
                    apply_policy_requests(&mut self.state, app);
                    if !driver.apply_native_effects(&mut self.state, app, &mut frame)? {
                        break;
                    }
                }
                // Let clients act on input and configuration before the native
                // presenter can block on GPU completion or swapchain acquisition.
                self.state.data.server.flush_protocol_events();
                if !driver.present(&mut self.state, app, frame)? {
                    break;
                }
                if app
                    .composition()
                    .is_some_and(crate::host::CompositionHost::take_render_settlement)
                {
                    driver.client_demand(CompositionDemand::Content);
                }
            } else {
                let now = Instant::now();
                if let Some(app) = integration.application()
                    && policy_dirty
                    && policy_clock.timeout(now, true).is_zero()
                {
                    policy_dirty = app.advance_main(started_at.elapsed().as_millis() as u32);
                    apply_policy_requests(&mut self.state, app);
                    let mut exit = app.should_exit();
                    self.state
                        .data
                        .server
                        .apply_cursor_update(app.take_cursor_update());
                    for command in app.take_host_commands() {
                        match self
                            .state
                            .children
                            .apply(&self.state.data.server, command)?
                        {
                            HostCommandEffect::Continue => {}
                            HostCommandEffect::Exit => exit = true,
                            HostCommandEffect::AdjustOutputScale(_)
                            | HostCommandEffect::MatchOutputPhysicalScale => {
                                bail!("output scale command requires a native output policy")
                            }
                        }
                    }
                    if app.take_virtual_terminal_switch_request().is_some() {
                        bail!("VT switching requires a native session");
                    }
                    if let Some(composition) = app.composition()
                        && let Some(capture) = composition.take_capture_request()
                    {
                        composition.complete_capture(
                            capture.request_id,
                            Err("no local presenter is installed".to_owned()),
                        );
                    }
                    self.state.data.server.flush_pending_resizes();
                    policy_clock.completed(now);
                    if exit {
                        break;
                    }
                }
            }
            let reap_first = integration
                .driver()
                .is_some_and(|driver| driver.reap_before_flush());
            if reap_first {
                self.state.children.reap();
            }
            {
                let _span = tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_flush_wayland_clients").entered();
                self.state.data.server.flush_clients();
            }
            let keep_running = match integration.native() {
                Some((driver, _)) => driver.after_flush(&mut self.state)?,
                None => true,
            };
            if !reap_first {
                self.state.children.reap();
            }
            if !keep_running {
                break;
            }
        }
        Ok(())
    }
}

/// Focus requests precede the matching pointer route/press; each group is
/// drained before the next so Smithay observes the same ordering as policy.
pub(crate) fn apply_policy_requests<Event>(
    state: &mut HostState<Event>,
    policy: &mut dyn HostPolicy,
) {
    let _span =
        tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_apply_policy_results").entered();
    state
        .data
        .server
        .suppress_local_modifiers(policy.suppressed_local_modifiers());
    if let Some(windows) = policy.take_desktop_windows() {
        state.data.server.publish_desktop_windows(windows);
    }
    if let Some(workspaces) = policy.take_desktop_workspaces() {
        state.data.server.publish_workspaces(workspaces);
    }
    for retirement in policy.take_local_input_retirements() {
        state.clients.retire_local_input(retirement);
    }
    state.data.server.apply_pending_client_work();
    for request in policy.take_client_requests() {
        if !state.clients.apply_request(request) {
            tracing::warn!("ignored a request for an unregistered client source");
        }
    }
    state.data.server.apply_pending_client_work();
    state
        .data
        .server
        .publish_window_pick(policy.picked_window());
    for route in policy.take_pointer_route_updates() {
        state.data.server.publish_desktop_drag_route(route);
        state.clients.publish_pointer_route(route);
    }
    state.data.server.apply_pending_client_work();
    for command in policy.take_adapter_commands() {
        if !state.clients.apply_command(command) {
            tracing::warn!("ignored a command for an unregistered client source");
        }
    }
    let mut invalid = Vec::new();
    state.clients.apply_pending_presentations(&mut invalid);
    for error in invalid {
        tracing::warn!(%error, "invalid presentation claim");
    }
    state.data.server.apply_pending_client_work();
}

fn adapter_dispatch_timeout(clients: &ClientRuntime, timeout: Duration, now: Instant) -> Duration {
    clients.next_deadline().map_or(timeout, |deadline| {
        timeout.min(deadline.saturating_duration_since(now))
    })
}

pub(crate) struct PolicyClock {
    interval: Duration,
    last: Option<Instant>,
}

impl PolicyClock {
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
        }
    }
    pub fn timeout(&self, now: Instant, pending: bool) -> Duration {
        if !pending {
            return super::MAINTENANCE_INTERVAL;
        }
        self.last.map_or(Duration::ZERO, |last| {
            (last + self.interval).saturating_duration_since(now)
        })
    }
    pub fn completed(&mut self, now: Instant) {
        self.last = Some(now);
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};
    use weld_client::{
        ClientAdapter, ClientAdapterCommandEnvelope, ClientInputEvent, ClientProvenance,
        ClientRequest, ClientSourceDescriptor, ClientSourceId,
    };

    struct DeadlineOnly {
        deadline: Option<Instant>,
        serviced: Rc<Cell<bool>>,
    }
    impl ClientAdapter for DeadlineOnly {
        fn next_deadline(&self) -> Option<Instant> {
            self.deadline
        }
        fn drain_events(&mut self, _: &mut ClientEventQueue) {
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.deadline = None;
                self.serviced.set(true);
            }
        }
        fn apply_request(&mut self, _: ClientRequest) {}
        fn apply_input(&mut self, _: ClientInputEvent) {}
        fn apply_command(&mut self, _: ClientAdapterCommandEnvelope) {}
        fn host_focus_lost(&mut self, _: u32) {}
    }

    #[test]
    fn adapter_deadline_wakes_without_input_display_or_worker_events() {
        let mut clients = ClientRuntime::default();
        let serviced = Rc::new(Cell::new(false));
        let start = Instant::now();
        let deadline = start + Duration::from_millis(20);
        clients
            .register(ClientRuntimeAdapter::new(
                ClientSourceDescriptor::new(ClientSourceId::new(99), ClientProvenance::Relocated),
                DeadlineOnly {
                    deadline: Some(deadline),
                    serviced: serviced.clone(),
                },
            ))
            .expect("register");
        let mut event_loop = EventLoop::<()>::try_new().expect("event loop");
        while !serviced.get() && start.elapsed() < Duration::from_millis(500) {
            let timeout = adapter_dispatch_timeout(
                &clients,
                super::super::MAINTENANCE_INTERVAL,
                Instant::now(),
            );
            // Deliberately install no other sources. A missing deadline would
            // sleep for the 1s maintenance interval and fail the bound below.
            event_loop
                .dispatch(Some(timeout), &mut ())
                .expect("dispatch");
            clients.drain_events(&mut ClientEventQueue::default(), &mut Vec::new());
        }
        assert!(serviced.get());
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(clients.next_deadline().is_none());
        assert_eq!(
            adapter_dispatch_timeout(&clients, Duration::from_secs(1), Instant::now()),
            Duration::from_secs(1)
        );
    }
}
