//! Opinionated server-side decorations built from Weld window primitives.

use std::collections::HashSet;
use weld_ssd_config::BorderStyle;

mod content_background;
mod persistence_notice;
mod style;
mod vacant;
use style::FrameGeometry;
pub use style::{BorderRequest, FrameColors, SsdSettings, TitleFont, WindowBorderStyle};

const PROFILE_TARGET: &str = "weld_profile";

use bevy::{
    app::{App, Plugin, PreUpdate},
    color::Color,
    ecs::{
        component::Component,
        entity::Entity,
        observer::On,
        query::{Has, With, Without},
        schedule::IntoScheduleConfigs,
        system::{Commands, Query, Res, SystemParam},
        template::{FromTemplate, template},
    },
    math::Vec2,
    prelude::{
        AlignItems, BackgroundColor, BorderColor, BorderRadius, BoxShadow, Children, Display,
        FlexDirection, GlobalZIndex, JustifyContent, Node, Overflow, PositionType, Scene,
        SceneList, UiRect, UiTargetCamera, ZIndex, percent, px,
    },
    scene::{CommandsSceneExt, bsn, bsn_list},
    window::RequestRedraw,
};
use weld_app::{
    border::BorderUnderlap,
    output::{OutputCompositionCamera, PrimaryOutput, WeldOutput},
    pixel_snap::PixelSnapPaint,
    surface::{
        ClientProvenance, ClientToplevel, ClientToplevelParent, MappedSurface, RoundedSurfaceClip,
        ServerDecorated, SurfaceId, SurfaceView, ToplevelResizeEdge,
    },
};
use weld_window::persistence::PersistentWindow;
use weld_window::{
    FloatingWindow, FocusedWindow, ManagedWindow, PresentationOffset, PresentsWindow,
    PrimaryWindowPresentation, WindowClientResolver, WindowGeometryAnchor,
    WindowInteractionSession, WindowMoveHandle, WindowOutput, WindowOutputIntersections,
    WindowPresentationOverride, WindowProjection, WindowResizeEdges, WindowResizeHandle,
    WindowSplitEdge, WindowSystems, WindowVacancy, WindowZOrder,
};
use weld_window_ui::{WindowFramePolicy, surface_content_with_node};

const HEADER_HEIGHT: f32 = 30.0;
pub const RESIZE_GRAB_EXTENT: f32 = 12.0;
const UNFOCUSED_BORDER: Color = Color::srgb(0.28, 0.34, 0.42);

#[derive(Component, Clone, Copy, Debug)]
struct SsdPresentation;

#[derive(Component, Clone, Copy, Debug)]
struct VacantSsdPresentation;

#[derive(Component, Clone, Copy, Debug, Default)]
struct WindowBody;

/// Header mount for window-owned controls. Resolve its window with [`weld_window::WindowProjectionLookup`].
#[derive(Component, Clone, Copy, Default)]
pub struct FrameHeader;

/// Content mount inside the shared frame's rounded clipping boundary.
/// Owns the rounded placeholder backing and fills unused space around a directly
/// mounted [`weld_app::surface::SurfaceNode`]. Feature content supplies labels,
/// controls and surfaces within this shared shell.
#[derive(Component, Clone, Copy, Default)]
pub struct FrameContent;

/// Requests the shared shell for a presentation owner that supplies its own content.
/// The owner must match [`WindowPresentationOverride`].
#[derive(Component, Clone, Copy, Debug)]
pub struct WindowShellContent(pub Entity);

#[derive(Component, Clone, Copy, Default)]
struct FrameHeaderBackdrop;

#[derive(Component, FromTemplate)]
#[relationship(relationship_target = FrameColorNodes)]
struct FrameColorOwner(Entity);

#[derive(Component)]
#[relationship_target(relationship = FrameColorOwner)]
struct FrameColorNodes(Vec<Entity>);

#[derive(SystemParam)]
struct FrameStyles<'w, 's> {
    frames: WindowFramePolicy<'w, 's>,
    settings: Res<'w, SsdSettings>,
    windows: StyledWindows<'w, 's>,
    persistent_windows: Query<'w, 's, &'static PersistentWindow>,
    headers: Query<'w, 's, (), With<weld_window::WindowHeaderRequested>>,
}

