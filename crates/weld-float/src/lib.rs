//! Conventional floating window-management policy for Weld.

use std::{collections::hash_map::RandomState, hash::BuildHasher};

use bevy::{
    app::{App, Plugin, PreUpdate},
    ecs::{
        component::Component,
        entity::Entity,
        lifecycle::{Add, Remove},
        observer::On,
        query::{Added, Changed, Or, With, Without},
        resource::Resource,
        schedule::{IntoScheduleConfigs, SystemSet},
        system::{Commands, Local, Query, Res, ResMut, SystemParam},
    },
    math::{Rect, Vec2},
};
use weld_app::{
    layer::{WINDOW_Z_INDEX_MAX, WINDOW_Z_INDEX_MIN},
    output::{OutputGeometry, OutputPosition, PrimaryOutput, WeldOutput},
    surface::{SurfaceCommitRevisions, ToplevelResizeEdge},
};
use weld_window::{
    ClientResizeState, FloatingWindow, FocusedWindow, ManagedBy, ManagedWindow, PresentationInsets,
    PrimaryWindowPresentation, WindowClientResolver, WindowCommand, WindowCommandKind,
    WindowGeometry, WindowIntent, WindowIntentKind, WindowInteractionKind,
    WindowInteractionSession, WindowOccupant, WindowOutput, WindowSystems, WindowVacancy,
    WindowVisibility, WindowZOrder,
    fullscreen::WindowFullscreen,
    pointer::{
        PointerInteractionControl, PointerInteractionRequest, WindowPointerPlugin,
        WindowPointerSystems,
    },
    rounded_client_size,
};

const FLOAT_Z_INDEX_MIN: i32 = WINDOW_Z_INDEX_MIN + 1;

/// The default freeform window manager.
pub struct FloatPlugin;

impl Plugin for FloatPlugin {
    fn build(&self, app: &mut App) {
        let manager = app.world_mut().spawn(FloatManager).id();
        app.insert_resource(DefaultFloatManager(manager))
            .init_resource::<PlacementRandom>()
            .add_plugins(FloatBehaviorPlugin)
            .add_systems(
                PreUpdate,
                classify_windows
                    .after(WindowSystems::Admission)
                    .before(WindowSystems::PresentationRevoke),
            )
            .add_systems(
                PreUpdate,
                (initialize_windows, adopt_orphaned_windows)
                    .chain()
                    .before(WindowPointerSystems::Start)
                    .before(FloatManagement)
                    .in_set(WindowSystems::Management),
            )
            .add_systems(
                PreUpdate,
                reconcile_focus
                    .after(reconcile_anchored_resize)
                    .in_set(WindowSystems::Management),
            )
            .add_systems(
                PreUpdate,
                rehome_windows_by_center
                    .after(reconcile_anchored_resize)
                    .in_set(WindowSystems::Management),
            );
    }
}

/// Move, resize and raise behavior shared by floating-first and tiled shells.
pub struct FloatBehaviorPlugin;

/// Freeform geometry reconciliation, ordered after the shell's admission.
#[derive(SystemSet, Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct FloatManagement;

impl Plugin for FloatBehaviorPlugin {
    fn build(&self, app: &mut App) {
        if !app.is_plugin_added::<WindowPointerPlugin>() {
            app.add_plugins(WindowPointerPlugin);
        }
        app.configure_sets(
            PreUpdate,
            FloatManagement
                .in_set(WindowSystems::Management)
                .after(WindowPointerSystems::Start),
        )
        .init_resource::<WindowStack>()
        .add_observer(handle_window_intent)
        .add_observer(resize_by_command)
        .add_observer(accept_pointer_interaction)
        .add_observer(remove_floating)
        .add_observer(clear_fullscreen_anchor)
        .add_systems(PreUpdate, initialize_stacking.in_set(FloatManagement))
        .add_systems(PreUpdate, reconcile_anchored_resize.in_set(FloatManagement))
        .add_systems(
            PreUpdate,
            initialize_resize_anchors
                .before(reconcile_anchored_resize)
                .in_set(FloatManagement),
        );
    }
}

