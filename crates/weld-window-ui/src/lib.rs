//! Reusable, unstyled Bevy UI presentation for managed windows.

use std::collections::{HashMap, HashSet};

const PROFILE_TARGET: &str = "weld_profile";

mod client;
mod drag;
mod interaction;
mod mount;
mod popup;

pub use mount::{surface_content, surface_content_with_node};

use bevy::{
    app::{App, Plugin, PreUpdate},
    ecs::{
        change_detection::DetectChangesMut,
        component::Component,
        entity::Entity,
        hierarchy::ChildOf,
        query::{Has, Or, With, Without},
        schedule::IntoScheduleConfigs,
        system::{Commands, Local, Query, Res, SystemParam},
    },
    math::Vec2,
    prelude::{BoxShadow, Display, GlobalZIndex, Node, UiTargetCamera, ZIndex, px},
    scene::CommandsSceneExt,
    window::RequestRedraw,
};
use weld_app::{
    cursor::{CursorRequest, CursorSystems},
    output::{OutputCompositionCamera, OutputPosition, PrimaryOutput, WeldOutput},
    surface::{
        ClientDecorated, ClientPopup, ClientSurface, ClientToplevel, ClientToplevelParent,
        LocalToplevelDrag, MappedSurface, SurfaceAlphaMode, SurfaceView,
    },
};
use weld_window::persistence::PersistentWindow;
use weld_window::{
    ManagedWindow, PresentationInsets, PresentationOffset, PresentsWindow,
    PrimaryWindowPresentation, ServerFrameRequested, WindowClientResolver, WindowGeometry,
    WindowGeometryAnchor, WindowOccupant, WindowOutput, WindowOutputIntersections,
    WindowPresentationOverride, WindowProjection, WindowSystems, WindowVacancy, WindowVisibility,
    WindowZOrder,
    fullscreen::{FullscreenOccluded, FullscreenOutput, WindowFullscreen},
};

/// Attaches a UI root to the client-surface entity it presents.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
#[relationship(relationship_target = PrimarySurfacePresentation)]
pub struct PresentsSurface(pub Entity);

/// The primary UI presentation of a popup or other non-window surface.
#[derive(Component, Debug)]
#[relationship_target(relationship = PresentsSurface, linked_spawn)]
pub struct PrimarySurfacePresentation(Entity);

impl PrimarySurfacePresentation {
    pub fn entity(&self) -> Entity {
        self.0
    }
}

#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
struct PopupProjection {
    source: Entity,
    window: Entity,
    output: Entity,
}

/// Installs baseline CSD, popup, and reusable window-UI behavior.
pub struct WindowUiPlugin;

/// Selects a destination-owned frame when requested or when client alpha was lost.
///
/// Cropping opaque media removes client shadow/resize margins, so the shell
/// supplies resize and close affordances. The client's decoration declaration
/// remains unchanged, and controls inside its window geometry remain visible.
#[derive(SystemParam)]
pub struct WindowFramePolicy<'w, 's> {
    requested: Query<'w, 's, (), FrameRequested>,
}

type FrameRequested = Or<(
    With<ServerFrameRequested>,
    With<weld_window::WindowHeaderRequested>,
    With<weld_window::WindowGroupHeader>,
    With<PersistentWindow>,
)>;

impl WindowFramePolicy<'_, '_> {
    pub fn server_frame_required(
        &self,
        window: Entity,
        server_requested: bool,
        mapped: Option<&MappedSurface>,
    ) -> bool {
        self.requested.contains(window)
            || server_requested
            || mapped.is_some_and(|mapped| mapped.alpha_mode == SurfaceAlphaMode::Discarded)
    }
}

impl Plugin for WindowUiPlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<CursorRequest>()
            .configure_sets(
                PreUpdate,
                WindowSystems::InteractionFinalize.before(CursorSystems::Resolve),
            )
            .add_systems(
                PreUpdate,
                (
                    interaction::attach_resize_cursor_icons,
                    interaction::request_interaction_cursor
                        .after(WindowSystems::InteractionFinalize)
                        .before(CursorSystems::Resolve),
                ),
            )
            .add_systems(
                PreUpdate,
                revoke_client_presentations.in_set(WindowSystems::PresentationRevoke),
            )
            .add_systems(
                PreUpdate,
                present_client_windows.in_set(WindowSystems::PresentationClaim),
            )
            .add_systems(
                PreUpdate,
                (sync_client_presentation_metrics, present_popups)
                    .in_set(WindowSystems::PresentationMetrics),
            )
            .add_systems(
                PreUpdate,
                (
                    drag::sync,
                    reconcile_client_window_projections,
                    sync_window_roots,
                    sync_popup_presentations,
                    reconcile_popup_projections,
                    popup::sync_content,
                )
                    .chain()
                    .in_set(WindowSystems::UiReconcile),
            )
            .add_systems(
                PreUpdate,
                sync_window_roots.in_set(WindowSystems::FinalReconcile),
            );
    }
}

