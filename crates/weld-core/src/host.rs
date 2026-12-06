//! Application-host contract driven by Weld's native backends.

use std::{
    ffi::OsString,
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result};
use calloop::signals::{Signal, Signals};
use tracing::warn;
use weld_client::{ClientAdapterRegistration, ClientBufferUseId, ClientRuntimeAdapter};
use weld_output::OutputSettings;

use crate::{
    desktop_window::{DesktopWindow, DesktopWindowRequest},
    dmabuf::DmabufContext,
    input::{KeyboardRepeatMode, RawSeatEvent},
    output::{OutputConfiguration, OutputHead, OutputId, OutputScale},
    runtime::HostCommand,
    surface::Extent,
    workspace::{DesktopWorkspace, DesktopWorkspaceId},
};
use weld_client::{ClientPointerRouteUpdate, ClientRequest, ClientSurfaceEvent};

/// Local pointer drag state published before window admission and hit testing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToplevelDrag {
    pub preview: Option<ToplevelDragPreview>,
}

/// Desktop pointer position and client-supplied hotspot in window-geometry coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToplevelDragPreview {
    pub surface: crate::surface::SurfaceId,
    pub pointer: weld_client::InputPosition,
    pub offset: (i32, i32),
}

/// Distribution options consumed by either host backend.
#[derive(Default)]
pub(crate) struct RunOptions {
    pub(crate) launch_requests: Option<crate::runtime::launch::LaunchRequests>,
    pub(crate) drag_requests: Option<crate::runtime::drag::DragRequests>,
    pub(crate) client_environment: Vec<(OsString, OsString)>,
    pub(crate) client: Vec<OsString>,
    pub(crate) screenshot: Option<PathBuf>,
    pub(crate) remote_debug_enabled: bool,
    pub(crate) output_scale: OutputScale,
    pub(crate) output_settings: OutputSettings,
    pub(crate) socket_name: Option<String>,
    pub(crate) keyboard_repeat_mode: Option<KeyboardRepeatMode>,
    pub(crate) xwayland: bool,
}

/// Native host selected before an application is constructed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HostBackend {
    #[default]
    Nested,
    Drm,
}

/// Configures and opens a native compositor host before application setup.
#[derive(Default)]
pub struct HostBuilder {
    backend: HostBackend,
    options: RunOptions,
    output_scale: Option<OutputScale>,
}

impl HostBuilder {
    pub fn drag_requests(mut self, requests: crate::runtime::drag::DragRequests) -> Self {
        self.options.drag_requests = Some(requests);
        self
    }
    /// Installs administrative process launch requests on this host's event loop.
    pub fn launch_requests(mut self, requests: crate::runtime::launch::LaunchRequests) -> Self {
        self.options.launch_requests = Some(requests);
        self
    }
    /// Environment overrides for processes launched inside this compositor session.
    pub fn client_environment(mut self, environment: Vec<(OsString, OsString)>) -> Self {
        self.options.client_environment = environment;
        self
    }
    /// Enables this host's rootless X11 compatibility server.
    pub fn xwayland(mut self, enabled: bool) -> Self {
        self.options.xwayland = enabled;
        self
    }
    /// Creates a builder that prepares the nested backend by default.
    pub fn new() -> Self {
        Self::default()
    }

    /// Selects the native backend to prepare.
    pub fn backend(mut self, backend: HostBackend) -> Self {
        self.backend = backend;
        self
    }

    /// Configures an optional client command to launch once the host is ready.
    pub fn launch<I, S>(mut self, command: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.options.client = command.into_iter().map(Into::into).collect();
        self
    }

    /// Requests a startup screenshot at the given path.
    pub fn screenshot(mut self, path: Option<PathBuf>) -> Self {
        self.options.screenshot = path;
        self
    }

    /// Records whether the host must remain live for remote capture requests.
    pub fn remote_debug_enabled(mut self, enabled: bool) -> Self {
        self.options.remote_debug_enabled = enabled;
        self
    }

    /// Configures an explicit scale for standalone DRM output.
    pub fn output_scale(mut self, scale: Option<OutputScale>) -> Self {
        self.output_scale = scale;
        self
    }

    /// Supplies preferences resolved by each native output's connector name.
    pub fn output_settings(mut self, settings: OutputSettings) -> Self {
        self.options.output_settings = settings;
        self
    }

    /// Selects an explicit Wayland socket name for this compositor instance.
    pub fn socket_name(mut self, socket_name: Option<String>) -> Self {
        self.options.socket_name = socket_name;
        self
    }