/// Center-preserving logical resize, constrained by the client's size hints.
#[derive(bevy::ecs::event::Event, Clone, Copy, Debug)]
pub struct FloatingResizeRequest {
    pub window: Entity,
    pub delta: Vec2,
}

fn resize_by_command(event: On<FloatingResizeRequest>, mut params: HandleWindowIntentParams) {
    if !event.delta.is_finite() || params.fullscreen.contains(event.window) {
        return;
    }
    let Ok((mut geometry, _, _, interaction)) = params.windows.get_mut(event.window) else {
        return;
    };
    if interaction.is_some() {
        return;
    }
    let insets = params
        .presentations
        .get(event.window)
        .ok()
        .and_then(|presentation| params.insets.get(presentation.entity()).ok())
        .copied()
        .unwrap_or_default()
        .extent();
    let desired = (geometry.size + event.delta).max(insets + Vec2::ONE);
    let size = params
        .clients
        .mapped_client(event.window)
        .map_or(desired, |client| {
            client.constrain_content_size(desired - insets) + insets
        });
    let change = size - geometry.size;
    geometry.size = size;
    geometry.position -= change / 2.0;
}

fn accept_pointer_interaction(
    event: On<PointerInteractionRequest>,
    windows: Query<Option<&WindowInteractionSession>, InteractiveFloating>,
    mut commands: Commands,
) {
    if windows
        .get(event.window)
        .is_ok_and(|session| session.is_none())
    {
        (*event.event()).accept(&mut commands, ());
    }
}

#[derive(Component)]
struct FloatManager;

type UnclassifiedWindows = (
    With<ManagedWindow>,
    Without<ManagedBy>,
    Without<FloatingWindow>,
    Without<weld_window::WindowManagementHold>,
);

fn classify_windows(mut commands: Commands, windows: Query<Entity, UnclassifiedWindows>) {
    for window in &windows {
        commands.entity(window).insert(FloatingWindow);
    }
}

#[derive(Resource)]
struct DefaultFloatManager(Entity);

fn remove_floating(event: On<Remove<FloatingWindow>>, mut commands: Commands) {
    commands
        .entity(event.entity)
        .try_remove::<(PointerInteractionControl, ResizeAnchor)>();
    commands.trigger(WindowCommand {
        window: event.entity,
        kind: WindowCommandKind::EndInteraction,
    });
}

fn clear_fullscreen_anchor(event: On<Add<WindowFullscreen>>, mut commands: Commands) {
    commands.entity(event.entity).try_remove::<ResizeAnchor>();
}

#[derive(Resource)]
struct PlacementRandom(RandomState);

impl Default for PlacementRandom {
    fn default() -> Self {
        Self(RandomState::new())
    }
}

impl PlacementRandom {
    fn samples(&self, key: u64) -> Vec2 {
        Vec2::new(
            hash_unit(self.0.hash_one((key, 0_u8))),
            hash_unit(self.0.hash_one((key, 1_u8))),
        )
    }
}

#[derive(Resource)]
struct WindowStack {
    next: Option<i32>,
}

impl Default for WindowStack {
    fn default() -> Self {
        Self {
            next: Some(FLOAT_Z_INDEX_MIN),
        }
    }
}

impl WindowStack {
    fn allocate(&mut self) -> Option<i32> {
        let current = self.next?;
        self.next = current
            .checked_add(1)
            .filter(|next| *next <= WINDOW_Z_INDEX_MAX);
        Some(current)
    }
}

#[derive(Component, Clone, Copy)]
struct ResizeAnchor {
    fixed: Vec2,
    edges: ToplevelResizeEdge,
    end_after_revision: Option<u64>,
}

fn rehome_windows_by_center(
    mut commands: Commands,
    manager: Res<DefaultFloatManager>,
    outputs: Query<(Entity, &OutputGeometry, &OutputPosition), With<WeldOutput>>,
    mut windows: Query<(Entity, &ManagedBy, &WindowOutput, &mut WindowGeometry)>,
) {
    for (window, managed_by, home, mut geometry) in &mut windows {
        if managed_by.0 != manager.0 {
            continue;
        }
        let Ok((_, _, home_position)) = outputs.get(home.0) else {
            continue;
        };
        let global_position = home_position.0 + geometry.position;
        let center = global_position + geometry.size * 0.5;
        let Some((next_output, _, next_position)) = outputs.iter().find(|(_, output, position)| {
            Rect::from_corners(position.0, position.0 + output.logical_size()).contains(center)
        }) else {
            continue;
        };
        if next_output == home.0 {
            continue;
        }
        geometry.position = global_position - next_position.0;
        commands.entity(window).insert(WindowOutput(next_output));
    }
}

type UnmanagedWindowQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static ManagedWindow,
        Option<&'static WindowOccupant>,
        Option<&'static WindowOutput>,
        &'static mut WindowGeometry,
    ),
    (
        Without<ManagedBy>,
        Without<weld_window::WindowManagementHold>,
    ),
>;

type OutputQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static OutputGeometry>,
        Option<&'static PrimaryOutput>,
    ),
    With<WeldOutput>,
>;

fn initialize_windows(
    mut commands: Commands,
    manager: Res<DefaultFloatManager>,
    random: Res<PlacementRandom>,
    mut windows: UnmanagedWindowQuery,
    occupants: Query<&weld_app::surface::ClientToplevel>,
    outputs: OutputQuery,
) {
    let mut primary_outputs = outputs.iter().filter(|(_, _, primary)| primary.is_some());
    let Some((primary_output, primary_geometry, _)) = primary_outputs.next() else {
        return;
    };
    if primary_outputs.next().is_some() {
        // Reporting this requires a latched diagnostic so a broken runtime
        // configuration cannot emit one warning on every application frame.
        return;
    }
    let Some(primary_geometry) = primary_geometry else {
        return;
    };

    let mut unmanaged = windows.iter_mut().collect::<Vec<_>>();
    unmanaged.sort_unstable_by_key(|(_, window, _, _, _)| window.id);
    for (entity, window, occupant, assigned_output, mut geometry) in unmanaged {
        let output = assigned_output.map_or(primary_output, |output| output.0);
        let output_geometry = if output == primary_output {
            primary_geometry
        } else if let Ok((_, Some(output_geometry), _)) = outputs.get(output) {
            output_geometry
        } else {
            continue;
        };
        let placement_key = occupant
            .and_then(|occupant| occupants.get(occupant.entity()).ok())
            .map_or(window.id.raw(), |toplevel| toplevel.surface.local());
        let position = random_placement(
            output_geometry.logical_size(),
            geometry.size,
            random.samples(placement_key),
        );
        geometry.position = position;
        let mut entity_commands = commands.entity(entity);
        entity_commands.insert((ManagedBy(manager.0), FloatingWindow));
        if assigned_output.is_none() {
            entity_commands.insert(WindowOutput(output));
        }
        commands.trigger(WindowCommand {
            window: entity,
            kind: WindowCommandKind::Focus,
        });
    }
}

type OrphanedWindowQuery<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static ManagedBy, &'static WindowGeometry),
    (With<ManagedWindow>, Without<WindowOutput>),
>;

fn adopt_orphaned_windows(
    mut commands: Commands,
    manager: Res<DefaultFloatManager>,
    outputs: OutputQuery,
    windows: OrphanedWindowQuery,
) {
    let mut primary_outputs = outputs.iter().filter(|(_, _, primary)| primary.is_some());
    let Some((primary_output, _, _)) = primary_outputs.next() else {
        return;
    };
    if primary_outputs.next().is_some() {
        return;
    }
    for (window, managed_by, _) in &windows {
        if managed_by.0 != manager.0 {
            continue;
        }
        commands.entity(window).insert(WindowOutput(primary_output));
    }
}

type InteractiveFloating = (With<FloatingWindow>, Without<WindowFullscreen>);

type FloatWindowQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut WindowGeometry,
        &'static mut WindowZOrder,
        &'static ManagedBy,
        Option<&'static WindowInteractionSession>,
    ),
    With<FloatingWindow>,
>;