type StyledWindows<'w, 's> = Query<
    'w,
    's,
    (
        Has<FloatingWindow>,
        Option<&'static WindowBorderStyle>,
        Has<weld_window::fullscreen::WindowFullscreen>,
        Has<weld_window::WindowInSoloFrame>,
        Option<&'static weld_window::WindowGroupHeader>,
        Option<&'static WindowResizeEdges>,
    ),
    With<ManagedWindow>,
>;

impl FrameStyles<'_, '_> {
    fn requested_border(&self, window: Entity) -> BorderStyle {
        let (floating, style, _, _, _, _) = self
            .windows
            .get(window)
            .unwrap_or((false, None, false, false, None, None));
        FrameGeometry::new(&self.settings, floating, style.copied()).border
    }
    fn default_border(&self, window: Entity) -> BorderStyle {
        if self
            .windows
            .get(window)
            .is_ok_and(|(floating, _, _, _, _, _)| floating)
        {
            self.settings.floating
        } else {
            self.settings.tiled
        }
    }
    fn resize_edges(&self, window: Entity) -> WindowResizeEdges {
        self.windows
            .get(window)
            .ok()
            .and_then(|(_, _, _, _, _, edges)| edges.copied())
            .unwrap_or_else(WindowResizeEdges::all)
    }
    fn geometry(&self, window: Entity) -> FrameGeometry {
        let (floating, style, fullscreen, sole_tile, group_header, _) = self
            .windows
            .get(window)
            .unwrap_or((false, None, false, false, None, None));
        let mut geometry = FrameGeometry::new(
            &self.settings,
            floating,
            if fullscreen {
                Some(WindowBorderStyle(BorderStyle::None))
            } else {
                style.copied()
            },
        );
        if let Some(group_header) = group_header
            && !floating
            && !fullscreen
        {
            geometry.border = BorderStyle::None;
            geometry.radius = if self.settings.hide_solo_border && sole_tile {
                0.0
            } else {
                (f32::from(self.settings.corner_radius.min(64)) - self.settings.tiled.width())
                    .max(0.0)
            };
            geometry.joined_top = true;
            geometry.round_bottom_left = group_header.bottom_left;
            geometry.round_bottom_right = group_header.bottom_right;
        }
        if self.settings.hide_solo_border
            && sole_tile
            && !floating
            && !fullscreen
            && group_header.is_none()
        {
            geometry.border = match geometry.border {
                BorderStyle::Normal(_) => BorderStyle::Normal(0),
                BorderStyle::Pixel(_) | BorderStyle::None => BorderStyle::None,
            };
            if geometry.border == BorderStyle::None {
                geometry.radius = 0.0;
            }
        }
        if self.headers.contains(window) {
            geometry.requested_header = Some(f32::from(self.settings.title_font.header_height()));
        }
        geometry
    }
}

fn border_request(
    event: On<BorderRequest>,
    focus: Res<FocusedWindow>,
    styles: FrameStyles,
    mut commands: Commands,
    mut redraw: bevy::ecs::message::MessageWriter<RequestRedraw>,
) {
    if let Some(window) = focus
        .entity()
        .filter(|window| styles.windows.contains(*window))
    {
        let style = event.0.unwrap_or_else(|| {
            styles
                .requested_border(window)
                .toggle(styles.default_border(window))
        });
        commands.entity(window).insert(WindowBorderStyle(style));
        redraw.write(RequestRedraw);
    }
}

/// Installs Weld's validating default server-decoration scene.
pub struct SsdPlugin;

impl Plugin for SsdPlugin {
    fn build(&self, app: &mut App) {
        content_background::install(app);
        app.init_resource::<SsdSettings>()
            .add_observer(border_request)
            .add_systems(
                PreUpdate,
                revoke_ssd_presentations.in_set(WindowSystems::PresentationRevoke),
            )
            .add_systems(
                PreUpdate,
                present_ssd_windows.in_set(WindowSystems::PresentationClaim),
            )
            .add_systems(
                PreUpdate,
                reconcile_ssd_projections.in_set(WindowSystems::UiReconcile),
            )
            .add_systems(
                PreUpdate,
                (sync_focus_style, sync_resize_handles).in_set(WindowSystems::UiReconcile),
            )
            .add_systems(PreUpdate, vacant::sync.in_set(WindowSystems::UiReconcile))
            .add_systems(
                PreUpdate,
                persistence_notice::sync.in_set(WindowSystems::FinalReconcile),
            )
            .add_systems(
                PreUpdate,
                (sync_focus_style, sync_resize_handles).in_set(WindowSystems::FinalReconcile),
            )
            .add_systems(
                PreUpdate,
                request_style_refresh.in_set(WindowSystems::FinalReconcile),
            );
    }
}

