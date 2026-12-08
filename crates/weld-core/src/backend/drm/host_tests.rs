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

    let now = t0 + Duration::from_millis(5);
    frame_state.defer_input_wake(t0);
    frame_state.poll_input_wake(now);
    assert_eq!(
        frame_state.composition_timeout(now),
        Duration::from_millis(11),
        "promoted input wake must sleep until frame deadline without spinning at zero"
    );

    let mut waiting = FrameState::with_interval(interval);
    for _ in 0..5 {
        waiting.composition_rendered(t0);
    }
    waiting.presented();
    let future_earliest = now + Duration::from_millis(4);
    waiting.defer_input_wake(future_earliest);
    assert_eq!(
        waiting.composition_timeout(now),
        Duration::from_millis(4),
        "deferred input wake still caps idle sleep until its earliest instant"
    );
}
