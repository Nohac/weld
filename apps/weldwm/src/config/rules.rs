//! Source-ordered, once-per-match commands targeting each managed client.

use bevy::app::{App, Plugin, PreUpdate};
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::ecs::{
    change_detection::{DetectChanges, Ref},
    component::Component,
    entity::Entity,
    event::Event,
    observer::On,
    query::{QueryData, With},
    system::{Commands, Local, Query, Res},
};
use bevy::math::Vec2;
use weld_app::output::OutputPosition;
use weld_app::surface::{ClientWindowMetadata, MappedSurface, SurfaceId};
use weld_ssd::WindowBorderStyle;
use weld_tile::TileFloatingRequest;
use weld_tile::TileSystems;
use weld_window::fullscreen::FullscreenRequest;
use weld_window::persistence::WindowPersistenceRequest;
use weld_window::{
    FloatingWindow, ManagedBy, ManagedWindow, WindowAdmissionPreferences, WindowClientResolver,
    WindowGeometry, WindowIntent, WindowIntentKind, WindowOutput,
};
use weld_window::{WindowSystems, rules::WindowRuleSystems};
use weld_window_config::RuleEffect;
use weldwm_config::RuleAction;

use weld_i3_quirks::workspace::I3WindowWorkspaceRequest;

/// Window rules instantiated with weldwm's cross-feature action vocabulary.
pub(super) type ConfiguredRules = weld_window::rules::WindowRules<RuleAction>;

pub(super) struct WindowRulePlugin;
impl Plugin for WindowRulePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ConfiguredRules>()
            .add_observer(execute)
            .add_systems(
                PreUpdate,
                apply
                    .in_set(WindowRuleSystems::Evaluate)
                    .in_set(WindowSystems::AdmissionPolicy),
            )
            .add_systems(
                PreUpdate,
                dispatch
                    .after(TileSystems::Prepare)
                    .before(TileSystems::Commands)
                    .in_set(WindowSystems::Management),
            );
    }
}

#[derive(Component)]
pub(crate) struct AppliedRules {
    surface: SurfaceId,
    generation: u64,
    matched: Vec<usize>,
}

#[derive(Component)]
pub(crate) struct PendingActions {
    surface: SurfaceId,
    actions: Vec<RuleAction>,
}

#[derive(Event)]
pub(crate) struct ExecuteAction {
    pub(super) window: Entity,
    pub(super) action: RuleAction,
}

#[derive(QueryData)]
pub(crate) struct RuleTarget {
    window: Entity,
    previous: Option<&'static AppliedRules>,
    owner: Option<&'static ManagedBy>,
    preferences: Option<&'static WindowAdmissionPreferences>,
}

