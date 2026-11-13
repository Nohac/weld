//! Desktop switchers use the same workspace and window intents as local controls.

use crate::{
    FocusedWindow, ManagedWindow, WindowIntent, WindowIntentKind, WindowManagementHold,
    WindowOccupant, WindowOutputIntersections, WindowSystems, WindowVisibility,
    fullscreen::{FullscreenOccluded, FullscreenRequest, WindowFullscreen},
    workspace::WorkspaceMember,
    workspace_protocol::ActivateWorkspace,
};
use bevy::{
    app::{App, Plugin, PostUpdate, PreUpdate},
    ecs::{
        change_detection::{DetectChanges, Ref},
        entity::Entity,
        lifecycle::RemovedComponents,
        message::MessageReader,
        query::{Changed, Or, QueryData, With, Without},
        schedule::IntoScheduleConfigs,
        system::{Commands, Query, Res, ResMut, SystemParam},
    },
};
use weld_app::{
    desktop_window::{DesktopWindow, DesktopWindowAction, DesktopWindowRequests, DesktopWindows},
    output::WeldOutput,
    surface::{ClientToplevel, ClientWindowMetadata, MappedSurface},
};
use weld_window_config::{FullscreenAction, FullscreenMode};

/// Enables window-switcher discovery and requests for a desktop window manager.
pub struct DesktopWindowProtocolPlugin;

impl Plugin for DesktopWindowProtocolPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<DesktopWindows>()
            .add_message::<DesktopWindowRequests>()
            .add_systems(
                PreUpdate,
                (reveal, act).chain().before(WindowSystems::Management),
            )
            .add_systems(PostUpdate, publish);
    }
}

type AdmittedWindow = (With<ManagedWindow>, Without<WindowManagementHold>);

fn reveal(
    mut requests: MessageReader<DesktopWindowRequests>,
    windows: Query<(&WindowOccupant, &WorkspaceMember), AdmittedWindow>,
    clients: Query<&ClientToplevel, With<MappedSurface>>,
    mut commands: Commands,
) {
    for batch in requests.read() {
        for request in &batch.0 {
            if request.action != DesktopWindowAction::Activate {
                continue;
            }
            if let Some((_, member)) = windows.iter().find(|(occupant, _)| {
                clients
                    .get(occupant.entity())
                    .is_ok_and(|client| client.surface == request.surface)
            }) {
                commands.trigger(ActivateWorkspace(member.0));
            }
        }
    }
}

fn act(
    mut requests: MessageReader<DesktopWindowRequests>,
    windows: Query<(Entity, &WindowOccupant), AdmittedWindow>,
    clients: Query<&ClientToplevel, With<MappedSurface>>,
    mut commands: Commands,
) {
    for batch in requests.read() {
        for request in &batch.0 {
            let Some((window, _)) = windows.iter().find(|(_, occupant)| {
                clients
                    .get(occupant.entity())
                    .is_ok_and(|client| client.surface == request.surface)
            }) else {
                continue;
            };
            match request.action {
                DesktopWindowAction::Activate => commands.trigger(WindowIntent {
                    window,
                    kind: WindowIntentKind::Activate,
                }),
                DesktopWindowAction::Close => commands.trigger(WindowIntent {
                    window,
                    kind: WindowIntentKind::CloseRequested,
                }),
                DesktopWindowAction::Fullscreen(enabled) => commands.trigger(FullscreenRequest {
                    window: Some(window),
                    action: if enabled {
                        FullscreenAction::Enable(FullscreenMode::Normal)
                    } else {
                        FullscreenAction::Disable
                    },
                }),
            }
        }
    }
}

#[derive(QueryData)]
struct SwitcherWindow {
    entity: Entity,
    occupant: Ref<'static, WindowOccupant>,
    visibility: Ref<'static, WindowVisibility>,
    outputs: Ref<'static, WindowOutputIntersections>,
    fullscreen: Option<Ref<'static, WindowFullscreen>>,
    occluded: Option<Ref<'static, FullscreenOccluded>>,
}

type ClientChanged = Or<(
    Changed<ClientToplevel>,
    Changed<ClientWindowMetadata>,
    Changed<MappedSurface>,
)>;

type AdmissionChanged = Or<(Changed<WindowManagementHold>, Changed<ManagedWindow>)>;

#[derive(SystemParam)]
struct InventoryChanges<'w, 's> {
    clients: Query<'w, 's, (), ClientChanged>,
    outputs: Query<'w, 's, (), Changed<WeldOutput>>,
    admission: Query<'w, 's, (), AdmissionChanged>,
    occupants_removed: RemovedComponents<'w, 's, WindowOccupant>,
    holds_removed: RemovedComponents<'w, 's, WindowManagementHold>,
    mappings_removed: RemovedComponents<'w, 's, MappedSurface>,
    fullscreen_removed: RemovedComponents<'w, 's, WindowFullscreen>,
    occlusion_removed: RemovedComponents<'w, 's, FullscreenOccluded>,
    metadata_removed: RemovedComponents<'w, 's, ClientWindowMetadata>,
    windows_removed: RemovedComponents<'w, 's, ManagedWindow>,
    outputs_removed: RemovedComponents<'w, 's, WeldOutput>,
    clients_removed: RemovedComponents<'w, 's, ClientToplevel>,
}

impl InventoryChanges<'_, '_> {
    fn changed(&mut self) -> bool {
        let removed = self.occupants_removed.read().count()
            + self.holds_removed.read().count()
            + self.mappings_removed.read().count()
            + self.fullscreen_removed.read().count()
            + self.occlusion_removed.read().count()
            + self.metadata_removed.read().count()
            + self.windows_removed.read().count()
            + self.outputs_removed.read().count()
            + self.clients_removed.read().count();
        removed != 0
            || !self.clients.is_empty()
            || !self.outputs.is_empty()
            || !self.admission.is_empty()
    }
}

fn publish(
    windows: Query<SwitcherWindow, AdmittedWindow>,
    clients: Query<(&ClientToplevel, Option<&ClientWindowMetadata>), With<MappedSurface>>,
    outputs: Query<&WeldOutput>,
    focus: Res<FocusedWindow>,
    mut changes: InventoryChanges,
    mut published: ResMut<DesktopWindows>,
) {
    let changed = changes.changed();
    if !published.is_added()
        && !focus.is_changed()
        && !changed
        && !windows.iter().any(|w| {
            w.occupant.is_changed()
                || w.visibility.is_changed()
                || w.outputs.is_changed()
                || w.fullscreen.is_some_and(|v| v.is_changed())
                || w.occluded.is_some_and(|v| v.is_changed())
        })
    {
        return;
    }
    published.publish(
        windows
            .iter()
            .filter_map(|window| {
                let (client, metadata) = clients.get(window.occupant.entity()).ok()?;
                let visible =
                    *window.visibility == WindowVisibility::Visible && window.occluded.is_none();
                Some(DesktopWindow {
                    surface: client.surface,
                    title: metadata.map(|m| m.0.title()).unwrap_or_default().to_owned(),
                    app_id: metadata
                        .map(|m| m.0.app_id())
                        .unwrap_or_default()
                        .to_owned(),
                    outputs: window
                        .outputs
                        .iter()
                        .filter(|_| visible)
                        .filter_map(|entity| outputs.get(entity).ok().map(|o| o.id))
                        .collect(),
                    activated: focus.entity() == Some(window.entity),
                    fullscreen: window.fullscreen.is_some(),
                })
            })
            .collect(),
    );
}
