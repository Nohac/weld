//! Real Wayland switcher inventory, request and handle-lifetime regressions.

use super::*;
use crate::desktop_window::{DesktopWindow, DesktopWindowAction, DesktopWindowRequest};
use wayland_client::event_created_child;
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self as handle, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self as manager, ZwlrForeignToplevelManagerV1},
};
use weld_client::ClientInputController;

#[derive(Default)]
pub(super) struct Probe {
    pub(super) manager: Option<ZwlrForeignToplevelManagerV1>,
    handles: Vec<ZwlrForeignToplevelHandleV1>,
    titles: HashMap<u32, String>,
    apps: HashMap<u32, String>,
    states: HashMap<u32, Vec<u32>>,
    outputs: HashMap<u32, HashSet<u32>>,
    closed: Vec<u32>,
    done: usize,
    finished: bool,
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Observer {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            manager::Event::Toplevel { toplevel } => state.desktop_windows.handles.push(toplevel),
            manager::Event::Finished => state.desktop_windows.finished = true,
            _ => {}
        }
    }
    event_created_child!(Observer, ZwlrForeignToplevelManagerV1, [0 => (ZwlrForeignToplevelHandleV1, ())]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Observer {
    fn event(
        state: &mut Self,
        resource: &ZwlrForeignToplevelHandleV1,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let probe = &mut state.desktop_windows;
        let id = resource.id().protocol_id();
        match event {
            handle::Event::Title { title } => {
                probe.titles.insert(id, title);
            }
            handle::Event::AppId { app_id } => {
                probe.apps.insert(id, app_id);
            }
            handle::Event::State { state } => {
                probe.states.insert(
                    id,
                    state
                        .chunks_exact(4)
                        .map(|v| u32::from_ne_bytes(v.try_into().expect("state word")))
                        .collect(),
                );
            }
            handle::Event::OutputEnter { output } => {
                probe
                    .outputs
                    .entry(id)
                    .or_default()
                    .insert(output.id().protocol_id());
            }
            handle::Event::OutputLeave { output } => {
                assert!(
                    probe
                        .outputs
                        .entry(id)
                        .or_default()
                        .remove(&output.id().protocol_id())
                );
            }
            handle::Event::Closed => probe.closed.push(id),
            handle::Event::Done => probe.done += 1,
            _ => {}
        }
    }
}

fn window(id: u64) -> DesktopWindow {
    DesktopWindow {
        surface: SurfaceId::for_test(id),
        title: format!("window {id}"),
        app_id: "test.app".into(),
        outputs: vec![OutputId::new(1)],
        activated: false,
        fullscreen: false,
    }
}

#[test]
#[ignore = "native socket fixture requires XDG_RUNTIME_DIR"]
fn switcher_inventory_requests_and_closed_handles() {
    let mut f = Fixture::new();
    assert!(f.observer.desktop_windows.manager.is_none());
    let mut windows = vec![window(1), window(2)];
    windows[1].outputs.clear(); // Hidden workspace remains searchable.
    f.server.publish_desktop_windows(windows.clone());
    f.sync();
    f.sync();
    let first = f.observer.desktop_windows.handles[0].clone();
    let hidden = f.observer.desktop_windows.handles[1].clone();
    let id = hidden.id().protocol_id();
    assert_eq!(f.observer.desktop_windows.titles[&id], "window 2");
    assert_eq!(f.observer.desktop_windows.apps[&id], "test.app");
    assert!(!f.observer.desktop_windows.outputs.contains_key(&id));
    assert_eq!(
        f.observer.desktop_windows.outputs[&first.id().protocol_id()].len(),
        1
    );
    let done = f.observer.desktop_windows.done;
    f.server.publish_desktop_windows(windows.clone());
    f.sync();
    assert_eq!(
        f.observer.desktop_windows.done, done,
        "unchanged snapshots emit nothing"
    );

    hidden.activate(&f.observer.selection.seats[0]);
    hidden.close();
    hidden.set_fullscreen(None);
    hidden.unset_fullscreen();
    f.sync();
    assert_eq!(
        f.server.take_desktop_window_requests(),
        [
            DesktopWindowAction::Activate,
            DesktopWindowAction::Close,
            DesktopWindowAction::Fullscreen(true),
            DesktopWindowAction::Fullscreen(false),
        ]
        .map(|action| DesktopWindowRequest {
            surface: windows[1].surface,
            action
        })
    );

    windows[1].title = "renamed".into();
    windows[1].activated = true;
    windows[1].fullscreen = true;
    windows[1].outputs = vec![OutputId::new(2)];
    f.server.publish_desktop_windows(windows.clone());
    f.sync();
    assert_eq!(f.observer.desktop_windows.titles[&id], "renamed");
    assert_eq!(f.observer.desktop_windows.states[&id], [2, 3]);
    assert_eq!(f.observer.desktop_windows.outputs[&id].len(), 1);

    hidden.activate(&f.observer.selection.seats[0]);
    f.sync();
    f.server.publish_desktop_windows(vec![windows[0].clone()]);
    f.sync();
    assert!(
        f.server.take_desktop_window_requests().is_empty(),
        "removed before policy dispatch"
    );
    assert_eq!(f.observer.desktop_windows.closed, [id]);
    hidden.activate(&f.observer.selection.seats[0]);
    f.sync();
    assert!(f.server.take_desktop_window_requests().is_empty());

    f.server.publish_desktop_windows(windows);
    f.sync();
    let remapped = f
        .observer
        .desktop_windows
        .handles
        .last()
        .expect("remapped")
        .clone();
    assert_ne!(remapped, hidden);
    hidden.close();
    hidden.destroy();
    f.sync();
    remapped.close();
    f.sync();
    assert_eq!(
        f.server.take_desktop_window_requests().len(),
        1,
        "old handle cannot affect a remap"
    );
}

#[test]
#[ignore = "native socket fixture requires XDG_RUNTIME_DIR"]
fn switcher_stop_keeps_existing_handles_and_destroy_does_not_reannounce() {
    let mut f = Fixture::new();
    f.server.publish_desktop_windows(vec![window(1), window(2)]);
    f.sync();
    f.sync();
    let first = f.observer.desktop_windows.handles[0].clone();
    let second = f.observer.desktop_windows.handles[1].clone();
    first.destroy();
    f.sync();
    f.server.publish_desktop_windows(vec![window(1), window(2)]);
    f.sync();
    assert_eq!(f.observer.desktop_windows.handles.len(), 2);
    f.observer
        .desktop_windows
        .manager
        .as_ref()
        .expect("manager")
        .stop();
    f.sync();
    assert!(f.observer.desktop_windows.finished);
    f.server
        .publish_desktop_windows(vec![window(1), window(2), window(3)]);
    f.sync();
    assert_eq!(f.observer.desktop_windows.handles.len(), 2);
    second.close();
    f.sync();
    assert_eq!(f.server.take_desktop_window_requests().len(), 1);
    f.server.publish_desktop_windows(Vec::new());
    f.sync();
    assert_eq!(
        f.observer.desktop_windows.closed,
        [second.id().protocol_id()]
    );
}

#[test]
#[ignore = "native socket fixture requires XDG_RUNTIME_DIR"]
fn switcher_requests_are_bounded_desktop_seat_only_and_blocked_by_lock() {
    let mut f = Fixture::with_session_lock(true);
    f.server.publish_desktop_windows(vec![window(1)]);
    f.sync();
    f.sync();
    let handle = f.observer.desktop_windows.handles[0].clone();
    let peer = ClientInputController {
        adapter: ClientSourceId::new(9),
        connection: 1,
    };
    f.server.remote_input(peer).expect("remote seat");
    f.server.advertise_remote_input(peer, &f.client);
    f.sync();
    f.sync();
    assert_eq!(f.observer.selection.seats.len(), 2);
    handle.activate(&f.observer.selection.seats[1]);
    f.sync();
    assert!(f.server.take_desktop_window_requests().is_empty());
    for _ in 0..300 {
        handle.close();
    }
    f.sync();
    assert_eq!(f.server.take_desktop_window_requests().len(), 256);
    handle.activate(&f.observer.selection.seats[0]);
    f.sync();
    let _lock = f
        .observer
        .lock
        .manager
        .as_ref()
        .expect("lock manager")
        .lock(&f.queue.handle(), 99);
    f.sync();
    assert!(f.server.session_locked());
    assert!(
        f.server.take_desktop_window_requests().is_empty(),
        "lock cancels queued requests"
    );
    handle.close();
    handle.set_fullscreen(None);
    handle.activate(&f.observer.selection.seats[0]);
    f.sync();
    assert!(f.server.take_desktop_window_requests().is_empty());
}
