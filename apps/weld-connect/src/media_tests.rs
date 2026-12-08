use super::*;
use std::sync::atomic::AtomicUsize;
use weld_client::ClientId;

#[test]
fn presenter_gate_isolates_outgoing_owner_from_newer_owner() {
    let mut gate = PresenterGate::default();
    let first_draws = Arc::new(AtomicUsize::new(0));
    let second_draws = Arc::new(AtomicUsize::new(0));
    let first = PresenterId(1);
    let second = PresenterId(2);

    gate.apply(PresenterEvent::Activate {
        owner: first,
        redraw: {
            let draws = first_draws.clone();
            Arc::new(move || {
                draws.fetch_add(1, Ordering::Relaxed);
            })
        },
    });
    assert!(gate.is_presenting());

    gate.apply(PresenterEvent::Activate {
        owner: second,
        redraw: {
            let draws = second_draws.clone();
            Arc::new(move || {
                draws.fetch_add(1, Ordering::Relaxed);
            })
        },
    });
    assert!(gate.is_presenting());
    assert_eq!(gate.take_input_reset(), InputReset::Clean);

    // Stale lifecycle callbacks from an unmounting widget cannot pause or detach a newer owner.
    gate.apply(PresenterEvent::Pause { owner: first });
    gate.apply(PresenterEvent::Detach { owner: first });
    assert!(gate.is_presenting());
    assert_eq!(gate.take_input_reset(), InputReset::Clean);
    gate.redraw_callback().expect("active redraw")();
    assert_eq!(first_draws.load(Ordering::Relaxed), 0);
    assert_eq!(second_draws.load(Ordering::Relaxed), 1);

    // Pausing the current owner stops presentation, and re-activating resumes it cleanly.
    gate.apply(PresenterEvent::Pause { owner: second });
    assert!(!gate.is_presenting());
    assert_eq!(gate.take_input_reset(), InputReset::Pending);

    gate.apply(PresenterEvent::Activate {
        owner: second,
        redraw: {
            let draws = second_draws.clone();
            Arc::new(move || {
                draws.fetch_add(1, Ordering::Relaxed);
            })
        },
    });
    assert!(gate.is_presenting());

    gate.apply(PresenterEvent::Detach { owner: second });
    assert!(!gate.is_presenting());
    assert!(gate.redraw_callback().is_none());
    assert_eq!(gate.take_input_reset(), InputReset::Pending);
}

#[test]
fn presenter_gate_combines_window_focus_with_active_owner() {
    let mut gate = PresenterGate::default();
    let owner = PresenterId(1);
    let noop: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

    gate.apply(PresenterEvent::Activate {
        owner,
        redraw: noop,
    });
    assert!(gate.is_presenting());

    gate.apply(PresenterEvent::SetFocus(WindowFocus::Unfocused));
    assert!(!gate.is_presenting());
    assert_eq!(gate.take_input_reset(), InputReset::Pending);

    // Repeated identical focus events do not trigger redundant input resets.
    gate.apply(PresenterEvent::SetFocus(WindowFocus::Unfocused));
    assert_eq!(gate.take_input_reset(), InputReset::Clean);

    gate.apply(PresenterEvent::SetFocus(WindowFocus::Focused));
    assert!(gate.is_presenting());
    assert_eq!(gate.take_input_reset(), InputReset::Pending);

    gate.apply(PresenterEvent::Pause { owner });
    assert!(!gate.is_presenting());
    gate.apply(PresenterEvent::SetFocus(WindowFocus::Focused));
    assert!(!gate.is_presenting());
}

#[test]
fn stream_binding_matches_surface_by_client_and_local_id() {
    let application = ApplicationInfo {
        window: 7,
        surface: ClientSurfaceId::new(ClientId::new(ClientSourceId::new(1), 4), 9),
        title: "Terminal".into(),
        app_id: "foot".into(),
        available: true,
        hoisted_here: false,
    };

    let relocated = ClientSurfaceId::new(ClientId::new(ClientSourceId::new(2), 4), 9);
    let other_surface = ClientSurfaceId::new(ClientId::new(ClientSourceId::new(2), 4), 10);
    let other_client = ClientSurfaceId::new(ClientId::new(ClientSourceId::new(2), 5), 9);

    assert!(StreamBinding::matches_surface(&application, relocated));
    assert!(!StreamBinding::matches_surface(&application, other_surface));
    assert!(!StreamBinding::matches_surface(&application, other_client));
}