#[derive(SystemParam)]
struct HandleWindowIntentParams<'w, 's> {
    commands: Commands<'w, 's>,
    stack: ResMut<'w, WindowStack>,
    windows: FloatWindowQuery<'w, 's>,
    fullscreen: Query<'w, 's, (), With<WindowFullscreen>>,
    insets: Query<'w, 's, &'static PresentationInsets>,
    presentations: Query<'w, 's, &'static PrimaryWindowPresentation>,
    clients: WindowClientResolver<'w, 's>,
    resize_states: Query<'w, 's, &'static ClientResizeState>,
    anchors: Query<'w, 's, &'static mut ResizeAnchor>,
    revisions: Res<'w, SurfaceCommitRevisions>,
}

fn handle_window_intent(intent: On<WindowIntent>, params: HandleWindowIntentParams) {
    let HandleWindowIntentParams {
        mut commands,
        mut stack,
        mut windows,
        fullscreen,
        insets,
        presentations,
        clients,
        resize_states,
        mut anchors,
        revisions,
    } = params;
    let window = intent.window;
    if fullscreen.contains(window)
        && matches!(
            intent.kind,
            WindowIntentKind::MoveBy(_)
                | WindowIntentKind::ResizeBy(_)
                | WindowIntentKind::InteractionEnded(_)
        )
    {
        return;
    }
    if intent.kind == WindowIntentKind::Activate {
        let Ok((_, _, owner, _)) = windows.get(window) else {
            return;
        };
        let manager = owner.0;
        let current = windows.get(window).ok().map(|(_, z, _, _)| z.0);
        let top = top_window_z(manager, &mut windows);
        if current != top && !fullscreen.contains(window) {
            let z_index = next_window_z(&mut stack, manager, &mut windows);
            if let Ok((_, mut z_order, _, _)) = windows.get_mut(window) {
                z_order.0 = z_index;
            }
        }
        commands.trigger(WindowCommand {
            window,
            kind: WindowCommandKind::Focus,
        });
        return;
    }
    let Ok((mut geometry, _, _, interaction)) = windows.get_mut(window) else {
        return;
    };
    match intent.kind {
        WindowIntentKind::Activate => {}
        WindowIntentKind::CloseRequested => {
            commands.trigger(WindowCommand {
                window,
                kind: WindowCommandKind::Close,
            });
        }
        WindowIntentKind::MoveBy(delta) => {
            geometry.position += delta;
        }
        WindowIntentKind::ResizeBy(delta) => {
            let Some(WindowInteractionSession {
                kind: WindowInteractionKind::Resize(edges),
            }) = interaction
            else {
                return;
            };
            let presentation_insets = presentations
                .get(window)
                .ok()
                .and_then(|presentation| insets.get(presentation.entity()).ok())
                .copied()
                .unwrap_or_default();
            let minimum = presentation_insets.extent() + Vec2::ONE;
            let desired = resized_size(geometry.size, delta, *edges).max(minimum);
            geometry.size = clients.mapped_client(window).map_or(desired, |client| {
                client.constrain_content_size(desired - presentation_insets.extent())
                    + presentation_insets.extent()
            });
        }
        WindowIntentKind::InteractionEnded(kind) => {
            let WindowInteractionKind::Resize(edges) = kind else {
                return;
            };
            if !edges.has_left() && !edges.has_top() {
                return;
            }
            let mapped_client = clients.mapped_client(window);
            let presentation_insets = presentations
                .get(window)
                .ok()
                .and_then(|presentation| insets.get(presentation.entity()).ok())
                .copied()
                .unwrap_or_default();
            let desired_client_size =
                rounded_client_size((geometry.size - presentation_insets.extent()).max(Vec2::ONE));
            let pending_after_revision = mapped_client.and_then(|client| {
                let resize = resize_states.get(window).ok()?;
                if resize.requested_size() != desired_client_size {
                    Some(revisions.revision(client.surface()))
                } else {
                    resize.pending_after_revision(client.surface())
                }
            });
            if let (Some(after_revision), Ok(mut anchor)) =
                (pending_after_revision, anchors.get_mut(window))
            {
                anchor.end_after_revision = Some(after_revision);
            } else {
                commands.entity(window).remove::<ResizeAnchor>();
            }
        }
    }
}