pub(crate) fn apply(
    rules: Res<ConfiguredRules>,
    mut generation: Local<u64>,
    windows: Query<RuleTarget, With<ManagedWindow>>,
    clients: WindowClientResolver,
    metadata: Query<(Ref<ClientWindowMetadata>, Ref<MappedSurface>)>,
    mut commands: Commands,
) {
    if rules.is_changed() {
        *generation = generation.wrapping_add(1);
    }
    for RuleTargetItem {
        window,
        previous,
        owner,
        preferences,
    } in &windows
    {
        let Some(client) = clients.mapped_client(window) else {
            continue;
        };
        let Ok((metadata, mapped)) = metadata.get(client.entity()) else {
            continue;
        };
        let reset = previous.is_none_or(|state| {
            state.surface != client.surface() || state.generation != *generation
        });
        if !reset && !metadata.is_changed() && !mapped.is_added() {
            continue;
        }
        let matched = if reset {
            &[][..]
        } else {
            previous.map_or(&[][..], |state| state.matched.as_slice())
        };
        let mut added = Vec::new();
        let mut border = None;
        let initial = owner.is_none();
        let mut preferences = if reset {
            WindowAdmissionPreferences::default()
        } else {
            preferences.copied().unwrap_or_default()
        };
        let mut actions = Vec::new();
        if reset {
            commands.entity(window).remove::<PendingActions>();
        }
        if initial {
            preferences.focus = !rules.iter().any(|rule| {
                matches!(rule.effect(), RuleEffect::NoFocus) && rule.matches(&metadata.0)
            });
            if let Some(target) = rules.iter().find_map(|rule| match rule.effect() {
                RuleEffect::Assign(target) if rule.matches(&metadata.0) => Some(target),
                _ => None,
            }) {
                commands.trigger(I3WindowWorkspaceRequest {
                    window,
                    target: target.clone(),
                });
            }
        }
        for (index, rule) in rules.iter().enumerate() {
            let RuleEffect::Commands(rule_actions) = rule.effect() else {
                continue;
            };
            if matched.contains(&index) || !rule.matches(&metadata.0) {
                continue;
            }
            added.push(index);
            for action in rule_actions {
                match action {
                    RuleAction::Persistent(action) => commands.trigger(WindowPersistenceRequest {
                        window: Some(window),
                        action: *action,
                    }),
                    RuleAction::Border(style) => border = Some(*style),
                    RuleAction::Floating(enabled) if initial => {
                        preferences.floating = Some(*enabled)
                    }
                    RuleAction::Workspace(target) if initial => {
                        commands.trigger(I3WindowWorkspaceRequest {
                            window,
                            target: target.clone(),
                        });
                    }
                    _ => {}
                }
                if !matches!(action, RuleAction::Border(_) | RuleAction::Persistent(_)) {
                    actions.push(action.clone());
                }
            }
        }
        if initial {
            commands.entity(window).insert(preferences);
        }
        if !actions.is_empty() {
            let additional = actions.clone();
            commands
                .entity(window)
                .entry::<PendingActions>()
                .and_modify(move |mut pending| pending.actions.extend(additional))
                .or_insert(PendingActions {
                    surface: client.surface(),
                    actions,
                });
        }
        if let Some(border) = border {
            commands.entity(window).insert(WindowBorderStyle(border));
        }
        if reset || !added.is_empty() {
            commands.entity(window).insert(AppliedRules {
                surface: client.surface(),
                generation: *generation,
                matched: matched.iter().copied().chain(added).collect(),
            });
        }
    }
}

/// Manager ownership exists before these ordered commands run.
pub(crate) fn dispatch(
    windows: Query<(Entity, &PendingActions), With<ManagedBy>>,
    clients: WindowClientResolver,
    mut commands: Commands,
) {
    for (window, pending) in &windows {
        if clients
            .mapped_client(window)
            .is_some_and(|client| client.surface() == pending.surface)
        {
            for action in &pending.actions {
                commands.trigger(ExecuteAction {
                    window,
                    action: action.clone(),
                });
            }
        }
        commands.entity(window).remove::<PendingActions>();
    }
}

pub(crate) fn execute(
    event: On<ExecuteAction>,
    windows: Query<(&WindowGeometry, &WindowOutput), With<FloatingWindow>>,
    outputs: Query<&OutputPosition>,
    mut commands: Commands,
) {
    let window = event.window;
    match &event.action {
        RuleAction::Fullscreen(action) => commands.trigger(FullscreenRequest {
            window: Some(window),
            action: *action,
        }),
        RuleAction::Sticky(enabled) => commands.trigger(weld_i3_quirks::I3StickyRequest {
            window: Some(window),
            enabled: *enabled,
        }),
        RuleAction::Persistent(action) => commands.trigger(WindowPersistenceRequest {
            window: Some(window),
            action: *action,
        }),
        RuleAction::Border(border) => {
            commands.entity(window).insert(WindowBorderStyle(*border));
        }
        RuleAction::Floating(enabled) => commands.trigger(TileFloatingRequest {
            window: Some(window),
            enabled: Some(*enabled),
        }),
        RuleAction::Workspace(target) => commands.trigger(I3WindowWorkspaceRequest {
            window,
            target: target.clone(),
        }),
        RuleAction::Position(position) => {
            if let Ok((geometry, output)) = windows.get(window) {
                let origin = outputs
                    .get(output.0)
                    .map_or(Vec2::ZERO, |position| position.0);
                commands.trigger(WindowIntent {
                    window,
                    kind: WindowIntentKind::MoveBy(
                        Vec2::from_array(*position) - origin - geometry.position,
                    ),
                });
            }
        }
    }
}
