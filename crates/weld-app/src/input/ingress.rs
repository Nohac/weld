//! Host input filtering and refresh-paced application buffering.

use std::collections::VecDeque;

use bevy::{ecs::world::World, input_focus::InputFocus};
use weld_core::InputDisposition;

use super::{
    GlobalShortcutRegistry, filter_global_shortcut_event, filter_pointer_shortcut_event,
    filter_virtual_terminal_event,
    raw::{InputPosition, RawSeatEvent, RawSeatEventKind},
    routing::PointerInteriorFastPath,
};

pub(super) const INPUT_BURST_CAPACITY: usize = 64;

/// Refresh-paced view of raw seat input for application systems.
///
/// Adjacent absolute pointer motion has one observable result at the next
/// application update, so only its latest position and timestamp are retained.
/// Every discrete transition remains an ordering barrier and the queue grows
/// rather than dropping input when a burst exceeds its initial capacity.
///
/// When a pointer motion event stays strictly inside the currently focused
/// client surface's [`PointerInteriorFastPath`], it is held in
/// `deferred_interior_motion` instead of waking Bevy immediately and flushed
/// before any discrete event or the next application update.
///
/// When no Bevy UI widget holds [`InputFocus`], unconsumed keyboard events that
/// do not alter shortcut holds or modes are forwarded directly to the focused
/// Wayland client without waking Bevy's policy schedule.
pub(crate) struct ApplicationInputBuffer {
    events: VecDeque<RawSeatEvent>,
    deferred_interior_motion: Option<RawSeatEvent>,
    fast_path: Option<PointerInteriorFastPath>,
    keyboard_fast_path: bool,
}

impl Default for ApplicationInputBuffer {
    fn default() -> Self {
        Self {
            events: VecDeque::with_capacity(INPUT_BURST_CAPACITY),
            deferred_interior_motion: None,
            fast_path: None,
            keyboard_fast_path: false,
        }
    }
}

impl ApplicationInputBuffer {
    pub(crate) fn enqueue(
        &mut self,
        world: &mut World,
        mut event: RawSeatEvent,
    ) -> InputDisposition {
        let shortcut_gen_before = world
            .get_resource::<GlobalShortcutRegistry>()
            .map(GlobalShortcutRegistry::state_generation);
        let consumed = filter_global_shortcut_event(world, &event)
            | filter_virtual_terminal_event(world, &event)
            | filter_pointer_shortcut_event(world, &event);
        let shortcut_gen_after = world
            .get_resource::<GlobalShortcutRegistry>()
            .map(GlobalShortcutRegistry::state_generation);
        if let RawSeatEventKind::PointerButton {
            position,
            button,
            state,
        } = &event.event
        {
            tracing::debug!(
                target: "weld_input_diag",
                time = event.time, ?position, ?button, ?state, consumed,
                "host pointer button filtered"
            );
        }
        if !consumed
            && self.events.is_empty()
            && self.keyboard_fast_path
            && shortcut_gen_before == shortcut_gen_after
            && matches!(event.event, RawSeatEventKind::Keyboard { .. })
            && world
                .get_resource::<InputFocus>()
                .is_none_or(|focus| focus.get().is_none())
        {
            return InputDisposition::forward_only();
        }
        if !consumed
            && self.events.is_empty()
            && let RawSeatEventKind::PointerMotion { position, .. } = event.event
            && self
                .fast_path
                .as_ref()
                .is_some_and(|fast_path| fast_path.contains(position))
        {
            match &mut self.deferred_interior_motion {
                None => {
                    self.deferred_interior_motion = Some(event);
                    return InputDisposition::forward_only();
                }
                Some(previous) => {
                    if let (
                        RawSeatEventKind::PointerMotion {
                            relative: older, ..
                        },
                        RawSeatEventKind::PointerMotion {
                            relative: newer, ..
                        },
                    ) = (&previous.event, &mut event.event)
                        && let Some(merged) = weld_client::RelativeMotion::coalesce(*newer, *older)
                    {
                        *newer = merged;
                        *previous = event;
                        return InputDisposition::forward_only();
                    }
                }
            }
        }
        self.flush_deferred();
        if !matches!(
            event.event,
            RawSeatEventKind::Keyboard {
                state: weld_core::input::KeyboardKeyState::Repeated,
                ..
            }
        ) {
            self.push(event);
        }
        if consumed {
            InputDisposition::consume()
        } else {
            InputDisposition::forward_and_wake()
        }
    }

    pub(crate) fn refresh_fast_path(&mut self, world: &World) {
        self.fast_path = PointerInteriorFastPath::compute(world);
        self.keyboard_fast_path = world
            .get_resource::<InputFocus>()
            .is_none_or(|focus| focus.get().is_none());
    }

    pub(crate) fn invalidate_fast_path(&mut self) {
        self.fast_path = None;
    }

    pub(crate) fn latest_pointer_position(&self) -> Option<InputPosition> {
        let event = self.deferred_interior_motion.as_ref()?;
        match event.event {
            RawSeatEventKind::PointerMotion { position, .. } => Some(position),
            _ => None,
        }
    }

    pub(super) fn flush_deferred(&mut self) {
        if let Some(event) = self.deferred_interior_motion.take() {
            self.push(event);
        }
    }

    fn push(&mut self, mut event: RawSeatEvent) {
        if let Some(previous) = self.events.back_mut()
            && let (
                RawSeatEventKind::PointerMotion {
                    relative: older, ..
                },
                RawSeatEventKind::PointerMotion {
                    relative: newer, ..
                },
            ) = (&previous.event, &mut event.event)
            && let Some(merged) = weld_client::RelativeMotion::coalesce(*newer, *older)
        {
            *newer = merged;
            *previous = event;
            return;
        }
        self.events.push_back(event);
    }

    pub(super) fn events_mut(&mut self) -> &mut VecDeque<RawSeatEvent> {
        self.flush_deferred();
        &mut self.events
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.events.len()
    }
}

#[cfg(test)]
mod tests {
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
}
