//! Bevy application integration and plugin-facing compositor model.

pub(crate) const PROFILE_TARGET: &str = "weld_profile";

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod benchmark;
pub mod border;
mod builder;
pub mod client;
pub mod cursor;
pub mod debug;
pub mod desktop_window;
mod dmabuf;
pub mod input;
pub mod inspection;
pub mod layer;
pub mod layer_shell;
pub mod output;
pub mod pixel_snap;
pub mod retained_ui;
mod scanout;
mod shell;
mod shm;
#[path = "surface.rs"]
mod surface_impl;
pub mod wake;
pub mod workspace;

/// Plugin-facing application surface model.
pub mod surface {
    pub use crate::surface_impl::{
        ClientDecorated, ClientId, ClientPopup, ClientProvenance, ClientSource, ClientSourceId,
        ClientSurface, ClientToplevel, ClientToplevelHints, ClientToplevelParent,
        ClientWindowMetadata, LocalToplevelDrag, MappedSurface, PassiveSurfaceNode,
        PendingClientFullscreen, RoundedSurfaceClip, ServerDecorated, SurfaceAction,
        SurfaceActionQueue, SurfaceAlphaMode, SurfaceCommitRevisions, SurfaceId, SurfaceLayerId,
        SurfaceNode, SurfaceSystems, SurfaceView, ToplevelInteractionRequest,
        ToplevelInteractionRequestKind, ToplevelResizeEdge, WindowDecoration,
        register_client_source,
    };

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub use crate::surface_impl::{
        HostSurfaceEvent, HostSurfaceEventKind, SurfaceBufferContent, SurfaceBufferUpdate,
        SurfaceContentView, SurfaceImageEncoding, SurfaceInputNode, SurfaceInputPlacement,
        SurfaceInputRect, SurfaceLayerPlacement, SurfacePlugin, SurfaceRenderImage,
        SurfaceTreeSnapshot, SurfaceWindowGeometry, enqueue_surface_event, take_surface_actions,
    };

    #[cfg(not(feature = "test-support"))]
    pub(crate) use crate::surface_impl::{
        HostSurfaceEvent, HostSurfaceEventKind, SurfaceBufferContent, SurfaceBufferUpdate,
        SurfaceContentView, SurfaceImageEncoding, SurfaceInputNode, SurfaceInputPlacement,
        SurfaceInputRect, SurfaceLayerPlacement, SurfacePlugin, SurfaceRenderImage,
        SurfaceTreeSnapshot, SurfaceWindowGeometry, enqueue_surface_event, take_surface_actions,
    };

    pub(crate) use crate::surface_impl::{
        SampledCommitsReader, SurfaceBindingPublisher, collect_referenced_dmabuf_ids,
        has_surface_frame, promote_dmabuf_sources, reject_dmabuf_sources,
    };
}

/// Bevy version supported by Weld applications and plugins.
pub use bevy;
pub use builder::{ActiveBackend, Backend, WeldApp, WeldAppBuilder, WeldAppExt};
pub use weld_core::OutputScale;

pub mod prelude {
    pub use crate::{
        ActiveBackend, Backend, OutputScale, WeldApp, WeldAppBuilder, WeldAppExt,
        client::ClientAdapterCommandQueue,
        cursor::{CursorIcon, CursorRequest, CursorSettings, CursorSystems, SystemCursorIcon},
        input::{
            InputDelta, PointerGesture, PointerGestureKind, PointerShortcut, PointerShortcutAppExt,
            PointerShortcutId, PointerShortcutPressed, TouchpadGesture, TouchpadHold,
            TouchpadPinch, TouchpadSwipe,
        },
        output::{
            OutputCompositionCamera, OutputFootprintProvenance, OutputGeometry, OutputId,
            OutputInfo, OutputPlacement, OutputPosition, PrimaryOutput, RendersOutput, WeldOutput,
        },
        pixel_snap::PixelSnap,
        surface::{
            ClientDecorated, ClientPopup, ClientSurface, ClientToplevel, ClientToplevelParent,
            MappedSurface, RoundedSurfaceClip, ServerDecorated, SurfaceAction, SurfaceActionQueue,
            SurfaceId, SurfaceNode, SurfaceView, ToplevelInteractionRequest,
            ToplevelInteractionRequestKind, ToplevelResizeEdge, WindowDecoration,
        },
    };
}
