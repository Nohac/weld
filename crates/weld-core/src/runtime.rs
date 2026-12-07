//! Shared host-runtime policy and process lifecycle.

mod assembly;
pub(crate) mod callbacks;
pub mod drag;
pub(crate) mod gpu;
pub mod launch;
pub(crate) mod native;
#[cfg(feature = "test-support")]
pub use assembly::probe as presentation_probe;
pub use assembly::{HostRuntime, RuntimeOptions};

use weld_system::DescriptorReservation;

use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Child, Command},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use weld_client::{
    ClientBufferUseId, ClientEventQueue, ClientEventSink, ClientRuntime, ClientRuntimeEffectError,
    ClientRuntimeEventError, ClientSurfaceEvent,
};

use crate::{cursor::CursorConfiguration, server::ServerState};

pub(crate) const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
pub(crate) const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
pub(crate) const REMOTE_DEBUG_MAINTENANCE_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const CAPTURE_DEADLINE: Duration = Duration::from_secs(10);
pub(crate) const BEVY_SETTLE_COMPOSITIONS: u8 = 5;

/// Data borrowed by calloop callbacks without making Smithay the owner of
/// backend events or process policy.
pub(crate) struct LoopData<Event> {
    pub(crate) server: ServerState,
    pub(crate) events: BackendEvents<Event>,
}

/// Backend notifications collected during protocol dispatch on the host thread.
pub(crate) struct BackendEvents<Event>(Rc<RefCell<VecDeque<Event>>>);

impl<Event> Default for BackendEvents<Event> {
    fn default() -> Self {
        Self(Rc::default())
    }
}

impl<Event> Clone for BackendEvents<Event> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<Event> BackendEvents<Event> {
    pub(crate) fn push_back(&self, event: Event) {
        self.0.borrow_mut().push_back(event);
    }
    pub(crate) fn pop_front(&self) -> Option<Event> {
        self.0.borrow_mut().pop_front()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

struct CaptureEventSink<'a> {
    server: &'a mut ServerState,
    events: &'a mut ClientEventQueue,
}
impl ClientEventSink for CaptureEventSink<'_> {
    fn push_event(&mut self, event: ClientSurfaceEvent) {
        self.server.observe_capture_event(&event);
        self.events.push(event);
    }
}

/// Preserve completion-before-ingress and input-before-resize ordering across
/// native hosts. Remote effects are serviced here, outside composition pacing.
pub(crate) fn service_client_adapters(
    server: &mut ServerState,
    clients: &mut ClientRuntime,
    events: &mut ClientEventQueue,
    invalid_events: &mut Vec<ClientRuntimeEventError>,
    invalid_effects: &mut Vec<ClientRuntimeEffectError>,
    mut complete_uses: impl FnMut(&[ClientBufferUseId]),
) {
    let completed = server.take_completed_dmabuf_uses();
    if !completed.is_empty() {
        complete_uses(&completed);
    }
    server.drain_local_dmabuf_releases();
    server.flush_cursor_feedback();
    clients.drain_events(&mut CaptureEventSink { server, events }, invalid_events);
    for invalid in invalid_events.drain(..) {
        tracing::warn!(%invalid, "client adapter published an invalid event");
    }
    clients.apply_pending_effects(invalid_effects);
    clients.apply_pending_presentations(invalid_effects);
    for invalid in invalid_effects.drain(..) {
        tracing::warn!(%invalid, "client adapter published an invalid effect");
    }
    server.apply_pending_client_work();
    server.flush_pending_resizes();
}

pub use weld_output::OutputScaleAdjustment;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostCommand {
    Launch {
        program: OsString,
        arguments: Vec<OsString>,
    },
    AdjustOutputScale(OutputScaleAdjustment),
    MatchOutputPhysicalScale,
    Exit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HostCommandEffect {
    Continue,
    Exit,
    AdjustOutputScale(OutputScaleAdjustment),
    MatchOutputPhysicalScale,
}

#[derive(Default)]
struct ChildLaunchContext<'a> {
    directory: Option<&'a Path>,
    attributed_socket: Option<&'a OsStr>,
    launch_id: Option<u64>,
    audio: Option<&'a weld_audio::PrivateOutput>,
    activity: Option<&'a launch::LaunchActivity>,
}

