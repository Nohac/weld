//! Native source offers tested through actual Wayland data-device requests.
use super::*;
use crate::{
    input::source::libinput::LibinputAdapter,
    output::{OutputConfiguration, OutputId, OutputLayout, OutputScale, OutputTopology},
    runtime::drag::FileDragPayload,
    surface::{Extent, LogicalPoint},
};
use std::io::Read;
use wayland_client::protocol::{wl_data_device, wl_data_device_manager, wl_data_offer};
use weld_client::{
    ButtonState, ClientPointerRoute, ClientPointerRouteUpdate, InputPosition, InputTransform,
    LinuxButtonCode, SurfaceLayerId,
};
use weld_input::{KeyboardKeyState, LinuxKeycode, RawSeatEvent, RawSeatEventKind};
use winit::keyboard::{Key, NamedKey};

#[derive(Default)]
pub(super) struct Probe {
    offer: Option<wl_data_offer::WlDataOffer>,
    enters: Vec<wayland_client::backend::ObjectId>,
    drops: usize,
    leaves: usize,
}
pub(super) fn device_event(probe: &mut Probe, event: &wl_data_device::Event) {
    match event {
        wl_data_device::Event::Enter {
            serial,
            surface,
            id: Some(offer),
            ..
        } => {
            offer.accept(*serial, Some("text/uri-list".into()));
            offer.set_actions(
                wl_data_device_manager::DndAction::Copy,
                wl_data_device_manager::DndAction::Copy,
            );
            probe.offer = Some(offer.clone());
            probe.enters.push(surface.id());
        }
        wl_data_device::Event::Drop => probe.drops += 1,
        wl_data_device::Event::Leave => probe.leaves += 1,
        _ => {}
    }
}

fn motion(f: &mut Fixture, target: Option<SurfaceId>) {
    let position = InputPosition::new(1.0, 1.0);
    assert!(!f.server.dispatch_desktop_drag_input(&RawSeatEvent::new(
        RawSeatEventKind::PointerMotion {
            position,
            relative: None
        },
        1
    )));
    f.server
        .publish_desktop_drag_route(ClientPointerRouteUpdate {
            route: target.map(|surface| ClientPointerRoute {
                surface,
                layer: SurfaceLayerId::new(1),
                transform: InputTransform::IDENTITY,
            }),
            position,
            time: 1,
        });
    f.sync();
    f.sync();
}
fn button(f: &mut Fixture, state: ButtonState) {
    assert!(f.server.dispatch_desktop_drag_input(&RawSeatEvent::new(
        RawSeatEventKind::PointerButton {
            position: Some(InputPosition::new(1.0, 1.0)),
            button: LinuxButtonCode(0x110),
            state,
        },
        2
    )));
    f.sync();
}

#[test]
#[ignore = "uses a private Wayland socket; run serialized"]
fn file_drag_starts_at_the_drm_cursor_before_motion_and_after_reactivation() {
    let mut f = Fixture::new();
    let output = OutputConfiguration::new(
        OutputId::new(1),
        Extent::new(1920, 1080),
        OutputScale::new(1.5).expect("scale"),
        LogicalPoint::ZERO,
        true,
        None,
    )
    .expect("output");
    let input = LibinputAdapter::new(OutputTopology::new(
        OutputLayout::new(1, vec![output]).expect("layout"),
    ));
    let files = tempfile::tempdir().expect("directory");
    let payload = FileDragPayload::from_paths(&[files.path().to_owned()]).expect("payload");
    for _ in 0..2 {
        assert!(!f.server.dispatch_desktop_drag_input(&input.initial_event()));
        f.server
            .begin_file_drag(payload.clone())
            .expect("initialized DRM cursor can start a drag without physical motion");
        let pointer = f.server.local_input.native.get_pointer().expect("pointer");
        assert_eq!(pointer.current_location(), (640.0, 360.0).into());
        assert!(f.server.file_drag_active());
        f.server
            .dispatch_desktop_drag_input(&RawSeatEvent::new(RawSeatEventKind::HostFocusLost, 1));
        assert!(!f.server.file_drag_active());
        assert!(
            f.server.begin_file_drag(payload.clone()).is_err(),
            "an inactive desktop must wait for pointer reactivation"
        );
    }
}

