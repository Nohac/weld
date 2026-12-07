//! Distribution action lowering and fallible runtime resource preparation.

use super::rules::ConfiguredRules;
use anyhow::{Context, Result};
use weld_app::input::ShellCommand;
use weld_config::UnsupportedPolicy;
use weld_input::KeyboardKeymap;
use weld_ssd::SsdSettings;
use weld_sway_config::lowering as sway;
use weld_sway_config::typed::WeldCommand;
use weldwm_config as model;

pub(super) type Action = model::Action<DistributionAction>;
/// Candidate with fallible native resources prepared before publication.
#[derive(Clone, Debug)]
pub(super) struct PreparedConfiguration {
    pub settings: model::Configuration<DistributionAction>,
    pub keymap: Option<KeyboardKeymap>,
    pub window_rules: ConfiguredRules,
    pub decorations: SsdSettings,
}
#[derive(Clone, Debug, PartialEq)]
pub(super) enum DistributionAction {
    RevokeAccess,
    ToggleRemoteControl,
    HoldLocalInteraction,
    ToggleLocalInteraction,
    Hoist,
    OutputTopology,
    ExclusiveFullscreen,
    Shell(ShellCommand),
}

pub(super) fn parse(name: &str, source: &str) -> Result<PreparedConfiguration> {
    let config = sway::parse_with_policy(name, source, UnsupportedPolicy::Warn, extension)?;
    for (chord, action) in config
        .bindings
        .iter()
        .chain(config.modes.iter().flat_map(|mode| &mode.bindings))
    {
        anyhow::ensure!(
            chord.trigger.is_none()
                == matches!(
                    action,
                    Action::Extension(DistributionAction::HoldLocalInteraction)
                ),
            "modifier-only chords require weld control interact hold"
        );
    }
    let keymap = config
        .keymap
        .as_ref()
        .map(KeyboardKeymap::compile)
        .transpose()
        .with_context(|| format!("{name}: keyboard configuration"))?;
    let mut window_rules = ConfiguredRules::default();
    for rule in &config.window_rules {
        window_rules.add(rule.value.clone()).with_context(|| {
            format!(
                "{}:{}: window rule",
                rule.location.source, rule.location.line
            )
        })?;
    }
    let decorations = config.decorations.clone().into();
    Ok(PreparedConfiguration {
        settings: config,
        keymap,
        window_rules,
        decorations,
    })
}

fn extension(command: &WeldCommand) -> Result<DistributionAction> {
    Ok(match command {
        WeldCommand::RevokeAccess => DistributionAction::RevokeAccess,
        WeldCommand::ToggleRemoteControl => DistributionAction::ToggleRemoteControl,
        WeldCommand::HoldLocalInteraction => DistributionAction::HoldLocalInteraction,
        WeldCommand::ToggleLocalInteraction => DistributionAction::ToggleLocalInteraction,
        WeldCommand::Hoist => DistributionAction::Hoist,
        WeldCommand::OutputTopology => DistributionAction::OutputTopology,
        WeldCommand::ExclusiveFullscreen => DistributionAction::ExclusiveFullscreen,
        WeldCommand::IncreaseScale => DistributionAction::Shell(ShellCommand::IncreaseOutputScale),
        WeldCommand::DecreaseScale => DistributionAction::Shell(ShellCommand::DecreaseOutputScale),
        WeldCommand::PhysicalScale => {
            DistributionAction::Shell(ShellCommand::MatchOutputPhysicalScale)
        }
    })
}