#[derive(Default)]
pub(crate) struct ChildProcesses {
    processes: Vec<TrackedChild>,
    pub(crate) environment: Vec<(OsString, OsString)>,
}

struct TrackedChild {
    process: Child,
    alive: Option<Arc<AtomicBool>>,
}
impl Drop for TrackedChild {
    fn drop(&mut self) {
        if let Some(alive) = &self.alive {
            alive.store(false, Ordering::Release);
        }
    }
}

impl ChildProcesses {
    pub(crate) fn spawn_requested(
        &mut self,
        server: &ServerState,
        arguments: &[OsString],
    ) -> Result<bool> {
        let Some((program, arguments)) = arguments.split_first() else {
            return Ok(false);
        };
        self.spawn(server, program, arguments)?;
        Ok(true)
    }

    pub(crate) fn apply(
        &mut self,
        server: &ServerState,
        command: HostCommand,
    ) -> Result<HostCommandEffect> {
        match command {
            HostCommand::Launch { program, arguments } => {
                self.spawn(server, &program, &arguments)?;
                Ok(HostCommandEffect::Continue)
            }
            HostCommand::AdjustOutputScale(adjustment) => {
                Ok(HostCommandEffect::AdjustOutputScale(adjustment))
            }
            HostCommand::MatchOutputPhysicalScale => {
                Ok(HostCommandEffect::MatchOutputPhysicalScale)
            }
            HostCommand::Exit => Ok(HostCommandEffect::Exit),
        }
    }

    pub(crate) fn reap(&mut self) {
        self.processes.retain_mut(|process| {
            process
                .process
                .try_wait()
                .map(|status| status.is_none())
                .unwrap_or(true)
        });
    }

    fn spawn(
        &mut self,
        server: &ServerState,
        program: &OsStr,
        arguments: &[OsString],
    ) -> Result<()> {
        self.spawn_at(server, program, arguments, ChildLaunchContext::default())
            .map(|_| ())
    }

    fn spawn_at(
        &mut self,
        server: &ServerState,
        program: &OsStr,
        arguments: &[OsString],
        launch: ChildLaunchContext<'_>,
    ) -> Result<u32> {
        let _launch_span =
            tracing::trace_span!(target: crate::PROFILE_TARGET, "host_launch_client").entered();
        let _reservation = DescriptorReservation::new("launch application", 32)?;
        let mut command = Command::new(program);
        command.args(arguments);
        if let Some(directory) = launch.directory {
            command.current_dir(directory);
        }
        configure_client_command(
            &mut command,
            launch.attributed_socket.unwrap_or(&server.socket_name),
            if launch.attributed_socket.is_some() {
                None
            } else {
                server.x11_display()
            },
            server.cursor_configuration(),
            &self.environment,
        );
        command.env("WELD_SESSION", &server.socket_name);
        if let Some(audio) = launch.audio {
            command.envs(audio.environment());
        }
        if let Some(id) = launch.launch_id {
            command.env(launch::lifetime::CONTEXT_ENV, launch::lifetime::context(id));
            weld_audio::attribute_launch(&mut command, id)?;
        }
        let child = command
            .spawn()
            .with_context(|| format!("failed to spawn Wayland client {program:?}"))?;
        tracing::trace!(
            target: crate::PROFILE_TARGET,
            ?program,
            process_id = child.id(),
            "launched Wayland client"
        );
        let process_id = child.id();
        let alive = launch.activity.map(|activity| {
            activity.start_process(child.id());
            activity.root_alive.clone()
        });
        self.processes.push(TrackedChild {
            process: child,
            alive,
        });
        Ok(process_id)
    }
}