    /// Overrides repeat ownership. Nested defaults to upstream/compositor repeats;
    /// DRM defaults to client timers until a native repeat scheduler is available.
    pub fn keyboard_repeat_mode(mut self, mode: Option<KeyboardRepeatMode>) -> Self {
        self.options.keyboard_repeat_mode = mode;
        self
    }

    /// Opens the selected backend and GPU resources on the current thread.
    pub fn prepare(mut self) -> Result<PreparedHost> {
        // Install the signalfd mask before the backend creates wgpu or any
        // application workers. Subsequently created threads inherit it.
        let signals = Signals::new(&[Signal::SIGINT, Signal::SIGTERM])
            .context("failed to initialize process signal handling")?;
        if (self.output_scale.is_some() || !self.options.output_settings.scales.is_empty())
            && self.backend == HostBackend::Nested
        {
            warn!("ignored explicit output scale because the nested backend follows its host");
        }
        self.options.output_scale = self.output_scale.unwrap_or_default();
        match self.backend {
            HostBackend::Nested => crate::backend::nested::prepare(self.options, signals),
            HostBackend::Drm => crate::backend::drm::prepare(self.options, signals),
        }
    }
}

#[cfg(test)]
mod output_scale_tests {
    use super::OutputScale;
    use crate::runtime::OutputScaleAdjustment;

    #[test]
    fn output_scale_rejects_non_positive_and_non_finite_values() {
        assert_eq!(OutputScale::new(1.25).expect("valid scale").value(), 1.25);
        assert!(OutputScale::new(0.0).is_err());
        assert!(OutputScale::new(-1.0).is_err());
        assert!(OutputScale::new(f64::NAN).is_err());
        assert!(OutputScale::new(f64::INFINITY).is_err());
        assert!("0".parse::<OutputScale>().is_err());
    }

    #[test]
    fn output_scale_adjustments_snap_to_directional_quarter_steps() {
        let scale = OutputScale::new(1.1).expect("valid scale");
        assert_eq!(
            scale.adjust(OutputScaleAdjustment::Increase),
            Some(OutputScale::new(1.25).expect("valid scale"))
        );
        assert_eq!(
            scale.adjust(OutputScaleAdjustment::Decrease),
            Some(OutputScale::new(1.0).expect("valid scale"))
        );
        assert_eq!(
            OutputScale::new(0.25)
                .expect("valid scale")
                .adjust(OutputScaleAdjustment::Decrease),
            None
        );
        assert_eq!(
            OutputScale::new(0.1)
                .expect("valid scale")
                .adjust(OutputScaleAdjustment::Decrease),
            None
        );
    }
}

/// GPU and output state required to construct a Bevy-backed application host.
#[derive(Clone)]
pub struct RenderContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub dmabuf: DmabufContext,
    pub output_heads: Vec<OutputHead>,
    pub outputs: Vec<OutputConfiguration>,
    pub composition_format: wgpu::TextureFormat,
}

type RunPreparedHost = Box<
    dyn FnOnce(
        Box<dyn ApplicationHost>,
        Vec<ClientRuntimeAdapter>,
        Vec<ClientRuntimeWakeSource>,
    ) -> Result<()>,
>;

/// One adapter-owned readiness source integrated into the native calloop.
pub struct ClientRuntimeWakeSource {
    descriptor: Box<dyn AsFd>,
    prepare: Box<dyn Fn() -> io::Result<()>>,
}

impl ClientRuntimeWakeSource {
    pub fn new(
        descriptor: impl AsFd + 'static,
        prepare: impl Fn() -> io::Result<()> + 'static,
    ) -> Self {
        Self {
            descriptor: Box::new(descriptor),
            prepare: Box::new(prepare),
        }
    }

    fn prepare(&self) -> io::Result<()> {
        (self.prepare)()
    }
}

impl AsFd for ClientRuntimeWakeSource {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.descriptor.as_fd()
    }
}

/// Thread-safe notification handle for work completed outside the host loop.
#[derive(Clone)]
pub struct ClientRuntimeNotifier {
    event: Arc<OwnedFd>,
}

