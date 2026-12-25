//! Smithay Wayland-server boundary shared by host backends.

mod activation;
mod adapter;
mod capture;
mod cursor;
mod decoration;
mod desktop_window;
mod dmabuf;
mod file_drag;
mod gamma;
mod input_admission;
mod input_seat;
mod keyboard;
mod keyboard_focus;
mod kill_selection;
pub(crate) mod launch;
mod layer;
mod output;
#[cfg(test)]
mod output_tests;
mod pointer_constraints;
mod popup;
mod presentation;
pub(crate) mod presentation_time;
mod resize;
mod seat;
mod seat_bindings;
pub(crate) mod session_lock;
mod shm;
mod surface_tree;
mod toplevel;
mod toplevel_drag;
mod touch;
mod touch_grab;
mod window;
mod workspace;
mod xwayland;

pub use adapter::WaylandClientImporter;
pub(crate) use adapter::{
    WaylandClientBridge, WaylandClientWork, registration as client_registration,
};
pub(crate) use output::{OutputDescriptor, OutputMetrics, ServerOutputDefinition};
pub(crate) use pointer_constraints::PointerConstraintMode;
pub use surface_tree::{
    PendingSurfaceBufferContent, PendingSurfaceBufferUpdate, PendingSurfaceTreeSnapshot,
};

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    os::fd::AsFd,
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use smithay::{
    backend::allocator::dmabuf::DmabufSource,
    desktop::PopupManager,
    input::SeatState,
    output::Output,
    reexports::{
        calloop::{
            Interest, LoopHandle, Mode, PostAction,
            channel::{Channel, Event as ChannelEvent},
            generic::Generic,
        },
        wayland_protocols_misc::server_decoration::server::org_kde_kwin_server_decoration_manager::Mode as KdeDefaultMode,
        wayland_server::{
            Client, Display, DisplayHandle,
            backend::{ClientData, ClientId as WaylandClientId, DisconnectReason},
        },
    },
    utils::Transform,
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        cursor_shape::CursorShapeManagerState,
        drm_syncobj::DrmSyncPointSource,
        fractional_scale::FractionalScaleManagerState,
        output::OutputManagerState,
        pointer_constraints::PointerConstraintsState,
        pointer_gestures::PointerGesturesState,
        relative_pointer::RelativePointerManagerState,
        selection::{data_device::DataDeviceState, ext_data_control, wlr_data_control},
        shell::kde::decoration::KdeDecorationState,
        shell::xdg::{XdgShellState, decoration::XdgDecorationState},
        shm::ShmState,
        viewporter::ViewporterState,
    },
};
use tracing::{debug, warn};
use weld_client::{
    ClientBufferUseId, ClientId, ClientRequest, ClientSurfaceRequestKind, ClientSurfaceRole,
};

use crate::{
    OutputId,
    dmabuf::{DmabufCapabilities, DmabufEvent, DmabufSourceCache},
    input::{KeyboardRepeatMode, LegacyKeyRepeat},
    surface::{SurfaceId, WindowInteractionRequestKind},
};
use cursor::CursorSurfaceStore;
use dmabuf::{DmabufProtocol, DmabufReleaseStore};
use input_seat::InputSeat;
use output::install_output_metrics;
use popup::PopupStore;
use resize::{PendingResize, PendingResizeRequests};
use toplevel::ToplevelStore;

const WELD_SOCKET_NAME: &str = "weld-0";

/// Live Wayland DMA-BUF resolved from a [`crate::host::ScanoutCandidate`].
#[derive(Clone, Debug)]
pub(crate) struct ResolvedScanoutBuffer {
    pub(crate) buffer: smithay::backend::renderer::utils::Buffer,
    pub(crate) opaque: bool,
}

/// Tracks whether zero, one, or multiple client surfaces committed since the
/// last DRM physical composition, allowing overlay-only frames to skip
/// dirtying the primary composition plane.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum CommittedSurfaceSet {
    #[default]
    None,
    One(SurfaceId),
    Many,
}

impl CommittedSurfaceSet {
    fn record(&mut self, surface: SurfaceId) {
        *self = match *self {
            Self::None => Self::One(surface),
            Self::One(existing) if existing == surface => Self::One(existing),
            Self::One(_) | Self::Many => Self::Many,
        };
    }