/// Computes the fixed outer edge before picking can mutate desired geometry.
///
/// The component insertion is deferred until the window pipeline flush before
/// picking. This system runs before picking on every main-world advance, so
/// the stored value reflects geometry before that advance's pointer deltas.
fn initialize_resize_anchors(mut commands: Commands, windows: UnanchoredResizeWindows) {
    for (window, _, geometry, interaction) in &windows {
        let WindowInteractionKind::Resize(edges) = interaction.kind else {
            continue;
        };
        if edges.has_left() || edges.has_top() {
            commands.entity(window).insert(ResizeAnchor {
                fixed: geometry.position + geometry.size,
                edges,
                end_after_revision: None,
            });
        }
    }
}

type UnanchoredResizeWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static ManagedBy,
        &'static WindowGeometry,
        &'static WindowInteractionSession,
    ),
    (Without<ResizeAnchor>, With<FloatingWindow>),
>;

type AnchoredResizeQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut WindowGeometry,
        &'static ManagedBy,
        &'static WindowVisibility,
        Option<&'static WindowInteractionSession>,
        &'static ResizeAnchor,
        Option<&'static PrimaryWindowPresentation>,
    ),
    InteractiveFloating,
>;

fn reconcile_anchored_resize(
    mut commands: Commands,
    revisions: Res<SurfaceCommitRevisions>,
    mut windows: AnchoredResizeQuery,
    clients: WindowClientResolver,
    insets: Query<&PresentationInsets>,
) {
    for (window, mut geometry, _, visibility, interaction, anchor, presentation) in &mut windows {
        if *visibility == WindowVisibility::Hidden {
            commands.entity(window).remove::<ResizeAnchor>();
            continue;
        }
        if let Some(interaction) = interaction {
            let interaction_matches_anchor =
                interaction.kind == WindowInteractionKind::Resize(anchor.edges);
            if anchor.end_after_revision.is_some() || !interaction_matches_anchor {
                commands.entity(window).remove::<ResizeAnchor>();
                continue;
            }
        } else if anchor.end_after_revision.is_none() {
            commands.entity(window).remove::<ResizeAnchor>();
            continue;
        }
        let Some(client) = clients.mapped_client(window) else {
            commands.entity(window).remove::<ResizeAnchor>();
            continue;
        };
        let inset_extent = presentation
            .and_then(|presentation| insets.get(presentation.entity()).ok())
            .copied()
            .unwrap_or_default()
            .extent();
        let committed_outer_size = client.mapped().logical_size + inset_extent;
        if anchor.edges.has_left() {
            geometry.position.x = anchor.fixed.x - committed_outer_size.x;
        }
        if anchor.edges.has_top() {
            geometry.position.y = anchor.fixed.y - committed_outer_size.y;
        }
        if let Some(expected) = anchor.end_after_revision {
            let revision = revisions.revision(client.surface());
            if revision > expected {
                commands.entity(window).remove::<ResizeAnchor>();
            }
        }
    }
}

type FocusWindowQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static WindowZOrder,
        &'static ManagedBy,
        &'static WindowVisibility,
        &'static WindowVacancy,
    ),
>;

fn reconcile_focus(
    mut commands: Commands,
    manager: Res<DefaultFloatManager>,
    focus: Res<FocusedWindow>,
    windows: FocusWindowQuery,
    clients: WindowClientResolver,
) {
    let mapped = |window: Entity, visibility: &WindowVisibility| {
        (*visibility == WindowVisibility::Visible && clients.mapped_client(window).is_some())
            .then_some(window)
    };
    if focus.entity().is_some_and(|window| {
        windows
            .get(window)
            .ok()
            .is_some_and(|(_, _, managed_by, _, _)| managed_by.0 != manager.0)
    }) {
        return;
    }
    if focus.entity().is_some_and(|window| {
        windows
            .get(window)
            .ok()
            .is_none_or(|(_, _, _, visibility, vacancy)| {
                mapped(window, visibility).is_none() && *vacancy != WindowVacancy::Retain
            })
    }) || focus.entity().is_none()
    {
        let next = windows
            .iter()
            .filter_map(|(window, z_order, managed_by, visibility, _)| {
                (managed_by.0 == manager.0)
                    .then(|| mapped(window, visibility))
                    .flatten()
                    .map(|window| (window, z_order.0))
            })
            .max_by_key(|(_, z_order)| *z_order)
            .map(|(window, _)| window);
        if focus.entity() == next {
            return;
        }
        if let Some(window) = next {
            commands.trigger(WindowCommand {
                window,
                kind: WindowCommandKind::Focus,
            });
        } else if let Some(window) = focus.entity() {
            commands.trigger(WindowCommand {
                window,
                kind: WindowCommandKind::ClearFocus,
            });
        }
    }
}