impl ClientRuntimeNotifier {
    /// Wakes the host loop. Multiple pending notifications are coalesced by eventfd.
    pub fn notify(&self) -> io::Result<()> {
        match rustix::io::write(self.event.as_fd(), &1_u64.to_ne_bytes()) {
            Ok(_) | Err(rustix::io::Errno::AGAIN) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Clone)]
struct SharedWakeDescriptor(Arc<OwnedFd>);

impl AsFd for SharedWakeDescriptor {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Creates a worker notifier paired with one level-triggered host wake source.
pub fn client_runtime_notifier() -> io::Result<(ClientRuntimeNotifier, ClientRuntimeWakeSource)> {
    let descriptor = rustix::event::eventfd(
        0,
        rustix::event::EventfdFlags::CLOEXEC | rustix::event::EventfdFlags::NONBLOCK,
    )?;
    let event = Arc::new(descriptor);
    let notifier = ClientRuntimeNotifier {
        event: event.clone(),
    };
    let descriptor = SharedWakeDescriptor(event.clone());
    let source = ClientRuntimeWakeSource::new(descriptor, move || {
        let mut counter = [0; std::mem::size_of::<u64>()];
        match rustix::io::read(event.as_fd(), &mut counter) {
            Ok(bytes) if bytes == counter.len() => Ok(()),
            Ok(bytes) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("eventfd returned {bytes} bytes"),
            )),
            Err(rustix::io::Errno::AGAIN) => Ok(()),
            Err(error) => Err(error.into()),
        }
    });
    Ok((notifier, source))
}

pub(crate) fn register_client_wake_sources<Data: 'static>(
    handle: &calloop::LoopHandle<'static, Data>,
    sources: Vec<ClientRuntimeWakeSource>,
) -> Result<()> {
    use calloop::{Interest, Mode, PostAction, generic::Generic};

    for source in sources {
        handle
            .insert_source(
                Generic::new(source, Interest::READ, Mode::Level),
                |_, source, _| {
                    source.prepare()?;
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|error| {
                anyhow::anyhow!("failed to register a client runtime wake source: {error}")
            })?;
    }
    Ok(())
}

/// Native event-loop state ready to drive one application host.
pub struct PreparedRuntime {
    run: RunPreparedHost,
}

impl PreparedRuntime {
    pub(crate) fn new(
        run: impl FnOnce(
            Box<dyn ApplicationHost>,
            Vec<ClientRuntimeAdapter>,
            Vec<ClientRuntimeWakeSource>,
        ) -> Result<()>
        + 'static,
    ) -> Self {
        Self { run: Box::new(run) }
    }

    /// Drives the prepared native event loop with one application host.
    ///
    /// This must run on the thread that prepared the host.
    pub fn run(
        self,
        host: impl ApplicationHost + 'static,
        adapters: Vec<ClientRuntimeAdapter>,
        wake_sources: Vec<ClientRuntimeWakeSource>,
    ) -> Result<()> {
        (self.run)(Box::new(host), adapters, wake_sources)
    }
}

/// A native host whose GPU is ready for application construction.
pub struct PreparedHost {
    context: RenderContext,
    runtime: PreparedRuntime,
    client_adapters: Vec<ClientAdapterRegistration>,
}

impl PreparedHost {
    pub(crate) fn new(
        context: RenderContext,
        client_adapters: Vec<ClientAdapterRegistration>,
        run: impl FnOnce(
            Box<dyn ApplicationHost>,
            Vec<ClientRuntimeAdapter>,
            Vec<ClientRuntimeWakeSource>,
        ) -> Result<()>
        + 'static,
    ) -> Self {
        Self {
            context,
            runtime: PreparedRuntime::new(run),
            client_adapters,
        }
    }

    /// Borrows the GPU context needed to construct an application host.
    pub const fn render_context(&self) -> &RenderContext {
        &self.context
    }

    /// Separates the GPU context from the one-shot native runtime.
    pub fn into_parts(
        self,
    ) -> (
        RenderContext,
        PreparedRuntime,
        Vec<ClientAdapterRegistration>,
    ) {
        (self.context, self.runtime, self.client_adapters)
    }
}

#[derive(Debug)]
pub struct CaptureRequest {
    pub request_id: u64,
    pub path: PathBuf,
}

/// Scheduling work requested by one host surface event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompositionDemand {
    /// Retain content until another opportunity; no local policy or render wake.
    /// Independent client consumers continue servicing their own demand.
    Deferred,
    /// Refresh surface content; ingress decides whether policy also needs updating.
    Content,
    /// Update application state and render once.
    Ordinary,
    /// Several paced application/render passes let structural work converge.
    Settle,
}

/// Disposition returned by [`HostPolicy::enqueue_input_event`].
///
/// Separates client protocol forwarding from waking the Bevy policy schedule:
/// interior pointer motion over an already-focused client surface can be
/// forwarded directly by core without triggering a Bevy update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputDisposition {
    /// Whether core should forward the raw input event to the focused client.
    pub forward: bool,
    /// Whether the host must schedule a Bevy policy update for this event.
    pub wake_policy: bool,
}