fn revoke_client_presentations(
    frames: WindowFramePolicy,
    mut commands: Commands,
    roots: Query<(Entity, &WindowProjection), With<client::ClientWindowPresentation>>,
    windows: Query<Option<&WindowPresentationOverride>, With<ManagedWindow>>,
    clients: WindowClientResolver,
    occupants: Query<Option<&MappedSurface>, With<ClientDecorated>>,
) {
    for (root, projection) in &roots {
        let still_client_decorated = windows
            .get(projection.window())
            .is_ok_and(|presentation_override| presentation_override.is_none())
            && clients
                .client_entity(projection.window())
                .is_some_and(|client| {
                    occupants.get(client).is_ok_and(|mapped| {
                        !frames.server_frame_required(projection.window(), false, mapped)
                    })
                });
        if !still_client_decorated {
            commands.entity(root).despawn();
        }
    }
}

type ProjectedClientWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static PrimaryWindowPresentation,
        &'static WindowZOrder,
        &'static WindowOutputIntersections,
        Option<&'static WindowPresentationOverride>,
    ),
>;

fn reconcile_client_window_projections(
    frames: WindowFramePolicy,
    mut commands: Commands,
    windows: ProjectedClientWindows,
    clients: WindowClientResolver,
    occupants: Query<(&ClientToplevel, &MappedSurface, Option<&ClientDecorated>)>,
    outputs: Query<&OutputCompositionCamera>,
    roots: Query<(Entity, &WindowProjection), With<client::ClientWindowPresentation>>,
) {
    let mut retained = HashSet::new();
    for (window, primary, _, _, presentation_override) in &windows {
        if presentation_override.is_some() {
            continue;
        }
        if let Ok((_, projection)) = roots.get(primary.entity()) {
            retained.insert((window, projection.output()));
        }
    }

    let mut secondary_roots = roots
        .iter()
        .filter(
            |(root, projection)| match windows.get(projection.window()) {
                Ok((_, primary, _, _, presentation_override)) => {
                    presentation_override.is_some() || *root != primary.entity()
                }
                Err(_) => true,
            },
        )
        .collect::<Vec<_>>();
    secondary_roots.sort_unstable_by_key(|(root, _)| root.to_bits());
    for (root, projection) in secondary_roots {
        let Ok((_, _, _, intersections, presentation_override)) = windows.get(projection.window())
        else {
            commands.entity(root).despawn();
            continue;
        };
        if presentation_override.is_some()
            || !intersections.contains(projection.output())
            || !retained.insert((projection.window(), projection.output()))
        {
            commands.entity(root).despawn();
        }
    }

    for (window, _, z_order, intersections, presentation_override) in &windows {
        if presentation_override.is_some() {
            continue;
        }
        let Some(client) = clients.client_entity(window) else {
            continue;
        };
        let Ok((toplevel, mapped, Some(_))) = occupants.get(client) else {
            continue;
        };
        if frames.server_frame_required(window, false, Some(mapped)) {
            continue;
        }
        for output in intersections.iter() {
            if !retained.insert((window, output)) {
                continue;
            }
            let Ok(camera) = outputs.get(output) else {
                continue;
            };
            let Some(camera) = camera.entity() else {
                continue;
            };
            commands
                .spawn_scene(client::scene(toplevel.surface))
                .insert((
                    WindowProjection::new(window, output),
                    UiTargetCamera(camera),
                    client::ClientWindowPresentation,
                    PresentationOffset(mapped.visual_offset),
                    PresentationInsets::default(),
                    WindowGeometryAnchor(-mapped.visual_offset),
                    GlobalZIndex(z_order.0),
                ));
        }
    }
}

type OutputCameraQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static OutputCompositionCamera>,
        Option<&'static PrimaryOutput>,
    ),
    With<WeldOutput>,
