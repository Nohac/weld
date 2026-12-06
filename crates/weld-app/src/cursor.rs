//! Reloadable cursor policy and Bevy-native hovered cursor shapes.

use anyhow::Result;
use bevy::{
    app::{Plugin, PreUpdate},
    ecs::{
        change_detection::DetectChanges,
        hierarchy::ChildOf,
        lifecycle::RemovedComponents,
        message::{Message, MessageReader},
        query::Changed,
        resource::Resource,
        schedule::{IntoScheduleConfigs, SystemSet},
        system::{Local, Query, Res, ResMut, SystemParam},
    },
    picking::{PickingSystems, hover::HoverMap, pointer::PointerId},
};
use weld_core::cursor::{
    CursorAppearance, CursorConfiguration, CursorHostUpdate, CursorIcon as CoreCursorIcon,
};

pub use bevy::window::{CursorIcon, SystemCursorIcon};

use crate::{
    input::{InputSystems, LocalInputBlockedSurfaces},
    surface::SurfaceInputNode,
};

/// Cursor scheduling hooks for systems that publish compositor-owned shapes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub enum CursorSystems {
    Resolve,
}

/// One-update cursor override emitted by Weld UI or policy systems.
///
/// Writers should publish the request on every update for which the override
/// remains active. If several systems write, the last request in explicitly
/// configured system order wins.
#[derive(Clone, Copy, Debug, Message)]
pub struct CursorRequest(pub SystemCursorIcon);

/// Compositor cursor theme and logical nominal size.
#[derive(Clone, Debug, Default, Eq, PartialEq, Resource)]
pub struct CursorSettings(CursorConfiguration);

impl CursorSettings {
    /// Creates validated reloadable cursor settings.
    pub fn new(theme: impl Into<String>, size: u32) -> Result<Self> {
        CursorConfiguration::new(theme, size).map(Self)
    }

    /// Returns the configured Xcursor theme name.
    pub fn theme(&self) -> &str {
        self.0.theme()
    }

    /// Returns the nominal cursor size in logical pixels.
    pub const fn size(&self) -> u32 {
        self.0.size()
    }

    pub(crate) fn configuration(&self) -> &CursorConfiguration {
        &self.0
    }
}

pub(crate) struct CursorPlugin;

impl Plugin for CursorPlugin {
    fn build(&self, app: &mut bevy::app::App) {
        app.init_resource::<CursorSettings>()
            .init_resource::<ResolvedCursor>()
            .add_message::<CursorRequest>()
            .add_systems(
                PreUpdate,
                resolve_hovered_cursor
                    .in_set(CursorSystems::Resolve)
                    .after(PickingSystems::Hover)
                    .before(InputSystems::Resolve),
            );
    }
}

#[derive(Default, Resource)]
struct ResolvedCursor {
    appearance: CursorAppearance,
    override_client: bool,
}

#[derive(Default)]
pub(crate) struct CursorHostTracker {
    configuration: Option<CursorConfiguration>,
    appearance: Option<CursorAppearance>,
    override_client: Option<bool>,
}

impl CursorHostTracker {
    pub(crate) fn take_changed(
        &mut self,
        settings: &CursorSettings,
        appearance: CursorAppearance,
        override_client: bool,
    ) -> CursorHostUpdate {
        let configuration = (self.configuration.as_ref() != Some(settings.configuration()))
            .then(|| settings.configuration().clone());
        if let Some(configuration) = &configuration {
            self.configuration = Some(configuration.clone());
        }
        let appearance = (self.appearance != Some(appearance)).then_some(appearance);
        if let Some(appearance) = appearance {
            self.appearance = Some(appearance);
        }
        let override_client =
            (self.override_client != Some(override_client)).then_some(override_client);
        if let Some(active) = override_client {
            self.override_client = Some(active);
        }
        CursorHostUpdate {
            configuration,
            appearance,
            override_client,
        }
    }
}

pub(crate) fn take_cursor_update(
    world: &bevy::ecs::world::World,
    tracker: &mut CursorHostTracker,
) -> CursorHostUpdate {
    let settings = world.resource::<CursorSettings>();
    let resolved = world.resource::<ResolvedCursor>();
    tracker.take_changed(settings, resolved.appearance, resolved.override_client)
}

