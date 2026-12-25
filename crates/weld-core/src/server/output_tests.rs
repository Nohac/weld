//! Real protocol regression for event-driven output and scale propagation.

#[path = "activation_tests.rs"]
mod activation_tests;
#[path = "clipboard_tests.rs"]
mod clipboard_tests;
#[path = "cursor_tests.rs"]
mod cursor_tests;
#[path = "desktop_window_tests.rs"]
mod desktop_window_tests;
#[path = "file_drag_tests.rs"]
mod file_drag_tests;
#[path = "gamma_tests.rs"]
mod gamma_tests;
#[path = "input_binding_tests.rs"]
mod input_binding_tests;
#[path = "input_seat_tests.rs"]
mod input_seat_tests;
#[path = "layer_tests.rs"]
mod layer_tests;
#[path = "pointer_constraints_tests.rs"]
mod pointer_constraints_tests;
#[path = "presentation_time_tests.rs"]
mod presentation_time_tests;
#[path = "session_lock_tests.rs"]
mod session_lock_tests;
#[path = "touch_tests.rs"]
mod touch_tests;
#[path = "workspace_tests.rs"]
mod workspace_tests;

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Write,
    os::fd::AsFd,
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

use calloop::{EventLoop, channel};
use rustix::fs::{MemfdFlags, memfd_create};
use smithay::reexports::wayland_server::{Client, Display};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool,
        wl_subcompositor, wl_subsurface, wl_surface,
    },
};
use wayland_protocols::{
    wp::fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
    xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base},
};
use wayland_protocols_misc::server_decoration::client::{
    org_kde_kwin_server_decoration::{self as kde, OrgKdeKwinServerDecoration},
    org_kde_kwin_server_decoration_manager::OrgKdeKwinServerDecorationManager,
};

use wayland_protocols::xdg::toplevel_drag::v1::client::{
    xdg_toplevel_drag_manager_v1::XdgToplevelDragManagerV1, xdg_toplevel_drag_v1::XdgToplevelDragV1,
};
delegate_noop!(Observer: ignore XdgToplevelDragManagerV1);
delegate_noop!(Observer: ignore XdgToplevelDragV1);

use super::{
    ClientState, OutputDescriptor, OutputMetrics, ServerOptions, ServerOutputDefinition,
    ServerState, WaylandClientBridge,
};
use crate::{
    OutputId, OutputScale, dmabuf::DmabufSourceCache, input::KeyboardRepeatMode, surface::SurfaceId,
};
use weld_client::{
    ClientId, ClientPresentationClaim, ClientPresentationUpdate, ClientSourceId, PresentationRate,
};

#[derive(Default)]
struct ObservedSurface {
    outputs: HashSet<u32>,
    fractional_scale: u32,
}