type ClaimedSsdRoots<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static WindowProjection,
        Option<&'static VacantSsdPresentation>,
        &'static FrameGeometry,
        &'static SsdContent,
    ),
    With<SsdPresentation>,
>;

fn revoke_ssd_presentations(
    mut commands: Commands,
    roots: ClaimedSsdRoots,
    windows: Query<(
        &WindowVacancy,
        Option<&WindowPresentationOverride>,
        Option<&WindowShellContent>,
    )>,
    clients: WindowClientResolver,
    occupants: Query<(
        &ClientToplevel,
        Option<&MappedSurface>,
        Has<ServerDecorated>,
    )>,
    styles: FrameStyles,
) {
    for (root, projection, vacant_presentation, geometry, content) in &roots {
        let still_server_decorated = windows.get(projection.window()).is_ok_and(
            |(vacancy, presentation_override, shell)| {
                if let Some(owner) = presentation_override {
                    return shell.is_some_and(|shell| shell.0 == owner.owner())
                        && *content == SsdContent::External(owner.owner());
                }
                clients.client_entity(projection.window()).map_or(
                    vacant_presentation.is_some()
                        && (*vacancy == WindowVacancy::Retain
                            || styles.persistent_windows.contains(projection.window())),
                    |client| {
                        vacant_presentation.is_none()
                            && occupants
                                .get(client)
                                .is_ok_and(|(toplevel, mapped, requested)| {
                                    // Unmapping hides the frame; remapping resolves policy.
                                    *content == SsdContent::Surface(toplevel.surface)
                                        && (mapped.is_none()
                                            || styles.frames.server_frame_required(
                                                projection.window(),
                                                requested,
                                                mapped,
                                            ))
                                })
                    },
                )
            },
        );
        if !still_server_decorated || *geometry != styles.geometry(projection.window()) {
            commands.entity(root).despawn();
        }
    }
}

type ProjectedSsdWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static PrimaryWindowPresentation,
        &'static WindowVacancy,
        &'static WindowZOrder,
        &'static WindowOutputIntersections,
        Option<&'static WindowPresentationOverride>,
        Option<&'static WindowShellContent>,
    ),
>;