    fn take_sole(&mut self) -> Option<SurfaceId> {
        match std::mem::take(self) {
            Self::One(surface) => Some(surface),
            Self::None | Self::Many => None,
        }
    }
}

/// Server-side presentation demand driven by explicit protocol events.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum PresentationDemand {
    #[default]
    Idle,
    /// A client committed content, frame callbacks, or protocol state requiring presentation.
    Requested,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PresentationDemandEvent {
    SurfaceCommitted,
    LayerLayoutChanged,
    ProtocolStateChanged,
    CallbacksRestored,
    CallbacksStaged,
}

impl PresentationDemand {
    pub(super) fn apply(&mut self, event: PresentationDemandEvent) {
        *self = match (*self, event) {
            (
                _,
                PresentationDemandEvent::SurfaceCommitted
                | PresentationDemandEvent::LayerLayoutChanged
                | PresentationDemandEvent::ProtocolStateChanged
                | PresentationDemandEvent::CallbacksRestored,
            ) => Self::Requested,
            (_, PresentationDemandEvent::CallbacksStaged) => Self::Idle,
        };
    }

    pub(crate) const fn is_requested(self) -> bool {
        matches!(self, Self::Requested)
    }
}

/// Smithay state kept outside Bevy's ECS world.
pub struct ServerState {
    // Taken only while dispatch runs callbacks borrowing this state.
    display: Option<Display<Self>>,
    pub display_handle: DisplayHandle,
    pub socket_name: OsString,
    compositor_state: CompositorState,
    capture: capture::ImageCaptures,
    gamma: gamma::GammaControl,
    _presentation_time: smithay::wayland::presentation::PresentationState,
    session_lock: session_lock::SessionLock,
    picked_window: Option<(weld_client::InputPosition, SurfaceId)>,
    kill_selection: kill_selection::KillSelection,
    file_drag: file_drag::FileDragState,
    toplevel_drags: toplevel_drag::ToplevelDrags,
    pointer_constraints: pointer_constraints::PointerConstraints,
    xdg_shell_state: XdgShellState,
    activation: smithay::wayland::xdg_activation::XdgActivationState,
    xwayland: xwayland::XwaylandState,
    layer_shell_state: smithay::wayland::shell::wlr_layer::WlrLayerShellState,
    layers: layer::LayerStore,
    published_work_areas: HashMap<OutputId, crate::geometry::LogicalRect>,
    pending_work_areas: HashMap<OutputId, crate::geometry::LogicalRect>,
    workspaces: workspace::WorkspaceProtocol,
    desktop_windows: desktop_window::DesktopWindowProtocol,
    _xdg_decoration_state: XdgDecorationState,
    kde_decoration_state: KdeDecorationState,
    _cursor_shape_manager_state: CursorShapeManagerState,
    _pointer_gestures_state: PointerGesturesState,
    shm_state: ShmState,
    dmabuf_protocol: DmabufProtocol,
    dmabuf_releases: DmabufReleaseStore,
    completed_dmabuf_uses: Vec<ClientBufferUseId>,
    dmabuf_sources: DmabufSourceCache,
    _viewporter_state: ViewporterState,
    _fractional_scale_manager_state: FractionalScaleManagerState,
    _output_manager_state: OutputManagerState,
    seat_state: SeatState<Self>,
    data_device_state: DataDeviceState,
    ext_data_control_state: ext_data_control::DataControlState,
    wlr_data_control_state: wlr_data_control::DataControlState,
    local_input: Rc<InputSeat>,
    remote_inputs: HashMap<weld_client::ClientInputController, Rc<InputSeat>>,
    input_bindings: Vec<seat_bindings::InputBinding>,
    touch: touch::TouchRouting,
    keyboard_mapper: crate::input::KeyboardMapper,
    keyboard_led_mapping: smithay::input::keyboard::LedMapping,
    keyboard_modifier_bits: [u32; 4],
    last_local_modifier_masks: Option<(u32, u32, u32, u32, u32, u32)>,
    suppressed_local_modifiers: weld_input::SeatModifiers,
    pending_keymap: Option<crate::input::KeyboardKeymap>,
    default_keymap: crate::input::KeyboardKeymap,
    outputs: HashMap<OutputId, ServerOutput>,
    primary_output: OutputId,
    initial_toplevel_size: Option<crate::surface::Extent>,
    toplevels: ToplevelStore,
    popups: PopupStore,
    popup_manager: PopupManager,
    keyboard_repeat_mode: KeyboardRepeatMode,
    legacy_key_repeat: LegacyKeyRepeat,
    pending_resizes: PendingResizeRequests,
    fullscreen_replies: HashMap<SurfaceId, Instant>,
    pending_surface_events: WaylandClientBridge,
    presentation_demand: PresentationDemand,
    next_presentation_id: u64,
    staged_frame_callbacks: VecDeque<(u64, Vec<presentation::SurfaceCallbacks>)>,
    dirty_callback_roots: HashSet<SurfaceId>,
    committed_since_present: CommittedSurfaceSet,
    presentation_claims: presentation::PresentationClaims,
    independent_callbacks: HashMap<SurfaceId, Vec<presentation::SurfaceCallbacks>>,
    next_surface_id: Option<u64>,
    next_client_id: Option<u64>,
    started_at: Instant,
    shell_cursor: crate::cursor::CursorAppearance,
    cursor_surfaces: CursorSurfaceStore,
    cursor_theme_link: Option<crate::cursor::theme_links::ThemeLink>,
    presented_cursor: Option<crate::cursor::CursorImage>,
    shell_cursor_override: bool,
    dmabuf_blocker_installer: Option<Box<dyn Fn(DmabufSource, Client) -> bool>>,
    syncobj_blocker_installer: Option<Box<dyn Fn(DrmSyncPointSource, Client) -> bool>>,
}