>;

type UnpresentedClientWindows<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static WindowZOrder, Option<&'static WindowOutput>),
    (
        Without<PrimaryWindowPresentation>,
        Without<WindowPresentationOverride>,
    ),
>;

fn present_client_windows(
    frames: WindowFramePolicy,
    mut commands: Commands,
    windows: UnpresentedClientWindows,
    clients: WindowClientResolver,
    occupants: Query<(&ClientToplevel, &MappedSurface, Option<&ClientDecorated>)>,
    outputs: OutputCameraQuery,
) {
    let _presentation_span =
        tracing::trace_span!(target: PROFILE_TARGET, "weld_window_present_client_windows")
            .entered();
    for (window, z_order, output) in &windows {
        let Some(client) = clients.client_entity(window) else {
            continue;
        };
        let Ok((toplevel, mapped, Some(_))) = occupants.get(client) else {
            continue;
        };
        if frames.server_frame_required(window, false, Some(mapped)) {
            continue;
        }
        let output = output.map(|output| output.0).or_else(|| {
            outputs
                .iter()
                .find_map(|(output, _, primary)| primary.is_some().then_some(output))
        });
        let Some(output) = output else {
            continue;
        };
        let camera = outputs
            .get(output)
            .ok()
            .and_then(|(_, camera, _)| camera)
            .and_then(OutputCompositionCamera::entity);
        let root = commands
            .spawn_scene(client::scene(toplevel.surface))
            .insert((
                PresentsWindow(window),
                WindowProjection::new(window, output),
                client::ClientWindowPresentation,
                PresentationOffset(mapped.visual_offset),
                PresentationInsets::default(),
                WindowGeometryAnchor(-mapped.visual_offset),
                GlobalZIndex(z_order.0),
            ))
            .id();
        if let Some(camera) = camera {
            commands.entity(root).insert(UiTargetCamera(camera));
        }
    }
}

type ClientMetricRoots<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static PresentsWindow,
        &'static mut PresentationOffset,
        &'static mut WindowGeometryAnchor,
        Option<&'static BoxShadow>,
    ),
    With<client::ClientWindowPresentation>,
>;

fn sync_client_presentation_metrics(
    mut commands: Commands,
    clients: WindowClientResolver,
    mut roots: ClientMetricRoots,
    fullscreen: Query<(), With<WindowFullscreen>>,
) {
    for (root, presentation, mut offset, mut anchor, shadow) in &mut roots {
        let Some(mapped) = clients
            .mapped_client(presentation.0)
            .map(|client| client.mapped())
        else {
            continue;
        };
        if offset.0 != mapped.visual_offset {
            offset.0 = mapped.visual_offset;
        }
        let expected_anchor = -mapped.visual_offset;
        if anchor.0 != expected_anchor {
            anchor.0 = expected_anchor;
        }
        match (
            mapped.has_visual_overflow() || fullscreen.contains(presentation.0),
            shadow.is_some(),
        ) {
            (true, true) => {
                commands.entity(root).remove::<BoxShadow>();
            }
            (false, false) => {
                commands.entity(root).insert(client::fallback_shadow());
            }
            _ => {}
        }
    }
}

type WindowRootStateQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static WindowGeometry,
        &'static WindowOutput,
        &'static WindowVisibility,
        &'static WindowZOrder,
        &'static WindowVacancy,
        Option<&'static WindowOccupant>,
        Has<FullscreenOccluded>,
        Has<PersistentWindow>,
    ),
>;

#[derive(SystemParam)]
struct ProjectionVisibility<'w, 's> {
    fullscreen: Query<'w, 's, &'static FullscreenOutput>,
    parents: Query<'w, 's, &'static ClientToplevelParent>,
    clients: WindowClientResolver<'w, 's>,
}

