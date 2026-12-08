//! Declarative shell-owned pointer shortcuts.

use std::collections::HashSet;
use weld_input_config::PointerShortcutModifiers;

use bevy::{
    app::App,
    ecs::{
        entity::Entity,
        message::{Message, Messages},
        resource::Resource,
        world::World,
    },
    input::mouse::MouseButton,
    math::Vec2,
};

use crate::{
    ButtonState, GlobalShortcutRegistry, InputPosition, LinuxButtonCode, LinuxKeycode,
    RawSeatEvent, RawSeatEventKind, SeatModifiers,
};

/// A pointer chord consumed by the shell before client delivery.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PointerShortcut {
    pub button: MouseButton,
    pub modifiers: PointerShortcutModifiers,
}

impl PointerShortcut {
    pub const fn new(button: MouseButton, modifiers: PointerShortcutModifiers) -> Self {
        Self { button, modifiers }
    }
}

/// Opaque identity returned when a pointer shortcut is registered.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PointerShortcutId(u64);

/// A raw-ingress shortcut decision retained for the next application frame.
#[derive(Clone, Copy, Debug, Message, PartialEq)]
pub struct PointerShortcutPressed {
    shortcut: PointerShortcutId,
    target: Option<Entity>,
    position: Option<Vec2>,
}

impl PointerShortcutPressed {
    pub const fn new(
        shortcut: PointerShortcutId,
        target: Option<Entity>,
        position: Option<Vec2>,
    ) -> Self {
        Self {
            shortcut,
            target,
            position,
        }
    }

    pub const fn shortcut(self) -> PointerShortcutId {
        self.shortcut
    }

    pub const fn target(self) -> Option<Entity> {
        self.target
    }

    /// Compositor-logical pointer position at the matching press.
    pub const fn position(self) -> Option<Vec2> {
        self.position
    }
}

/// Registers shell-owned pointer shortcuts on a Bevy application.
pub trait PointerShortcutAppExt {
    fn register_pointer_shortcut(&mut self, shortcut: PointerShortcut) -> PointerShortcutId;
}

