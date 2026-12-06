//! Publishes the window owner's inventory to native control consumers.

use std::collections::HashMap;

use crate::remote_control::{ControlPolicy, ControlledWindow};
use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use weld_app::inspection::{InspectionPlugin, InspectionSystems};
use weld_control::windows::{Rect, WindowInfo, WindowService};
use weld_window::inspection::WindowInventory;
use weld_window::{ManagedWindow, WindowId};

pub(crate) struct NativeWindowPlugin(pub WindowService);

#[derive(Resource)]
struct Publisher(WindowService);

impl Plugin for NativeWindowPlugin {
    fn build(&self, app: &mut App) {
        if !app.is_plugin_added::<InspectionPlugin>() {
            app.add_plugins(InspectionPlugin);
        }
        app.insert_resource(Publisher(self.0.clone()))
            .add_systems(Last, publish.in_set(InspectionSystems::Publish));
    }
}

#[derive(SystemParam)]
struct WindowMetadataChanges<'w, 's> {
    controlled: Query<'w, 's, (), Changed<ControlledWindow>>,
    policies: Query<'w, 's, (), Changed<ControlPolicy>>,
    launches: Query<'w, 's, (), Changed<super::launch::WindowLaunch>>,
    retired: RemovedComponents<'w, 's, ControlledWindow>,
    removed_policies: RemovedComponents<'w, 's, ControlPolicy>,
    removed_launches: RemovedComponents<'w, 's, super::launch::WindowLaunch>,
}

impl WindowMetadataChanges<'_, '_> {
    fn any_changed(&mut self) -> bool {
        let removed = self.retired.read().count()
            + self.removed_policies.read().count()
            + self.removed_launches.read().count();
        removed != 0
            || !self.controlled.is_empty()
            || !self.policies.is_empty()
            || !self.launches.is_empty()
    }
}

fn publish(
    windows: Res<WindowInventory>,
    publisher: Res<Publisher>,
    controlled: Query<(&ManagedWindow, &ControlledWindow)>,
    policies: Query<(&ManagedWindow, &ControlPolicy)>,
    launches: Query<(&ManagedWindow, &super::launch::WindowLaunch)>,
    mut changes: WindowMetadataChanges,
) {
    let metadata_changed = changes.any_changed();
    if !windows.is_changed() && !publisher.is_added() && !metadata_changed {
        return;
    }
    let controlled_by_id: HashMap<WindowId, &ControlledWindow> = controlled
        .iter()
        .filter(|(_, control)| control.0.active())
        .map(|(window, control)| (window.id, control))
        .collect();
    let policies_by_id: HashMap<WindowId, &ControlPolicy> = policies
        .iter()
        .map(|(window, policy)| (window.id, policy))
        .collect();
    let launches_by_id: HashMap<WindowId, &super::launch::WindowLaunch> = launches
        .iter()
        .map(|(window, launch)| (window.id, launch))
        .collect();
    let snapshot = windows
        .windows()
        .iter()
        .map(|(id, window)| {
            let policy = policies_by_id.get(id).copied();
            let launch = launches_by_id.get(id).copied();
            WindowInfo {
                id: id.raw().to_string(),
                app_id: window.occupant.as_ref().map(|app| app.app_id().to_owned()),
                title: window.occupant.as_ref().map(|app| app.title().to_owned()),
                workspace: window
                    .workspace
                    .map(|workspace| workspace.raw().to_string()),
                output: window.output.map(|output| output.raw().to_string()),
                wayland_process_id: window
                    .occupant
                    .as_ref()
                    .filter(|app| app.x11_class().is_none())
                    .and_then(|app| app.local_process_id()),
                desktop_slot: Rect {
                    x: window.geometry.position.x,
                    y: window.geometry.position.y,
                    width: window.geometry.size.x,
                    height: window.geometry.size.y,
                },
                application_viewport: None,
                occupied: window.occupant.is_some(),
                desktop_focused: windows.focused() == Some(*id),
                remote_keyboard_target: false,
                urgent: window.urgent,
                visible: window.visible,
                floating: window.floating,
                control: controlled_by_id
                    .get(id)
                    .map(|control| control.0.id().to_owned()),
                control_key: policy.map(|policy| policy.key.clone()),
                capabilities: policy.map(|policy| policy.capabilities),
                launch_id: launch.map(|launch| format!("{:08x}", launch.0.id)),
                owner: launch.and_then(|launch| launch.0.options.owner.clone()),
            }
        })
        .collect();
    if let Err(error) = publisher.0.publish(snapshot) {
        tracing::warn!(%error, "could not publish native window inventory");
    }
}