#[test]
#[ignore = "uses a private Wayland socket; run serialized"]
fn windowless_drag_offers_files_without_a_source_window_and_cleans_up_cancel() {
    let mut f = Fixture::new();
    let manager = f
        .observer
        .selection
        .manager
        .clone()
        .expect("data device manager");
    let _device = manager.get_data_device(&f.observer.selection.seats[0], &f.queue.handle(), ());
    let windows = [1701, 1702].map(|number| {
        let surface = f.surface(number);
        let (id, _) = f.toplevel(&surface);
        surface.attach(Some(&f.buffer()), 0, 0);
        surface.commit();
        f.sync();
        (id, surface)
    });
    let dir = tempfile::tempdir().expect("files");
    let path = dir.path().join("local file.txt");
    std::fs::write(&path, b"offered by URI").expect("file");
    let payload = FileDragPayload::from_paths(&[path]).expect("payload");
    let expected = payload.0.clone();
    assert!(
        f.server.begin_file_drag(payload.clone()).is_err(),
        "requires a local pointer"
    );
    motion(&mut f, Some(windows[0].0));
    f.server.begin_file_drag(payload.clone()).expect("begin");
    f.sync();
    f.sync();
    assert!(
        f.server.begin_file_drag(payload.clone()).is_err(),
        "one active drag"
    );
    assert_eq!(f.observer.file_drag.enters, [windows[0].1.id()]);
    motion(&mut f, Some(windows[1].0));
    assert_eq!(
        f.observer.file_drag.enters,
        [windows[0].1.id(), windows[1].1.id()]
    );
    let offer = f.observer.file_drag.offer.clone().expect("offer");
    button(&mut f, ButtonState::Pressed);
    button(&mut f, ButtonState::Released);
    assert_eq!(f.observer.file_drag.drops, 1);
    assert!(!f.server.file_drag_active());
    let (mut read, write) = UnixStream::pair().expect("transfer pipe");
    read.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    offer.receive("text/uri-list".into(), write.as_fd());
    drop(write);
    f.sync();
    let mut bytes = Vec::new();
    read.read_to_end(&mut bytes).expect("URI transfer");
    assert_eq!(bytes, expected.as_ref());
    offer.finish();
    f.sync();

    f.server.begin_file_drag(payload.clone()).expect("restart");
    f.sync();
    f.sync();
    button(&mut f, ButtonState::Pressed);
    for state in [KeyboardKeyState::Pressed, KeyboardKeyState::Released] {
        assert!(f.server.dispatch_desktop_drag_input(&RawSeatEvent::new(
            RawSeatEventKind::Keyboard {
                keycode: LinuxKeycode(1),
                logical_key: Some(Key::Named(NamedKey::Escape)),
                state,
            },
            3
        )));
    }
    button(&mut f, ButtonState::Released);
    assert!(!f.server.file_drag_active());
    assert_eq!(
        f.observer.file_drag.drops, 1,
        "cancel cannot produce a drop"
    );
    f.server
        .begin_file_drag(payload)
        .expect("no stuck native button or grab");
    assert!(
        !f.server
            .dispatch_desktop_drag_input(&RawSeatEvent::new(RawSeatEventKind::HostFocusLost, 4))
    );
    assert!(!f.server.file_drag_active());
}

