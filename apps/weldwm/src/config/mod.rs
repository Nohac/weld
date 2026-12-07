//! weldwm configuration and ordered distribution actions.

use weld_input_config::PointerDeviceSettings;
use weld_tile_config::FocusWrapping;
use weld_tile_config::TileSettings;
use weld_window_config::{FullscreenAction, FullscreenMode};
mod discovery;
mod prepare;
mod rules;
#[cfg(test)]
mod rules_tests;

pub(crate) use discovery::discover;

use self::rules::ConfiguredRules;
use crate::overlay::ToggleOutputTopology;
use crate::remote_control::LocalInteractionBindings;
use anyhow::{Context, Result};
use bevy::{
    app::{App, Plugin, PreUpdate},
    ecs::{
        change_detection::DetectChanges,
        event::Event,
        message::{MessageReader, Messages},
        observer::On,
        resource::Resource,
        schedule::IntoScheduleConfigs,
        system::{Commands, In, Res, ResMut, RunSystemOnce, SystemParam},
    },
    window::RequestRedraw,
};
use prepare::{Action, DistributionAction, PreparedConfiguration};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
};
use weld_app::cursor::CursorSettings;
use weld_app::{
    ActiveBackend,
    input::{ShellCommand, ShellCommands},
    output::{OutputPreferences, OutputSettings},
};
use weld_float::FloatManagement;
use weld_hoist::HoistWindow;
use weld_i3_quirks::{I3FocusRequest, I3MoveRequest, I3QuirksPlugin};
use weld_input::{
    GlobalShortcutId, GlobalShortcutMode, GlobalShortcutPlugin, GlobalShortcutPressed,
    GlobalShortcutRegistry, GlobalShortcutSet, KeyboardSettings,
};
use weld_ssd::{BorderRequest, SsdSettings};
use weld_tile::{TileRequest, TileSystems};
use weld_window::fullscreen::FullscreenRequest;
use weld_window::{
    FocusedWindow, desktop_protocol::DesktopWindowProtocolPlugin,
    workspace_protocol::WorkspaceProtocolPlugin,
};
use weld_window_config::WindowPointerSettings;
use weld_window_config::WorkspaceSettings;

/// Selects and translates the distribution's configuration file.
pub(crate) struct ConfigPlugin {
    path: PathBuf,
    initial: PreparedConfiguration,
}

impl ConfigPlugin {
    pub(crate) fn output_settings(&self) -> OutputSettings {
        self.initial.settings.outputs.clone()
    }

    pub(crate) fn load(path: &Path) -> Result<Self> {
        let initial = read_configuration(path)?;
        let path = path.to_owned();
        Ok(Self { path, initial })
    }
}

fn read_configuration(path: &Path) -> Result<PreparedConfiguration> {
    let source =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    prepare::parse(&path.display().to_string(), &source)
}

pub(crate) fn validate_configuration(path: &Path) -> Result<()> {
    let prepared = read_configuration(path)?;
    let config = &prepared.settings;
    report_warnings(&config.warnings);
    tracing::info!(
        bindings = config.bindings.len(),
        startup_commands = config.startup.len(),
        warnings = config.warnings.len(),
        "configuration valid; no applications started"
    );
    Ok(())
}

fn report_warnings(warnings: &[weld_config::ConfigWarning]) {
    for warning in warnings {
        tracing::warn!(source = %warning.source, line = warning.line, reason = %warning.message, "skipped unsupported configuration feature");
    }
}

