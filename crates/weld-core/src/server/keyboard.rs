//! Publish one configured keymap to native clients and shell input resolution.

use super::{ServerState, input_seat::InputSeat};
use crate::input::{KeyboardMapper, KeyboardSettings, RawSeatEvent, RawSeatEventKind};
use anyhow::Result;
use smithay::input::keyboard::{KeyboardHandle, LedMapping, LedState, xkb};

pub(super) fn led_mapping_for(mapper: &KeyboardMapper) -> LedMapping {
    LedMapping::from_keymap(&mapper.xkb_state().get_keymap())
}

pub(super) fn modifier_bits_for(mapper: &KeyboardMapper) -> [u32; 4] {
    let keymap = mapper.xkb_state().get_keymap();
    [
        xkb::MOD_NAME_CTRL,
        xkb::MOD_NAME_ALT,
        xkb::MOD_NAME_SHIFT,
        xkb::MOD_NAME_LOGO,
    ]
    .map(|name| 1_u32.checked_shl(keymap.mod_get_index(name)).unwrap_or(0))
}

impl ServerState {
    pub(crate) fn keyboard_leds(&self) -> LedState {
        LedState::from_state(self.keyboard_mapper.xkb_state(), &self.keyboard_led_mapping)
    }

    pub(crate) fn resolve_input(&mut self, event: RawSeatEvent) -> RawSeatEvent {
        if matches!(event.event, RawSeatEventKind::HostFocusLost) {
            self.suppressed_local_modifiers = weld_input::SeatModifiers::default();
            self.last_local_modifier_masks = None;
        }
        let event = self.keyboard_mapper.resolve(event);
        // Releases still update the active client after the press recipient has
        // closed, or when the shell consumes the corresponding key event.
        if matches!(
            event.event,
            RawSeatEventKind::Keyboard { .. } | RawSeatEventKind::HostFocusLost
        ) {
            let masks = self.desired_local_modifier_masks();
            if self.last_local_modifier_masks != Some(masks) {
                let input = self.local_input.keyboard_binding.borrow().clone();
                if let Some(input) = input {
                    self.synchronize_local_modifiers(&input);
                }
            }
        }
        event
    }

    pub(super) fn synchronize_local_modifiers(&mut self, input: &InputSeat) {
        if input.controller.get().is_none()
            && let Some(keyboard) = input.native.get_keyboard()
        {
            self.apply_local_modifiers(&keyboard);
        }
    }

    fn desired_local_modifier_masks(&self) -> (u32, u32, u32, u32, u32, u32) {
        let state = self.keyboard_mapper.xkb_state();
        let suppressed = self.suppressed_local_modifiers;
        let [ctrl, alt, shift, super_key] = self.keyboard_modifier_bits;
        let mut mask = 0_u32;
        if suppressed.control {
            mask |= ctrl;
        }
        if suppressed.alt {
            mask |= alt;
        }
        if suppressed.shift {
            mask |= shift;
        }
        if suppressed.super_key {
            mask |= super_key;
        }
        (
            state.serialize_mods(xkb::STATE_MODS_DEPRESSED) & !mask,
            state.serialize_mods(xkb::STATE_MODS_LATCHED) & !mask,
            state.serialize_mods(xkb::STATE_MODS_LOCKED) & !mask,
            state.serialize_layout(xkb::STATE_LAYOUT_DEPRESSED),
            state.serialize_layout(xkb::STATE_LAYOUT_LATCHED),
            state.serialize_layout(xkb::STATE_LAYOUT_LOCKED),
        )
    }

    pub(super) fn apply_local_modifiers(&mut self, keyboard: &KeyboardHandle<Self>) {
        let masks = self.desired_local_modifier_masks();
        self.last_local_modifier_masks = Some(masks);
        let (depressed, latched, locked, layout_depressed, layout_latched, layout_locked) = masks;
        keyboard.with_xkb_state(self, |mut context| {
            context.set_modifier_masks(
                depressed,
                latched,
                locked,
                layout_depressed,
                layout_latched,
                layout_locked,
            );
        });
    }

    pub(crate) fn suppress_local_modifiers(&mut self, modifiers: weld_input::SeatModifiers) {
        if self.suppressed_local_modifiers == modifiers {
            return;
        }
        self.suppressed_local_modifiers = modifiers;
        self.last_local_modifier_masks = None;
        let input = self.local_input.keyboard_binding.borrow().clone();
        if let Some(input) = input {
            self.synchronize_local_modifiers(&input);
        }
    }

    pub(crate) fn synchronize_keyboard_settings(
        &mut self,
        settings: Option<KeyboardSettings>,
    ) -> Result<()> {
        if let Some(settings) = settings {
            self.set_legacy_key_repeat(settings.legacy_repeat);
            let keymap = settings
                .keymap
                .unwrap_or_else(|| self.default_keymap.clone());
            self.pending_keymap = (self.keyboard_mapper.keymap() != &keymap).then_some(keymap);
        }
        if self.pending_keymap.is_none() || self.keyboard_mapper.has_pressed_keys() {
            return Ok(());
        }
        let keyboards = self
            .input_seats()
            .filter_map(|input| input.native.get_keyboard())
            .collect::<Vec<_>>();
        if keyboards
            .iter()
            .any(|keyboard| !keyboard.pressed_keys().is_empty())
        {
            return Ok(());
        }
        let Some(keymap) = self.pending_keymap.as_ref() else {
            return Ok(());
        };
        // A reload waits for all local and client-visible holds to finish, so
        // releases use the same map as their presses. Both interpreters switch
        // between input batches, after the new map has compiled successfully.
        let mapper = KeyboardMapper::new(keymap.clone())?;
        let keymap_text = keymap.as_str().to_owned();
        for keyboard in keyboards {
            keyboard.set_keymap_from_string(self, keymap_text.clone())?;
        }
        self.keyboard_led_mapping = led_mapping_for(&mapper);
        self.keyboard_modifier_bits = modifier_bits_for(&mapper);
        self.last_local_modifier_masks = None;
        self.keyboard_mapper = mapper;
        self.pending_keymap = None;
        tracing::info!("applied keyboard keymap");
        Ok(())
    }
}