pub(crate) struct ServerOptions<'a> {
    pub(crate) started_at: Instant,
    pub(crate) seat_name: &'a str,
    pub(crate) outputs: Vec<ServerOutputDefinition>,
    pub(crate) dmabuf_capabilities: Option<&'a DmabufCapabilities>,
    pub(crate) dmabuf_sources: DmabufSourceCache,
    pub(crate) socket_name: Option<&'a str>,
    pub(crate) keyboard_repeat_mode: KeyboardRepeatMode,
    pub(crate) initial_toplevel_size: Option<crate::surface::Extent>,
}

struct ServerOutput {
    native: Output,
    metrics: OutputMetrics,
    logical_position: (i32, i32),
}

impl ServerState {
    pub(crate) fn new(
        loop_handle: &LoopHandle<'static, Self>,
        display: Display<Self>,
        dmabuf_release_source: Channel<DmabufEvent>,
        client_bridge: WaylandClientBridge,
        options: ServerOptions<'_>,
    ) -> Result<Self> {
        let ServerOptions {
            started_at,
            seat_name,
            outputs,
            dmabuf_capabilities,
            dmabuf_sources,
            socket_name: requested_socket_name,
            keyboard_repeat_mode,
            initial_toplevel_size,
        } = options;
        let display_handle = display.handle();
        toplevel_drag::init(&display_handle);
        let compositor_state = CompositorState::new::<Self>(&display_handle);
        let capture =
            capture::ImageCaptures::new(&display_handle, loop_handle.clone(), dmabuf_capabilities);
        let presentation_time = presentation_time::global(&display_handle);
        let session_lock = session_lock::SessionLock::new(&display_handle);
        let xdg_shell_state = XdgShellState::new::<Self>(&display_handle);
        let activation =
            smithay::wayland::xdg_activation::XdgActivationState::new::<Self>(&display_handle);
        let xwayland = xwayland::XwaylandState::new(&display_handle);
        let layer_shell_state =
            smithay::wayland::shell::wlr_layer::WlrLayerShellState::new::<Self>(&display_handle);
        let kde_decoration_state =
            KdeDecorationState::new::<Self>(&display_handle, KdeDefaultMode::Server);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&display_handle);
        let cursor_shape_manager_state = CursorShapeManagerState::new::<Self>(&display_handle);
        let pointer_gestures_state = PointerGesturesState::new::<Self>(&display_handle);
        RelativePointerManagerState::new::<Self>(&display_handle);
        PointerConstraintsState::new::<Self>(&display_handle);
        let shm_state = ShmState::new::<Self>(&display_handle, []);
        let dmabuf_protocol = DmabufProtocol::new(&display_handle, dmabuf_capabilities)?;
        let viewporter_state = ViewporterState::new::<Self>(&display_handle);
        let fractional_scale_manager_state =
            FractionalScaleManagerState::new::<Self>(&display_handle);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&display_handle);
        let data_device_state = DataDeviceState::new::<Self>(&display_handle);
        // Local Wayland clients may manage the clipboard directly, allowing
        // clipboard utilities to transfer selections while keyboard focus stays put.
        let ext_data_control_state =
            ext_data_control::DataControlState::new::<Self, _>(&display_handle, None, |_| true);
        let wlr_data_control_state =
            wlr_data_control::DataControlState::new::<Self, _>(&display_handle, None, |_| true);

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&display_handle, seat_name);
        seat.add_keyboard(Default::default(), 200, 25)
            .context("failed to initialize the compositor keyboard keymap")?;
        seat.add_pointer();
        seat.add_touch();

        let primary_output = outputs
            .iter()
            .find(|output| output.primary)
            .map(|output| output.id)
            .context("server output layout has no primary output")?;
        if outputs.iter().filter(|output| output.primary).count() != 1 {
            bail!("server output layout must contain exactly one primary output");
        }
        let mut installed_outputs = HashMap::with_capacity(outputs.len());
        for definition in outputs {
            let output = Output::new(
                definition.descriptor.name,
                definition.descriptor.physical_properties,
            );
            let output_mode = definition.metrics.mode();
            output.create_global::<Self>(&display_handle);
            output.change_current_state(
                Some(output_mode),
                Some(Transform::Normal),
                Some(definition.metrics.scale()),
                Some(definition.logical_position.into()),
            );
            output.set_preferred(output_mode);
            if installed_outputs
                .insert(
                    definition.id,
                    ServerOutput {
                        native: output,
                        metrics: definition.metrics,
                        logical_position: definition.logical_position,
                    },
                )
                .is_some()
            {
                bail!("server output layout contains duplicate output IDs");
            }
        }

        let requested_socket_name = requested_socket_name.unwrap_or(WELD_SOCKET_NAME);
        let listening_socket = if std::path::Path::new(requested_socket_name).is_absolute() {
            smithay::reexports::wayland_server::ListeningSocket::bind_absolute(
                requested_socket_name.into(),
            )
        } else {
            smithay::reexports::wayland_server::ListeningSocket::bind(requested_socket_name)
        }
        .with_context(|| {
            format!(
                "failed to bind Weld Wayland socket {requested_socket_name:?}; another compositor may already be using it"
            )
        })?;
        let socket_name = listening_socket.socket_name().map_or_else(
            || OsString::from(requested_socket_name),
            std::ffi::OsStr::to_os_string,
        );
        loop_handle
            .insert_source(
                Generic::new(listening_socket, Interest::READ, Mode::Level),
                move |_, socket, state| {
                    while let Some(client_stream) = socket.accept()? {
                        let _accept_span = tracing::trace_span!(
                            target: crate::PROFILE_TARGET,
                            "host_accept_wayland_client"
                        )
                        .entered();
                        let Some(client_id) = state.allocate_client_id() else {
                            warn!("rejected a Wayland client because ClientId space is exhausted");
                            continue;
                        };
                        match state
                            .display_handle
                            .insert_client(client_stream, Arc::new(ClientState::new(client_id)))
                        {
                            Ok(_) => tracing::trace!(
                                target: crate::PROFILE_TARGET,
                                "accepted Wayland client"
                            ),
                            Err(error) => warn!(%error, "rejected a Wayland client"),
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .context("failed to register the Wayland listening socket")?;

        loop_handle
            .insert_source(
                Generic::new(
                    display.as_fd().try_clone_to_owned()?,
                    Interest::READ,
                    Mode::Level,
                ),
                move |_, _, state| {
                    if let Some(mut display) = state.display.take() {
                        let result = display.dispatch_clients(state);
                        state.display = Some(display);
                        if let Err(error) = result {
                            warn!(%error, "Wayland client dispatch failed");
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .context("failed to register the Wayland display")?;

        loop_handle
            .insert_source(dmabuf_release_source, move |event, _, state| {
                if let ChannelEvent::Msg(DmabufEvent::GpuUsesCompleted(uses)) = event {
                    state.completed_dmabuf_uses.extend(uses);
                }
            })
            .map_err(|_| anyhow::anyhow!("failed to register DMA-BUF completion results"))?;

        let dmabuf_blocker_installer = dmabuf_capabilities.map(|_| {
            let blocker_handle = loop_handle.clone();
            Box::new(move |source: DmabufSource, client: Client| {
                blocker_handle
                    .insert_source(source, move |_, _, state| {
                        let display_handle = state.display_handle.clone();
                        xwayland::compositor_state(&client).blocker_cleared(state, &display_handle);
                        Ok(())
                    })
                    .is_ok()
            }) as Box<dyn Fn(DmabufSource, Client) -> bool>
        });
        let syncobj_blocker_installer = dmabuf_protocol.explicit_sync_enabled().then(|| {
            let blocker_handle = loop_handle.clone();
            Box::new(move |source: DrmSyncPointSource, client: Client| {
                blocker_handle
                    .insert_source(source, move |_, _, state| {
                        let display_handle = state.display_handle.clone();
                        xwayland::compositor_state(&client).blocker_cleared(state, &display_handle);
                        Ok(())
                    })
                    .is_ok()
            }) as Box<dyn Fn(DrmSyncPointSource, Client) -> bool>
        });

        let default_keymap = crate::input::KeyboardKeymap::compile(&Default::default())?;
        let keyboard_mapper = crate::input::KeyboardMapper::new(default_keymap.clone())?;
        let mut state = Self {
            display: Some(display),
            display_handle,
            socket_name,
            compositor_state,
            capture,
            _presentation_time: presentation_time,
            session_lock,
            toplevel_drags: Default::default(),
            picked_window: None,
            kill_selection: Default::default(),
            file_drag: file_drag::FileDragState::default(),
            pointer_constraints: pointer_constraints::PointerConstraints::default(),
            xdg_shell_state,
            activation,
            xwayland,
            layer_shell_state,
            layers: layer::LayerStore::default(),
            published_work_areas: HashMap::new(),
            pending_work_areas: HashMap::new(),
            workspaces: workspace::WorkspaceProtocol::default(),
            desktop_windows: desktop_window::DesktopWindowProtocol::default(),
            gamma: gamma::GammaControl::default(),
            _xdg_decoration_state: xdg_decoration_state,
            kde_decoration_state,
            _cursor_shape_manager_state: cursor_shape_manager_state,
            _pointer_gestures_state: pointer_gestures_state,
            shm_state,
            dmabuf_protocol,
            dmabuf_releases: DmabufReleaseStore::default(),
            completed_dmabuf_uses: Vec::new(),
            dmabuf_sources,
            _viewporter_state: viewporter_state,
            _fractional_scale_manager_state: fractional_scale_manager_state,
            _output_manager_state: output_manager_state,
            seat_state,
            data_device_state,
            ext_data_control_state,
            wlr_data_control_state,
            local_input: InputSeat::new(seat, None),
            remote_inputs: HashMap::new(),
            input_bindings: Vec::new(),
            touch: touch::TouchRouting::default(),
            keyboard_led_mapping: keyboard::led_mapping_for(&keyboard_mapper),
            keyboard_modifier_bits: keyboard::modifier_bits_for(&keyboard_mapper),
            last_local_modifier_masks: None,
            keyboard_mapper,
            suppressed_local_modifiers: weld_input::SeatModifiers::default(),
            pending_keymap: None,
            default_keymap,
            outputs: installed_outputs,
            primary_output,
            initial_toplevel_size,
            toplevels: ToplevelStore::default(),
            popups: PopupStore::default(),
            popup_manager: PopupManager::default(),
            keyboard_repeat_mode,
            legacy_key_repeat: LegacyKeyRepeat::default(),
            pending_resizes: PendingResizeRequests::default(),
            fullscreen_replies: HashMap::new(),
            pending_surface_events: client_bridge,
            presentation_demand: PresentationDemand::Idle,
            next_presentation_id: 1,
            staged_frame_callbacks: VecDeque::new(),
            dirty_callback_roots: HashSet::new(),
            committed_since_present: CommittedSurfaceSet::None,
            presentation_claims: presentation::PresentationClaims::default(),
            independent_callbacks: HashMap::new(),
            next_surface_id: Some(1),
            next_client_id: Some(1),
            started_at,
            shell_cursor: crate::cursor::CursorAppearance::default(),
            cursor_surfaces: CursorSurfaceStore::default(),
            cursor_theme_link: None,
            presented_cursor: None,
            shell_cursor_override: false,
            dmabuf_blocker_installer,
            syncobj_blocker_installer,
        };
        state.configure_keyboard_repeat();
        if let Some(keyboard) = state.local_input.native.get_keyboard() {
            let keymap = state.default_keymap.as_str().to_owned();
            keyboard.set_keymap_from_string(&mut state, keymap)?;
        }
        Ok(state)
    }

    pub(crate) fn update_output_metrics(
        &mut self,
        id: OutputId,
        metrics: OutputMetrics,
        logical_position: (i32, i32),
    ) {
        let Some(output) = self.outputs.get_mut(&id) else {
            return;
        };
        let metrics_changed = output.metrics != metrics;
        let position_changed = output.logical_position != logical_position;
        if !metrics_changed && !position_changed {
            return;
        }
        if metrics_changed {
            install_output_metrics(&output.native, output.metrics, metrics);
            output.metrics = metrics;
        }
        if position_changed {
            output
                .native
                .change_current_state(None, None, None, Some(logical_position.into()));
            output.logical_position = logical_position;
        }
        if metrics_changed {
            self.send_all_surface_scales();
            self.arrange_layers(id);
            self.configure_lock_output(id);
        }
    }

    pub(crate) fn native_output(&self, id: OutputId) -> Option<Output> {
        self.outputs.get(&id).map(|output| output.native.clone())
    }

    fn primary_output(&self) -> &Output {
        &self.outputs[&self.primary_output].native
    }

    fn enter_primary_output(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        self.primary_output().enter(surface);
        output::send_preferred_surface_scale(self.primary_output(), surface);
    }

    fn leave_all_outputs(
        &self,
        surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    ) {
        for output in self.outputs.values() {
            output.native.leave(surface);
        }
    }

    pub(crate) fn drain_local_dmabuf_releases(&mut self) {
        let releases = self.dmabuf_sources.local_releases();
        let mut releases = releases.borrow_mut();
        for release in releases.drain(..) {
            self.dmabuf_releases.complete(release);
        }
    }

    /// Resolves a host-supplied [`crate::host::ScanoutCandidate`] to a live,
    /// DRM-scanout-eligible Wayland DMA-BUF [`WlBuffer`].
    pub(crate) fn resolve_scanout_buffer(
        &self,
        candidate: &crate::host::ScanoutCandidate,
    ) -> Option<ResolvedScanoutBuffer> {
        use smithay::{
            backend::allocator::{Buffer, Modifier, dmabuf::DmabufFlags},
            reexports::wayland_server::{Resource, protocol::wl_output},
            wayland::dmabuf::get_dmabuf,
        };
        if candidate.surface.source() != crate::WAYLAND_CLIENT_SOURCE {
            return None;
        }
        let tree = self
            .toplevels
            .get(candidate.surface)
            .map(|state| &state.tree)
            .or_else(|| self.popups.get(candidate.surface).map(|state| &state.tree))
            .or_else(|| {
                self.layers
                    .0
                    .get(candidate.surface)
                    .map(|state| &state.tree)
            })?;
        let (wl_buffer, transform, opaque) = tree.scanout_buffer(candidate.layer)?;
        if transform != wl_output::Transform::Normal {
            return None;
        }
        let buffer = self.dmabuf_releases.buffer(&wl_buffer.id())?;
        let dmabuf = get_dmabuf(&wl_buffer).ok()?;
        if dmabuf.num_planes() != 1
            || dmabuf.format().modifier == Modifier::Invalid
            || dmabuf.flags().contains(DmabufFlags::Y_INVERT)
        {
            return None;
        }
        let size = dmabuf.size();
        if size.w <= 0 || size.h <= 0 {
            return None;
        }
        let src_x = f64::from(candidate.source_x);
        let src_y = f64::from(candidate.source_y);
        let src_w = f64::from(candidate.source_width);
        let src_h = f64::from(candidate.source_height);
        if !src_x.is_finite()
            || !src_y.is_finite()
            || !src_w.is_finite()
            || !src_h.is_finite()
            || src_x < 0.0
            || src_y < 0.0
            || src_w <= 0.0
            || src_h <= 0.0
            || src_x + src_w > f64::from(size.w) + 0.01
            || src_y + src_h > f64::from(size.h) + 0.01
        {
            return None;
        }
        Some(ResolvedScanoutBuffer {
            buffer,
            opaque: opaque && candidate.opaque,
        })
    }

    pub(crate) fn register_scanout_use(
        &mut self,
        buffer: &smithay::backend::renderer::utils::Buffer,
    ) -> Option<crate::dmabuf::DmabufReleaseId> {
        let wl_buffer: smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer =
            (**buffer).clone();
        self.dmabuf_releases.register_scanout(wl_buffer)
    }

    pub(crate) fn complete_scanout_releases(
        &mut self,
        releases: impl IntoIterator<Item = crate::dmabuf::DmabufReleaseId>,
    ) {
        for release in releases {
            self.dmabuf_releases.complete(release);
        }
    }

    pub(crate) fn take_sole_committed_surface(&mut self) -> Option<SurfaceId> {
        self.committed_since_present.take_sole()
    }

    pub(crate) fn clear_committed_surfaces(&mut self) {
        self.committed_since_present = CommittedSurfaceSet::None;
    }

    pub(crate) fn take_completed_dmabuf_uses(&mut self) -> Vec<ClientBufferUseId> {
        std::mem::take(&mut self.completed_dmabuf_uses)
    }

    pub(super) fn record_presentation_event(&mut self, event: PresentationDemandEvent) {
        self.presentation_demand.apply(event);
    }

    pub(crate) const fn presentation_demand(&self) -> PresentationDemand {
        self.presentation_demand
    }

    pub const fn presentation_requested(&self) -> bool {
        self.presentation_demand.is_requested()
    }

    pub fn flush_clients(&mut self) {
        self.expire_fullscreen_replies(Instant::now());
        self.drain_local_dmabuf_releases();
        self.poll_file_drag();
        self.cleanup_input_bindings();
        self.refresh_pointer_constraints();
        self.popup_manager.cleanup();
        let ended = self
            .input_seats()
            .filter(|input| {
                input
                    .popup_grab
                    .borrow()
                    .as_ref()
                    .is_some_and(|grab| grab.has_ended())
            })
            .cloned()
            .collect::<Vec<_>>();
        for input in ended {
            self.dismiss_popup_grab(&input, self.event_time());
        }
        self.flush_protocol_events();
    }

    /// Publish pending protocol events, including input and configure requests.
    pub(crate) fn flush_protocol_events(&mut self) {
        if let Err(error) = self.display_handle.flush_clients() {
            warn!(%error, "failed to flush Wayland clients");
        }
    }

    pub(crate) fn apply_pending_client_work(&mut self) {
        while let Some(work) = self.pending_surface_events.pop_work() {
            match work {
                WaylandClientWork::ResolveKeys(controller, query) => {
                    self.resolve_remote_keys(controller, query);
                }
                WaylandClientWork::RemoteInput(controller, event) => {
                    self.remote_client_input(controller, event)
                }
                WaylandClientWork::RemoteFocus(controller, focus) => {
                    self.remote_client_focus(controller, focus)
                }
                WaylandClientWork::RetireInput(controller) => self.retire_remote_seat(controller),
                WaylandClientWork::ConnectInput(controller) => {
                    self.remote_input(controller);
                }
                WaylandClientWork::Request(request) => self.apply_client_request(request),
                WaylandClientWork::Input(event) => self.apply_client_input(event),
                WaylandClientWork::HostFocusLost(time) => self.release_host_input(time),
                WaylandClientWork::RetireLocalInput(surface, time) => {
                    self.retire_local_input_target(surface, time)
                }
                WaylandClientWork::Presentation(claimant, update) => {
                    self.apply_presentation_claim(claimant, update)
                }
            }
        }
    }

    fn apply_client_request(&mut self, request: ClientRequest) {
        match request {
            ClientRequest::Surface(request) => match request.kind {
                ClientSurfaceRequestKind::Close => {
                    self.pending_resizes.discard(request.surface);
                    self.close_toplevel(request.surface);
                }
                ClientSurfaceRequestKind::Configure {
                    logical_size,
                    resizing,
                    fullscreen,
                    layout,
                } => {
                    self.pending_resizes.queue(
                        request.surface,
                        PendingResize {
                            layout,
                            logical_size,
                            resizing,
                            fullscreen,
                        },
                    );
                }
                ClientSurfaceRequestKind::SetOutputs {
                    outputs,
                    preferred,
                    geometry_origin,
                    ..
                } => {
                    let outputs = outputs
                        .into_iter()
                        .map(|output| OutputId::new(output.raw()))
                        .collect::<Vec<_>>();
                    self.set_toplevel_outputs(
                        request.surface,
                        &outputs,
                        preferred.map(|output| OutputId::new(output.raw())),
                        geometry_origin,
                    );
                }
                ClientSurfaceRequestKind::SetPreferredScale { scale_120 } => {
                    self.set_toplevel_preferred_scale(request.surface, scale_120);
                }
                ClientSurfaceRequestKind::SetPresentation { rate } => {
                    self.set_local_presentation(request.surface, rate);
                }
                // Local Wayland presentation has no encoded bitrate to allocate.
                ClientSurfaceRequestKind::SetBitratePreference { .. } => {}
            },
            ClientRequest::Focus(request) => {
                if request.source == crate::WAYLAND_CLIENT_SOURCE {
                    self.focus_toplevel(request.surface);
                }
            }
            ClientRequest::ClearFocus => {}
        }
    }

    /// Applies at most one pending configure per surface.
    pub(crate) fn flush_pending_resizes(&mut self) {
        let pending = self.pending_resizes.drain().collect::<Vec<_>>();
        for (surface, request) in pending {
            self.configure_toplevel(
                surface,
                request.logical_size,
                request.resizing,
                request.fullscreen,
                request.layout,
            );
        }
    }

    fn take_pending_resize(&mut self, surface: SurfaceId) -> Option<PendingResize> {
        self.pending_resizes.take(surface)
    }

    fn event_time(&self) -> u32 {
        self.started_at.elapsed().as_millis() as u32
    }

    fn allocate_client_id(&mut self) -> Option<ClientId> {
        let local = self.next_client_id?;
        self.next_client_id = local.checked_add(1);
        Some(ClientId::new(crate::WAYLAND_CLIENT_SOURCE, local))
    }
}

/// Host-only ingress. Its tree snapshots may still own Smithay DMA-BUFs.
#[derive(Debug)]
pub struct PendingSurfaceEvent {
    pub surface: SurfaceId,
    pub kind: PendingSurfaceEventKind,
}

#[derive(Debug)]
pub enum PendingSurfaceEventKind {
    Role(ClientSurfaceRole),
    Metadata(weld_client::ClientSurfaceMetadata),
    TreeSnapshot(surface_tree::PendingSurfaceTreeSnapshot),
    WindowInteraction(WindowInteractionRequestKind),
    WindowStateRequest(weld_client::ToplevelStateRequestKind),
    Destroyed,
}

struct ClientState {
    compositor_state: CompositorClientState,
    id: ClientId,
    launch_id: Option<u64>,
    launch_connection: Option<crate::runtime::launch::LaunchConnection>,
}

impl ClientState {
    fn new(id: ClientId) -> Self {
        Self {
            compositor_state: CompositorClientState::default(),
            id,
            launch_id: None,
            launch_connection: None,
        }
    }
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: WaylandClientId) {}

    fn disconnected(&self, _client_id: WaylandClientId, reason: DisconnectReason) {
        if let Some(connection) = &self.launch_connection {
            connection.disconnect();
        }
        debug!(?reason, "Wayland client disconnected");
    }
}

smithay::delegate_dispatch2!(ServerState);