#[test]
#[ignore = "uses a private Wayland socket; run serialized"]
fn file_drag_crosses_per_client_seats_without_moving_keyboard_focus() {
    let mut f = Fixture::new();
    let manager = f.observer.selection.manager.clone().expect("manager");
    let _first_device =
        manager.get_data_device(&f.observer.selection.seats[0], &f.queue.handle(), ());
    let first = f.surface(1801);
    let (first_id, _) = f.toplevel(&first);
    first.attach(Some(&f.buffer()), 0, 0);
    first.commit();
    f.sync();
    f.server.route_controller_focus(None, Some(first_id));
    motion(&mut f, Some(first_id));
    let dir = tempfile::tempdir().expect("file directory");
    let payload = FileDragPayload::from_paths(&[dir.path().to_owned()]).expect("directory offer");
    f.server.begin_file_drag(payload).expect("begin");
    f.sync();
    f.sync();
    assert_eq!(f.observer.file_drag.enters, [first.id()]);

    let (server_socket, client_socket) = UnixStream::pair().expect("socket");
    let client = f
        .server
        .display_handle
        .insert_client(
            server_socket,
            Arc::new(ClientState::new(ClientId::new(
                crate::WAYLAND_CLIENT_SOURCE,
                20,
            ))),
        )
        .expect("client");
    let connection = Connection::from_socket(client_socket).expect("connection");
    let queue = connection.new_event_queue::<Observer>();
    connection.display().get_registry(&queue.handle(), ());
    // Keep the first protocol connection alive while driving a distinct client
    // through the same server and its per-client seat binding.
    let _first_connection = (
        std::mem::replace(&mut f.connection, connection),
        std::mem::replace(&mut f.queue, queue),
        std::mem::replace(&mut f.client, client),
        std::mem::take(&mut f.observer),
    );
    f.sync();
    f.sync();
    let manager = f.observer.selection.manager.clone().expect("manager");
    let _second_device =
        manager.get_data_device(&f.observer.selection.seats[0], &f.queue.handle(), ());
    let second = f.surface(1802);
    let (second_id, _) = f.toplevel(&second);
    second.attach(Some(&f.buffer()), 0, 0);
    second.commit();
    f.sync();
    motion(&mut f, Some(second_id));
    assert_eq!(f.observer.file_drag.enters, [second.id()]);
    assert_eq!(f.server.local_input.desired_focus.get(), Some(first_id));
    button(&mut f, ButtonState::Pressed);
    button(&mut f, ButtonState::Released);
    assert_eq!(f.observer.file_drag.drops, 1);
    assert_eq!(f.server.local_input.desired_focus.get(), Some(first_id));
}

#[test]
#[ignore = "uses a private Wayland socket; run serialized"]
fn toplevel_drag_tracks_mapping_destination_and_release() {
    let mut f = Fixture::new();
    let origin = f.surface(1801);
    let (origin_id, _) = f.toplevel(&origin);
    origin.attach(Some(&f.buffer()), 0, 0);
    origin.commit();
    let target = f.surface(1802);
    let (target_id, _) = f.toplevel(&target);
    target.attach(Some(&f.buffer()), 0, 0);
    target.commit();
    f.sync();
    f.sync();
    let queue = f.queue.handle();
    let manager = f.observer.selection.manager.clone().expect("data manager");
    let device = manager.get_data_device(&f.observer.selection.seats[0], &queue, ());
    let source = manager.create_data_source(&queue, 1);
    source.offer("text/uri-list".into());
    source.set_actions(wl_data_device_manager::DndAction::Copy);
    let manager = f.observer.drag_manager.clone().expect("drag protocol");
    let drag = manager.get_xdg_toplevel_drag(&source, &queue, ());
    manager.destroy();
    f.server.route_controller_input(
        None,
        input_seat_tests::button(origin_id, ButtonState::Pressed),
    );
    f.sync();
    device.start_drag(
        Some(&source),
        &origin,
        None,
        f.observer.input.last_button_serial.expect("grab serial"),
    );
    f.sync();
    assert!(f.server.toplevel_drag().expect("started").preview.is_none());

    let preview = f.surface(1803);
    let shell = f.observer.shell.clone().expect("shell");
    let xdg = shell.get_xdg_surface(&preview, &queue, ());
    let role = xdg.get_toplevel(&queue, ());
    drag.attach(&role, 10, 20);
    preview.commit();
    f.sync();
    preview.attach(Some(&f.buffer()), 0, 0);
    preview.commit();
    f.sync();
    motion(&mut f, Some(target_id));
    let attached = f
        .server
        .toplevel_drag()
        .expect("drag")
        .preview
        .expect("attached");
    assert_eq!(attached.pointer, InputPosition::new(1.0, 1.0));
    assert_eq!(attached.offset, (10, 20));
    assert_eq!(f.observer.file_drag.enters.last(), Some(&target.id()));
    motion(&mut f, Some(attached.surface));
    assert!(!f.observer.file_drag.enters.contains(&preview.id()));
    preview.attach(None, 0, 0);
    preview.commit();
    f.sync();
    assert!(
        f.server
            .toplevel_drag()
            .expect("drag continues")
            .preview
            .is_none()
    );
    drag.attach(&role, 1, 1);
    f.sync();
    assert!(f.server.toplevel_drag().expect("drag").preview.is_some());
    motion(&mut f, None);
    origin.attach(None, 0, 0);
    origin.commit();
    f.sync();
    assert!(
        f.server.toplevel_drag().is_some(),
        "the source owns the grab after its origin unmaps"
    );
    f.server.dispatch_desktop_drag_input(&RawSeatEvent::new(
        RawSeatEventKind::PointerButton {
            position: Some(InputPosition::new(2.0, 2.0)),
            button: LinuxButtonCode(0x110),
            state: ButtonState::Released,
        },
        2,
    ));
    f.sync();
    assert!(f.server.toplevel_drag().is_none());
    assert_eq!(f.observer.selection.performed, [1]);
    drag.destroy();
    source.destroy();
    f.sync();
}