fn sync_window_roots(
    windows: WindowRootStateQuery,
    visibility_policy: ProjectionVisibility,
    occupants: Query<(&ClientToplevel, Option<&MappedSurface>)>,
    drag: Option<Res<LocalToplevelDrag>>,
    mut roots: Query<(
        &WindowProjection,
        Option<&PresentationOffset>,
        &mut GlobalZIndex,
        &mut Node,
    )>,
    output_positions: Query<&OutputPosition>,
    mut redraw: bevy::ecs::message::MessageWriter<RequestRedraw>,
) {
    let mut changed = false;
    for (projection, offset, mut z_index, mut node) in &mut roots {
        let Ok((geometry, home, visibility, window_z, vacancy, occupant, occluded, persistent)) =
            windows.get(projection.window())
        else {
            changed |= node
                .map_unchanged(|node| &mut node.display)
                .set_if_neq(Display::None);
            continue;
        };
        let (Ok(home_position), Ok(target_position)) = (
            output_positions.get(home.0),
            output_positions.get(projection.output()),
        ) else {
            changed |= node
                .map_unchanged(|node| &mut node.display)
                .set_if_neq(Display::None);
            continue;
        };
        let presentable = occupant.map_or(
            *vacancy == WindowVacancy::Retain || persistent,
            |occupant| {
                occupants
                    .get(occupant.entity())
                    .is_ok_and(|(client, mapped)| {
                        mapped.is_some()
                            && !drag
                                .as_ref()
                                .and_then(|drag| drag.0.preview)
                                .is_some_and(|preview| preview.surface == client.surface)
                    })
            },
        );
        let allowed = visibility_policy
            .fullscreen
            .get(projection.output())
            .map_or(true, |claim| {
                claim.allows_window(
                    projection.window(),
                    &visibility_policy.clients,
                    &visibility_policy.parents,
                )
            });
        let visible =
            *visibility == WindowVisibility::Visible && presentable && !occluded && allowed;
        let display = if visible {
            Display::Flex
        } else {
            Display::None
        };
        let position = home_position.0 + geometry.position - target_position.0
            + offset.copied().unwrap_or_default().0;
        let size = geometry.size.max(Vec2::ONE);
        if node.display != display
            || node.left != px(position.x)
            || node.top != px(position.y)
            || node.width != px(size.x)
            || node.height != px(size.y)
        {
            node.display = display;
            node.left = px(position.x);
            node.top = px(position.y);
            node.width = px(size.x);
            node.height = px(size.y);
            changed = true;
        }
        if z_index.0 != window_z.0 {
            z_index.0 = window_z.0;
            changed = true;
        }
    }
    if changed {
        redraw.write(RequestRedraw);
    }
}

fn present_popups(
    mut commands: Commands,
    popups: Query<
        (Entity, &ClientSurface, &ClientPopup, &MappedSurface),
        Without<PrimarySurfacePresentation>,
    >,
    clients: WindowClientResolver,
    windows: Query<
        (
            &PrimaryWindowPresentation,
            &WindowVisibility,
            Option<&WindowPresentationOverride>,
        ),
        Without<FullscreenOccluded>,
    >,
    anchors: Query<&WindowGeometryAnchor>,
    window_projections: Query<&WindowProjection>,
) {
    for (source, client_surface, popup, mapped) in &popups {
        let Some(window) = clients.window_for_surface(popup.owner) else {
            continue;
        };
        let Ok((presentation, WindowVisibility::Visible, None)) = windows.get(window) else {
            continue;
        };
        let Ok(anchor) = anchors.get(presentation.entity()) else {
            continue;
        };
        let Ok(window_projection) = window_projections.get(presentation.entity()) else {
            continue;
        };
        let position = popup_position(*popup, *mapped, *anchor);
        commands
            .spawn_scene(popup::scene(
                client_surface.surface,
                popup::content_view(*mapped),
            ))
            .insert((
                PresentsSurface(source),
                PopupProjection {
                    source,
                    window,
                    output: window_projection.output(),
                },
                popup::PopupPresentation,
                ChildOf(presentation.entity()),
                ZIndex(popup.stack_index),
                popup_node(position, true),
            ));
    }
}

type PopupRoots<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static PresentsSurface,
        &'static mut Node,
        &'static mut ZIndex,
        Option<&'static ChildOf>,
    ),
    With<popup::PopupPresentation>,
>;

