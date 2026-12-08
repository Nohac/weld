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
#[path = "ingress_tests.rs"]
mod tests;