fn reconcile_ssd_projections(
    mut commands: Commands,
    windows: ProjectedSsdWindows,
    clients: WindowClientResolver,
    occupants: Query<(
        &ClientToplevel,
        Option<&MappedSurface>,
        Option<&ServerDecorated>,
    )>,
    outputs: Query<&OutputCompositionCamera>,
    roots: Query<(bevy::ecs::entity::Entity, &WindowProjection), With<SsdPresentation>>,
    styles: FrameStyles,
) {
    let mut retained = HashSet::new();
    for (window, primary, _, _, _, presentation_override, shell) in &windows {
        if !shared_shell(presentation_override, shell) {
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
                Ok((_, primary, _, _, _, presentation_override, shell)) => {
                    !shared_shell(presentation_override, shell) || *root != primary.entity()
                }
                Err(_) => true,
            },
        )
        .collect::<Vec<_>>();
    secondary_roots.sort_unstable_by_key(|(root, _)| root.to_bits());
    for (root, projection) in secondary_roots {
        let Ok((_, _, _, _, intersections, presentation_override, shell)) =
            windows.get(projection.window())
        else {
            commands.entity(root).despawn();
            continue;
        };
        if !shared_shell(presentation_override, shell)
            || !intersections.contains(projection.output())
            || !retained.insert((projection.window(), projection.output()))
        {
            commands.entity(root).despawn();
        }
    }

    for (window, _, vacancy, z_order, intersections, presentation_override, shell) in &windows {
        if !shared_shell(presentation_override, shell) {
            continue;
        }
        let content = if let Some(owner) = presentation_override {
            SsdContent::External(owner.owner())
        } else {
            match clients.client_entity(window) {
                Some(client) => {
                    let Ok((toplevel, Some(mapped), requested)) = occupants.get(client) else {
                        continue;
                    };
                    if !styles.frames.server_frame_required(
                        window,
                        requested.is_some(),
                        Some(mapped),
                    ) {
                        continue;
                    }
                    SsdContent::Surface(toplevel.surface)
                }
                None if *vacancy == WindowVacancy::Retain
                    || styles.persistent_windows.contains(window) =>
                {
                    SsdContent::Vacant
                }
                None => continue,
            }
        };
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
            let style = styles.geometry(window);
            let root = spawn_ssd_scene(&mut commands, content, style, window, &styles);
            let mut root_commands = commands.entity(root);
            root_commands.insert((
                WindowProjection::new(window, output),
                UiTargetCamera(camera),
                SsdPresentation,
                PresentationOffset::default(),
                style.insets(),
                WindowGeometryAnchor(Vec2::new(0.0, style.header())),
                GlobalZIndex(z_order.0),
            ));
            if content == SsdContent::Vacant {
                root_commands.insert(VacantSsdPresentation);
            }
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

type UnpresentedSsdWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static WindowVacancy,
        &'static WindowZOrder,
        Option<&'static WindowOutput>,
        Option<&'static WindowPresentationOverride>,
        Option<&'static WindowShellContent>,
    ),
    Without<PrimaryWindowPresentation>,
>;

fn shared_shell(
    owner: Option<&WindowPresentationOverride>,
    shell: Option<&WindowShellContent>,
) -> bool {
    owner.is_none_or(|owner| shell.is_some_and(|shell| shell.0 == owner.owner()))
}

fn present_ssd_windows(
    mut commands: Commands,
    windows: UnpresentedSsdWindows,
    clients: WindowClientResolver,
    occupants: Query<(
        &ClientToplevel,
        Option<&MappedSurface>,
        Option<&ServerDecorated>,
    )>,
    outputs: OutputCameraQuery,
    styles: FrameStyles,
) {
    let _presentation_span =
        tracing::trace_span!(target: PROFILE_TARGET, "weld_ssd_present_windows").entered();
    for (window, vacancy, z_order, output, owner, shell) in &windows {
        if !shared_shell(owner, shell) {
            continue;
        }
        let content = if let Some(owner) = owner {
            SsdContent::External(owner.owner())
        } else {
            match clients.client_entity(window) {
                Some(client) => {
                    let Ok((toplevel, Some(mapped), requested)) = occupants.get(client) else {
                        continue;
                    };
                    if !styles.frames.server_frame_required(
                        window,
                        requested.is_some(),
                        Some(mapped),
                    ) {
                        continue;
                    }
                    SsdContent::Surface(toplevel.surface)
                }
                None if *vacancy == WindowVacancy::Retain
                    || styles.persistent_windows.contains(window) =>
                {
                    SsdContent::Vacant
                }
                None => continue,
            }
        };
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
        let style = styles.geometry(window);
        let root = spawn_ssd_scene(&mut commands, content, style, window, &styles);
        commands.entity(root).insert((
            PresentsWindow(window),
            WindowProjection::new(window, output),
            SsdPresentation,
            PresentationOffset::default(),
            style.insets(),
            WindowGeometryAnchor(Vec2::new(0.0, style.header())),
            GlobalZIndex(z_order.0),
        ));
        if content == SsdContent::Vacant {
            commands.entity(root).insert(VacantSsdPresentation);
        }
        if let Some(camera) = camera {
            commands.entity(root).insert(UiTargetCamera(camera));
        }
    }
}

#[derive(SystemParam)]
/// Shared palette policy for window frames and their group dividers.
pub struct WindowFrameColors<'w, 's> {
    attention: Query<'w, 's, &'static weld_window::attention::WindowAttention>,
    focus: Res<'w, FocusedWindow>,
    selected_group: Query<'w, 's, (), With<weld_window::WindowGroupSelected>>,
    clients: WindowClientResolver<'w, 's>,
    settings: Res<'w, SsdSettings>,
    interactions: Query<'w, 's, (), With<WindowInteractionSession>>,
    splits: Query<'w, 's, &'static WindowSplitEdge, Without<FloatingWindow>>,
    parents: Query<'w, 's, &'static ClientToplevelParent>,
    persistent_windows: Query<'w, 's, (), With<PersistentWindow>>,
    shells: Query<'w, 's, (), With<WindowShellContent>>,
}

impl WindowFrameColors<'_, '_> {
    /// Color of a content border, including selection, provenance and resize feedback.
    pub fn content_border(&self, window: Entity) -> Color {
        let palette = self.palette(window);
        if self.interactions.contains(window) {
            palette.indicator
        } else {
            palette.child_border
        }
    }
    /// Configured frame palette for the window's focus, persistence and provenance.
    pub fn palette(&self, window: Entity) -> FrameColors {
        if self
            .attention
            .get(window)
            .is_ok_and(|attention| attention.is_urgent())
        {
            return self.settings.urgent;
        }
        let group_selected = self.selected_group.contains(window);
        let focused = self.focus.entity() == Some(window) || group_selected;
        if self.persistent_windows.contains(window) {
            return if focused {
                self.settings.persistent_focused
            } else {
                self.settings.persistent_unfocused
            };
        }
        if self.clients.client_entity(window).is_none()
            && !group_selected
            && !self.shells.contains(window)
        {
            return self.settings.placeholder;
        }
        let relocated = self
            .clients
            .mapped_client(window)
            .is_some_and(|client| client.provenance() == ClientProvenance::Relocated);
        match (relocated, focused) {
            (true, true) => self.settings.relocated_focused,
            (true, false) => self.settings.relocated_unfocused,
            (false, true) => self.settings.focused,
            (false, false) => {
                let parent = self
                    .focus
                    .entity()
                    .and_then(|focused| self.clients.client_entity(focused))
                    .and_then(|client| self.parents.get(client).ok());
                if parent.is_some_and(|parent| {
                    self.clients
                        .mapped_client(window)
                        .is_some_and(|client| client.surface() == parent.surface)
                }) {
                    self.settings.focused_inactive
                } else {
                    self.settings.unfocused
                }
            }
        }
    }
}

type FrameStyleRoots<'w, 's> = Query<
    'w,
    's,
    (
        &'static WindowProjection,
        &'static FrameGeometry,
        &'static FrameColorNodes,
        &'static mut BorderColor,
    ),
    With<SsdPresentation>,
>;

fn request_style_refresh(
    styles: FrameStyles,
    roots: Query<(&WindowProjection, &FrameGeometry), With<SsdPresentation>>,
    mut redraw: bevy::ecs::message::MessageWriter<RequestRedraw>,
) {
    if roots
        .iter()
        .any(|(projection, geometry)| *geometry != styles.geometry(projection.window()))
    {
        redraw.write(RequestRedraw);
    }
}

fn sync_focus_style(
    colors: WindowFrameColors,
    mut roots: FrameStyleRoots,
    mut nodes: Query<&mut BackgroundColor, With<FrameHeaderBackdrop>>,
    mut redraw: bevy::ecs::message::MessageWriter<RequestRedraw>,
) {
    let mut changed = false;
    for (projection, geometry, children, mut border) in &mut roots {
        let palette = colors.palette(projection.window());
        let mut expected = if colors.interactions.contains(projection.window()) {
            BorderColor::all(palette.indicator)
        } else if matches!(geometry.border, BorderStyle::Normal(_)) {
            BorderColor {
                top: palette.border,
                left: palette.child_border,
                right: palette.child_border,
                bottom: palette.child_border,
            }
        } else {
            BorderColor::all(colors.content_border(projection.window()))
        };
        if colors.focus.entity() == Some(projection.window())
            && let Ok(edge) = colors.splits.get(projection.window())
        {
            match edge {
                WindowSplitEdge::Right => expected.right = palette.indicator,
                WindowSplitEdge::Bottom => expected.bottom = palette.indicator,
            }
        }
        if *border != expected {
            *border = expected;
            changed = true;
        }
        for child in &children.0 {
            let Ok(mut background) = nodes.get_mut(*child) else {
                continue;
            };
            let expected = palette.background;
            if background.0 != expected {
                background.0 = expected;
                changed = true;
            }
        }
    }
    if changed {
        redraw.write(RequestRedraw);
    }
}

fn sync_resize_handles(
    roots: Query<(&WindowProjection, &FrameGeometry, &Children), With<SsdPresentation>>,
    edges: Query<&WindowResizeEdges>,
    mut handles: Query<(&WindowResizeHandle, &mut Node)>,
    mut redraw: bevy::ecs::message::MessageWriter<RequestRedraw>,
) {
    let mut changed = false;
    for (projection, geometry, children) in &roots {
        let allowed = edges
            .get(projection.window())
            .copied()
            .unwrap_or_else(|_| WindowResizeEdges::all());
        let border_allows = geometry.joined_top || geometry.border != BorderStyle::None;
        for &child in children.iter() {
            let Ok((handle, mut node)) = handles.get_mut(child) else {
                continue;
            };
            let display = if border_allows && allowed.contains(handle.0) {
                Display::Flex
            } else {
                Display::None
            };
            if node.display != display {
                node.display = display;
                changed = true;
            }
        }
    }
    if changed {
        redraw.write(RequestRedraw);
    }
}

#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
enum SsdContent {
    Surface(SurfaceId),
    Vacant,
    External(Entity),
}

fn spawn_ssd_scene(
    commands: &mut Commands,
    content: SsdContent,
    style: FrameGeometry,
    window: Entity,
    styles: &FrameStyles,
) -> Entity {
    let edges = styles.resize_edges(window);
    let root = match content {
        SsdContent::External(_) => {
            commands
                .spawn_scene(window_scene(bsn_list! {}, style, edges))
                .id()
        }
        SsdContent::Surface(surface) => commands.spawn_scene(scene(surface, style, edges)).id(),
        SsdContent::Vacant => commands
            .spawn_scene(vacant::scene(
                window,
                style,
                edges,
                &styles.settings,
                styles.persistent_windows.get(window).ok(),
            ))
            .id(),
    };
    commands.entity(root).insert((style, content));
    root
}

fn scene(surface: SurfaceId, style: FrameGeometry, edges: WindowResizeEdges) -> impl Scene {
    let content = surface_content_with_node(
        surface,
        SurfaceView::WindowGeometry,
        Node {
            overflow: Overflow::clip(),
            border_radius: style.content_radius(),
            ..Default::default()
        },
    );
    window_scene(content, style, edges)
}

fn window_scene(
    content: impl SceneList,
    style: FrameGeometry,
    edges: WindowResizeEdges,
) -> impl Scene {
    // The header crops this backing to its row. Extra height keeps its bottom
    // antialias fringe past the join and preserves tall outer corner radii.
    let header_backdrop_height = (style.header() + 1.0).max(2.0 * style.inner_radius());
    let resize_handles = resize_handles(
        if style.joined_top {
            BorderStyle::Pixel(0)
        } else {
            style.border
        },
        edges,
    );
    bsn! {
        #FrameRoot
        BorderUnderlap(#Body)
        Node {
            display: Display::None,
            position_type: PositionType::Absolute,
            flex_direction: FlexDirection::Column,
            border: UiRect::all(px(style.border.width())),
            border_radius: BorderRadius::px(
                if style.joined_top { 0.0 } else { style.radius },
                if style.joined_top { 0.0 } else { style.radius },
                if style.round_bottom_right { style.radius } else { 0.0 },
                if style.round_bottom_left { style.radius } else { 0.0 },
            ),
        }
        BorderColor::all(UNFOCUSED_BORDER)
        template(move |_| Ok(if style.border == BorderStyle::None { BoxShadow::default() } else { window_shadow() }))
        Children [
            #Body
            WindowBody
            Node {
                width: percent(100),
                height: percent(100),
                min_width: px(0),
                min_height: px(0),
                flex_direction: FlexDirection::Column,
                border_radius: BorderRadius::px(
                    if style.joined_top { 0.0 } else { style.inner_radius() },
                    if style.joined_top { 0.0 } else { style.inner_radius() },
                    if style.round_bottom_right { style.inner_radius() } else { 0.0 },
                    if style.round_bottom_left { style.inner_radius() } else { 0.0 },
                ),
                overflow: Overflow::clip(),
            }
            Children [
                WindowMoveHandle
                FrameHeader
                Node {
                    display: {if style.header() > 0.0 { Display::Flex } else { Display::None }},
                    width: percent(100),
                    height: px(style.header()),
                    flex_shrink: 0.0,
                    align_items: AlignItems::Center,
                    justify_content: JustifyContent::FlexEnd,
                    overflow: Overflow::clip(),
                }
                Children [
                    FrameHeaderBackdrop
                    PixelSnapPaint
                    FrameColorOwner(#FrameRoot)
                    Node {
                        position_type: PositionType::Absolute,
                        left: px(0), top: px(0), width: percent(100),
                        height: px(header_backdrop_height),
                        border_radius: BorderRadius::px(
                            if style.joined_top { 0.0 } else { style.inner_radius() },
                            if style.joined_top { 0.0 } else { style.inner_radius() },
                            0.0, 0.0,
                        ),
                    }
                    BackgroundColor(Color::srgb(0.14, 0.17, 0.22))
                    ZIndex(-1)
                    bevy::picking::Pickable::IGNORE
                ]
                --
                FrameContent
                PixelSnapPaint
                RoundedSurfaceClip
                Node {
                    width: percent(100),
                    flex_grow: 1.0,
                    flex_basis: px(0),
                    min_width: px(0),
                    min_height: px(0),
                    overflow: Overflow::clip(),
                    border_radius: {style.content_radius()},
                }
                Children [{content}]
            ]
            --
            {resize_handles}
        ]
    }
}

fn resize_handles(border: BorderStyle, edges: WindowResizeEdges) -> impl SceneList {
    // Reach from the padding-box edge through the entire visible border.
    let extent = RESIZE_GRAB_EXTENT.max(border.width());
    let inset = -extent;
    let handle = |edge, mut node: Node| {
        if border == BorderStyle::None || !edges.contains(edge) {
            node.display = Display::None;
        }
        resize_handle(edge, node)
    };
    bsn_list! {
        @handle(
            ToplevelResizeEdge::Top,
            Node {
                position_type: PositionType::Absolute,
                left: px(0),
                right: px(0),
                top: px(inset),
                height: px(extent),
                ..Default::default()
            }
        )
        --
        @handle(
            ToplevelResizeEdge::Bottom,
            Node {
                position_type: PositionType::Absolute,
                left: px(0),
                right: px(0),
                bottom: px(inset),
                height: px(extent),
                ..Default::default()
            }
        )
        --
        @handle(
            ToplevelResizeEdge::Left,
            Node {
                position_type: PositionType::Absolute,
                left: px(inset),
                top: px(0),
                bottom: px(0),
                width: px(extent),
                ..Default::default()
            }
        )
        --
        @handle(
            ToplevelResizeEdge::Right,
            Node {
                position_type: PositionType::Absolute,
                right: px(inset),
                top: px(0),
                bottom: px(0),
                width: px(extent),
                ..Default::default()
            }
        )
        --
        @handle(
            ToplevelResizeEdge::TopLeft,
            Node {
                position_type: PositionType::Absolute,
                left: px(inset),
                top: px(inset),
                width: px(extent),
                height: px(extent),
                ..Default::default()
            }
        )
        --
        @handle(
            ToplevelResizeEdge::TopRight,
            Node {
                position_type: PositionType::Absolute,
                right: px(inset),
                top: px(inset),
                width: px(extent),
                height: px(extent),
                ..Default::default()
            }
        )
        --
        @handle(
            ToplevelResizeEdge::BottomLeft,
            Node {
                position_type: PositionType::Absolute,
                left: px(inset),
                bottom: px(inset),
                width: px(extent),
                height: px(extent),
                ..Default::default()
            }
        )
        --
        @handle(
            ToplevelResizeEdge::BottomRight,
            Node {
                position_type: PositionType::Absolute,
                right: px(inset),
                bottom: px(inset),
                width: px(extent),
                height: px(extent),
                ..Default::default()
            }
        )
    }
}

fn resize_handle(edge: ToplevelResizeEdge, node: Node) -> impl Scene {
    bsn! {
        template(move |_| Ok(WindowResizeHandle(edge)))
        ZIndex(0)
        template(move |_| Ok(node.clone()))
    }
}

/// Shared outer shadow for a window or a complete tab/stack group.
pub fn window_shadow() -> BoxShadow {
    BoxShadow::new(
        Color::srgba(0.0, 0.0, 0.0, 0.55),
        px(0),
        px(12),
        px(2),
        px(24),
    )
}