/// Configures display endpoints, IPC overrides, and cursor defaults for child apps.
fn configure_client_command(
    command: &mut Command,
    socket_name: &OsStr,
    x11_display: Option<u32>,
    cursor: &CursorConfiguration,
    environment: &[(OsString, OsString)],
) {
    command
        .env("WAYLAND_DISPLAY", socket_name)
        .env("GDK_BACKEND", "wayland")
        .env("QT_QPA_PLATFORM", "wayland")
        .env("SDL_VIDEODRIVER", "wayland")
        .env("SDL_VIDEO_DRIVER", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1")
        .env("NIXOS_OZONE_WL", "1")
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .env_remove("SWAYSOCK")
        .env_remove("I3SOCK")
        .env_remove("WAYLAND_SOCKET");
    if let Some(display) = x11_display {
        command.env("DISPLAY", format!(":{display}"));
        // Let toolkit backend discovery use this session's two display endpoints.
        for key in [
            "GDK_BACKEND",
            "QT_QPA_PLATFORM",
            "SDL_VIDEODRIVER",
            "SDL_VIDEO_DRIVER",
        ] {
            command.env_remove(key);
        }
    }
    command
        .envs(environment.iter().cloned())
        .env("XCURSOR_THEME", cursor.theme())
        .env("XCURSOR_SIZE", cursor.size().to_string());
}

/// Pending policy and composition work in [`FrameState`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PendingWork {
    /// No policy update or composition is queued.
    Idle,
    /// The latest composition is complete and presentable; `remaining`
    /// additional settled policy+compose passes are scheduled for later frames.
    Settling { remaining: u8 },
    /// Composition is dirty without requiring a Bevy policy update;
    /// `settle_after` settled passes remain once this composition finishes.
    ComposeOnly { settle_after: u8 },
    /// A policy update is dirty without forcing composition unless redraw fires.
    PolicyOnly,
    /// Both policy and composition are dirty for this frame; `settle_after`
    /// settled passes remain once this composition finishes.
    PolicyAndCompose { settle_after: u8 },
}

/// Whether the most recently rendered frame (or hardware cursor) still needs presentation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PresentDemand {
    Clean,
    Needed,
}

/// Frame-interval pacing gate for [`PendingWork`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PacingGate {
    Ready,
    WaitingUntil(Instant),
}

impl PacingGate {
    fn is_ready(self, now: Instant) -> bool {
        match self {
            Self::Ready => true,
            Self::WaitingUntil(deadline) => deadline <= now,
        }
    }

    fn timeout(self, now: Instant, max_interval: Duration) -> Duration {
        match self {
            Self::Ready => Duration::ZERO,
            Self::WaitingUntil(deadline) => {
                deadline.saturating_duration_since(now).min(max_interval)
            }
        }
    }
}

/// Deferred DRM input wake waiting to promote into [`PendingWork::PolicyOnly`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputWakeGate {
    Idle,
    Pending { earliest: Instant },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FrameEvent {
    RequestPresent,
    RequestUpdate,
    RequestContent,
    RequestComposition,
    RequestSettledComposition,
    DeferInputWake { earliest: Instant },
    PollInputWake { now: Instant },
    ApplicationAdvanced { now: Instant },
    CompositionRendered { now: Instant },
    Presented,
    PhysicalFrameRetired,
}

#[derive(Debug)]
pub(crate) struct FrameState {
    work: PendingWork,
    present: PresentDemand,
    pacing: PacingGate,
    input_wake: InputWakeGate,
    frame_interval: Duration,
}

impl Default for FrameState {
    fn default() -> Self {
        Self::with_interval(FRAME_INTERVAL)
    }
}

