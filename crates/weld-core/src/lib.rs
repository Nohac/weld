//! Native compositor host, protocol server, GPU ownership, and backends.

pub(crate) const PROFILE_TARGET: &str = "weld_profile";

/// Stable source namespace of the built-in Smithay Wayland adapter.
pub const WAYLAND_CLIENT_SOURCE: weld_client::ClientSourceId = weld_client::ClientSourceId::new(0);

mod backend;
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod benchmark;
pub mod cursor;
pub mod desktop_window;
pub mod dmabuf;
mod gamma;
pub mod geometry;
pub mod host;
pub mod input;
pub mod output;
pub mod renderer;
pub mod runtime;
pub mod server;
pub mod surface;
pub mod workspace;

pub use host::{
    ApplicationHost, CompositionDemand, CompositionHost, HostBackend, HostBuilder, HostPolicy,
    InputDisposition, PreparedHost, PreparedRuntime, RenderContext, ScanoutCandidate,
};
pub use output::{
    OutputConfiguration, OutputFootprint, OutputFootprintProvenance, OutputHead, OutputId,
    OutputLayout, OutputPhysicalSize, OutputScale, OutputTopology,
};
