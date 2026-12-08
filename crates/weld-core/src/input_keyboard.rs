//! Keyboard repeat policy, independent of native keyboard state and timers.

use std::collections::HashMap;

use weld_client::{ClientSurfaceId, KeyboardKeyState, LinuxKeycode};

struct HeldKey {
    surface: ClientSurfaceId,
    repeat_allowed: bool,
}

/// Remembers Weld's addressed press context, not Smithay's XKB state.
#[derive(Default)]
pub(crate) struct KeyboardRepeatTracker {
    held: HashMap<LinuxKeycode, HeldKey>,
}

impl KeyboardRepeatTracker {
    pub(crate) fn keys_for_surface(&self, surface: ClientSurfaceId) -> Vec<LinuxKeycode> {
        self.held
            .iter()
            .filter_map(|(key, held)| (held.surface == surface).then_some(*key))
            .collect()
    }

    pub(crate) fn has_pressed_keys(&self) -> bool {
        !self.held.is_empty()
    }

    pub(crate) fn observe(
        &mut self,
        surface: ClientSurfaceId,
        keycode: LinuxKeycode,
        state: KeyboardKeyState,
    ) -> bool {
        match state {
            KeyboardKeyState::Pressed => {
                self.held.insert(
                    keycode,
                    HeldKey {
                        surface,
                        repeat_allowed: true,
                    },
                );
                true
            }
            KeyboardKeyState::Released => self.held.remove(&keycode).is_some(),
            KeyboardKeyState::Repeated => self
                .held
                .get(&keycode)
                .is_some_and(|held| held.surface == surface && held.repeat_allowed),
        }
    }

    pub(crate) fn focus_changed(&mut self) {
        for held in self.held.values_mut() {
            held.repeat_allowed = false;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.held.clear();
    }
}