impl FrameState {
    pub(crate) fn with_interval(frame_interval: Duration) -> Self {
        Self {
            // Bevy's own winit runner forces five startup updates because
            // plugin startup, layout, extraction, and GPU asset preparation
            // need not settle in one pass. Weld drives those stages manually.
            work: PendingWork::PolicyAndCompose {
                settle_after: BEVY_SETTLE_COMPOSITIONS,
            },
            present: PresentDemand::Needed,
            pacing: PacingGate::Ready,
            input_wake: InputWakeGate::Idle,
            frame_interval,
        }
    }

    pub(crate) fn apply(&mut self, event: FrameEvent) {
        match event {
            FrameEvent::RequestPresent => {
                self.present = PresentDemand::Needed;
            }
            FrameEvent::RequestUpdate => {
                self.work = match self.work {
                    PendingWork::Idle => PendingWork::PolicyOnly,
                    PendingWork::Settling { remaining } => PendingWork::PolicyAndCompose {
                        settle_after: remaining,
                    },
                    PendingWork::ComposeOnly { settle_after } => {
                        PendingWork::PolicyAndCompose { settle_after }
                    }
                    PendingWork::PolicyOnly => PendingWork::PolicyOnly,
                    PendingWork::PolicyAndCompose { settle_after } => {
                        PendingWork::PolicyAndCompose { settle_after }
                    }
                };
            }
            FrameEvent::RequestContent => {
                self.work = match self.work {
                    PendingWork::Idle => PendingWork::ComposeOnly { settle_after: 0 },
                    PendingWork::Settling { remaining } => PendingWork::ComposeOnly {
                        settle_after: remaining,
                    },
                    PendingWork::ComposeOnly { settle_after } => {
                        PendingWork::ComposeOnly { settle_after }
                    }
                    PendingWork::PolicyOnly => PendingWork::PolicyAndCompose { settle_after: 0 },
                    PendingWork::PolicyAndCompose { settle_after } => {
                        PendingWork::PolicyAndCompose { settle_after }
                    }
                };
            }
            FrameEvent::RequestComposition => {
                let settle_after = self.settle_compositions_remaining();
                self.work = PendingWork::PolicyAndCompose { settle_after };
            }
            FrameEvent::RequestSettledComposition => {
                self.work = PendingWork::PolicyAndCompose {
                    settle_after: BEVY_SETTLE_COMPOSITIONS,
                };
            }
            FrameEvent::DeferInputWake { earliest } => {
                if matches!(self.input_wake, InputWakeGate::Idle) {
                    self.input_wake = InputWakeGate::Pending { earliest };
                }
            }
            FrameEvent::PollInputWake { now } => {
                if let InputWakeGate::Pending { earliest } = self.input_wake
                    && now >= earliest
                {
                    self.input_wake = InputWakeGate::Idle;
                    self.apply(FrameEvent::RequestUpdate);
                }
            }
            FrameEvent::ApplicationAdvanced { now } => {
                self.work = match self.work {
                    PendingWork::Idle | PendingWork::PolicyOnly => PendingWork::Idle,
                    PendingWork::Settling { remaining } => PendingWork::Settling { remaining },
                    PendingWork::ComposeOnly { settle_after }
                    | PendingWork::PolicyAndCompose { settle_after } => {
                        PendingWork::ComposeOnly { settle_after }
                    }
                };
                self.pacing = PacingGate::WaitingUntil(now + self.frame_interval);
                self.input_wake = InputWakeGate::Idle;
            }
            FrameEvent::CompositionRendered { now } => {
                let next_settle = self.settle_compositions_remaining().saturating_sub(1);
                self.work = if next_settle > 0 {
                    PendingWork::Settling {
                        remaining: next_settle,
                    }
                } else {
                    PendingWork::Idle
                };
                self.present = PresentDemand::Needed;
                self.pacing = PacingGate::WaitingUntil(now + self.frame_interval);
            }
            FrameEvent::Presented => {
                self.present = PresentDemand::Clean;
            }
            FrameEvent::PhysicalFrameRetired => {
                self.present = PresentDemand::Clean;
                self.pacing = PacingGate::Ready;
                if matches!(self.input_wake, InputWakeGate::Pending { .. }) {
                    self.input_wake = InputWakeGate::Idle;
                    self.apply(FrameEvent::RequestUpdate);
                }
            }
        }
    }