impl InputDisposition {
    /// Forward to the focused client and wake policy on the next frame.
    pub const fn forward_and_wake() -> Self {
        Self {
            forward: true,
            wake_policy: true,
        }
    }

    /// Forward directly to the focused client without waking policy.
    pub const fn forward_only() -> Self {
        Self {
            forward: true,
            wake_policy: false,
        }
    }

    /// Consume the event in compositor policy (do not forward to clients).
    pub const fn consume() -> Self {
        Self {
            forward: false,
            wake_policy: true,
        }
    }
}

/// Application policy, independent of whether the host renders locally.
pub trait HostPolicy {
    /// Current global pointer location and the mapped window under it after picking.
    fn picked_window(&self) -> Option<(weld_client::InputPosition, crate::surface::SurfaceId)> {
        None
    }
    fn update_toplevel_drag(&mut self, _drag: Option<ToplevelDrag>) {}
    /// First publication enables the desktop window-management protocol.
    fn take_desktop_windows(&mut self) -> Option<Vec<DesktopWindow>> {
        None
    }
    /// Enqueues native switcher actions for policy validation and application.
    fn request_desktop_windows(&mut self, _requests: Vec<DesktopWindowRequest>) {}
    /// Consume coalesced externally queued policy work after host wake dispatch.
    fn take_policy_wake(&mut self) -> bool {
        false
    }
    /// Returns a changed inventory; the first publication enables workspace control.
    fn take_desktop_workspaces(&mut self) -> Option<Vec<DesktopWorkspace>> {
        None
    }
    /// Enqueues one committed protocol transaction for the next policy update.
    fn activate_desktop_workspaces(&mut self, _workspaces: Vec<DesktopWorkspaceId>) {}
    fn enqueue_client_event(&mut self, event: ClientSurfaceEvent) -> CompositionDemand;
    /// Apply selected surface content before presentation. Returns true when
    /// geometry, lifecycle or asset changes require an application update.
    fn prepare_presentation(&mut self) -> bool {
        false
    }
    /// Buffers an input event for the next application frame and reports
    /// whether core should forward it to the focused client and whether
    /// Bevy policy must wake to re-evaluate routing or UI state.
    fn enqueue_input_event(&mut self, event: RawSeatEvent) -> InputDisposition;
    /// Effective shortcut modifiers withheld from local application keyboards.
    fn suppressed_local_modifiers(&self) -> weld_input::SeatModifiers {
        weld_input::SeatModifiers::default()
    }
    /// Reasserts the current keyboard selection after the native session resumes.
    /// Publish the resulting focus request through [`Self::take_client_requests`].
    fn restore_input_focus(&mut self) {}
    /// Advances policy and requests another paced update when returning true.
    /// With a local presenter this also requests composition. A presenter-free
    /// host does not render or impose Bevy's startup-settle passes.
    fn advance_main(&mut self, input_time: u32) -> bool;
    /// Services the restricted remote-control schedule without advancing the
    /// application world.
    fn service_remote_debug(&mut self);
    /// Reconciles enabled output geometry before the next main advance.
    fn update_output_topology(&mut self, outputs: &[OutputConfiguration]);
    /// Publishes output-local space remaining after desktop surface reservations.
    fn update_output_work_area(&mut self, _output: OutputId, _area: crate::geometry::LogicalRect) {}
    fn should_exit(&self) -> bool;
    fn take_pointer_route_updates(&mut self) -> Vec<ClientPointerRouteUpdate>;
    /// Retires newly blocked local input before publishing focus and pointer routes.
    fn take_local_input_retirements(&mut self) -> Vec<weld_client::ClientInputRetirement> {
        Vec::new()
    }
    fn take_cursor_update(&mut self) -> crate::cursor::CursorHostUpdate;
    fn take_host_commands(&mut self) -> Vec<HostCommand>;
    /// Publishes changed keyboard policy before the next native input batch.
    fn take_keyboard_settings(&mut self) -> Option<crate::input::KeyboardSettings> {
        None
    }
    /// Publishes a complete replacement of physical pointer-device preferences.
    fn take_pointer_device_settings(&mut self) -> Option<weld_input_config::PointerDeviceSettings> {
        None
    }
    /// Publishes a complete replacement of native output preferences.
    fn take_output_settings(&mut self) -> Option<OutputSettings> {
        None
    }
    fn take_virtual_terminal_switch_request(&mut self) -> Option<i32>;
    fn take_client_requests(&mut self) -> Vec<ClientRequest>;
    fn take_adapter_commands(&mut self) -> Vec<weld_client::ClientAdapterCommandEnvelope>;
}