impl Plugin for ConfigPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<LocalInteractionBindings>()
            .init_resource::<ShellCommands>()
            .init_resource::<PointerDeviceSettings>()
            .init_resource::<CursorSettings>()
            .init_resource::<InitialCursorSettings>()
            .init_resource::<OutputPreferences>()
            .init_resource::<WindowPointerSettings>()
            .init_resource::<SsdSettings>()
            .init_resource::<TileSettings>();
        if !app.is_plugin_added::<I3QuirksPlugin>() {
            app.add_plugins(I3QuirksPlugin);
        }
        if !app.is_plugin_added::<rules::WindowRulePlugin>() {
            app.add_plugins(rules::WindowRulePlugin);
        }
        if !app.is_plugin_added::<WorkspaceProtocolPlugin>() {
            app.add_plugins(WorkspaceProtocolPlugin);
        }
        if !app.is_plugin_added::<DesktopWindowProtocolPlugin>() {
            app.add_plugins(DesktopWindowProtocolPlugin);
        }
        weld_input::register_keyboard_settings(app);
        if !app.is_plugin_added::<GlobalShortcutPlugin>() {
            app.add_plugins(GlobalShortcutPlugin);
        }
        app.insert_resource(ConfigState {
            path: self.path.clone(),
            shortcuts: GlobalShortcutSet::default(),
            actions: HashMap::new(),
            mode_labels: Vec::new(),
            initialized: false,
            pending_launches: VecDeque::new(),
        })
        .configure_sets(
            PreUpdate,
            FloatManagement
                .after(TileSystems::Prepare)
                .before(TileSystems::Actions),
        )
        .add_observer(dispatch_action)
        .add_systems(
            PreUpdate,
            (handle_actions, publish_mode, launch_startup)
                .chain()
                .in_set(TileSystems::Actions),
        );
        // Native settings are published before the first Bevy update. Bootstrap
        // through the same typed system access used for live configuration.
        if let Err(error) = app
            .world_mut()
            .run_system_once_with(apply_configuration, self.initial.clone())
            .map_err(|error| anyhow::anyhow!("{error}"))
            .and_then(std::convert::identity)
        {
            tracing::error!(%error, "could not install weldwm configuration");
        }
    }
}

#[derive(Resource)]
struct ConfigState {
    path: PathBuf,
    shortcuts: GlobalShortcutSet,
    actions: HashMap<GlobalShortcutId, Action>,
    mode_labels: Vec<(String, bool)>,
    initialized: bool,
    pending_launches: VecDeque<String>,
}

#[derive(Resource)]
pub(crate) struct ModeStatus(pub weld_sway_ipc::ModePublisher);

fn publish_mode(
    state: Res<ConfigState>,
    shortcuts: Res<GlobalShortcutRegistry>,
    publisher: Option<Res<ModeStatus>>,
) {
    let Some(publisher) = publisher else {
        return;
    };
    if !state.is_changed() && !shortcuts.is_changed() {
        return;
    }
    let name = state.shortcuts.active_mode(&shortcuts).unwrap_or("default");
    let pango_markup = state
        .mode_labels
        .iter()
        .find(|(label, _)| label == name)
        .is_some_and(|(_, markup)| *markup);
    publisher.0.publish(weld_sway_ipc::ModeSnapshot {
        name: name.to_owned(),
        pango_markup,
        names: state
            .mode_labels
            .iter()
            .map(|(label, _)| label.clone())
            .collect(),
    });
}

/// These borrows make candidate publication atomic to other scheduled systems.
#[derive(SystemParam)]
struct ConfigTarget<'w> {
    local_interaction: ResMut<'w, LocalInteractionBindings>,
    state: ResMut<'w, ConfigState>,
    shortcuts: ResMut<'w, GlobalShortcutRegistry>,
    tiling: ResMut<'w, TileSettings>,
    focus_wrapping: ResMut<'w, FocusWrapping>,
    workspaces: ResMut<'w, WorkspaceSettings>,
    keyboard: ResMut<'w, KeyboardSettings>,
    pointer_devices: ResMut<'w, PointerDeviceSettings>,
    cursor: ResMut<'w, CursorSettings>,
    initial_cursor: Res<'w, InitialCursorSettings>,
    outputs: ResMut<'w, OutputPreferences>,
    pointer: ResMut<'w, WindowPointerSettings>,
    decorations: ResMut<'w, SsdSettings>,
    window_rules: ResMut<'w, ConfiguredRules>,
    backend: Option<Res<'w, ActiveBackend>>,
}