    pub(crate) const fn update_dirty(&self) -> bool {
        matches!(
            self.work,
            PendingWork::PolicyOnly | PendingWork::PolicyAndCompose { .. }
        )
    }

    pub(crate) const fn composition_dirty(&self) -> bool {
        matches!(
            self.work,
            PendingWork::ComposeOnly { .. } | PendingWork::PolicyAndCompose { .. }
        )
    }

    #[cfg(test)]
    pub(crate) const fn present_needed(&self) -> bool {
        matches!(self.present, PresentDemand::Needed)
    }

    pub(crate) const fn settle_compositions_remaining(&self) -> u8 {
        match self.work {
            PendingWork::Idle | PendingWork::PolicyOnly => 0,
            PendingWork::Settling { remaining } => remaining,
            PendingWork::ComposeOnly { settle_after }
            | PendingWork::PolicyAndCompose { settle_after } => settle_after,
        }
    }

    pub(crate) const fn presentation_due(&self) -> bool {
        matches!(self.present, PresentDemand::Needed) && !self.composition_dirty()
    }

    pub(crate) fn request_update(&mut self) {
        self.apply(FrameEvent::RequestUpdate);
    }

    pub(crate) fn request_composition(&mut self) {
        self.apply(FrameEvent::RequestComposition);
    }

    pub(crate) fn request_content(&mut self) {
        self.apply(FrameEvent::RequestContent);
    }

    /// Request enough paced compositions for deferred Bevy work to settle.
    ///
    /// Structural changes such as newly mapped surface trees can span main
    /// schedules, render extraction, asset preparation, and the GPU queue.
    pub(crate) fn request_settled_composition(&mut self) {
        self.apply(FrameEvent::RequestSettledComposition);
    }

    pub(crate) fn request_present(&mut self) {
        self.apply(FrameEvent::RequestPresent);
    }

    pub(crate) fn defer_input_wake(&mut self, earliest: Instant) {
        self.apply(FrameEvent::DeferInputWake { earliest });
    }

    pub(crate) fn poll_input_wake(&mut self, now: Instant) {
        self.apply(FrameEvent::PollInputWake { now });
    }

    pub(crate) fn update_due(&self, now: Instant) -> bool {
        matches!(
            self.work,
            PendingWork::PolicyOnly
                | PendingWork::PolicyAndCompose { .. }
                | PendingWork::Settling { .. }
        ) && self.pacing.is_ready(now)
    }

    pub(crate) fn composition_due(&self, now: Instant) -> bool {
        matches!(
            self.work,
            PendingWork::ComposeOnly { .. }
                | PendingWork::PolicyAndCompose { .. }
                | PendingWork::Settling { .. }
        ) && self.pacing.is_ready(now)
    }

    pub(crate) fn composition_timeout(&self, now: Instant) -> Duration {
        let mut timeout = if self.work_pending() {
            self.pacing.timeout(now, self.frame_interval)
        } else {
            MAINTENANCE_INTERVAL
        };
        if let InputWakeGate::Pending { earliest } = self.input_wake {
            timeout = timeout.min(earliest.saturating_duration_since(now));
        }
        timeout
    }

    pub(crate) fn application_advanced(&mut self, now: Instant) {
        self.apply(FrameEvent::ApplicationAdvanced { now });
    }

    pub(crate) fn composition_rendered(&mut self, now: Instant) {
        self.apply(FrameEvent::CompositionRendered { now });
    }

    pub(crate) fn presented(&mut self) {
        self.apply(FrameEvent::Presented);
    }

    /// Retires a physical frame and makes its vblank the next pacing origin.
    pub(crate) fn physical_frame_retired(&mut self) {
        self.apply(FrameEvent::PhysicalFrameRetired);
    }