pub(crate) fn has_cursor_override(world: &bevy::ecs::world::World) -> bool {
    world
        .get_resource::<ResolvedCursor>()
        .is_some_and(|resolved| resolved.override_client)
}

#[derive(SystemParam)]
struct CursorHierarchyQueries<'w, 's> {
    cursor_icons: Query<'w, 's, &'static CursorIcon>,
    parents: Query<'w, 's, &'static ChildOf>,
    surfaces: Query<'w, 's, &'static SurfaceInputNode>,
    changed_icons: Query<'w, 's, (), Changed<CursorIcon>>,
    removed_icons: RemovedComponents<'w, 's, CursorIcon>,
    changed_parents: Query<'w, 's, (), Changed<ChildOf>>,
    changed_surfaces: Query<'w, 's, (), Changed<SurfaceInputNode>>,
}

impl CursorHierarchyQueries<'_, '_> {
    fn any_changed(&mut self) -> bool {
        let removed = self.removed_icons.read().next().is_some();
        removed
            || !self.changed_icons.is_empty()
            || !self.changed_parents.is_empty()
            || !self.changed_surfaces.is_empty()
    }
}

fn resolve_hovered_cursor(
    hover_map: Res<HoverMap>,
    mut requests: MessageReader<CursorRequest>,
    mut resolved: ResMut<ResolvedCursor>,
    blocked: Res<LocalInputBlockedSurfaces>,
    mut hierarchy: CursorHierarchyQueries,
    mut had_request: Local<bool>,
) {
    let request = requests.read().last();
    let tree_changed = hierarchy.any_changed();
    if request.is_none()
        && !*had_request
        && !hover_map.is_changed()
        && !blocked.is_changed()
        && !tree_changed
    {
        return;
    }
    *had_request = request.is_some();
    let blocked_content = hover_map
        .get(&PointerId::Mouse)
        .and_then(|hovered| {
            hovered
                .iter()
                .min_by(|left, right| left.1.depth.total_cmp(&right.1.depth))
        })
        .and_then(|(entity, _)| hierarchy.surfaces.get(*entity).ok())
        .is_some_and(|node| blocked.0.contains(&node.surface));
    let hovered = hover_map
        .get(&PointerId::Mouse)
        .and_then(|hovered| {
            hovered
                .iter()
                .filter_map(|(entity, hit)| {
                    inherited_cursor_icon(*entity, &hierarchy.cursor_icons, &hierarchy.parents)
                        .map(|icon| (hit.depth, icon))
                })
                .min_by(|left, right| left.0.total_cmp(&right.0))
                .map(|(_, icon)| CursorAppearance::Named(core_cursor_icon(icon)))
        })
        .unwrap_or_default();
    let override_client = request.is_some() || blocked_content;
    let hovered = if blocked_content {
        CursorAppearance::Named(CoreCursorIcon::NotAllowed)
    } else {
        hovered
    };
    let appearance = request.map_or(hovered, |request| {
        CursorAppearance::Named(core_cursor_icon(request.0))
    });
    if resolved.appearance != appearance || resolved.override_client != override_client {
        resolved.appearance = appearance;
        resolved.override_client = override_client;
    }
}

fn inherited_cursor_icon(
    mut entity: bevy::ecs::entity::Entity,
    cursor_icons: &Query<&CursorIcon>,
    parents: &Query<&ChildOf>,
) -> Option<SystemCursorIcon> {
    loop {
        if let Ok(icon) = cursor_icons.get(entity) {
            return icon.as_system().copied();
        }
        entity = parents.get(entity).ok()?.parent();
    }
}