#[test]
#[ignore = "uses a private Wayland socket; run serialized"]
fn toplevel_drag_rejects_duplicate_source_reservations() {
    let mut f = Fixture::new();
    let queue = f.queue.handle();
    let data = f.observer.selection.manager.as_ref().expect("data device");
    let source = data.create_data_source(&queue, 1);
    let manager = f.observer.drag_manager.as_ref().expect("drag manager");
    manager.get_xdg_toplevel_drag(&source, &queue, ());
    manager.get_xdg_toplevel_drag(&source, &queue, ());
    f.connection.flush().expect("send duplicate reservation");
    f.event_loop
        .dispatch(Some(Duration::from_millis(10)), &mut f.server)
        .expect("dispatch");
    f.server.flush_clients();
    let _ = f.queue.prepare_read().expect("read guard").read();
    let error = f
        .connection
        .protocol_error()
        .expect("duplicate source error");
    assert_eq!(error.object_id, manager.id().protocol_id());
    assert_eq!(error.code, wayland_protocols::xdg::toplevel_drag::v1::client::xdg_toplevel_drag_manager_v1::Error::InvalidSource as u32);
}

#[test]
#[ignore = "uses a private Wayland socket; run serialized"]
fn kill_selection_consumes_clicks_and_checks_the_pick_location() {
    let mut f = Fixture::new();
    let root = f.surface(1901);
    let (id, _) = f.toplevel(&root);
    root.attach(Some(&f.buffer()), 0, 0);
    root.commit();
    f.sync();
    let position = InputPosition::new(10.0, 20.0);
    let click = |server: &mut ServerState, code, state| {
        server.dispatch_desktop_drag_input(&RawSeatEvent::new(
            RawSeatEventKind::PointerButton {
                position: Some(position),
                button: LinuxButtonCode(code),
                state,
            },
            1,
        ))
    };
    f.server.begin_kill_selection().expect("arm");
    assert!(click(&mut f.server, 0x111, ButtonState::Pressed));
    assert!(click(&mut f.server, 0x111, ButtonState::Released));
    assert!(!f.server.kill_selection_active());
    f.server.begin_kill_selection().expect("rearm");
    assert!(click(&mut f.server, 0x110, ButtonState::Pressed));
    f.server
        .publish_window_pick(Some((InputPosition::new(9.0, 20.0), id)));
    assert!(click(&mut f.server, 0x110, ButtonState::Released));
    f.sync();
    f.server
        .publish_window_pick(Some((position, SurfaceId::for_test(9999))));
    f.server
        .begin_kill_selection()
        .expect("rearm on changed target");
    assert!(click(&mut f.server, 0x110, ButtonState::Pressed));
    f.server.publish_window_pick(Some((position, id)));
    assert!(click(&mut f.server, 0x110, ButtonState::Released));
    f.sync();
    f.server.begin_kill_selection().expect("arm again");
    assert!(click(&mut f.server, 0x110, ButtonState::Pressed));
    f.server.publish_window_pick(Some((position, id)));
    assert!(click(&mut f.server, 0x110, ButtonState::Released));
    f.event_loop
        .dispatch(Some(Duration::from_millis(10)), &mut f.server)
        .expect("disconnect");
    assert!(f.server.toplevels.get(id).is_none());
}
