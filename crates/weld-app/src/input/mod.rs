//! Input sources, Bevy/Leafwing projection, and client-surface routing.
//!
//! Host-specific sources emit owned raw::RawSeatEvent values. The input
//! bridge projects each refresh-paced batch into standard Bevy and Leafwing
//! input in First, then publishes the picked client target in PreUpdate. Core
//! retains that target and forwards unconsumed raw events to Smithay at input
//! pace. Smithay resources never enter the application world.

#[cfg(test)]
use weld_input_config::PointerShortcutModifiers;
mod ingress;
mod projection;
mod routing;
mod shell_commands;
mod state;
mod virtual_terminal;

pub(crate) mod raw {
    pub use weld_core::input::*;
}

use bevy::{
    app::{App, Plugin},
    camera::NormalizedRenderTarget,
    ecs::{schedule::SystemSet, world::World},
};
use weld_core::OutputConfiguration;
use weld_core::runtime::HostCommand;

#[derive(Clone)]
pub(crate) struct InputOutputTarget {
    pub(crate) configuration: OutputConfiguration,
    pub(crate) target: NormalizedRenderTarget,
}

pub(crate) use ingress::ApplicationInputBuffer;
pub use projection::TouchpadGesture;
pub(crate) use projection::enqueue_application_input_batch;
#[cfg(test)]
pub(crate) use projection::enqueue_raw_input;
#[cfg(feature = "test-support")]
pub(crate) use projection::enqueue_raw_input_batch;
pub(crate) use projection::update_output_configurations;
pub use routing::LocalInputBlockedSurfaces;
pub(crate) use routing::take_input_effects;
pub(crate) use routing::take_input_retirements;
pub use shell_commands::{ShellCommand, ShellCommands};
pub(crate) use state::set_input_update_time;
pub use virtual_terminal::VirtualTerminalShortcutPlugin;
pub(crate) use virtual_terminal::{
    filter_virtual_terminal_event, take_virtual_terminal_switch_request,
};
pub use weld_client::{
    InputDelta, PointerGesture, PointerGestureKind, TouchpadHold, TouchpadPinch, TouchpadSwipe,
};
pub(crate) use weld_input::filter_global_shortcut_event;
pub(crate) use weld_input::filter_pointer_shortcut_event;
pub use weld_input::{
    GlobalShortcut, GlobalShortcutAppExt, GlobalShortcutId, GlobalShortcutModifiers,
    GlobalShortcutPlugin, GlobalShortcutPressed, GlobalShortcutRegistry, GlobalShortcutSet,
};
pub use weld_input::{KeyboardRepeatMode, KeyboardSettings, LegacyKeyRepeat};
pub use weld_input::{
    PointerShortcut, PointerShortcutAppExt, PointerShortcutId, PointerShortcutPressed,
};

/// Mapped occupant of the frontmost window projection picked by the local pointer.
#[derive(bevy::prelude::Resource, Default)]
pub struct PickedWindow(pub Option<crate::surface::SurfaceId>);

pub(crate) fn picked_window(
    world: &World,
) -> Option<(weld_client::InputPosition, crate::surface::SurfaceId)> {
    let position = world
        .get_resource::<state::ProjectedPointerState>()?
        .0
        .host_position?;
    Some((position, world.get_resource::<PickedWindow>()?.0?))
}

/// Collect configured shell effects.
pub(crate) fn take_host_commands(world: &mut World) -> Vec<HostCommand> {
    shell_commands::take_commands(world)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, SystemSet)]
pub(crate) enum InputSystems {
    Resolve,
}

pub(crate) struct InputBridgePlugin {
    targets: Vec<InputOutputTarget>,
}

impl InputBridgePlugin {
    /// Build the input bridge for Weld's manual composition target.
    ///
    /// Raw input is buffered until the next refresh-paced application frame.
    /// Client delivery remains independent of that frame through the target
    /// most recently published by picking.
    pub(crate) fn new(targets: Vec<InputOutputTarget>) -> Self {
        Self { targets }
    }
}

impl Plugin for InputBridgePlugin {
    fn build(&self, app: &mut App) {
        state::register(app);
        weld_input::register_keyboard_settings(app);
        app.init_resource::<weld_input_config::PointerDeviceSettings>();
        projection::register(app, self.targets.clone());
        routing::register(app);
    }
}

#[cfg(test)]
mod tests;