fn sync_popup_presentations(
    mut commands: Commands,
    popups: Query<(
        &ClientPopup,
        Option<&MappedSurface>,
        &PrimarySurfacePresentation,
    )>,
    clients: WindowClientResolver,
    windows: Query<
        (
            &PrimaryWindowPresentation,
            &WindowVisibility,
            Option<&WindowPresentationOverride>,
        ),
        Without<FullscreenOccluded>,
    >,
    anchors: Query<&WindowGeometryAnchor>,
    mut roots: PopupRoots,
) {
    for (root, claim, mut node, mut z_index, parent) in &mut roots {
        let Ok((popup, Some(mapped), primary)) = popups.get(claim.0) else {
            if node.display != Display::None {
                node.display = Display::None;
            }
            continue;
        };
        if primary.entity() != root {
            continue;
        }
        let Some(window) = clients.window_for_surface(popup.owner) else {
            if node.display != Display::None {
                node.display = Display::None;
            }
            continue;
        };
        let Ok((presentation, WindowVisibility::Visible, None)) = windows.get(window) else {
            if node.display != Display::None {
                node.display = Display::None;
            }
            continue;
        };
        let Ok(anchor) = anchors.get(presentation.entity()) else {
            if node.display != Display::None {
                node.display = Display::None;
            }
            continue;
        };
        if parent.is_none_or(|parent| parent.parent() != presentation.entity()) {
            commands
                .entity(root)
                .try_insert(ChildOf(presentation.entity()));
        }
        let expected = popup_node(popup_position(*popup, *mapped, *anchor), true);
        if *node != expected {
            *node = expected;
        }
        if z_index.0 != popup.stack_index {
            z_index.0 = popup.stack_index;
        }
    }
}

type PopupProjectionRoots<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static PopupProjection,
        &'static mut Node,
        &'static mut ZIndex,
        Option<&'static ChildOf>,
    ),
    With<popup::PopupPresentation>,
>;

#[derive(Default)]
struct PopupProjectionScratch {
    window_roots_by_key: HashMap<(Entity, Entity), (Entity, WindowGeometryAnchor)>,
    window_roots_by_window: HashMap<Entity, Vec<(Entity, Entity, WindowGeometryAnchor)>>,
    existing_roots: HashSet<(Entity, Entity)>,
}

fn reconcile_popup_projections(
    mut commands: Commands,
    popups: Query<(Entity, &ClientSurface, &ClientPopup, Option<&MappedSurface>)>,
    clients: WindowClientResolver,
    windows: Query<
        (&WindowVisibility, Option<&WindowPresentationOverride>),
        Without<FullscreenOccluded>,
    >,
    window_roots: Query<(Entity, &WindowProjection, &WindowGeometryAnchor)>,
    mut roots: PopupProjectionRoots,
    mut scratch: Local<PopupProjectionScratch>,
) {
    if popups.is_empty() && roots.is_empty() {
        return;
    }
    let PopupProjectionScratch {
        window_roots_by_key,
        window_roots_by_window,
        existing_roots,
    } = &mut *scratch;
    window_roots_by_key.clear();
    for entries in window_roots_by_window.values_mut() {
        entries.clear();
    }
    for (window_root, projection, anchor) in &window_roots {
        window_roots_by_key.insert(
            (projection.window(), projection.output()),
            (window_root, *anchor),
        );
        window_roots_by_window
            .entry(projection.window())
            .or_default()
            .push((window_root, projection.output(), *anchor));
    }
    existing_roots.clear();

    for (root, projection, mut node, mut z_index, parent) in &mut roots {
        let Ok((_, _, popup, Some(mapped))) = popups.get(projection.source) else {
            commands.entity(root).despawn();
            continue;
        };
        let Some(&(window_root, anchor)) =
            window_roots_by_key.get(&(projection.window, projection.output))
        else {
            commands.entity(root).despawn();
            continue;
        };
        let window_state = windows.get(projection.window).ok();
        if window_state.is_some_and(|(_, presentation_override)| presentation_override.is_some()) {
            commands.entity(root).despawn();
            continue;
        }
        let visible = window_state.is_some_and(|(visibility, presentation_override)| {
            *visibility == WindowVisibility::Visible
                && clients.mapped_client(projection.window).is_some()
                && presentation_override.is_none()
        });
        existing_roots.insert((projection.source, projection.output));
        if parent.is_none_or(|parent| parent.parent() != window_root) {
            commands.entity(root).try_insert(ChildOf(window_root));
        }
        let expected = popup_node(popup_position(*popup, *mapped, anchor), visible);
        if *node != expected {
            *node = expected;
        }
        if z_index.0 != popup.stack_index {
            z_index.0 = popup.stack_index;
        }
    }

    for (source, client_surface, popup, mapped) in &popups {
        let Some(mapped) = mapped else {
            continue;
        };
        let Some(window) = clients.window_for_surface(popup.owner) else {
            continue;
        };
        if windows
            .get(window)
            .ok()
            .is_some_and(|(_, presentation_override)| presentation_override.is_some())
        {
            continue;
        }
        let Some(target_roots) = window_roots_by_window.get(&window) else {
            continue;
        };
        for &(window_root, output, anchor) in target_roots {
            if !existing_roots.insert((source, output)) {
                continue;
            }
            commands
                .spawn_scene(popup::scene(
                    client_surface.surface,
                    popup::content_view(*mapped),
                ))
                .insert((
                    PopupProjection {
                        source,
                        window,
                        output,
                    },
                    popup::PopupPresentation,
                    ChildOf(window_root),
                    ZIndex(popup.stack_index),
                    popup_node(popup_position(*popup, *mapped, anchor), true),
                ));
        }
    }
}