#[derive(Default)]
struct Observer {
    gamma: gamma_tests::Probe,
    constraints: pointer_constraints_tests::Probe,
    presentation: presentation_time_tests::Probe,
    lock: session_lock_tests::Probe,
    touch: touch_tests::Probe,
    input: input_seat_tests::Probe,
    selection: input_binding_tests::SelectionProbe,
    workspaces: workspace_tests::Probe,
    desktop_windows: desktop_window_tests::Probe,
    activation: activation_tests::Probe,
    file_drag: file_drag_tests::Probe,
    drag_manager: Option<XdgToplevelDragManagerV1>,
    layers: Option<
        wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::ZwlrLayerShellV1,
    >,
    layer_configures: Vec<(u32, u32)>,
    kde_manager: Option<OrgKdeKwinServerDecorationManager>,
    popup_configures: Vec<(i32, i32, i32, i32)>,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    subsurfaces: Option<wl_subcompositor::WlSubcompositor>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    fractional: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    outputs: HashMap<u32, String>,
    output_objects: Vec<wl_output::WlOutput>,
    surfaces: HashMap<u32, ObservedSurface>,
    frames: usize,
    toplevel_configures: Vec<(i32, i32, Vec<u32>)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Observer {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "zwlr_gamma_control_manager_v1" => {
                    state.gamma.manager = Some(registry.bind(name, 1, qh, ()))
                }
                "zwp_pointer_constraints_v1" => {
                    state.constraints.manager = Some(registry.bind(name, 1, qh, ()));
                }
                "zwp_relative_pointer_manager_v1" => {
                    state.constraints.relative_manager = Some(registry.bind(name, 1, qh, ()));
                }
                "xdg_activation_v1" => {
                    state.activation.manager = Some(registry.bind(name, 1, qh, ()))
                }
                "wp_presentation" => {
                    state.presentation.manager = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "ext_session_lock_manager_v1" => {
                    state.lock.manager = Some(registry.bind(name, 1, qh, ()));
                }
                "xdg_toplevel_drag_manager_v1" => {
                    state.drag_manager = Some(registry.bind(name, 1, qh, ()))
                }
                "wl_data_device_manager" => {
                    state.selection.manager = Some(registry.bind(name, version.min(3), qh, ()));
                }
                "wl_seat" => {
                    if state.input.first_only {
                        state.input.deferred.push((registry.clone(), name, version));
                        return;
                    }
                    if state.input.newest_only {
                        if let Some(keyboard) = state.input.keyboard.take() {
                            keyboard.release();
                        }
                        for (_, pointer) in state.constraints.pointers.drain() {
                            pointer.release();
                        }
                        for seat in state.selection.seats.drain(..) {
                            seat.release();
                        }
                    }
                    let seat = registry.bind::<wayland_client::protocol::wl_seat::WlSeat, _, _>(
                        name,
                        version.min(10),
                        qh,
                        name,
                    );
                    state.selection.seats.push(seat);
                }
                "zwlr_foreign_toplevel_manager_v1" => {
                    state.desktop_windows.manager =
                        Some(registry.bind(name, version.min(2), qh, ()));
                }
                "ext_workspace_manager_v1" => {
                    state.workspaces.manager = Some(registry.bind(name, 1, qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layers = Some(registry.bind(name, version.min(4), qh, ()))
                }
                "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(6), qh, ()))
                }
                "wl_subcompositor" => state.subsurfaces = Some(registry.bind(name, 1, qh, ())),
                "org_kde_kwin_server_decoration_manager" => {
                    state.kde_manager = Some(registry.bind(name, 1, qh, ()))
                }
                "xdg_wm_base" => state.shell = Some(registry.bind(name, version.min(6), qh, ())),
                "wp_fractional_scale_manager_v1" => {
                    state.fractional = Some(registry.bind(name, 1, qh, ()))
                }
                "wl_output" => {
                    state.workspaces.output_registry = Some((registry.clone(), name));
                    state
                        .output_objects
                        .push(registry.bind::<wl_output::WlOutput, _, _>(name, 4, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Observer {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs.insert(output.id().protocol_id(), name);
        }
    }
}

impl Dispatch<wl_surface::WlSurface, u32> for Observer {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let surface = state.surfaces.entry(*id).or_default();
        match event {
            wl_surface::Event::Enter { output } => {
                surface.outputs.insert(output.id().protocol_id());
            }
            wl_surface::Event::Leave { output } => {
                surface.outputs.remove(&output.id().protocol_id());
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, u32> for Observer {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.surfaces.entry(*id).or_default().fractional_scale = scale;
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Observer {
    fn event(
        _: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
        }
    }
}

delegate_noop!(Observer: ignore wl_callback::WlCallback);
delegate_noop!(Observer: ignore wl_shm::WlShm);
delegate_noop!(Observer: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Observer: ignore wl_buffer::WlBuffer);
delegate_noop!(Observer: ignore wl_compositor::WlCompositor);
delegate_noop!(Observer: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(Observer: ignore wl_subsurface::WlSubsurface);
delegate_noop!(Observer: ignore xdg_wm_base::XdgWmBase);
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Observer {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure {
            width,
            height,
            states,
        } = event
        {
            let states = states
                .chunks_exact(4)
                .map(|bytes| u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                .collect();
            state.toplevel_configures.push((width, height, states));
        }
    }
}
delegate_noop!(Observer: ignore xdg_positioner::XdgPositioner);
impl Dispatch<xdg_popup::XdgPopup, ()> for Observer {
    fn event(
        state: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::Configure {
            x,
            y,
            width,
            height,
        } = event
        {
            state.popup_configures.push((x, y, width, height));
        }
    }
}
delegate_noop!(Observer: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);

impl Dispatch<wl_callback::WlCallback, bool> for Observer {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &bool,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.frames += 1;
    }
}

struct Fixture {
    _socket_dir: tempfile::TempDir,
    event_loop: EventLoop<'static, ServerState>,
    server: ServerState,
    client: Client,
    connection: Connection,
    queue: EventQueue<Observer>,
    observer: Observer,
}

impl Fixture {
    fn new() -> Self {
        Self::with_session_lock(false)
    }

    fn with_session_lock(enable: bool) -> Self {
        Self::with_protocols(enable, false)
    }

    fn with_protocols(enable: bool, gamma: bool) -> Self {
        let event_loop = EventLoop::try_new().expect("event loop");
        let (_, receiver) = channel::channel();
        let display = Display::new().expect("display");
        let mut handle = display.handle();
        let socket_dir = tempfile::tempdir().expect("socket tempdir");
        let socket = socket_dir.path().join("wayland-0");
        let mut server = ServerState::new(
            &event_loop.handle(),
            display,
            receiver,
            WaylandClientBridge::default(),
            ServerOptions {
                started_at: Instant::now(),
                seat_name: "output-test",
                socket_name: Some(socket.to_str().expect("socket path")),
                dmabuf_capabilities: None,
                dmabuf_sources: DmabufSourceCache::unavailable(),
                keyboard_repeat_mode: KeyboardRepeatMode::Client,
                initial_toplevel_size: None,
                outputs: [1, 2]
                    .into_iter()
                    .map(|id| {
                        let mut descriptor = OutputDescriptor::nested();
                        descriptor.name = format!("test-{id}");
                        ServerOutputDefinition {
                            id: OutputId::new(id),
                            primary: id == 1,
                            logical_position: (0, 0),
                            descriptor,
                            metrics: OutputMetrics::new(
                                800,
                                600,
                                OutputScale::new(id as f64).expect("scale"),
                            )
                            .expect("metrics"),
                        }
                    })
                    .collect(),
            },
        )
        .expect("server");
        if enable {
            server.enable_session_lock();
        }
        if gamma {
            server.enable_gamma_control([(OutputId::new(1), 4), (OutputId::new(2), 8)]);
        }
        let (server_socket, client_socket) = UnixStream::pair().expect("socket pair");
        let client = handle
            .insert_client(
                server_socket,
                Arc::new(ClientState::new(ClientId::new(
                    crate::WAYLAND_CLIENT_SOURCE,
                    1,
                ))),
            )
            .expect("client");
        let connection = Connection::from_socket(client_socket).expect("connection");
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut fixture = Self {
            _socket_dir: socket_dir,
            event_loop,
            server,
            client,
            connection,
            queue,
            observer: Observer::default(),
        };
        fixture.sync();
        fixture.sync();
        fixture
    }

    fn sync(&mut self) {
        self.connection.display().sync(&self.queue.handle(), ());
        self.connection.flush().expect("flush requests");
        self.event_loop
            .dispatch(Some(Duration::from_millis(10)), &mut self.server)
            .expect("dispatch");
        self.server.flush_clients();
        self.queue
            .prepare_read()
            .expect("read guard")
            .read()
            .expect("read events");
        self.queue
            .dispatch_pending(&mut self.observer)
            .expect("dispatch client events");
    }

    fn surface(&self, id: u32) -> wl_surface::WlSurface {
        let surface = self
            .observer
            .compositor
            .as_ref()
            .expect("compositor")
            .create_surface(&self.queue.handle(), id);
        self.observer
            .fractional
            .as_ref()
            .expect("fractional scale")
            .get_fractional_scale(&surface, &self.queue.handle(), id);
        surface
    }

    fn toplevel(
        &mut self,
        surface: &wl_surface::WlSurface,
    ) -> (SurfaceId, xdg_surface::XdgSurface) {
        let xdg = self
            .observer
            .shell
            .as_ref()
            .expect("shell")
            .get_xdg_surface(surface, &self.queue.handle(), ());
        xdg.get_toplevel(&self.queue.handle(), ());
        surface.commit();
        self.sync();
        let root = self.client.object_from_protocol_id::<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>(
            &self.server.display_handle, surface.id().protocol_id()).expect("server surface");
        let id = self
            .server
            .toplevels
            .id_for_surface(&root)
            .expect("toplevel id");
        (id, xdg)
    }

    fn buffer(&self) -> wl_buffer::WlBuffer {
        self.sized_buffer(2, 2)
    }

    fn sized_buffer(&self, width: i32, height: i32) -> wl_buffer::WlBuffer {
        let stride = width * 4;
        let bytes = stride * height;
        let mut file = File::from(memfd_create("output-test", MemfdFlags::CLOEXEC).expect("memfd"));
        file.write_all(&vec![0x80; bytes as usize]).expect("pixels");
        let pool = self.observer.shm.as_ref().expect("shm").create_pool(
            file.as_fd(),
            bytes,
            &self.queue.handle(),
            (),
        );
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            stride,
            wl_shm::Format::Xrgb8888,
            &self.queue.handle(),
            (),
        );
        pool.destroy();
        buffer
    }

    fn assert_output(&self, id: u32, output: &str, scale_120: u32) {
        let observed = &self.observer.surfaces[&id];
        assert_eq!(observed.fractional_scale, scale_120);
        let names = observed
            .outputs
            .iter()
            .map(|id| self.observer.outputs[id].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, [output]);
    }
}

#[test]
fn hidden_local_presentation_pauses_callbacks_but_active_remote_demand_keeps_them_alive() {
    let mut f = Fixture::new();
    let surface = f.surface(50);
    let (id, _) = f.toplevel(&surface);
    let buffer = f.buffer();
    surface.attach(Some(&buffer), 0, 0);
    surface.frame(&f.queue.handle(), true);
    surface.commit();
    f.sync();
    let staged = f.server.stage_frame_callbacks();
    let presentation = |rate| {
        weld_client::ClientRequest::Surface(weld_client::ClientSurfaceRequest {
            surface: id,
            kind: weld_client::ClientSurfaceRequestKind::SetPresentation { rate },
        })
    };
    f.server.apply_client_request(presentation(None));
    f.server.complete_frame_callbacks(staged);
    f.sync();
    assert_eq!(
        f.observer.frames, 0,
        "hiding also withdraws already-staged callbacks"
    );
    let now = Instant::now();
    assert_eq!(f.server.independent_callback_timeout(now), None);
    let frame = f.server.stage_frame_callbacks();
    f.server.complete_frame_callbacks(frame);
    f.sync();
    assert_eq!(f.observer.frames, 0);

    // Becoming visible wakes native presentation without needing another commit.
    f.server
        .apply_client_request(presentation(Some(PresentationRate::HZ_60)));
    assert!(f.server.take_local_callback_demand());
    let frame = f.server.stage_frame_callbacks();
    f.server.complete_frame_callbacks(frame);
    f.sync();
    assert_eq!(f.observer.frames, 1);

    surface.frame(&f.queue.handle(), true);
    surface.commit();
    f.sync();
    f.server.apply_client_request(presentation(None));
    let owner = ClientSourceId::new(99);
    f.server.apply_presentation_claim(
        owner,
        ClientPresentationUpdate {
            surface: id,
            claim: ClientPresentationClaim::Active {
                rate: Some(PresentationRate::HZ_60),
            },
        },
    );
    assert_eq!(
        f.server.independent_callback_timeout(now),
        Some(Duration::ZERO)
    );
    f.server.service_independent_callbacks(now);
    f.sync();
    assert_eq!(
        f.observer.frames, 2,
        "hidden source still feeds its remote presenter"
    );

    surface.frame(&f.queue.handle(), true);
    surface.commit();
    f.sync();
    f.server.apply_presentation_claim(
        owner,
        ClientPresentationUpdate {
            surface: id,
            claim: ClientPresentationClaim::Paused,
        },
    );
    f.server
        .service_independent_callbacks(now + Duration::from_secs(1));
    let frame = f.server.stage_frame_callbacks();
    f.server.complete_frame_callbacks(frame);
    f.sync();
    assert_eq!(
        f.observer.frames, 2,
        "no active consumer means no frame opportunities"
    );
    f.server
        .apply_client_request(presentation(Some(PresentationRate::HZ_60)));
    assert!(f.server.take_local_callback_demand());
    let frame = f.server.stage_frame_callbacks();
    f.server.complete_frame_callbacks(frame);
    f.sync();
    assert_eq!(
        f.observer.frames, 3,
        "paused remote consumer cannot block a visible local presenter"
    );

    f.server.apply_client_request(presentation(None));
    f.server.apply_presentation_claim(
        owner,
        ClientPresentationUpdate {
            surface: id,
            claim: ClientPresentationClaim::Release,
        },
    );
    assert!(
        !f.server.take_local_callback_demand(),
        "release must not reactivate a hidden source"
    );
}

#[test]
fn fullscreen_size_and_state_arrive_in_one_configure_and_restore_constraints() {
    use crate::surface::Extent;
    let mut f = Fixture::new();
    let surface = f.surface(40);
    let xdg =
        f.observer
            .shell
            .as_ref()
            .expect("shell")
            .get_xdg_surface(&surface, &f.queue.handle(), ());
    let toplevel = xdg.get_toplevel(&f.queue.handle(), ());
    toplevel.set_max_size(400, 300);
    surface.commit();
    f.sync();
    let native = f.client.object_from_protocol_id::<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>(&f.server.display_handle, surface.id().protocol_id()).expect("native surface");
    let id = f.server.toplevels.id_for_surface(&native).expect("id");
    f.server
        .configure_toplevel(id, Extent::new(320, 240), false, false, Default::default());
    f.sync();
    f.observer.toplevel_configures.clear();
    toplevel.set_fullscreen(None);
    f.sync();
    assert!(
        f.observer.toplevel_configures.is_empty(),
        "a stale windowed configure rejects video fullscreen"
    );
    for (logical_size, resizing, fullscreen) in [
        (Extent::new(300, 200), true, false),
        (Extent::new(800, 600), true, true),
    ] {
        f.server
            .apply_client_request(weld_client::ClientRequest::Surface(
                weld_client::ClientSurfaceRequest {
                    surface: id,
                    kind: weld_client::ClientSurfaceRequestKind::Configure {
                        layout: Default::default(),
                        logical_size,
                        resizing,
                        fullscreen,
                    },
                },
            ));
    }
    f.server.flush_pending_resizes();
    f.server
        .expire_fullscreen_replies(Instant::now() + Duration::from_secs(2));
    f.sync();
    assert_eq!(f.observer.toplevel_configures.len(), 1);
    let (width, height, states) = &f.observer.toplevel_configures[0];
    assert_eq!((*width, *height), (800, 600));
    assert!(states.contains(&(xdg_toplevel::State::Fullscreen as u32)));
    assert!(!states.contains(&(xdg_toplevel::State::Resizing as u32)));
    f.observer.toplevel_configures.clear();
    toplevel.unset_fullscreen();
    f.sync();
    assert!(
        f.observer.toplevel_configures.is_empty(),
        "wait for the restored size on exit"
    );
    f.server
        .configure_toplevel(id, Extent::new(500, 400), false, false, Default::default());
    f.server
        .expire_fullscreen_replies(Instant::now() + Duration::from_secs(2));
    f.sync();
    assert_eq!(f.observer.toplevel_configures.len(), 1);
    let (width, height, states) = &f.observer.toplevel_configures[0];
    assert_eq!((*width, *height), (400, 300));
    assert!(!states.contains(&(xdg_toplevel::State::Fullscreen as u32)));
}

#[test]
fn fullscreen_requests_get_a_reply_even_without_a_policy_resize() {
    let mut f = Fixture::new();
    let surface = f.surface(42);
    let xdg =
        f.observer
            .shell
            .as_ref()
            .expect("shell")
            .get_xdg_surface(&surface, &f.queue.handle(), ());
    let toplevel = xdg.get_toplevel(&f.queue.handle(), ());
    toplevel.set_fullscreen(None);
    surface.commit();
    f.sync();
    assert_eq!(f.observer.toplevel_configures.len(), 1, "initial configure");
    assert!(f.server.fullscreen_reply_timeout(Instant::now()).is_none());

    f.observer.toplevel_configures.clear();
    toplevel.unset_fullscreen();
    f.sync();
    assert_eq!(f.observer.toplevel_configures.len(), 1, "already windowed");

    f.observer.toplevel_configures.clear();
    toplevel.set_fullscreen(None);
    f.sync();
    assert!(f.observer.toplevel_configures.is_empty());
    let now = Instant::now();
    let wait = f
        .server
        .fullscreen_reply_timeout(now)
        .expect("outstanding request");
    f.server.expire_fullscreen_replies(now + wait);
    f.sync();
    assert_eq!(f.observer.toplevel_configures.len(), 1, "ignored request");
    assert!(
        !f.observer.toplevel_configures[0]
            .2
            .contains(&(xdg_toplevel::State::Fullscreen as u32))
    );
    assert!(f.server.fullscreen_reply_timeout(now).is_none());

    toplevel.set_fullscreen(None);
    f.sync();
    toplevel.destroy();
    f.sync();
    assert!(f.server.fullscreen_reply_timeout(Instant::now()).is_none());
}

#[test]
fn tiled_configures_override_client_limits_and_restore_them_when_floating() {
    use weld_client::{Extent, ToplevelLayout};
    let mut f = Fixture::new();
    let surface = f.surface(41);
    let xdg =
        f.observer
            .shell
            .as_ref()
            .expect("shell")
            .get_xdg_surface(&surface, &f.queue.handle(), ());
    let toplevel = xdg.get_toplevel(&f.queue.handle(), ());
    toplevel.set_min_size(400, 300);
    toplevel.set_max_size(600, 500);
    surface.commit();
    f.sync();
    let native = f.client.object_from_protocol_id::<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>(&f.server.display_handle, surface.id().protocol_id()).expect("native");
    let id = f.server.toplevels.id_for_surface(&native).expect("id");
    for (layout, requested, expected) in [
        (ToplevelLayout::Tiled, Extent::new(200, 150), (200, 150)),
        (ToplevelLayout::Floating, Extent::new(200, 150), (400, 300)),
        (ToplevelLayout::Tiled, Extent::new(800, 700), (800, 700)),
        (ToplevelLayout::Floating, Extent::new(800, 700), (600, 500)),
    ] {
        f.observer.toplevel_configures.clear();
        f.server
            .configure_toplevel(id, requested, false, false, layout);
        f.sync();
        let (width, height, states) = f.observer.toplevel_configures.last().expect("configure");
        assert_eq!((*width, *height), expected);
        for edge in [
            xdg_toplevel::State::TiledLeft,
            xdg_toplevel::State::TiledRight,
            xdg_toplevel::State::TiledTop,
            xdg_toplevel::State::TiledBottom,
        ] {
            assert_eq!(
                states.contains(&(edge as u32)),
                layout == ToplevelLayout::Tiled
            );
        }
    }
}

#[test]
fn application_popups_follow_the_anchor_output_and_parent_geometry() {
    let mut f = Fixture::new();
    let left = OutputId::new(1);
    let right = OutputId::new(2);
    f.server.update_output_metrics(
        right,
        OutputMetrics::new(800, 600, OutputScale::new(2.0).expect("scale")).expect("metrics"),
        (800, 0),
    );
    let root = f.surface(111);
    let (id, root_xdg) = f.toplevel(&root);
    root.attach(Some(&f.sized_buffer(420, 100)), 0, 0);
    root.commit();
    f.sync();
    // The anchor is on the 400x300 logical output even though the window prefers the left one.
    f.server
        .set_toplevel_outputs(id, &[left, right], Some(left), (780, 200));
    let shell = f.observer.shell.clone().expect("xdg shell");
    let positioner = shell.create_positioner(&f.queue.handle(), ());
    positioner.set_size(120, 100);
    positioner.set_anchor_rect(405, 85, 10, 10);
    positioner.set_anchor(xdg_positioner::Anchor::BottomRight);
    positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
    positioner.set_constraint_adjustment(
        xdg_positioner::ConstraintAdjustment::FlipX | xdg_positioner::ConstraintAdjustment::FlipY,
    );
    let popup = f.surface(112);
    let popup_xdg = shell.get_xdg_surface(&popup, &f.queue.handle(), ());
    let role = popup_xdg.get_popup(Some(&root_xdg), &positioner, &f.queue.handle(), ());
    popup.commit();
    f.sync();
    assert_eq!(
        f.observer.popup_configures.last(),
        Some(&(285, -15, 120, 100))
    );
    popup.attach(Some(&f.sized_buffer(120, 100)), 0, 0);
    popup.commit();
    f.sync();

    let submenu = f.surface(113);
    let submenu_xdg = shell.get_xdg_surface(&submenu, &f.queue.handle(), ());
    positioner.set_anchor_rect(110, 5, 5, 5);
    positioner.set_size(80, 50);
    submenu_xdg.get_popup(Some(&popup_xdg), &positioner, &f.queue.handle(), ());
    submenu.commit();
    f.sync();
    assert_eq!(f.observer.popup_configures.last(), Some(&(30, 10, 80, 50)));

    // A move leaves membership unchanged but changes which side has room.
    f.server
        .set_toplevel_outputs(id, &[left, right], Some(left), (500, 200));
    positioner.set_anchor_rect(405, 85, 10, 10);
    positioner.set_size(120, 100);
    role.reposition(&positioner, 1);
    f.sync();
    assert_eq!(
        f.observer.popup_configures.last(),
        Some(&(415, -15, 120, 100))
    );
}

#[test]
fn output_assignment_follows_attached_subtrees_and_scale_changes() {
    let mut f = Fixture::new();
    let parent = f.surface(1);
    let (id, parent_xdg) = f.toplevel(&parent);
    f.server
        .set_toplevel_outputs(id, &[OutputId::new(2)], Some(OutputId::new(2)), (0, 0));
    f.sync();
    f.assert_output(1, "test-2", 240);

    let child = f.surface(2);
    let grandchild = f.surface(3);
    let sub = f.observer.subsurfaces.clone().expect("subcompositor");
    sub.get_subsurface(&grandchild, &child, &f.queue.handle(), ());
    f.sync();
    f.assert_output(3, "test-1", 120);
    sub.get_subsurface(&child, &parent, &f.queue.handle(), ());
    f.sync();
    for surface in [1, 2, 3] {
        f.assert_output(surface, "test-2", 240);
    }

    let popup = f.surface(4);
    let shell = f.observer.shell.as_ref().expect("shell");
    let positioner = shell.create_positioner(&f.queue.handle(), ());
    positioner.set_size(2, 2);
    positioner.set_anchor_rect(0, 0, 2, 2);
    let popup_xdg = shell.get_xdg_surface(&popup, &f.queue.handle(), ());
    popup_xdg.get_popup(Some(&parent_xdg), &positioner, &f.queue.handle(), ());
    popup.commit();
    f.sync();
    f.assert_output(4, "test-2", 240);

    f.server.set_toplevel_preferred_scale(id, Some(180));
    f.sync();
    assert_eq!(f.observer.surfaces[&3].fractional_scale, 180);
    // No buffer/map transition is needed for a topology or preferred-scale update.
    f.server
        .set_toplevel_outputs(id, &[OutputId::new(1)], Some(OutputId::new(1)), (0, 0));
    f.sync();
    for surface in [1, 2, 3, 4] {
        f.assert_output(surface, "test-1", 180);
    }
    f.server.set_toplevel_preferred_scale(id, None);
    f.sync();
    for surface in [1, 2, 3, 4] {
        f.assert_output(surface, "test-1", 120);
    }
    f.server.update_output_metrics(
        OutputId::new(1),
        OutputMetrics::new(800, 600, OutputScale::new(2.5).expect("scale")).expect("metrics"),
        (0, 0),
    );
    f.sync();
    for surface in [1, 2, 3, 4] {
        f.assert_output(surface, "test-1", 300);
    }
    assert_eq!(f.observer.surfaces[&3].fractional_scale, 300);

    let buffer = f.buffer();
    parent.attach(Some(&buffer), 0, 0);
    parent.frame(&f.queue.handle(), true);
    parent.commit();
    f.sync();
    let now = Instant::now();
    assert_eq!(f.server.independent_callback_timeout(now), None);
    let claimant = ClientSourceId::new(99);
    f.server.apply_presentation_claim(
        claimant,
        ClientPresentationUpdate {
            surface: id,
            claim: ClientPresentationClaim::Active {
                rate: Some(PresentationRate::HZ_60),
            },
        },
    );
    assert_eq!(
        f.server.independent_callback_timeout(now),
        Some(Duration::ZERO)
    );
    f.server.service_independent_callbacks(now);
    f.sync();
    assert_eq!(f.observer.frames, 1);

    parent.attach(None, 0, 0);
    parent.frame(&f.queue.handle(), true);
    parent.commit();
    f.sync();
    let later = now + Duration::from_secs(1);
    // XDG remapping needs a new initial configure before attaching content.
    parent.commit();
    f.sync();
    assert_eq!(f.server.independent_callback_timeout(later), None);
    parent.attach(Some(&buffer), 0, 0);
    parent.commit();
    f.sync();
    assert_eq!(
        f.server.independent_callback_timeout(later),
        Some(Duration::ZERO)
    );
    for surface in [1, 2, 3] {
        f.assert_output(surface, "test-1", 300);
    }
    f.server.apply_presentation_claim(
        claimant,
        ClientPresentationUpdate {
            surface: id,
            claim: ClientPresentationClaim::Paused,
        },
    );
    assert_eq!(f.server.independent_callback_timeout(later), None);
    f.server.service_independent_callbacks(later);
    f.sync();
    assert_eq!(f.observer.frames, 1);
    f.server.apply_presentation_claim(
        claimant,
        ClientPresentationUpdate {
            surface: id,
            claim: ClientPresentationClaim::Release,
        },
    );
    assert!(f.server.take_local_callback_demand());
    let frame = f.server.stage_frame_callbacks();
    f.server.complete_frame_callbacks(frame);
    f.sync();
    assert_eq!(f.observer.frames, 2);
}

delegate_noop!(Observer: ignore OrgKdeKwinServerDecorationManager);
delegate_noop!(Observer: ignore OrgKdeKwinServerDecoration);

#[test]
fn kde_decoration_follows_surface_across_role_creation_and_release() {
    use weld_client::WindowDecoration::{ClientSide, ServerSide};
    let mut f = Fixture::new();
    let manager = f.observer.kde_manager.clone().expect("KDE manager");
    let root = f.surface(81);
    let decoration = manager.create(&root, &f.queue.handle(), ());
    let (id, _) = f.toplevel(&root);
    let mode = |f: &Fixture| {
        f.server
            .toplevels
            .get(id)
            .expect("registered window")
            .decoration
    };
    assert_eq!(mode(&f), ServerSide);
    for (request, expected) in [
        (kde::Mode::Client, ClientSide),
        (kde::Mode::None, ClientSide),
        (kde::Mode::Server, ServerSide),
    ] {
        decoration.request_mode(request);
        f.sync();
        assert_eq!(mode(&f), expected);
    }
    decoration.release();
    f.sync();
    assert_eq!(mode(&f), ClientSide);

    let other = f.surface(82);
    let (other_id, _) = f.toplevel(&other);
    assert_eq!(
        f.server
            .toplevels
            .get(other_id)
            .expect("ordinary window")
            .decoration,
        ClientSide
    );
    let _decoration = manager.create(&other, &f.queue.handle(), ());
    f.sync();
    assert_eq!(
        f.server
            .toplevels
            .get(other_id)
            .expect("decorated window")
            .decoration,
        ServerSide
    );
}