const fn core_cursor_icon(icon: SystemCursorIcon) -> CoreCursorIcon {
    match icon {
        SystemCursorIcon::Default => CoreCursorIcon::Default,
        SystemCursorIcon::ContextMenu => CoreCursorIcon::ContextMenu,
        SystemCursorIcon::Help => CoreCursorIcon::Help,
        SystemCursorIcon::Pointer => CoreCursorIcon::Pointer,
        SystemCursorIcon::Progress => CoreCursorIcon::Progress,
        SystemCursorIcon::Wait => CoreCursorIcon::Wait,
        SystemCursorIcon::Cell => CoreCursorIcon::Cell,
        SystemCursorIcon::Crosshair => CoreCursorIcon::Crosshair,
        SystemCursorIcon::Text => CoreCursorIcon::Text,
        SystemCursorIcon::VerticalText => CoreCursorIcon::VerticalText,
        SystemCursorIcon::Alias => CoreCursorIcon::Alias,
        SystemCursorIcon::Copy => CoreCursorIcon::Copy,
        SystemCursorIcon::Move => CoreCursorIcon::Move,
        SystemCursorIcon::NoDrop => CoreCursorIcon::NoDrop,
        SystemCursorIcon::NotAllowed => CoreCursorIcon::NotAllowed,
        SystemCursorIcon::Grab => CoreCursorIcon::Grab,
        SystemCursorIcon::Grabbing => CoreCursorIcon::Grabbing,
        SystemCursorIcon::EResize => CoreCursorIcon::EResize,
        SystemCursorIcon::NResize => CoreCursorIcon::NResize,
        SystemCursorIcon::NeResize => CoreCursorIcon::NeResize,
        SystemCursorIcon::NwResize => CoreCursorIcon::NwResize,
        SystemCursorIcon::SResize => CoreCursorIcon::SResize,
        SystemCursorIcon::SeResize => CoreCursorIcon::SeResize,
        SystemCursorIcon::SwResize => CoreCursorIcon::SwResize,
        SystemCursorIcon::WResize => CoreCursorIcon::WResize,
        SystemCursorIcon::EwResize => CoreCursorIcon::EwResize,
        SystemCursorIcon::NsResize => CoreCursorIcon::NsResize,
        SystemCursorIcon::NeswResize => CoreCursorIcon::NeswResize,
        SystemCursorIcon::NwseResize => CoreCursorIcon::NwseResize,
        SystemCursorIcon::ColResize => CoreCursorIcon::ColResize,
        SystemCursorIcon::RowResize => CoreCursorIcon::RowResize,
        SystemCursorIcon::AllScroll => CoreCursorIcon::AllScroll,
        SystemCursorIcon::ZoomIn => CoreCursorIcon::ZoomIn,
        SystemCursorIcon::ZoomOut => CoreCursorIcon::ZoomOut,
    }
}

#[cfg(test)]
mod tests {
    use bevy::{
        app::{App, PreUpdate},
        ecs::hierarchy::ChildOf,
        math::Vec2,
        picking::{backend::HitData, hover::HoverMap, pointer::PointerId},
    };

    use super::*;
    use crate::surface::{SurfaceId, SurfaceLayerId};

    #[test]
    fn cursor_handoff_reports_only_changed_host_state() {
        let mut tracker = CursorHostTracker::default();
        let initial = CursorSettings::new("default", 24).expect("valid settings");
        assert_eq!(
            tracker.take_changed(&initial, CursorAppearance::default(), false),
            CursorHostUpdate {
                configuration: Some(initial.0.clone()),
                appearance: Some(CursorAppearance::default()),
                override_client: Some(false),
            }
        );
        assert!(
            tracker
                .take_changed(&initial, CursorAppearance::default(), false)
                .is_empty()
        );

        let changed = CursorSettings::new("default", 36).expect("valid settings");
        assert_eq!(
            tracker.take_changed(
                &changed,
                CursorAppearance::Named(CoreCursorIcon::Crosshair),
                false
            ),
            CursorHostUpdate {
                configuration: Some(changed.0.clone()),
                appearance: Some(CursorAppearance::Named(CoreCursorIcon::Crosshair)),
                override_client: None,
            }
        );
    }

    #[test]
    fn ending_an_override_is_published_even_when_the_hover_shape_is_identical() {
        let mut tracker = CursorHostTracker::default();
        let settings = CursorSettings::default();
        let shape = CursorAppearance::Named(CoreCursorIcon::EwResize);
        tracker.take_changed(&settings, shape, false);
        let started = tracker.take_changed(&settings, shape, true);
        assert_eq!(started.appearance, None);
        assert_eq!(started.override_client, Some(true));
        let ended = tracker.take_changed(&settings, shape, false);
        assert_eq!(ended.appearance, None);
        assert_eq!(ended.override_client, Some(false));
    }

