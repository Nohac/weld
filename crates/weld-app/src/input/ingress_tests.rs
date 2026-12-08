use super::*;
use crate::input::raw::{ButtonState, InputPosition, LinuxButtonCode, RawSeatEventKind};

fn motion(x: f64, time: u32) -> RawSeatEvent {
    RawSeatEvent::new(
        RawSeatEventKind::PointerMotion {
            relative: None,
            position: InputPosition::new(x, 20.0),
        },
        time,
    )
}

fn button(state: ButtonState, time: u32) -> RawSeatEvent {
    RawSeatEvent::new(
        RawSeatEventKind::PointerButton {
            position: None,
            button: LinuxButtonCode(0x117),
            state,
        },
        time,
    )
}

#[test]
fn adjacent_pointer_motion_keeps_only_the_latest_observation() {
    let mut input = ApplicationInputBuffer::default();
    input.push(motion(10.0, 1));
    input.push(motion(20.0, 2));
    input.push(motion(30.0, 3));

    assert_eq!(input.events, VecDeque::from([motion(30.0, 3)]));
}

#[test]
fn application_batch_retains_accumulated_relative_motion() {
    use weld_client::{InputDelta, RelativeMotion};
    let mut input = ApplicationInputBuffer::default();
    for time in 1..=3 {
        let mut event = motion(f64::from(time), time);
        if let RawSeatEventKind::PointerMotion { relative, .. } = &mut event.event {
            *relative = Some(RelativeMotion {
                delta: InputDelta::new(2.0, -1.0),
                unaccelerated: InputDelta::new(1.0, -0.5),
                time_micros: u64::from(time) * 1000,
            });
        }
        input.push(event);
    }
    input.push(motion(4.0, 4));
    assert_eq!(
        input.len(),
        2,
        "absolute motion remains an ordering barrier"
    );
    assert!(
        matches!(input.events[0].event, RawSeatEventKind::PointerMotion { position, relative: Some(relative) }
        if position.x == 3.0 && relative.delta == InputDelta::new(6.0, -3.0)
        && relative.unaccelerated == InputDelta::new(3.0, -1.5) && relative.time_micros == 3000)
    );
}

#[test]
fn discrete_input_preserves_the_motion_ordering_barrier() {
    let mut input = ApplicationInputBuffer::default();
    input.push(motion(10.0, 1));
    input.push(button(ButtonState::Pressed, 2));
    input.push(motion(20.0, 3));
    input.push(motion(30.0, 4));
    input.push(button(ButtonState::Released, 5));

    assert_eq!(
        input.events,
        VecDeque::from([
            motion(10.0, 1),
            button(ButtonState::Pressed, 2),
            motion(30.0, 4),
            button(ButtonState::Released, 5),
        ])
    );
}

#[test]
fn input_bursts_grow_without_dropping_discrete_transitions() {
    let mut input = ApplicationInputBuffer::default();
    for time in 0..(INPUT_BURST_CAPACITY as u32 * 2) {
        let state = if time % 2 == 0 {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        input.push(button(state, time));
    }

    assert_eq!(input.events.len(), INPUT_BURST_CAPACITY * 2);
    assert_eq!(input.events.front().map(|event| event.time), Some(0));
    assert_eq!(
        input.events.back().map(|event| event.time),
        Some(INPUT_BURST_CAPACITY as u32 * 2 - 1)
    );
}

#[test]
fn interior_pointer_motion_defers_without_waking_and_flushes_on_boundary_or_button() {
    let mut world = World::new();
    let mut input = ApplicationInputBuffer::default();
    input.fast_path = Some(PointerInteriorFastPath::for_test(
        bevy::math::Rect::from_corners(
            bevy::math::Vec2::new(10.0, 10.0),
            bevy::math::Vec2::new(200.0, 200.0),
        ),
        vec![bevy::math::Rect::from_corners(
            bevy::math::Vec2::new(80.0, 10.0),
            bevy::math::Vec2::new(120.0, 60.0),
        )],
    ));

    assert_eq!(
        input.enqueue(&mut world, motion(30.0, 1)),
        InputDisposition::forward_only()
    );
    assert_eq!(
        input.enqueue(&mut world, motion(45.0, 2)),
        InputDisposition::forward_only()
    );
    assert_eq!(input.len(), 0);
    assert_eq!(
        input.latest_pointer_position(),
        Some(InputPosition::new(45.0, 20.0))
    );

    // Entering an occluder flushes the coalesced interior motion first and wakes policy.
    assert_eq!(
        input.enqueue(&mut world, motion(100.0, 3)),
        InputDisposition::forward_and_wake()
    );
    assert_eq!(input.events, VecDeque::from([motion(100.0, 3)]));

    // Clear events, defer again, then verify a button preserves the ordering barrier.
    input.events.clear();
    assert_eq!(
        input.enqueue(&mut world, motion(50.0, 4)),
        InputDisposition::forward_only()
    );
    assert_eq!(
        input.enqueue(&mut world, button(ButtonState::Pressed, 5)),
        InputDisposition::forward_and_wake()
    );
    assert_eq!(
        input.events,
        VecDeque::from([motion(50.0, 4), button(ButtonState::Pressed, 5)])
    );
}

#[test]
fn unconsumed_keyboard_events_forward_without_waking_unless_ui_focus_or_shortcut() {
    use crate::input::{
        GlobalShortcut, GlobalShortcutAppExt, GlobalShortcutModifiers, GlobalShortcutPlugin,
    };
    use bevy::{app::App, input::keyboard::KeyCode};

    let mut app = App::new();
    app.add_plugins(GlobalShortcutPlugin)
        .init_resource::<InputFocus>()
        .register_global_shortcut(GlobalShortcut::new(
            KeyCode::KeyF,
            GlobalShortcutModifiers::super_key(),
        ));

    let mut input = ApplicationInputBuffer::default();
    input.refresh_fast_path(app.world());

    let key = |keycode, state, time| {
        RawSeatEvent::new(
            RawSeatEventKind::Keyboard {
                keycode: crate::input::raw::LinuxKeycode(keycode),
                logical_key: None,
                state,
            },
            time,
        )
    };

    // Plain typing keys forward directly without waking Bevy or buffering.
    assert_eq!(
        input.enqueue(
            app.world_mut(),
            key(30, weld_core::input::KeyboardKeyState::Pressed, 1)
        ),
        InputDisposition::forward_only()
    );
    assert_eq!(
        input.enqueue(
            app.world_mut(),
            key(30, weld_core::input::KeyboardKeyState::Released, 2)
        ),
        InputDisposition::forward_only()
    );
    assert_eq!(input.len(), 0);

    // Matching a global shortcut still consumes and wakes Bevy.
    assert_eq!(
        input.enqueue(
            app.world_mut(),
            key(125, weld_core::input::KeyboardKeyState::Pressed, 3)
        ),
        InputDisposition::forward_only()
    );
    assert_eq!(
        input.enqueue(
            app.world_mut(),
            key(33, weld_core::input::KeyboardKeyState::Pressed, 4)
        ),
        InputDisposition::consume()
    );
    assert_eq!(input.len(), 1);
    input.events.clear();

    // When a Bevy UI widget holds InputFocus, keyboard events wake Bevy.
    let focused = app.world_mut().spawn_empty().id();
    app.insert_resource(InputFocus::from_entity(focused));
    assert_eq!(
        input.enqueue(
            app.world_mut(),
            key(30, weld_core::input::KeyboardKeyState::Pressed, 5)
        ),
        InputDisposition::forward_and_wake()
    );
    assert_eq!(input.len(), 1);
}