fn top_window_z(manager: Entity, windows: &mut FloatWindowQuery) -> Option<i32> {
    windows
        .iter_mut()
        .filter_map(|(_, z_order, managed_by, _)| (managed_by.0 == manager).then_some(z_order.0))
        .max()
}

type NewlyFloating = (
    With<FloatingWindow>,
    Or<(Added<FloatingWindow>, Changed<ManagedBy>)>,
);

fn initialize_stacking(
    added: Query<(Entity, &ManagedWindow, &ManagedBy), NewlyFloating>,
    mut stack: ResMut<WindowStack>,
    mut windows: FloatWindowQuery,
    mut ordered: Local<Vec<(weld_window::WindowId, Entity, Entity)>>,
) {
    ordered.clear();
    ordered.extend(
        added
            .iter()
            .map(|(entity, window, owner)| (window.id, entity, owner.0)),
    );
    ordered.sort_unstable_by_key(|(id, _, _)| *id);
    for (_, window, owner) in ordered.iter().copied() {
        let z = next_window_z(&mut stack, owner, &mut windows);
        if let Ok((_, mut order, _, _)) = windows.get_mut(window) {
            order.0 = z;
        }
    }
}

fn next_window_z(stack: &mut WindowStack, manager: Entity, windows: &mut FloatWindowQuery) -> i32 {
    if let Some(top) = top_window_z(manager, windows)
        && stack.next.is_some_and(|next| next <= top)
    {
        stack.next = top
            .checked_add(1)
            .filter(|next| *next <= WINDOW_Z_INDEX_MAX);
    }
    if let Some(z_index) = stack.allocate() {
        return z_index;
    }
    let mut order = windows
        .iter_mut()
        .filter_map(|(_, z, managed_by, _)| (managed_by.0 == manager).then_some(z.0))
        .collect::<Vec<_>>();
    rebase_window_order(stack, &mut order);
    let mut windows = windows.iter_mut().collect::<Vec<_>>();
    windows.retain(|(_, _, managed_by, _)| managed_by.0 == manager);
    windows.sort_unstable_by_key(|(_, z, _, _)| z.0);
    for ((_, mut z, _, _), value) in windows.into_iter().zip(order.iter().copied()) {
        z.0 = value;
    }
    stack.allocate().unwrap_or(WINDOW_Z_INDEX_MAX)
}

fn rebase_window_order(stack: &mut WindowStack, order: &mut [i32]) {
    order.sort_unstable();
    for (offset, z_index) in order.iter_mut().enumerate() {
        let offset = i32::try_from(offset).unwrap_or(WINDOW_Z_INDEX_MAX);
        *z_index = FLOAT_Z_INDEX_MIN
            .saturating_add(offset)
            .min(WINDOW_Z_INDEX_MAX);
    }
    stack.next = match order.last().copied() {
        Some(z_index) => z_index
            .checked_add(1)
            .filter(|next| *next <= WINDOW_Z_INDEX_MAX),
        None => Some(FLOAT_Z_INDEX_MIN),
    };
}

fn random_placement(output_size: Vec2, window_size: Vec2, samples: Vec2) -> Vec2 {
    let available = (output_size - window_size).max(Vec2::ZERO);
    Vec2::new(
        available.x * samples.x.clamp(0.0, 1.0),
        available.y * samples.y.clamp(0.0, 1.0),
    )
}

fn resized_size(size: Vec2, delta: Vec2, edges: ToplevelResizeEdge) -> Vec2 {
    let mut resized = size;
    if edges.has_left() {
        resized.x -= delta.x;
    }
    if edges.has_right() {
        resized.x += delta.x;
    }
    if edges.has_top() {
        resized.y -= delta.y;
    }
    if edges.has_bottom() {
        resized.y += delta.y;
    }
    resized
}

fn hash_unit(hash: u64) -> f32 {
    (hash as f64 / u64::MAX as f64) as f32
}