impl ConfigTarget<'_> {
    fn apply(&mut self, config: PreparedConfiguration) -> Result<()> {
        let PreparedConfiguration {
            settings: config,
            keymap,
            window_rules,
            decorations,
        } = config;
        let cursor = match &config.cursor {
            Some(cursor) => CursorSettings::new(
                &cursor.theme,
                cursor
                    .size
                    .map_or(self.initial_cursor.0.size(), |size| size.get()),
            )?,
            None => self.initial_cursor.0.clone(),
        };
        let drm = self.backend.as_deref() == Some(&ActiveBackend::Drm);
        let mut modes = vec![weldwm_config::BindingMode {
            name: "default".into(),
            pango_markup: false,
            bindings: config.bindings,
        }];
        modes.extend(config.modes);
        for mode in &mut modes {
            mode.bindings.retain(|(_, action)| {
                !matches!(action, Action::Extension(DistributionAction::Shell(command)) if command.requires_drm() && !drm)
            });
        }
        let definitions = modes
            .iter()
            .map(|mode| GlobalShortcutMode {
                name: mode.name.clone(),
                bindings: mode
                    .bindings
                    .iter()
                    .map(|(chord, action)| {
                        (
                            weld_input::GlobalShortcut::from(*chord),
                            match action {
                                Action::Mode(target) => Some(target.clone()),
                                _ => None,
                            },
                        )
                    })
                    .collect(),
            })
            .collect();
        let ids = self
            .state
            .shortcuts
            .replace_modes(&mut self.shortcuts, definitions)?;
        self.state.mode_labels = modes
            .iter()
            .map(|mode| (mode.name.clone(), mode.pango_markup))
            .collect();
        self.state.actions = ids
            .into_iter()
            .flatten()
            .zip(
                modes
                    .into_iter()
                    .flat_map(|mode| mode.bindings.into_iter().map(|(_, action)| action)),
            )
            .collect();
        self.local_interaction.0 = self
            .state
            .actions
            .iter()
            .filter(|(_, action)| {
                matches!(
                    action,
                    Action::Extension(DistributionAction::HoldLocalInteraction)
                )
            })
            .map(|(id, _)| *id)
            .collect();
        report_warnings(&config.warnings);
        self.outputs.0 = config.outputs;
        *self.window_rules = window_rules;
        let startup = !self.state.initialized;
        self.state.pending_launches.extend(
            config
                .startup
                .into_iter()
                .filter(|command| startup || command.on_reload)
                .map(|command| command.command),
        );
        self.state.initialized = true;
        if *self.tiling != config.tiling {
            *self.tiling = config.tiling;
        }
        if *self.focus_wrapping != config.focus_wrapping {
            *self.focus_wrapping = config.focus_wrapping;
        }
        if *self.workspaces != config.workspaces {
            *self.workspaces = config.workspaces;
        }
        if self.keyboard.keymap != keymap {
            self.keyboard.keymap = keymap;
        }
        if *self.pointer_devices != config.pointer_devices {
            *self.pointer_devices = config.pointer_devices;
        }
        if *self.cursor != cursor {
            *self.cursor = cursor;
        }
        if *self.pointer != config.pointer {
            *self.pointer = config.pointer;
        }
        if *self.decorations != decorations {
            *self.decorations = decorations;
        }
        Ok(())
    }
}

#[derive(Resource)]
struct InitialCursorSettings(CursorSettings);

impl bevy::ecs::world::FromWorld for InitialCursorSettings {
    fn from_world(world: &mut bevy::ecs::world::World) -> Self {
        Self(world.resource::<CursorSettings>().clone())
    }
}

fn apply_configuration(
    In(config): In<PreparedConfiguration>,
    mut target: ConfigTarget,
) -> Result<()> {
    target.apply(config)
}

fn launch_startup(
    mut state: ResMut<ConfigState>,
    mut shell: ResMut<ShellCommands>,
    mut redraw: Option<ResMut<Messages<RequestRedraw>>>,
) {
    while let Some(command) = state.pending_launches.front() {
        if shell.push(shell_launch(command.clone())).is_err() {
            if let Some(redraw) = redraw.as_mut() {
                redraw.write(RequestRedraw);
            }
            break;
        }
        state.pending_launches.pop_front();
    }
}

fn shell_launch(command: String) -> ShellCommand {
    ShellCommand::Launch {
        program: "sh".to_owned(),
        arguments: vec!["-c".to_owned(), command],
    }
}

#[derive(Event)]
struct DispatchShortcut(GlobalShortcutId);

fn handle_actions(mut pressed: MessageReader<GlobalShortcutPressed>, mut commands: Commands) {
    for event in pressed.read() {
        // Each observer's commands finish before the next shortcut is resolved.
        commands.trigger(DispatchShortcut(event.shortcut()));
    }
}

#[derive(SystemParam)]
struct ActionEffects<'w, 's> {
    access: Option<Res<'w, crate::control::SessionAccess>>,
    focus: Res<'w, FocusedWindow>,
    shell: ResMut<'w, ShellCommands>,
    hoist: Option<ResMut<'w, Messages<HoistWindow>>>,
    topology: Option<ResMut<'w, Messages<ToggleOutputTopology>>>,
    redraw: Option<ResMut<'w, Messages<RequestRedraw>>>,
    commands: Commands<'w, 's>,
}