    #[test]
    fn hovered_child_inherits_a_bevy_cursor_icon_from_its_ui_parent() {
        let mut app = App::new();
        app.init_resource::<HoverMap>()
            .init_resource::<LocalInputBlockedSurfaces>()
            .init_resource::<ResolvedCursor>()
            .add_message::<CursorRequest>()
            .add_systems(PreUpdate, resolve_hovered_cursor);
        let parent = app
            .world_mut()
            .spawn(CursorIcon::System(SystemCursorIcon::EwResize))
            .id();
        let child = app.world_mut().spawn(ChildOf(parent)).id();
        let camera = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<HoverMap>()
            .entry(PointerId::Mouse)
            .or_default()
            .insert(
                child,
                HitData::new(camera, 0.0, Some(Vec2::ZERO.extend(0.0)), None),
            );

        app.update();

        assert_eq!(
            app.world().resource::<ResolvedCursor>().appearance,
            CursorAppearance::Named(CoreCursorIcon::EwResize)
        );
    }

    #[test]
    fn blocked_content_cursor_tracks_stationary_permission_changes_and_shell_controls() {
        let mut app = App::new();
        app.init_resource::<HoverMap>()
            .init_resource::<LocalInputBlockedSurfaces>()
            .init_resource::<ResolvedCursor>()
            .add_message::<CursorRequest>()
            .add_systems(PreUpdate, resolve_hovered_cursor);
        let surface = SurfaceId::for_test(1);
        let content = app
            .world_mut()
            .spawn((
                SurfaceInputNode {
                    surface,
                    layer: SurfaceLayerId::new(1),
                    local_origin: Vec2::ZERO,
                },
                CursorIcon::System(SystemCursorIcon::Text),
            ))
            .id();
        let header = app
            .world_mut()
            .spawn(CursorIcon::System(SystemCursorIcon::Pointer))
            .id();
        let camera = app.world_mut().spawn_empty().id();
        app.world_mut()
            .resource_mut::<HoverMap>()
            .entry(PointerId::Mouse)
            .or_default()
            .insert(content, HitData::new(camera, 1., None, None));
        for blocked in [true, false, true] {
            let mut surfaces = app.world_mut().resource_mut::<LocalInputBlockedSurfaces>();
            if blocked {
                surfaces.0.insert(surface);
            } else {
                surfaces.0.clear();
            }
            app.update();
            let resolved = app.world().resource::<ResolvedCursor>();
            assert_eq!(resolved.override_client, blocked);
            assert_eq!(
                resolved.appearance,
                CursorAppearance::Named(if blocked {
                    CoreCursorIcon::NotAllowed
                } else {
                    CoreCursorIcon::Text
                })
            );
        }
        app.world_mut()
            .write_message(CursorRequest(SystemCursorIcon::EwResize));
        app.update();
        assert_eq!(
            app.world().resource::<ResolvedCursor>().appearance,
            CursorAppearance::Named(CoreCursorIcon::EwResize)
        );
        app.update();
        assert_eq!(
            app.world().resource::<ResolvedCursor>().appearance,
            CursorAppearance::Named(CoreCursorIcon::NotAllowed)
        );
        app.world_mut()
            .resource_mut::<HoverMap>()
            .entry(PointerId::Mouse)
            .or_default()
            .insert(header, HitData::new(camera, 0., None, None));
        app.update();
        let resolved = app.world().resource::<ResolvedCursor>();
        assert_eq!(
            resolved.appearance,
            CursorAppearance::Named(CoreCursorIcon::Pointer)
        );
        assert!(
            !resolved.override_client,
            "shell controls remain usable above blocked content"
        );
        app.world_mut().resource_mut::<HoverMap>().clear();
        app.update();
        assert_eq!(
            app.world().resource::<ResolvedCursor>().appearance,
            CursorAppearance::default()
        );
    }
}