fn popup_position(popup: ClientPopup, mapped: MappedSurface, anchor: WindowGeometryAnchor) -> Vec2 {
    let offset = match popup::content_view(mapped) {
        SurfaceView::FullSurface => mapped.visual_offset,
        SurfaceView::WindowGeometry => Vec2::ZERO,
    };
    anchor.0 + popup.position + offset
}

fn popup_node(position: Vec2, visible: bool) -> Node {
    Node {
        position_type: bevy::ui::PositionType::Absolute,
        left: px(position.x),
        top: px(position.y),
        display: if visible {
            Display::Flex
        } else {
            Display::None
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::{
        change_detection::{DetectChanges, Ref},
        schedule::Schedule,
        world::World,
    };
    use weld_app::surface::{
        ClientId, ClientProvenance, ClientSource, ClientSourceId, ClientSurface, SurfaceAlphaMode,
        SurfaceId,
    };
    use weld_window::{OccupiesWindow, WindowId};

    #[test]
    fn unchanged_csd_metrics_do_not_mark_presentation_dirty() {
        let mut world = World::new();
        let source_id = ClientSourceId::new(1);
        let surface = SurfaceId::new(ClientId::new(source_id, 1), 1);
        let mapped = MappedSurface {
            logical_size: Vec2::new(400.0, 300.0),
            visual_offset: Vec2::new(-8.0, -6.0),
            visual_size: Vec2::new(416.0, 312.0),
            alpha_mode: SurfaceAlphaMode::Preserved,
            opaque: false,
        };
        let window = world
            .spawn(ManagedWindow {
                id: WindowId::new(1),
            })
            .id();
        world.spawn((
            ClientSource {
                id: source_id,
                provenance: ClientProvenance::Local,
            },
            ClientSurface { surface },
            ClientToplevel { surface },
            ClientDecorated,
            OccupiesWindow(window),
            mapped,
        ));
        let root = world
            .spawn((
                PresentsWindow(window),
                client::ClientWindowPresentation,
                PresentationOffset(mapped.visual_offset),
                WindowGeometryAnchor(-mapped.visual_offset),
            ))
            .id();

        let mut schedule = Schedule::default();
        schedule.add_systems(sync_client_presentation_metrics);
        schedule.run(&mut world);
        world.clear_trackers();

        schedule.run(&mut world);
        assert!(
            !world
                .query::<Ref<PresentationOffset>>()
                .get(&world, root)
                .expect("offset")
                .is_changed(),
            "unchanged visual_offset must not bump PresentationOffset change tick"
        );
        assert!(
            !world
                .query::<Ref<WindowGeometryAnchor>>()
                .get(&world, root)
                .expect("anchor")
                .is_changed(),
            "unchanged visual_offset must not bump WindowGeometryAnchor change tick"
        );
    }

    #[test]
    fn hidden_popup_does_not_mark_node_dirty() {
        let mut world = World::new();
        let missing_popup = world.spawn_empty().id();
        let root = world
            .spawn((
                PresentsSurface(missing_popup),
                popup::PopupPresentation,
                Node {
                    display: Display::None,
                    ..Default::default()
                },
                ZIndex(0),
            ))
            .id();

        let mut schedule = Schedule::default();
        schedule.add_systems(sync_popup_presentations);
        schedule.run(&mut world);
        world.clear_trackers();

        schedule.run(&mut world);
        assert!(
            !world
                .query::<Ref<Node>>()
                .get(&world, root)
                .expect("node")
                .is_changed(),
            "already-hidden popup must not bump Node change tick"
        );
    }
}