    const fn work_pending(&self) -> bool {
        !matches!(self.work, PendingWork::Idle)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct IterationWork {
    pub(crate) advance_main: bool,
    pub(crate) render_composition: bool,
}

pub(crate) const fn iteration_work(update_due: bool, composition_due: bool) -> IterationWork {
    IterationWork {
        advance_main: update_due,
        render_composition: composition_due,
    }
}

pub(crate) struct PendingCapture {
    pub(crate) path: PathBuf,
    pub(crate) remote_request_id: Option<u64>,
    pub(crate) deadline: Instant,
    pub(crate) wait_for_client: bool,
    pub(crate) task: Option<crate::renderer::capture_task::CaptureTask>,
}

impl PendingCapture {
    pub(crate) fn startup(path: PathBuf, wait_for_client: bool) -> Self {
        Self {
            path,
            remote_request_id: None,
            deadline: Instant::now() + CAPTURE_DEADLINE,
            wait_for_client,
            task: None,
        }
    }

    pub(crate) fn remote(request_id: u64, path: PathBuf) -> Self {
        Self {
            path,
            remote_request_id: Some(request_id),
            deadline: Instant::now() + CAPTURE_DEADLINE,
            wait_for_client: false,
            task: None,
        }
    }

    pub(crate) const fn is_startup(&self) -> bool {
        self.remote_request_id.is_none()
    }
}

pub(crate) fn finish_capture(
    pending: &mut Option<PendingCapture>,
    application: &mut dyn crate::host::ApplicationHost,
) -> Result<bool> {
    let Some(result) = pending
        .as_ref()
        .and_then(|capture| capture.task.as_ref()?.poll())
    else {
        return Ok(true);
    };
    let capture = pending
        .take()
        .context("completed capture request disappeared")?;
    if let Some(request_id) = capture.remote_request_id {
        application
            .composition()
            .context("capture requires local composition")?
            .complete_capture(request_id, result.map(|_| ()));
        Ok(true)
    } else {
        result.map_err(anyhow::Error::msg)?;
        tracing::info!(path = %capture.path.display(), "startup screenshot saved");
        Ok(false)
    }
}

#[cfg(test)]
mod launch_tests {
    use super::{BackendEvents, configure_client_command};
    use crate::cursor::CursorConfiguration;
    use std::{ffi::OsStr, process::Command};

    #[test]
    fn launch_environment_owns_both_display_endpoints() {
        for display in [None, Some(17)] {
            let mut command = Command::new("test-client");
            command
                .env("DISPLAY", ":foreign")
                .env("XCURSOR_THEME", "Old")
                .env("XCURSOR_SIZE", "24")
                .env("SWAYSOCK", "/foreign/sway.sock")
                .env("I3SOCK", "/foreign/i3.sock")
                .env("WAYLAND_SOCKET", "99");
            let cursor =
                CursorConfiguration::new("Configured", 36).expect("valid cursor configuration");
            configure_client_command(
                &mut command,
                OsStr::new("weld-private"),
                display,
                &cursor,
                &[],
            );
            let value = |name: &str| {
                command
                    .get_envs()
                    .find(|(key, _)| *key == OsStr::new(name))
                    .map(|(_, value)| value)
            };
            assert_eq!(
                value("WAYLAND_DISPLAY"),
                Some(Some(OsStr::new("weld-private")))
            );
            assert_eq!(value("WAYLAND_SOCKET"), Some(None));
            assert_eq!(value("XCURSOR_THEME"), Some(Some(OsStr::new("Configured"))));
            assert_eq!(value("XCURSOR_SIZE"), Some(Some(OsStr::new("36"))));
            assert_eq!(value("SWAYSOCK"), Some(None));
            assert_eq!(value("I3SOCK"), Some(None));
            assert_eq!(value("DISPLAY"), Some(display.map(|_| OsStr::new(":17"))));
            assert_eq!(
                value("GDK_BACKEND"),
                Some(if display.is_some() {
                    None
                } else {
                    Some(OsStr::new("wayland"))
                })
            );
        }
    }

    #[test]
    fn backend_publishers_preserve_dispatch_order_and_drain_once() {
        let queue = BackendEvents::default();
        let producer = queue.clone();
        producer.push_back(1);
        queue.push_back(2);
        assert_eq!(queue.pop_front(), Some(1));
        producer.push_back(3);
        assert_eq!(queue.pop_front(), Some(2));
        assert_eq!(queue.pop_front(), Some(3));
        assert!(queue.is_empty());
    }
}

#[cfg(test)]
mod frame_state_tests {
    use std::time::{Duration, Instant};

    use super::FrameState;

    #[test]
    fn physical_retirement_makes_pending_composition_immediately_due() {
        let interval = Duration::from_millis(16);
        let rendered_at = Instant::now();
        let mut state = FrameState::with_interval(interval);
        state.composition_rendered(rendered_at);
        state.request_composition();
        let vblank_at = rendered_at + Duration::from_millis(4);

        assert!(!state.composition_due(vblank_at));
        state.physical_frame_retired();

        assert!(state.composition_due(vblank_at));
        assert!(!state.present_needed());
    }

    #[test]
    fn physical_retirement_keeps_an_idle_frame_state_asleep() {
        let interval = Duration::from_millis(16);
        let now = Instant::now();
        let mut state = FrameState::with_interval(interval);
        for _ in 0..5 {
            state.composition_rendered(now);
        }
        state.presented();

        state.physical_frame_retired();

        assert!(!state.work_pending());
        assert_eq!(state.composition_timeout(now), super::MAINTENANCE_INTERVAL);
    }

    #[test]
    fn deferred_input_wake_promotes_on_retirement_and_respects_pacing_gate() {
        let interval = Duration::from_millis(16);
        let rendered_at = Instant::now();
        let mut state = FrameState::with_interval(interval);
        for _ in 0..5 {
            state.composition_rendered(rendered_at);
        }
        state.presented();

        let input_ready = rendered_at + Duration::from_millis(4);
        state.defer_input_wake(input_ready);
        // Before earliest wake, timeout is bounded by earliest input wake.
        assert_eq!(
            state.composition_timeout(rendered_at),
            Duration::from_millis(4)
        );
        // Once earliest wake is reached, polling promotes to PolicyOnly without
        // causing a zero-timeout spin while the frame pacing gate is still waiting.
        state.poll_input_wake(input_ready);
        assert!(!state.update_due(input_ready));
        assert_eq!(
            state.composition_timeout(input_ready),
            Duration::from_millis(12)
        );

        // Retiring a physical frame clears the pacing gate and promotes pending input.
        let mut retirement_state = FrameState::with_interval(interval);
        for _ in 0..5 {
            retirement_state.composition_rendered(rendered_at);
        }
        retirement_state.presented();
        retirement_state.defer_input_wake(rendered_at + Duration::from_millis(8));
        retirement_state.physical_frame_retired();
        assert!(retirement_state.update_due(input_ready));
        assert!(!retirement_state.composition_due(input_ready));
    }

    #[test]
    fn application_advanced_while_compose_pending_preserves_composition_and_settle_count() {
        let interval = Duration::from_millis(16);
        let now = Instant::now();
        let mut state = FrameState::with_interval(interval);
        state.request_settled_composition();
        assert!(state.update_due(now));
        assert!(state.composition_due(now));

        // Advancing policy alone (e.g. while a physical output is busy) keeps
        // composition and its settle count intact.
        state.application_advanced(now);
        assert!(!state.update_due(now + interval));
        assert!(state.composition_due(now + interval));

        state.composition_rendered(now + interval);
        assert!(state.present_needed());
        assert!(state.work_pending());
        assert!(state.composition_due(now + interval * 2));
    }
}