/// Optional local rendering and capture capability. One application may supply
/// both this interface and [`HostPolicy`], borrowed sequentially by the runtime.
pub trait CompositionHost {
    /// Fills `frames` with the completed outputs.
    ///
    /// The buffer is cleared before rendering, retains its allocation between
    /// calls, and contains a complete composition only when this returns `Ok`.
    fn render_outputs(
        &mut self,
        requests: &[CompositionOutputRequest],
        frames: &mut Vec<CompositionOutputFrame>,
    ) -> Result<()>;
    fn complete_dmabuf_uses(&mut self, uses: &[ClientBufferUseId]);
    fn has_surface_frame(&self) -> bool;
    fn take_capture_request(&mut self) -> Option<CaptureRequest>;
    fn complete_capture(&mut self, request_id: u64, result: Result<(), String>);
    /// Reports whether local UI render settlement requires another composition pass.
    fn take_render_settlement(&mut self) -> bool {
        false
    }
    /// Returns an unoccluded client surface layer eligible for hardware DRM
    /// primary or overlay plane scanout on `output`, if any.
    fn scanout_candidate(&self, _output: OutputId) -> Option<ScanoutCandidate> {
        None
    }
}

/// Unoccluded client surface layer eligible for hardware DRM plane scanout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScanoutCandidate {
    /// Client surface owning this layer.
    pub surface: crate::surface::SurfaceId,
    /// Specific layer (root or subsurface) displaying the buffer.
    pub layer: weld_client::SurfaceLayerId,
    /// Committed surface tree revision currently bound to this layer.
    pub revision: u64,
    /// Source crop rectangle in buffer pixels `(x, y, width, height)`.
    pub source_x: f32,
    pub source_y: f32,
    pub source_width: f32,
    pub source_height: f32,
    /// Destination rectangle in output physical pixels `(x, y, width, height)`.
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_width: i32,
    pub dst_height: i32,
    /// Whether this layer covers the entire output for primary-plane direct scanout.
    pub covers_output: bool,
    /// Whether the layer's buffer format is opaque.
    pub opaque: bool,
}

/// One owner of policy and optional local composition; never two owners of an app.
pub trait ApplicationHost: HostPolicy {
    fn composition(&mut self) -> Option<&mut dyn CompositionHost>;
}

/// One concrete GPU view selected for the next application composition.
#[derive(Clone)]
pub struct CompositionTargetView {
    view: wgpu::TextureView,
    extent: Extent,
    format: wgpu::TextureFormat,
}

impl CompositionTargetView {
    pub fn new(view: wgpu::TextureView, extent: Extent, format: wgpu::TextureFormat) -> Self {
        Self {
            view,
            extent,
            format,
        }
    }

    pub fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    pub const fn extent(&self) -> Extent {
        self.extent
    }

    pub const fn format(&self) -> wgpu::TextureFormat {
        self.format
    }
}

/// Selects whether the application renders into its retained target or a
/// backend-leased external target for this composition.
#[derive(Clone)]
pub enum CompositionDestination {
    Owned,
    External(CompositionTargetView),
}

/// Output and destination selected for one member of an atomic composition.
pub struct CompositionOutputRequest {
    pub output: OutputId,
    pub destination: CompositionDestination,
}

/// Output identity paired with its completed composition.
pub struct CompositionOutputFrame {
    pub output: OutputId,
    pub frame: CompositionFrame,
    /// Client layers and commit revisions sampled by this completed composition.
    pub surfaces: Vec<SurfacePresentation>,
}

/// One client layer sampled into a completed output frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SurfacePresentation {
    pub surface: weld_client::ClientSurfaceId,
    pub revision: weld_client::ClientCommitRevision,
    pub layer: weld_client::SurfaceLayerId,
}

/// Completed application composition and any storage retained for readback.
pub struct CompositionFrame {
    target: CompositionTargetView,
    owned_texture: Option<wgpu::Texture>,
}

impl CompositionFrame {
    pub fn owned(target: CompositionTargetView, texture: wgpu::Texture) -> Self {
        Self {
            target,
            owned_texture: Some(texture),
        }
    }

    pub fn external(target: CompositionTargetView) -> Self {
        Self {
            target,
            owned_texture: None,
        }
    }

    pub const fn target(&self) -> &CompositionTargetView {
        &self.target
    }

    pub fn owned_texture(&self) -> Option<&wgpu::Texture> {
        self.owned_texture.as_ref()
    }
}
