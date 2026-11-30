//! Session-scoped native administration supplied by the distribution.

use crate::launch::{LaunchHandler, LaunchReceipt, LaunchRequest};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DragRequest {
    Files(Vec<PathBuf>),
    Cancel,
}

pub struct NativeOperations {
    pub(crate) pick_client_to_kill: Box<dyn FnMut() -> Result<()> + Send>,
    pub(crate) launch: LaunchHandler,
    pub(crate) drag: Box<dyn FnMut(DragRequest) -> Result<()> + Send>,
}
impl<F: FnMut(LaunchRequest) -> Result<LaunchReceipt> + Send + 'static> From<F>
    for NativeOperations
{
    fn from(launch: F) -> Self {
        Self {
            pick_client_to_kill: Box::new(|| {
                anyhow::bail!("window selection requires a local desktop presenter")
            }),
            launch: Box::new(launch),
            drag: Box::new(|_| anyhow::bail!("file dragging requires a local desktop presenter")),
        }
    }
}
impl NativeOperations {
    pub fn with_kill_selection(
        mut self,
        pick: impl FnMut() -> Result<()> + Send + 'static,
    ) -> Self {
        self.pick_client_to_kill = Box::new(pick);
        self
    }

    pub fn with_drag(
        mut self,
        drag: impl FnMut(DragRequest) -> Result<()> + Send + 'static,
    ) -> Self {
        self.drag = Box::new(drag);
        self
    }
}
