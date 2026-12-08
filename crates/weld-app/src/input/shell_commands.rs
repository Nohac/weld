//! Typed shell effects, independent of which configuration or UI requests them.

use std::collections::VecDeque;

use bevy::ecs::{resource::Resource, world::World};
use weld_core::runtime::{HostCommand, OutputScaleAdjustment};

/// Distribution-requested host work. Commands run through the normal host
/// boundary; configuration parsing never executes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellCommand {
    Launch {
        program: String,
        arguments: Vec<String>,
    },
    Exit,
    IncreaseOutputScale,
    DecreaseOutputScale,
    MatchOutputPhysicalScale,
}

impl ShellCommand {
    pub const fn requires_drm(&self) -> bool {
        matches!(
            self,
            Self::IncreaseOutputScale | Self::DecreaseOutputScale | Self::MatchOutputPhysicalScale
        )
    }

    fn into_host(self) -> HostCommand {
        match self {
            Self::Launch { program, arguments } => HostCommand::Launch {
                program: program.into(),
                arguments: arguments.into_iter().map(Into::into).collect(),
            },
            Self::Exit => HostCommand::Exit,
            Self::IncreaseOutputScale => {
                HostCommand::AdjustOutputScale(OutputScaleAdjustment::Increase)
            }
            Self::DecreaseOutputScale => {
                HostCommand::AdjustOutputScale(OutputScaleAdjustment::Decrease)
            }
            Self::MatchOutputPhysicalScale => HostCommand::MatchOutputPhysicalScale,
        }
    }
}

/// Bounded, ordered shell effects. Adding this resource installs no key bindings.
#[derive(Resource, Default)]
pub struct ShellCommands(VecDeque<ShellCommand>);

impl ShellCommands {
    pub fn push(&mut self, command: ShellCommand) -> Result<(), ShellCommand> {
        if self.0.len() == 256 {
            return Err(command);
        }
        self.0.push_back(command);
        Ok(())
    }
}

pub(super) fn take_commands(world: &mut World) -> Vec<HostCommand> {
    world
        .get_resource_mut::<ShellCommands>()
        .map(|mut commands| commands.0.drain(..).map(ShellCommand::into_host).collect())
        .unwrap_or_default()
}
