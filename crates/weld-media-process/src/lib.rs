//! Private Linux media processes. The application dispatches the same executable
//! before initializing the compositor. Only worker threads wait for IPC or exit.

mod process;
mod wire;

pub use process::{dispatch, inspect, probe};
pub use wire::Capabilities;