fn dispatch_action(
    event: On<DispatchShortcut>,
    mut target: ConfigTarget,
    mut effects: ActionEffects,
) {
    let Some(action) = target.state.actions.get(&event.0).cloned() else {
        return;
    };
    match action {
        Action::Extension(DistributionAction::HoldLocalInteraction) => {}
        Action::Extension(DistributionAction::ToggleLocalInteraction) => {
            if let Some(window) = effects.focus.entity() {
                effects
                    .commands
                    .trigger(crate::remote_control::ToggleLocalInteraction(window));
            }
        }
        Action::Extension(DistributionAction::ToggleRemoteControl) => {
            if let Some(window) = effects.focus.entity() {
                effects
                    .commands
                    .trigger(crate::remote_control::ToggleControl(window));
            }
        }
        Action::Extension(DistributionAction::RevokeAccess) => {
            if let Some(access) = &effects.access {
                if let Err(error) = access.0.revoke_all() {
                    tracing::warn!(%error, "could not revoke external access");
                }
            }
        }
        Action::Focus(direction) => effects.commands.trigger(I3FocusRequest(direction)),
        Action::Move(direction) => effects.commands.trigger(I3MoveRequest(direction)),
        Action::Workspace(request) => effects.commands.trigger(request),
        Action::Exec(command) => {
            effects.push_shell(shell_launch(command));
        }
        Action::Exit => effects.push_shell(ShellCommand::Exit),
        Action::Extension(DistributionAction::Shell(command)) => effects.push_shell(command),
        Action::Extension(DistributionAction::Hoist) => {
            if let Some(window) = effects.focus.entity() {
                if let Some(requests) = effects.hoist.as_mut() {
                    requests.write(HoistWindow {
                        window,
                        endpoint: None,
                    });
                } else {
                    tracing::warn!("hoisting is unavailable in this assembly");
                }
            }
        }
        Action::Extension(DistributionAction::OutputTopology) => {
            if let Some(requests) = effects.topology.as_mut() {
                requests.write(ToggleOutputTopology);
            }
        }
        Action::Mode(_) => {}
        Action::Resize(request) => effects.commands.trigger(request),
        Action::Reload => {
            match read_configuration(&target.state.path).and_then(|config| target.apply(config)) {
                Ok(()) => {
                    tracing::info!("reloaded weldwm configuration");
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "weldwm reload rejected; keeping current configuration")
                }
            }
        }
        Action::Tile(operation) => effects.commands.trigger(TileRequest::Focused(operation)),
        Action::Layout(request) => effects.commands.trigger(request),
        Action::Floating(enabled) => effects.commands.trigger(weld_tile::TileFloatingRequest {
            window: None,
            enabled,
        }),
        Action::FocusPlane(request) => effects.commands.trigger(request),
        Action::FocusHierarchy(request) => effects.commands.trigger(request),
        Action::Sticky(enabled) => effects.commands.trigger(weld_i3_quirks::I3StickyRequest {
            window: None,
            enabled,
        }),
        Action::Position(position) => {
            if let Some(window) = effects.focus.entity() {
                effects.commands.trigger(rules::ExecuteAction {
                    window,
                    action: weldwm_config::RuleAction::Position(position),
                });
            }
        }
        Action::Border(style) => effects.commands.trigger(BorderRequest(style)),
        Action::Persistent(action) => {
            effects
                .commands
                .trigger(weld_window::persistence::WindowPersistenceRequest {
                    window: None,
                    action,
                })
        }
        Action::Fullscreen(action) => effects.commands.trigger(FullscreenRequest {
            window: None,
            action,
        }),
        Action::Extension(DistributionAction::ExclusiveFullscreen) => {
            effects.commands.trigger(FullscreenRequest {
                window: None,
                action: FullscreenAction::Toggle(FullscreenMode::Exclusive),
            })
        }
    }
    if let Some(redraw) = effects.redraw.as_mut() {
        redraw.write(RequestRedraw);
    }
}

impl ActionEffects<'_, '_> {
    fn push_shell(&mut self, command: ShellCommand) {
        if self.shell.push(command).is_err() {
            tracing::warn!("shell command queue is full");
        }
    }
}