impl PointerShortcutAppExt for App {
    fn register_pointer_shortcut(&mut self, shortcut: PointerShortcut) -> PointerShortcutId {
        register_pointer_shortcuts(self);
        let mut shortcuts = self.world_mut().resource_mut::<PointerShortcutRegistry>();
        shortcuts.register(shortcut)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RegisteredPointerShortcut {
    id: PointerShortcutId,
    chord: PointerShortcut,
}

#[derive(Resource, Default)]
pub struct PointerShortcutRegistry {
    next_id: u64,
    shortcuts: Vec<RegisteredPointerShortcut>,
    pressed_keys: HashSet<LinuxKeycode>,
    captured_buttons: HashSet<LinuxButtonCode>,
}

/// Owner-scoped pointer bindings. Held captures survive replacement until release.
#[derive(Default)]
pub struct PointerShortcutSet(Vec<PointerShortcutId>);

impl PointerShortcutSet {
    pub fn replace(
        &mut self,
        registry: &mut PointerShortcutRegistry,
        shortcuts: impl IntoIterator<Item = PointerShortcut>,
    ) -> Vec<PointerShortcutId> {
        registry
            .shortcuts
            .retain(|entry| !self.0.contains(&entry.id));
        self.0 = shortcuts
            .into_iter()
            .map(|chord| registry.register(chord))
            .collect();
        self.0.clone()
    }
}

impl PointerShortcutRegistry {
    fn register(&mut self, chord: PointerShortcut) -> PointerShortcutId {
        let id = PointerShortcutId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.shortcuts.push(RegisteredPointerShortcut { id, chord });
        id
    }
}

#[derive(Resource, Default)]
pub struct PublishedPointerTarget(pub Option<Entity>);

pub fn register_pointer_shortcuts(app: &mut App) {
    app.init_resource::<PointerShortcutRegistry>()
        .init_resource::<PublishedPointerTarget>();
    if !app
        .world()
        .contains_resource::<Messages<PointerShortcutPressed>>()
    {
        app.add_message::<PointerShortcutPressed>();
    }
}

pub fn filter_pointer_shortcut_event(world: &mut World, event: &RawSeatEvent) -> bool {
    match event.event {
        RawSeatEventKind::Keyboard { keycode, state, .. } => {
            let Some(state) = state.transition() else {
                return false;
            };
            if let Some(mut registry) = world.get_resource_mut::<PointerShortcutRegistry>() {
                match state {
                    ButtonState::Pressed => {
                        registry.pressed_keys.insert(keycode);
                    }
                    ButtonState::Released => {
                        registry.pressed_keys.remove(&keycode);
                    }
                }
            }
            false
        }
        RawSeatEventKind::PointerButton {
            position,
            button,
            state,
        } => filter_pointer_button(world, position, button, state, event.modifiers),
        RawSeatEventKind::HostFocusLost => {
            if let Some(mut registry) = world.get_resource_mut::<PointerShortcutRegistry>() {
                registry.pressed_keys.clear();
                registry.captured_buttons.clear();
            }
            false
        }
        RawSeatEventKind::PointerMotion { .. } => world
            .get_resource::<PointerShortcutRegistry>()
            .is_some_and(|registry| !registry.captured_buttons.is_empty()),
        RawSeatEventKind::PointerLeft { .. }
        | RawSeatEventKind::PointerAxis { .. }
        | RawSeatEventKind::PointerGesture { .. } => false,
    }
}

fn filter_pointer_button(
    world: &mut World,
    position: Option<InputPosition>,
    button: LinuxButtonCode,
    state: ButtonState,
    modifiers: Option<SeatModifiers>,
) -> bool {
    if state == ButtonState::Released {
        return world
            .get_resource_mut::<PointerShortcutRegistry>()
            .is_some_and(|mut registry| registry.captured_buttons.remove(&button));
    }

    let suppressed = world
        .get_resource::<GlobalShortcutRegistry>()
        .map(GlobalShortcutRegistry::suppressed_modifiers)
        .unwrap_or_default();

    let matches = {
        let Some(registry) = world.get_resource::<PointerShortcutRegistry>() else {
            return false;
        };
        let mut modifiers =
            modifiers.unwrap_or_else(|| SeatModifiers::from_pressed_keys(&registry.pressed_keys));
        modifiers.control &= !suppressed.control;
        modifiers.alt &= !suppressed.alt;
        modifiers.shift &= !suppressed.shift;
        modifiers.super_key &= !suppressed.super_key;
        registry
            .shortcuts
            .iter()
            .filter(|&&shortcut| shortcut_matches(shortcut, button, modifiers))
            .map(|shortcut| shortcut.id)
            .collect::<Vec<_>>()
    };
    if matches.is_empty() {
        return false;
    }

    if let Some(mut registry) = world.get_resource_mut::<PointerShortcutRegistry>() {
        registry.captured_buttons.insert(button);
    }
    let target = world
        .get_resource::<PublishedPointerTarget>()
        .and_then(|target| target.0);
    let position = position.and_then(pointer_position);
    if let Some(mut messages) = world.get_resource_mut::<Messages<PointerShortcutPressed>>() {
        for shortcut in matches {
            messages.write(PointerShortcutPressed {
                shortcut,
                target,
                position,
            });
        }
    }
    true
}

fn pointer_position(position: InputPosition) -> Option<Vec2> {
    let position = Vec2::new(position.x as f32, position.y as f32);
    position.is_finite().then_some(position)
}

fn shortcut_matches(
    shortcut: RegisteredPointerShortcut,
    button: LinuxButtonCode,
    modifiers: SeatModifiers,
) -> bool {
    linux_button(shortcut.chord.button) == Some(button)
        && modifiers_pressed(shortcut.chord.modifiers, modifiers)
}

fn linux_button(button: MouseButton) -> Option<LinuxButtonCode> {
    match button {
        MouseButton::Left => Some(LinuxButtonCode(0x110)),
        MouseButton::Right => Some(LinuxButtonCode(0x111)),
        MouseButton::Middle => Some(LinuxButtonCode(0x112)),
        MouseButton::Back => Some(LinuxButtonCode(0x113)),
        MouseButton::Forward => Some(LinuxButtonCode(0x114)),
        MouseButton::Other(_) => None,
    }
}

fn modifiers_pressed(required: PointerShortcutModifiers, pressed: SeatModifiers) -> bool {
    (!required.control || pressed.control)
        && (!required.alt || pressed.alt)
        && (!required.shift || pressed.shift)
        && (!required.super_key || pressed.super_key)
}
