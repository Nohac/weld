//! Bevy-facing application-surface state and client-content rendering.
//!
//! Smithay feeds this module owned lifecycle events and pixel data. The durable
//! [`ClientSurface`] entities contain protocol-neutral state only. Presentation
//! plugins claim that entity separately and render its content through
//! [`SurfaceNode`]; its root and overlay rendering materials remain internal.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::pixel_snap::{PixelSnap, PixelSnapPlugin, PixelSnapSize, PixelSnapSystems};
use bevy::{
    app::{App, Plugin, PostUpdate, PreUpdate},
    asset::{Asset, AssetId, Assets, Handle, RenderAssetUsages, load_internal_asset, uuid_handle},
    camera::visibility::InheritedVisibility,
    ecs::{
        change_detection::Mut,
        component::Component,
        entity::Entity,
        hierarchy::{ChildOf, Children},
        message::Message,
        query::{QueryState, With, Without},
        resource::Resource,
        schedule::{IntoScheduleConfigs, SystemSet},
        system::{Local, Query, ResMut, SystemParam},
        world::World,
    },
    image::Image,
    math::{UVec2, Vec2, Vec4},
    picking::{Pickable, PickingSystems},
    prelude::px,
    reflect::TypePath,
    render::{
        RenderApp,
        render_resource::{AsBindGroup, Extent3d, ShaderType, TextureDimension, TextureFormat},
    },
    shader::{Shader, ShaderRef},
    ui::{
        CalculatedClip, ComputedNode, ComputedUiTargetCamera, Display, LayoutConfig, Node,
        PositionType, Val,
    },
    ui_render::{
        UiMaterialPlugin, prelude::UiMaterial, stack_z_offsets, ui_material::MaterialNode,
    },
};
use tracing::warn;
use weld_client::ClientSourceDescriptor;
pub use weld_client::{ClientId, ClientSurfaceId as SurfaceId, SurfaceLayerId};
pub use weld_client::{
    ClientProvenance, ClientSourceId, SurfaceAlphaMode, ToplevelInteractionRequestKind,
    WindowDecoration, WindowResizeEdge as ToplevelResizeEdge,
};
use weld_core::dmabuf::ImportId;

#[path = "surface/binding.rs"]
mod binding;
pub(crate) use binding::{SurfaceBindingPublisher, prepare_surface_bindings_direct};

#[path = "surface/clip.rs"]
mod clip;
pub use clip::RoundedSurfaceClip;
#[path = "surface/snap.rs"]
mod snap;

const SURFACE_MATERIAL_SHADER: Handle<Shader> =
    uuid_handle!("f69ff2a0-2dc4-4a34-8f64-bf77475398a1");

#[derive(Clone, Copy, Debug, PartialEq, ShaderType)]
struct SurfaceMaterialParameters {
    source_rect: Vec4,
    buffer_size: Vec2,
    flags: UVec2,
    clip: clip::ClipParameters,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct SurfaceParameterKey([u32; 24]);

impl From<SurfaceMaterialParameters> for SurfaceParameterKey {
    fn from(parameters: SurfaceMaterialParameters) -> Self {
        Self([
            parameters.source_rect.x.to_bits(),
            parameters.source_rect.y.to_bits(),
            parameters.source_rect.z.to_bits(),
            parameters.source_rect.w.to_bits(),
            parameters.buffer_size.x.to_bits(),
            parameters.buffer_size.y.to_bits(),
            parameters.flags.x,
            parameters.flags.y,
            parameters.clip.x.x.to_bits(),
            parameters.clip.x.y.to_bits(),
            parameters.clip.x.z.to_bits(),
            parameters.clip.x.w.to_bits(),
            parameters.clip.y.x.to_bits(),
            parameters.clip.y.y.to_bits(),
            parameters.clip.y.z.to_bits(),
            parameters.clip.y.w.to_bits(),
            parameters.clip.radii.x.to_bits(),
            parameters.clip.radii.y.to_bits(),
            parameters.clip.radii.z.to_bits(),
            parameters.clip.radii.w.to_bits(),
            parameters.clip.radii_y.x.to_bits(),
            parameters.clip.radii_y.y.to_bits(),
            parameters.clip.radii_y.z.to_bits(),
            parameters.clip.radii_y.w.to_bits(),
        ])
    }
}

#[derive(Asset, AsBindGroup, Clone, Debug, PartialEq, TypePath)]
struct SurfaceUiMaterial {
    #[texture(0, filterable = false)]
    image: Handle<Image>,
    #[uniform(1)]
    parameters: SurfaceMaterialParameters,
}

impl UiMaterial for SurfaceUiMaterial {
    fn fragment_shader() -> ShaderRef {
        SURFACE_MATERIAL_SHADER.into()
    }

    fn stack_z_offset() -> f32 {
        stack_z_offsets::IMAGE
    }
}

/// Semantic application-window state exposed to compositor plugins.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientToplevel {
    pub surface: SurfaceId,
}

/// Protocol-provided placement and size hints for an application window.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientToplevelHints(pub weld_client::ToplevelHints);

/// Parent toplevel declared by the client for dialog and family policy.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientToplevelParent {
    pub surface: SurfaceId,
}

/// Latest unhandled client fullscreen intent, retained until window admission.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingClientFullscreen(pub bool);

/// Generic identity shared by every buffer-bearing client surface role.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientSurface {
    pub surface: SurfaceId,
}

/// Client-supplied labels used by window rules and shell presentation.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct ClientWindowMetadata(pub weld_client::ClientSurfaceMetadata);

/// Adapter identity and descriptive origin projected onto every client surface.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientSource {
    pub id: ClientSourceId,
    pub provenance: ClientProvenance,
}

impl From<ClientSourceDescriptor> for ClientSource {
    fn from(descriptor: ClientSourceDescriptor) -> Self {
        Self {
            id: descriptor.id,
            provenance: descriptor.provenance,
        }
    }
}

#[derive(Resource)]
struct ClientSources(HashMap<ClientSourceId, ClientSourceDescriptor>);

impl Default for ClientSources {
    fn default() -> Self {
        let wayland =
            ClientSourceDescriptor::new(weld_core::WAYLAND_CLIENT_SOURCE, ClientProvenance::Local);
        Self(HashMap::from([(wayland.id, wayland)]))
    }
}

/// Registers provenance before events from one client adapter are ingested.
pub fn register_client_source(world: &mut World, descriptor: ClientSourceDescriptor) -> bool {
    let Some(mut sources) = world.get_resource_mut::<ClientSources>() else {
        return false;
    };
    match sources.0.get(&descriptor.id) {
        Some(existing) => *existing == descriptor,
        None => {
            sources.0.insert(descriptor.id, descriptor);
            true
        }
    }
}

fn registered_client_source(world: &World, surface: SurfaceId) -> Option<ClientSource> {
    world
        .get_resource::<ClientSources>()?
        .0
        .get(&surface.source())
        .copied()
        .map(Into::into)
}

/// Protocol-owned popup placement relative to its owning window geometry.
///
/// Unlike [`ClientToplevel`], this role has no shell-owned placement, decoration,
/// dragging, or resizing policy. Presentation plugins consume the committed
/// position and stacking rank without rewriting them.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct ClientPopup {
    pub owner: SurfaceId,
    pub position: Vec2,
    pub stack_index: i32,
}

/// A window whose client owns its frame, titlebar, and resize handles.
#[derive(Component, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClientDecorated;

/// A window whose compositor owns its frame and titlebar.
#[derive(Component, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ServerDecorated;

/// Protocol-neutral state available while an application surface is mapped.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct MappedSurface {
    /// Window-geometry extent exposed to shell layout, excluding client-side
    /// shadows and other invisible root-buffer margins.
    pub logical_size: Vec2,
    /// Offset from the window-geometry anchor to the full surface bounds.
    pub visual_offset: Vec2,
    /// Full surface extent, including client-owned visual overflow.
    pub visual_size: Vec2,
    /// Whether the root buffer's pixel format is opaque; not an alpha-loss policy.
    pub opaque: bool,
    /// Alpha fidelity of the entire committed tree, independent of pixel format.
    pub alpha_mode: SurfaceAlphaMode,
}

impl MappedSurface {
    /// Whether the client renders pixels outside its declared window geometry.
    pub fn has_visual_overflow(self) -> bool {
        self.visual_offset != Vec2::ZERO || self.visual_size != self.logical_size
    }
}

/// Active native drag, including the optional attached desktop preview.
#[derive(Resource)]
pub struct LocalToplevelDrag(pub weld_core::host::ToplevelDrag);

/// Mount surface pixels without adding input regions to picking.
#[derive(Component)]
pub struct PassiveSurfaceNode;

/// Which logical bounds a [`SurfaceNode`] presents.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SurfaceView {
    /// Present the complete client surface, including CSD shadow margins.
    FullSurface,
    /// Present only the declared xdg window geometry.
    #[default]
    WindowGeometry,
}

/// A client surface that composes as an ordinary Bevy UI primitive.
///
/// Plugins should decorate or arrange this component's entity rather than
/// depending on its internal material and ignored overlay children.
#[derive(Component, Clone, Copy, Debug, Eq, PartialEq)]
#[require(MaterialNode<SurfaceUiMaterial>, Node, PixelSnap, PixelSnapSize, LayoutConfig { use_rounding: false })]
pub struct SurfaceNode {
    pub surface: SurfaceId,
    pub view: SurfaceView,
}

/// Protocol-neutral request emitted by ECS policy for the host to apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SurfaceAction {
    SetPresentation {
        surface: SurfaceId,
        rate: Option<weld_client::PresentationRate>,
    },
    Close {
        surface: SurfaceId,
    },
    Focus {
        surface: Option<SurfaceId>,
    },
    Resize {
        surface: SurfaceId,
        layout: weld_client::ToplevelLayout,
        logical_size: bevy::math::UVec2,
        resizing: bool,
        fullscreen: bool,
    },
    SetOutputs {
        /// Global logical origin of the client window geometry.
        geometry_origin: (i32, i32),
        surface: SurfaceId,
        outputs: Vec<crate::output::OutputId>,
        preferred: Option<crate::output::OutputId>,
        preferred_scale_120: Option<u32>,
    },
}

/// Validated client request for compositor-owned pointer interaction.
#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub struct ToplevelInteractionRequest {
    pub surface: SurfaceId,
    pub kind: ToplevelInteractionRequestKind,
}

#[derive(Resource, Default)]
pub struct SurfaceActionQueue(VecDeque<SurfaceAction>);

impl SurfaceActionQueue {
    pub fn push(&mut self, action: SurfaceAction) {
        self.0.push_back(action);
    }
}

/// Internal render backing for one mapped client surface tree.
#[derive(Component, Clone, Debug, PartialEq)]
struct SurfaceContent {
    root: SurfaceLayerContent,
    window_geometry: SurfaceWindowGeometry,
    overlays: Vec<SurfaceLayerContent>,
    inputs: Vec<SurfaceInputPlacement>,
}

#[derive(Clone, Debug, PartialEq)]
struct SurfaceLayerContent {
    layer: SurfaceLayerId,
    image: Handle<Image>,
    view: SurfaceContentView,
    position: Vec2,
    pixel_size: (u32, u32),
}

/// ECS-facing content for a surface layer. Host buffer types stop before this boundary.
#[derive(Debug)]
#[doc(hidden)]
pub enum SurfaceBufferContent {
    Retained,
    Pixels(Vec<u8>),
    /// Pixels already uploaded into a stable compositor-owned GPU image.
    UploadedImage(Handle<Image>),
    RenderImage(SurfaceRenderImage),
}

/// Sampling metadata for an externally owned image resolved before ECS ingress.
#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceRenderImage {
    pub import: ImportId,
    pub image: Handle<Image>,
    pub encoding: SurfaceImageEncoding,
    pub y_inverted: bool,
    pub promoted: bool,
}

/// Color representation consumed by the private surface material.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub enum SurfaceImageEncoding {
    Unbound,
    EncodedPremultiplied,
    EncodedOpaque,
}

/// Updated metadata and optional content for one tree layer.
#[derive(Debug)]
#[doc(hidden)]
pub struct SurfaceBufferUpdate {
    pub layer: SurfaceLayerId,
    pub width: u32,
    pub height: u32,
    pub content: SurfaceBufferContent,
    pub opaque: bool,
}

/// Placement of one imported layer in root-surface logical coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceLayerPlacement {
    pub layer: SurfaceLayerId,
    pub position: Vec2,
    pub view: SurfaceContentView,
}

/// Effective xdg window geometry within the full root surface.
#[derive(Clone, Copy, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceWindowGeometry {
    pub origin: Vec2,
    pub view: SurfaceContentView,
}

/// One effective rectangular part of a Wayland surface's input region.
#[derive(Clone, Copy, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceInputRect {
    pub position: Vec2,
    pub size: Vec2,
}

/// Input regions for one exact root or subsurface layer.
#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceInputPlacement {
    pub layer: SurfaceLayerId,
    pub position: Vec2,
    pub regions: Vec<SurfaceInputRect>,
}

/// Complete visible tree state plus pixel deltas copied at the Smithay boundary.
#[derive(Debug)]
#[doc(hidden)]
pub struct SurfaceTreeSnapshot {
    /// Admitted client revision, cleared when its content cannot be imported.
    pub revision: Option<weld_client::ClientCommitRevision>,
    pub client_mapped: bool,
    pub alpha_mode: SurfaceAlphaMode,
    pub root: Option<SurfaceLayerPlacement>,
    pub window_geometry: Option<SurfaceWindowGeometry>,
    pub overlays: Vec<SurfaceLayerPlacement>,
    pub inputs: Vec<SurfaceInputPlacement>,
    pub buffers: Vec<SurfaceBufferUpdate>,
}

impl SurfaceTreeSnapshot {
    fn carry_pending_content_from(&mut self, previous: &mut Self) {
        for buffer in &mut self.buffers {
            if matches!(buffer.content, SurfaceBufferContent::Retained)
                && let Some(previous) = previous
                    .buffers
                    .iter_mut()
                    .find(|old| old.layer == buffer.layer)
            {
                buffer.content =
                    std::mem::replace(&mut previous.content, SurfaceBufferContent::Retained);
            }
        }
    }
}

/// The part of a client buffer displayed by a surface and its logical extent.
///
/// Source coordinates are physical image pixels. Destination coordinates are
/// Wayland surface-logical pixels and therefore also drive Bevy layout and
/// client-local pointer coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceContentView {
    pub source_x: f32,
    pub source_y: f32,
    pub source_width: f32,
    pub source_height: f32,
    pub logical_width: f32,
    pub logical_height: f32,
}

/// Owned input translated from the Smithay host into compositor ECS state.
#[derive(Debug)]
#[doc(hidden)]
pub struct HostSurfaceEvent {
    pub surface: SurfaceId,
    pub kind: HostSurfaceEventKind,
}

#[derive(Debug)]
#[doc(hidden)]
pub enum HostSurfaceEventKind {
    Role(weld_client::ClientSurfaceRole),
    Metadata(weld_client::ClientSurfaceMetadata),
    Commit(SurfaceTreeSnapshot),
    Interaction(ToplevelInteractionRequestKind),
    StateRequest(weld_client::ToplevelStateRequestKind),
    Destroyed,
}

#[doc(hidden)]
pub struct SurfacePlugin;

/// Stable ordering points around surface ingress and fallback presentation.
///
/// A specialized presentation plugin may run after [`Self::Ingress`] and
/// before [`Self::FallbackPresentation`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, SystemSet)]
pub enum SurfaceSystems {
    Ingress,
    FallbackPresentation,
}

impl Plugin for SurfacePlugin {
    fn build(&self, app: &mut App) {
        crate::retained_ui::watch_asset::<SurfaceUiMaterial>(app);
        load_internal_asset!(
            app,
            SURFACE_MATERIAL_SHADER,
            "surface_material.wesl",
            Shader::from_wesl
        );
        app.add_plugins((
            UiMaterialPlugin::<SurfaceUiMaterial>::default(),
            PixelSnapPlugin,
        ));
        crate::layer_shell::register(app);
        app.init_resource::<ClientSources>()
            .init_resource::<SurfaceEventQueue>()
            .init_resource::<SurfaceActionQueue>()
            .init_resource::<SurfaceRegistry>()
            .init_resource::<SurfaceCommitRevisions>()
            .init_resource::<MaterialSelectorRegistry>()
            .add_message::<ToplevelInteractionRequest>()
            .configure_sets(
                PreUpdate,
                (
                    SurfaceSystems::Ingress,
                    SurfaceSystems::FallbackPresentation,
                )
                    .chain()
                    .before(PickingSystems::Backend),
            )
            // Asset change collection and UI measurement happen later in the frame.
            .add_systems(
                PreUpdate,
                apply_host_surface_events.in_set(SurfaceSystems::Ingress),
            )
            .add_systems(
                PreUpdate,
                sync_surface_nodes
                    .after(SurfaceSystems::FallbackPresentation)
                    .before(PickingSystems::Backend),
            )
            .add_systems(
                PostUpdate,
                snap::prepare
                    .after(bevy::ui::UiSystems::Layout)
                    .before(PixelSnapSystems),
            )
            .add_systems(
                PostUpdate,
                clip::sync
                    .after(bevy::ui::UiSystems::PostLayout)
                    .after(crate::pixel_snap::PixelSnapPaintSystems)
                    .before(bevy::asset::AssetEventSystems),
            );
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            binding::configure_render_app(render_app);
        }
    }
}

#[derive(Resource, Default)]
pub(crate) struct SurfaceEventQueue(VecDeque<HostSurfaceEvent>);

impl SurfaceEventQueue {
    pub(crate) fn push(&mut self, event: HostSurfaceEvent) {
        self.0.push_back(event);
    }
}

#[derive(Resource, Default)]
struct SurfaceRegistry {
    pending_metadata: HashMap<SurfaceId, weld_client::ClientSurfaceMetadata>,
    entries: HashMap<SurfaceId, SurfaceEntry>,
    pending_snapshots: HashMap<SurfaceId, SurfaceTreeSnapshot>,
}

#[derive(Resource, Default)]
struct MaterialSelectorRegistry(HashMap<AssetId<SurfaceUiMaterial>, MaterialSelector>);

#[derive(Clone, Copy, Eq, PartialEq)]
struct MaterialSelector {
    surface: SurfaceId,
    layer: SurfaceLayerId,
    parameters: SurfaceParameterKey,
}

struct SurfaceEntry {
    revision: Option<weld_client::ClientCommitRevision>,
    entity: Entity,
    buffers: HashMap<SurfaceLayerId, SurfaceBufferAsset>,
    frame_ready: bool,
}

/// Monotonic client-commit sequence, kept outside surface components.
#[derive(Resource, Default)]
pub struct SurfaceCommitRevisions {
    revisions: HashMap<SurfaceId, u64>,
    policy_waiters: HashSet<SurfaceId>,
}

impl SurfaceCommitRevisions {
    pub(crate) fn awaits_commit(&self, surface: SurfaceId) -> bool {
        self.policy_waiters.contains(&surface)
    }

    pub fn revision(&self, surface: SurfaceId) -> u64 {
        self.revisions.get(&surface).copied().unwrap_or_default()
    }

    /// Records an admitted commit and reports whether resize-settlement policy
    /// requested this client's next commit.
    pub fn record_commit(&mut self, surface: SurfaceId) -> bool {
        let revision = self.revisions.entry(surface).or_default();
        *revision = revision.saturating_add(1);
        self.policy_waiters.remove(&surface)
    }
}

struct SurfaceBufferAsset {
    /// Stable material-facing selector for this surface layer.
    image: Handle<Image>,
    pixel_size: (u32, u32),
    opaque: bool,
    encoding: SurfaceImageEncoding,
    displayed_dmabuf: Option<SurfaceRenderImage>,
    displayed_pixel_size: Option<(u32, u32)>,
    pending_dmabuf: Option<SurfaceRenderImage>,
    generation: u64,
}

#[derive(Component, Default, PartialEq)]
struct SurfaceOverlayNodes(Vec<(SurfaceLayerId, Entity)>);

#[derive(Component)]
struct SurfaceOverlayNode;

#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[doc(hidden)]
pub struct SurfaceInputNode {
    pub surface: SurfaceId,
    pub layer: SurfaceLayerId,
    pub local_origin: Vec2,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct SurfaceInputNodeKey {
    layer: SurfaceLayerId,
    region: usize,
}

#[derive(Component, Default, PartialEq)]
struct SurfaceInputNodes(Vec<(SurfaceInputNodeKey, Entity)>);

#[doc(hidden)]
pub fn enqueue_surface_event(world: &mut World, event: HostSurfaceEvent) {
    let Some(mut events) = world.get_resource_mut::<SurfaceEventQueue>() else {
        warn!("discarded a surface event because the compositor ingress is unavailable");
        return;
    };
    events.push(event);
}

#[doc(hidden)]
pub fn take_surface_actions(world: &mut World) -> Vec<SurfaceAction> {
    let actions: Vec<SurfaceAction> = world
        .get_resource_mut::<SurfaceActionQueue>()
        .map(|mut actions| actions.0.drain(..).collect())
        .unwrap_or_default();
    if let Some(mut revisions) = world.get_resource_mut::<SurfaceCommitRevisions>() {
        for action in &actions {
            if let SurfaceAction::Resize { surface, .. } = action {
                revisions.policy_waiters.insert(*surface);
            }
        }
    }
    crate::layer_shell::resolve_focus_actions(world, actions)
}

pub(crate) struct SurfaceScanoutInfo {
    pub(crate) surface: SurfaceId,
    pub(crate) layer: SurfaceLayerId,
    pub(crate) revision: u64,
    pub(crate) source_x: f32,
    pub(crate) source_y: f32,
    pub(crate) source_width: f32,
    pub(crate) source_height: f32,
    pub(crate) opaque: bool,
    pub(crate) has_rounded_clip: bool,
    pub(crate) y_inverted: bool,
    pub(crate) has_dmabuf: bool,
}

pub(crate) fn surface_scanout_info(world: &World, entity: Entity) -> Option<SurfaceScanoutInfo> {
    let material_node = world.get::<MaterialNode<SurfaceUiMaterial>>(entity)?;
    let selector = world
        .get_resource::<MaterialSelectorRegistry>()?
        .0
        .get(&material_node.0.id())?;
    let material = world
        .get_resource::<Assets<SurfaceUiMaterial>>()?
        .get(&material_node.0)?;
    let entry = world
        .get_resource::<SurfaceRegistry>()?
        .entries
        .get(&selector.surface)?;
    let buffer = entry.buffers.get(&selector.layer)?;
    let revision = entry
        .revision
        .map(weld_client::ClientCommitRevision::raw)
        .unwrap_or(0);
    let has_dmabuf = buffer.displayed_dmabuf.is_some() || buffer.pending_dmabuf.is_some();
    let y_inverted = buffer
        .pending_dmabuf
        .as_ref()
        .or(buffer.displayed_dmabuf.as_ref())
        .is_some_and(|image| image.y_inverted);
    Some(SurfaceScanoutInfo {
        surface: selector.surface,
        layer: selector.layer,
        revision,
        source_x: material.parameters.source_rect.x,
        source_y: material.parameters.source_rect.y,
        source_width: material.parameters.source_rect.z,
        source_height: material.parameters.source_rect.w,
        opaque: buffer.opaque,
        has_rounded_clip: material.parameters.clip.x.w >= 0.0,
        y_inverted,
        has_dmabuf,
    })
}

pub(crate) fn has_surface_frame(world: &World) -> bool {
    world
        .get_resource::<SurfaceRegistry>()
        .is_some_and(|registry| registry.entries.values().any(|entry| entry.frame_ready))
}

/// Detach superseded hidden imports before retiring their native sampling leases.
/// Unchanged layers remain retained until a replacement or lifecycle event arrives.
pub(crate) fn retire_hidden_dmabuf_replacements(
    world: &mut World,
    surface: SurfaceId,
    replacements: impl Iterator<Item = SurfaceLayerId>,
) -> Vec<SurfaceLayerId> {
    let Some(mut registry) = world.get_resource_mut::<SurfaceRegistry>() else {
        return Vec::new();
    };
    let Some(entry) = registry.entries.get_mut(&surface) else {
        return Vec::new();
    };
    let mut retired = Vec::new();
    for layer in replacements {
        let Some(buffer) = entry.buffers.get_mut(&layer) else {
            continue;
        };
        let displayed = buffer.displayed_dmabuf.take().is_some();
        let pending = buffer.pending_dmabuf.take().is_some();
        if displayed || pending {
            buffer.displayed_pixel_size = None;
            buffer.encoding = SurfaceImageEncoding::Unbound;
            retired.push(layer);
        }
    }
    retired
}

#[cfg(test)]
pub(crate) fn referenced_dmabuf_ids(world: &World) -> HashSet<ImportId> {
    let mut ids = HashSet::new();
    collect_referenced_dmabuf_ids(world, &mut ids);
    ids
}

pub(crate) fn collect_referenced_dmabuf_ids(world: &World, ids: &mut HashSet<ImportId>) {
    ids.clear();
    let Some(registry) = world.get_resource::<SurfaceRegistry>() else {
        return;
    };
    ids.extend(
        registry
            .entries
            .values()
            .flat_map(|entry| entry.buffers.values())
            .flat_map(|buffer| {
                buffer
                    .displayed_dmabuf
                    .iter()
                    .chain(buffer.pending_dmabuf.iter())
                    .map(|image| image.import)
            })
            .chain(
                registry
                    .pending_snapshots
                    .values()
                    .flat_map(|snapshot| snapshot.buffers.iter())
                    .filter_map(|buffer| match &buffer.content {
                        SurfaceBufferContent::RenderImage(image) => Some(image.import),
                        SurfaceBufferContent::Retained
                        | SurfaceBufferContent::Pixels(_)
                        | SurfaceBufferContent::UploadedImage(_) => None,
                    }),
            ),
    );
}

pub(crate) fn promote_dmabuf_sources(world: &mut World, promoted: &[ImportId]) {
    if promoted.is_empty() {
        return;
    }
    let promoted_set =
        (promoted.len() > 8).then(|| promoted.iter().copied().collect::<HashSet<_>>());
    let is_promoted = |import: ImportId| match &promoted_set {
        Some(set) => set.contains(&import),
        None => promoted.contains(&import),
    };
    let Some(mut registry) = world.get_resource_mut::<SurfaceRegistry>() else {
        return;
    };
    for buffer in registry
        .entries
        .values_mut()
        .flat_map(|entry| entry.buffers.values_mut())
    {
        if buffer
            .pending_dmabuf
            .as_ref()
            .is_some_and(|image| is_promoted(image.import))
        {
            buffer.displayed_dmabuf = buffer.pending_dmabuf.take();
            buffer.displayed_pixel_size = Some(buffer.pixel_size);
        }
    }
    for image in registry
        .pending_snapshots
        .values_mut()
        .flat_map(|snapshot| snapshot.buffers.iter_mut())
        .filter_map(|buffer| match &mut buffer.content {
            SurfaceBufferContent::RenderImage(image) => Some(image),
            SurfaceBufferContent::Retained
            | SurfaceBufferContent::Pixels(_)
            | SurfaceBufferContent::UploadedImage(_) => None,
        })
    {
        if is_promoted(image.import) {
            image.promoted = true;
        }
    }
}

pub(crate) fn reject_dmabuf_sources(world: &mut World, rejected: &HashSet<ImportId>) {
    let Some(mut registry) = world.get_resource_mut::<SurfaceRegistry>() else {
        return;
    };
    for entry in registry.entries.values_mut() {
        for buffer in entry.buffers.values_mut() {
            if buffer
                .pending_dmabuf
                .as_ref()
                .is_some_and(|image| rejected.contains(&image.import))
            {
                entry.revision = None;
                buffer.pending_dmabuf = None;
                if buffer.displayed_pixel_size != Some(buffer.pixel_size) {
                    buffer.displayed_dmabuf = None;
                    buffer.displayed_pixel_size = None;
                }
            }
        }
    }
    for snapshot in registry.pending_snapshots.values_mut() {
        for buffer in &mut snapshot.buffers {
            let rejected_image = matches!(
                &buffer.content,
                SurfaceBufferContent::RenderImage(image)
                    if rejected.contains(&image.import)
            );
            if rejected_image {
                snapshot.revision = None;
                buffer.content = SurfaceBufferContent::Retained;
            }
        }
    }
}

type SampledCommitNodeQuery = (
    &'static MaterialNode<SurfaceUiMaterial>,
    &'static ComputedNode,
    &'static ComputedUiTargetCamera,
    &'static InheritedVisibility,
    Option<&'static CalculatedClip>,
);

/// Cached reader that collects sampled surface commits across all output frames
/// in a single main-world pass without per-frame query or set allocations.
pub(crate) struct SampledCommitsReader {
    nodes: QueryState<SampledCommitNodeQuery>,
    materials: HashSet<AssetId<SurfaceUiMaterial>>,
    seen: HashSet<(
        usize,
        SurfaceId,
        weld_client::ClientCommitRevision,
        SurfaceLayerId,
    )>,
}

impl SampledCommitsReader {
    pub(crate) fn new(world: &mut World) -> Self {
        Self {
            nodes: world.query::<SampledCommitNodeQuery>(),
            materials: HashSet::new(),
            seen: HashSet::new(),
        }
    }

    pub(crate) fn collect_for_cameras(
        &mut self,
        app: &mut App,
        cameras: &[Option<Entity>],
        frames: &mut [weld_core::host::CompositionOutputFrame],
    ) {
        binding::collect_sampled_materials(app, &mut self.materials);
        if self.materials.is_empty() {
            return;
        }
        let world = app.world_mut();
        self.nodes.update_archetypes(world);
        let Some(registry) = world.get_resource::<SurfaceRegistry>() else {
            return;
        };
        let Some(selectors) = world.get_resource::<MaterialSelectorRegistry>() else {
            return;
        };
        self.seen.clear();
        for (material, node, target, visible, clip) in self.nodes.iter_manual(world) {
            if !visible.get()
                || node.is_empty()
                || matches!(clip, Some(CalculatedClip::FullyClipped))
            {
                continue;
            }
            let Some(camera) = target.get() else {
                continue;
            };
            let Some(frame_index) = cameras
                .iter()
                .position(|candidate| *candidate == Some(camera))
            else {
                continue;
            };
            if !self.materials.contains(&material.0.id()) {
                continue;
            }
            let Some(surface) = selectors.0.get(&material.0.id()) else {
                continue;
            };
            let Some(entry) = registry.entries.get(&surface.surface) else {
                continue;
            };
            let Some(revision) = entry.revision else {
                continue;
            };
            if !entry.frame_ready
                || entry
                    .buffers
                    .get(&surface.layer)
                    .is_none_or(|buffer| buffer.pending_dmabuf.is_some())
            {
                continue;
            }
            let commit = weld_core::host::SurfacePresentation {
                surface: surface.surface,
                revision,
                layer: surface.layer,
            };
            if self
                .seen
                .insert((frame_index, commit.surface, commit.revision, commit.layer))
                && let Some(frame) = frames.get_mut(frame_index)
            {
                frame.surfaces.push(commit);
            }
        }
    }
}

fn apply_host_surface_events(world: &mut World) {
    prepare_surface_events(world);
}

/// Apply selected pixels and surface state, reporting work needed by UI policy.
pub(crate) fn prepare_surface_events(world: &mut World) -> bool {
    let events = world
        .get_resource_mut::<SurfaceEventQueue>()
        .map(|mut events| std::mem::take(&mut events.0))
        .unwrap_or_default();
    if events.is_empty() {
        return false;
    }
    let mut registry = world
        .remove_resource::<SurfaceRegistry>()
        .unwrap_or_default();

    let mut policy_changed = false;
    for HostSurfaceEvent { surface, kind } in events {
        policy_changed |= !matches!(&kind, HostSurfaceEventKind::Commit(_));
        match kind {
            HostSurfaceEventKind::Metadata(metadata) => {
                if registered_client_source(world, surface).is_some() {
                    registry.pending_metadata.insert(surface, metadata);
                    apply_pending_metadata(world, &mut registry, surface);
                }
            }
            HostSurfaceEventKind::Role(role) => match role {
                weld_client::ClientSurfaceRole::Layer(layer) => {
                    if ensure_layer_entity(world, &mut registry, surface, layer).is_some() {
                        apply_pending_snapshot(world, &mut registry, surface);
                    }
                }
                weld_client::ClientSurfaceRole::Toplevel(toplevel) => {
                    if let Some(entity) =
                        ensure_window_entity(world, &mut registry, surface, toplevel.decoration)
                    {
                        set_decoration_marker(world, entity, toplevel.decoration);
                        if world
                            .get::<ClientToplevelHints>(entity)
                            .map(|hints| hints.0)
                            != Some(toplevel.hints)
                        {
                            world
                                .entity_mut(entity)
                                .insert(ClientToplevelHints(toplevel.hints));
                        }
                        set_toplevel_parent(world, &registry, surface, toplevel.parent);
                        apply_pending_snapshot(world, &mut registry, surface);
                    }
                }
                weld_client::ClientSurfaceRole::Popup(popup) => {
                    let popup = ClientPopup {
                        owner: popup.owner,
                        position: Vec2::new(popup.position.x, popup.position.y),
                        stack_index: popup.stack_index,
                    };
                    if ensure_popup_entity(world, &mut registry, surface, popup).is_some() {
                        apply_pending_snapshot(world, &mut registry, surface);
                    }
                }
            },
            HostSurfaceEventKind::Commit(snapshot) => {
                if registry.entries.contains_key(&surface) {
                    policy_changed |=
                        apply_surface_tree_snapshot(world, &mut registry, surface, snapshot);
                } else {
                    queue_pending_snapshot(&mut registry, surface, snapshot);
                }
            }
            HostSurfaceEventKind::Interaction(kind) => {
                world.write_message(ToplevelInteractionRequest { surface, kind });
            }
            HostSurfaceEventKind::StateRequest(
                weld_client::ToplevelStateRequestKind::Fullscreen(enabled),
            ) => {
                if let Some(entry) = registry.entries.get(&surface)
                    && let Ok(mut entity) = world.get_entity_mut(entry.entity)
                {
                    entity.insert(PendingClientFullscreen(enabled));
                }
            }
            HostSurfaceEventKind::Destroyed => {
                destroy_surface(world, &mut registry, surface);
            }
        }
    }

    world.insert_resource(registry);
    policy_changed
}

fn set_toplevel_parent(
    world: &mut World,
    registry: &SurfaceRegistry,
    surface: SurfaceId,
    parent: Option<SurfaceId>,
) {
    let Some(entry) = registry.entries.get(&surface) else {
        return;
    };
    let Ok(mut entity) = world.get_entity_mut(entry.entity) else {
        return;
    };
    if !entity.contains::<ClientToplevel>() {
        return;
    }
    if let Some(parent) = parent {
        entity.insert(ClientToplevelParent { surface: parent });
    } else {
        entity.remove::<ClientToplevelParent>();
    }
}

fn ensure_window_entity(
    world: &mut World,
    registry: &mut SurfaceRegistry,
    surface: SurfaceId,
    decoration: WindowDecoration,
) -> Option<Entity> {
    let Some(source) = registered_client_source(world, surface) else {
        warn!(
            ?surface,
            "ignored a surface from an unregistered client source"
        );
        return None;
    };
    if let Some(entry) = registry.entries.get(&surface)
        && world.get_entity(entry.entity).is_ok()
    {
        if world.get::<ClientPopup>(entry.entity).is_some()
            || world
                .get::<crate::layer_shell::ClientLayerSurface>(entry.entity)
                .is_some()
        {
            warn!(
                ?surface,
                "ignored an application-window role conflicting with another surface role"
            );
            return None;
        }
        let Ok(mut entity) = world.get_entity_mut(entry.entity) else {
            return None;
        };
        entity.insert((
            source,
            ClientSurface { surface },
            ClientToplevel { surface },
        ));
        return Some(entry.entity);
    }
    registry.entries.remove(&surface);

    let entity = world
        .spawn((
            source,
            ClientSurface { surface },
            ClientToplevel { surface },
            ClientWindowMetadata(Default::default()),
        ))
        .id();
    set_decoration_marker(world, entity, decoration);
    registry.entries.insert(
        surface,
        SurfaceEntry {
            revision: None,
            entity,
            buffers: HashMap::new(),
            frame_ready: false,
        },
    );
    Some(entity)
}

fn ensure_popup_entity(
    world: &mut World,
    registry: &mut SurfaceRegistry,
    surface: SurfaceId,
    popup: ClientPopup,
) -> Option<Entity> {
    let Some(source) = registered_client_source(world, surface) else {
        warn!(
            ?surface,
            "ignored a popup from an unregistered client source"
        );
        return None;
    };
    if let Some(entry) = registry.entries.get(&surface)
        && world.get_entity(entry.entity).is_ok()
    {
        if world.get::<ClientToplevel>(entry.entity).is_some()
            || world
                .get::<crate::layer_shell::ClientLayerSurface>(entry.entity)
                .is_some()
        {
            warn!(
                ?surface,
                "ignored a popup role conflicting with another surface role"
            );
            return None;
        }
        let Ok(mut entity) = world.get_entity_mut(entry.entity) else {
            return None;
        };
        entity.insert((source, ClientSurface { surface }, popup));
        return Some(entry.entity);
    }
    registry.entries.remove(&surface);

    let entity = world.spawn((source, ClientSurface { surface }, popup)).id();
    registry.entries.insert(
        surface,
        SurfaceEntry {
            revision: None,
            entity,
            buffers: HashMap::new(),
            frame_ready: false,
        },
    );
    Some(entity)
}

fn ensure_layer_entity(
    world: &mut World,
    registry: &mut SurfaceRegistry,
    surface: SurfaceId,
    layer: weld_client::LayerSurfaceState,
) -> Option<Entity> {
    let source = registered_client_source(world, surface)?;
    if source.provenance != ClientProvenance::Local {
        return None;
    }
    let role = crate::layer_shell::ClientLayerSurface(layer);
    if let Some(entry) = registry.entries.get(&surface) {
        let mut entity = world.get_entity_mut(entry.entity).ok()?;
        if entity.contains::<ClientToplevel>() || entity.contains::<ClientPopup>() {
            return None;
        }
        if entity.get::<crate::layer_shell::ClientLayerSurface>() != Some(&role) {
            entity.insert(role);
        }
        return Some(entry.entity);
    }
    let entity = world.spawn((source, ClientSurface { surface }, role)).id();
    registry.entries.insert(
        surface,
        SurfaceEntry {
            revision: None,
            entity,
            buffers: HashMap::new(),
            frame_ready: false,
        },
    );
    Some(entity)
}

fn queue_pending_snapshot(
    registry: &mut SurfaceRegistry,
    surface: SurfaceId,
    mut snapshot: SurfaceTreeSnapshot,
) {
    if let Some(previous) = registry.pending_snapshots.get_mut(&surface) {
        snapshot.carry_pending_content_from(previous);
        *previous = snapshot;
    } else {
        registry.pending_snapshots.insert(surface, snapshot);
    }
}

fn apply_pending_snapshot(world: &mut World, registry: &mut SurfaceRegistry, surface: SurfaceId) {
    apply_pending_metadata(world, registry, surface);
    if let Some(snapshot) = registry.pending_snapshots.remove(&surface) {
        apply_surface_tree_snapshot(world, registry, surface, snapshot);
    }
}

fn apply_pending_metadata(world: &mut World, registry: &mut SurfaceRegistry, surface: SurfaceId) {
    let Some(entry) = registry.entries.get(&surface) else {
        return;
    };
    if let Some(metadata) = registry.pending_metadata.remove(&surface)
        && let Ok(mut entity) = world.get_entity_mut(entry.entity)
    {
        let metadata = ClientWindowMetadata(metadata);
        if entity.get::<ClientWindowMetadata>() != Some(&metadata) {
            entity.insert(metadata);
        }
    }
}

fn set_decoration_marker(world: &mut World, entity: Entity, decoration: WindowDecoration) {
    let Ok(mut entity) = world.get_entity_mut(entity) else {
        return;
    };
    match decoration {
        WindowDecoration::ClientSide => {
            entity.remove::<ServerDecorated>();
            entity.insert(ClientDecorated);
        }
        WindowDecoration::ServerSide => {
            entity.remove::<ClientDecorated>();
            entity.insert(ServerDecorated);
        }
    }
}

fn apply_surface_tree_snapshot(
    world: &mut World,
    registry: &mut SurfaceRegistry,
    surface: SurfaceId,
    mut snapshot: SurfaceTreeSnapshot,
) -> bool {
    if !validate_snapshot(&snapshot) {
        warn!(?surface, "discarded an invalid surface tree snapshot");
        return false;
    }
    let Some(entity) = registry.entries.get(&surface).map(|entry| entry.entity) else {
        queue_pending_snapshot(registry, surface, snapshot);
        return true;
    };
    let mut policy_changed = world
        .get_resource_mut::<SurfaceCommitRevisions>()
        .is_some_and(|mut revisions| revisions.record_commit(surface));

    let Some(entry) = registry.entries.get_mut(&surface) else {
        return true;
    };
    entry.revision = snapshot.revision;
    policy_changed |= snapshot.buffers.iter().any(|buffer| match &buffer.content {
        SurfaceBufferContent::Pixels(_) => true,
        SurfaceBufferContent::RenderImage(image) => {
            image.promoted
                || entry
                    .buffers
                    .get(&buffer.layer)
                    .is_none_or(|previous| previous.encoding != image.encoding)
        }
        SurfaceBufferContent::Retained | SurfaceBufferContent::UploadedImage(_) => false,
    });
    let retained_set = (snapshot.buffers.len() > 8).then(|| {
        snapshot
            .buffers
            .iter()
            .map(|buffer| buffer.layer)
            .collect::<HashSet<_>>()
    });
    let has_removed = entry.buffers.keys().any(|layer| match &retained_set {
        Some(set) => !set.contains(layer),
        None => !snapshot.buffers.iter().any(|buffer| buffer.layer == *layer),
    });
    let removed = if has_removed {
        entry
            .buffers
            .keys()
            .copied()
            .filter(|layer| match &retained_set {
                Some(set) => !set.contains(layer),
                None => !snapshot.buffers.iter().any(|buffer| buffer.layer == *layer),
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if let Some(mut images) = world.get_resource_mut::<Assets<Image>>() {
        policy_changed |= !removed.is_empty();
        for layer in removed {
            if let Some(asset) = entry.buffers.remove(&layer) {
                images.remove(asset.image.id());
            }
        }
        for buffer in &mut snapshot.buffers {
            let pixel_size = (buffer.width, buffer.height);
            let extent = Extent3d {
                width: buffer.width,
                height: buffer.height,
                depth_or_array_layers: 1,
            };
            let content = std::mem::replace(&mut buffer.content, SurfaceBufferContent::Retained);
            if let SurfaceBufferContent::Pixels(pixels) = content {
                let generation = entry
                    .buffers
                    .get(&buffer.layer)
                    .map_or(1, |asset| asset.generation.saturating_add(1));
                let image = if let Some(previous) = entry.buffers.get(&buffer.layer)
                    && let Some(mut image) = images.get_mut(&previous.image)
                    && image.asset_usage.contains(RenderAssetUsages::RENDER_WORLD)
                    && image.texture_descriptor.format == TextureFormat::Bgra8Unorm
                {
                    image.texture_descriptor.size = extent;
                    image.data = Some(pixels);
                    previous.image.clone()
                } else {
                    let image = images.add(surface_image(extent, pixels));
                    if let Some(previous) = entry.buffers.get(&buffer.layer) {
                        images.remove(previous.image.id());
                    }
                    image
                };
                entry.buffers.insert(
                    buffer.layer,
                    SurfaceBufferAsset {
                        image,
                        pixel_size,
                        opaque: buffer.opaque,
                        encoding: if buffer.opaque {
                            SurfaceImageEncoding::EncodedOpaque
                        } else {
                            SurfaceImageEncoding::EncodedPremultiplied
                        },
                        displayed_dmabuf: None,
                        displayed_pixel_size: None,
                        pending_dmabuf: None,
                        generation,
                    },
                );
            } else if let SurfaceBufferContent::UploadedImage(image) = content {
                if images.get(&image).is_none() {
                    entry.revision = None;
                    warn!(?surface, ?buffer.layer, "discarded an unknown uploaded surface image");
                    continue;
                }
                let encoding = if buffer.opaque {
                    SurfaceImageEncoding::EncodedOpaque
                } else {
                    SurfaceImageEncoding::EncodedPremultiplied
                };
                policy_changed |= entry.buffers.get(&buffer.layer).is_none_or(|previous| {
                    previous.image != image || previous.encoding != encoding
                });
                if let Some(previous) = entry.buffers.insert(
                    buffer.layer,
                    SurfaceBufferAsset {
                        image: image.clone(),
                        pixel_size,
                        opaque: buffer.opaque,
                        encoding,
                        displayed_dmabuf: None,
                        displayed_pixel_size: None,
                        pending_dmabuf: None,
                        generation: 0,
                    },
                ) && previous.image != image
                {
                    images.remove(previous.image.id());
                }
            } else if let SurfaceBufferContent::RenderImage(render_image) = content {
                if images.get(&render_image.image).is_none() {
                    warn!(?surface, ?buffer.layer, "discarded an unknown rendered surface image");
                    continue;
                }
                let selector = entry.buffers.get(&buffer.layer).map_or_else(
                    || images.add(transparent_surface_image()),
                    |previous| previous.image.clone(),
                );
                let (mut displayed_dmabuf, mut displayed_pixel_size, generation) = entry
                    .buffers
                    .get(&buffer.layer)
                    .map_or((None, None, 0), |previous| {
                        (
                            previous.displayed_dmabuf.clone(),
                            previous.displayed_pixel_size,
                            previous.generation,
                        )
                    });
                let encoding = render_image.encoding;
                let pending_dmabuf = if render_image.promoted {
                    displayed_pixel_size = Some(pixel_size);
                    displayed_dmabuf = Some(render_image);
                    None
                } else {
                    Some(render_image)
                };
                entry.buffers.insert(
                    buffer.layer,
                    SurfaceBufferAsset {
                        image: selector,
                        pixel_size,
                        opaque: buffer.opaque,
                        encoding,
                        displayed_dmabuf,
                        displayed_pixel_size,
                        pending_dmabuf,
                        generation,
                    },
                );
            } else if let Some(asset) = entry.buffers.get_mut(&buffer.layer) {
                asset.pixel_size = pixel_size;
                asset.opaque = buffer.opaque;
            }
        }
    } else {
        entry.revision = None;
        warn!(
            ?surface,
            "discarded surface pixels because Bevy image assets are unavailable"
        );
        return true;
    }

    let valid_root = snapshot
        .client_mapped
        .then_some(())
        .and(snapshot.root.zip(snapshot.window_geometry))
        .and_then(|(root, window_geometry)| {
            let root_asset = entry.buffers.get(&root.layer)?;
            (validate_view(root.view, root_asset.pixel_size.0, root_asset.pixel_size.1)
                && validate_view(
                    window_geometry.view,
                    root_asset.pixel_size.0,
                    root_asset.pixel_size.1,
                ))
            .then_some((root, window_geometry, root_asset))
        });

    let Ok(mut entity_mut) = world.get_entity_mut(entity) else {
        registry.entries.remove(&surface);
        warn!(
            ?surface,
            "discarded a surface snapshot because its ECS entity disappeared"
        );
        return true;
    };
    if let Some((root, window_geometry, root_asset)) = valid_root {
        let logical_size = Vec2::new(
            window_geometry.view.logical_width,
            window_geometry.view.logical_height,
        );
        let visual_offset = -window_geometry.origin;
        let visual_size = Vec2::new(root.view.logical_width, root.view.logical_height);
        let mapped = MappedSurface {
            alpha_mode: snapshot.alpha_mode,
            logical_size,
            visual_offset,
            visual_size,
            opaque: root_asset.opaque,
        };
        let unchanged_single_layer = snapshot.overlays.is_empty()
            && entity_mut.get::<SurfaceContent>().is_some_and(|existing| {
                existing.overlays.is_empty()
                    && existing.root.layer == root.layer
                    && existing.root.image.id() == root_asset.image.id()
                    && existing.root.view == root.view
                    && existing.root.position == Vec2::ZERO
                    && existing.root.pixel_size == root_asset.pixel_size
                    && existing.window_geometry == window_geometry
                    && existing.inputs == snapshot.inputs
            });
        let content_changed = if unchanged_single_layer {
            false
        } else {
            let overlays = snapshot
                .overlays
                .iter()
                .filter_map(|placement| {
                    let asset = entry.buffers.get(&placement.layer)?;
                    validate_view(placement.view, asset.pixel_size.0, asset.pixel_size.1).then(
                        || SurfaceLayerContent {
                            layer: placement.layer,
                            image: asset.image.clone(),
                            view: placement.view,
                            position: placement.position,
                            pixel_size: asset.pixel_size,
                        },
                    )
                })
                .collect();
            let content = SurfaceContent {
                root: SurfaceLayerContent {
                    layer: root.layer,
                    image: root_asset.image.clone(),
                    view: root.view,
                    position: Vec2::ZERO,
                    pixel_size: root_asset.pixel_size,
                },
                window_geometry,
                overlays,
                inputs: snapshot.inputs,
            };
            let changed = entity_mut.get::<SurfaceContent>() != Some(&content);
            if changed {
                entity_mut.insert(content);
            }
            changed
        };
        let mapping_changed = entity_mut.get::<MappedSurface>() != Some(&mapped);
        policy_changed |= content_changed || mapping_changed;
        if mapping_changed {
            entity_mut.insert(mapped);
        }
        entry.frame_ready = true;
        if content_changed || mapping_changed {
            tracing::trace!(
                target: crate::PROFILE_TARGET,
                surface = surface.local(),
                logical_width = logical_size.x,
                logical_height = logical_size.y,
                visual_offset_x = visual_offset.x,
                visual_offset_y = visual_offset.y,
                visual_width = visual_size.x,
                visual_height = visual_size.y,
                "mapped structural surface state in ECS"
            );
        }
    } else {
        let was_mapped =
            entity_mut.contains::<SurfaceContent>() || entity_mut.contains::<MappedSurface>();
        policy_changed |= was_mapped;
        if was_mapped {
            entity_mut.remove::<(SurfaceContent, MappedSurface)>();
        }
        entry.frame_ready = false;
        if was_mapped {
            tracing::trace!(
                target: crate::PROFILE_TARGET,
                surface = surface.local(),
                "unmapped structural surface state in ECS"
            );
        }
    }
    policy_changed
}

fn destroy_surface(world: &mut World, registry: &mut SurfaceRegistry, surface: SurfaceId) {
    registry.pending_metadata.remove(&surface);
    registry.pending_snapshots.remove(&surface);
    if let Some(mut revisions) = world.get_resource_mut::<SurfaceCommitRevisions>() {
        revisions.revisions.remove(&surface);
        revisions.policy_waiters.remove(&surface);
    }
    let Some(entry) = registry.entries.remove(&surface) else {
        return;
    };
    if let Some(mut images) = world.get_resource_mut::<Assets<Image>>() {
        for asset in entry.buffers.into_values() {
            images.remove(asset.image.id());
        }
    }
    if let Ok(entity) = world.get_entity_mut(entry.entity) {
        entity.despawn();
    }
}

/// Resolve promoted root images for the fixed-row diagnostic presenter.
#[cfg(feature = "test-support")]
pub(crate) fn benchmark_root_images(world: &World) -> Vec<bevy::asset::AssetId<Image>> {
    let registry = world.resource::<SurfaceRegistry>();
    let mut roots = registry
        .entries
        .iter()
        .filter_map(|(id, entry)| {
            let content = world.get::<SurfaceContent>(entry.entity)?;
            let image = entry
                .buffers
                .get(&content.root.layer)?
                .displayed_dmabuf
                .as_ref()?;
            Some((*id, image.image.id()))
        })
        .collect::<Vec<_>>();
    roots.sort_by_key(|(id, _)| *id);
    roots.into_iter().map(|(_, image)| image).collect()
}

type SurfaceNodeQuery<'world, 'state> = Query<
    'world,
    'state,
    (
        Entity,
        &'static SurfaceNode,
        bevy::ecs::query::Has<PassiveSurfaceNode>,
        &'static mut MaterialNode<SurfaceUiMaterial>,
        &'static mut Node,
        Option<&'static SurfaceOverlayNodes>,
        Option<&'static SurfaceInputNodes>,
        Option<&'static Children>,
    ),
    (Without<SurfaceOverlayNode>, Without<SurfaceInputNode>),
>;
type SurfaceOverlayNodeQuery<'world, 'state> = Query<
    'world,
    'state,
    (
        &'static mut MaterialNode<SurfaceUiMaterial>,
        &'static mut Node,
    ),
    (With<SurfaceOverlayNode>, Without<SurfaceInputNode>),
>;
type SurfaceInputNodeQuery<'world, 'state> = Query<
    'world,
    'state,
    (&'static mut SurfaceInputNode, &'static mut Node),
    (With<SurfaceInputNode>, Without<SurfaceOverlayNode>),
>;

#[derive(SystemParam)]
struct SyncSurfaceNodesParams<'w, 's> {
    commands: bevy::ecs::system::Commands<'w, 's>,
    materials: ResMut<'w, Assets<SurfaceUiMaterial>>,
    surfaces: Query<'w, 's, &'static SurfaceContent>,
    nodes: SurfaceNodeQuery<'w, 's>,
    overlay_nodes: SurfaceOverlayNodeQuery<'w, 's>,
    input_nodes: SurfaceInputNodeQuery<'w, 's>,
    registry: bevy::ecs::system::Res<'w, SurfaceRegistry>,
    selector_registry: ResMut<'w, MaterialSelectorRegistry>,
    scratch: Local<'s, SyncSurfaceNodesScratch>,
}

#[derive(Default)]
struct SyncSurfaceNodesScratch {
    reusable_overlays: HashMap<SurfaceLayerId, Entity>,
    ordered: Vec<Entity>,
    tracked_overlays: Vec<(SurfaceLayerId, Entity)>,
    reusable_inputs: HashMap<SurfaceInputNodeKey, Entity>,
    tracked_inputs: Vec<(SurfaceInputNodeKey, Entity)>,
}

fn sync_surface_nodes(params: SyncSurfaceNodesParams) {
    let SyncSurfaceNodesParams {
        mut commands,
        mut materials,
        surfaces,
        mut nodes,
        mut overlay_nodes,
        mut input_nodes,
        registry,
        mut selector_registry,
        mut scratch,
    } = params;
    for (
        entity,
        surface_node,
        passive,
        mut material_node,
        mut node,
        existing_overlays,
        existing_inputs,
        existing_children,
    ) in &mut nodes
    {
        let resolved = registry
            .entries
            .get(&surface_node.surface)
            .and_then(|entry| {
                surfaces
                    .get(entry.entity)
                    .ok()
                    .map(|content| (entry, content))
            });
        let Some((entry, content)) = resolved else {
            if node.display != Display::None {
                node.display = Display::None;
                node.width = Val::Auto;
                node.height = Val::Auto;
            }
            clear_surface_material(&mut materials, &mut selector_registry, &mut material_node);
            if let Some(existing) = existing_overlays {
                for (_, overlay) in &existing.0 {
                    if let Ok((mut overlay_material, _)) = overlay_nodes.get_mut(*overlay) {
                        clear_surface_material(
                            &mut materials,
                            &mut selector_registry,
                            &mut overlay_material,
                        );
                    }
                    commands.entity(*overlay).despawn();
                }
                commands.entity(entity).remove::<SurfaceOverlayNodes>();
            }
            if let Some(existing) = existing_inputs {
                for (_, input) in &existing.0 {
                    commands.entity(*input).despawn();
                }
                commands.entity(entity).remove::<SurfaceInputNodes>();
            }
            continue;
        };

        let (root_view, coordinate_origin) = match surface_node.view {
            SurfaceView::FullSurface => (content.root.view, Vec2::ZERO),
            SurfaceView::WindowGeometry => {
                (content.window_geometry.view, content.window_geometry.origin)
            }
        };
        let Some(root_buffer) = entry.buffers.get(&content.root.layer) else {
            continue;
        };
        let expected_material = surface_material(&content.root, root_view, root_buffer);
        update_surface_material(
            &mut materials,
            &mut selector_registry,
            &mut material_node,
            expected_material,
            surface_node.surface,
            content.root.layer,
        );
        let logical_width = px(root_view.logical_width);
        let logical_height = px(root_view.logical_height);
        if node.display != Display::Flex
            || node.width != logical_width
            || node.height != logical_height
        {
            node.display = Display::Flex;
            node.width = logical_width;
            node.height = logical_height;
            tracing::trace!(
                target: crate::PROFILE_TARGET,
                surface = surface_node.surface.local(),
                width = root_view.logical_width,
                height = root_view.logical_height,
                "made surface content node visible"
            );
        }

        let SyncSurfaceNodesScratch {
            reusable_overlays,
            ordered,
            tracked_overlays,
            reusable_inputs,
            tracked_inputs,
        } = &mut *scratch;
        reusable_overlays.clear();
        if let Some(overlays) = existing_overlays {
            reusable_overlays.extend(overlays.0.iter().copied());
        }
        ordered.clear();
        tracked_overlays.clear();
        for overlay in &content.overlays {
            let Some(overlay_buffer) = entry.buffers.get(&overlay.layer) else {
                continue;
            };
            let expected_material = surface_material(overlay, overlay.view, overlay_buffer);
            let expected_node = overlay_node(overlay, coordinate_origin);
            let overlay_entity = if let Some(overlay_entity) =
                reusable_overlays.remove(&overlay.layer)
            {
                if let Ok((mut material_node, mut node)) = overlay_nodes.get_mut(overlay_entity) {
                    update_surface_material(
                        &mut materials,
                        &mut selector_registry,
                        &mut material_node,
                        expected_material,
                        surface_node.surface,
                        overlay.layer,
                    );
                    if *node != expected_node {
                        *node = expected_node;
                    }
                }
                overlay_entity
            } else {
                let material = materials.add(expected_material.clone());
                selector_registry.0.insert(
                    material.id(),
                    MaterialSelector {
                        surface: surface_node.surface,
                        layer: overlay.layer,
                        parameters: expected_material.parameters.into(),
                    },
                );
                commands
                    .spawn((
                        SurfaceOverlayNode,
                        Pickable::IGNORE,
                        MaterialNode(material),
                        expected_node,
                        ChildOf(entity),
                    ))
                    .id()
            };
            ordered.push(overlay_entity);
            tracked_overlays.push((overlay.layer, overlay_entity));
        }
        for (_, overlay) in reusable_overlays.drain() {
            if let Ok((mut material_node, _)) = overlay_nodes.get_mut(overlay) {
                clear_surface_material(&mut materials, &mut selector_registry, &mut material_node);
            }
            commands.entity(overlay).despawn();
        }

        reusable_inputs.clear();
        if let Some(inputs) = existing_inputs {
            reusable_inputs.extend(inputs.0.iter().copied());
        }
        tracked_inputs.clear();
        for input in content.inputs.iter().filter(|_| !passive) {
            for (region, rectangle) in input.regions.iter().enumerate() {
                let key = SurfaceInputNodeKey {
                    layer: input.layer,
                    region,
                };
                let expected_target = SurfaceInputNode {
                    surface: surface_node.surface,
                    layer: input.layer,
                    local_origin: rectangle.position,
                };
                let expected_node = input_node(input.position - coordinate_origin, *rectangle);
                let input_entity = if let Some(input_entity) = reusable_inputs.remove(&key) {
                    if let Ok((mut target, mut node)) = input_nodes.get_mut(input_entity) {
                        if *target != expected_target {
                            *target = expected_target;
                        }
                        if *node != expected_node {
                            *node = expected_node;
                        }
                    }
                    input_entity
                } else {
                    commands
                        .spawn((
                            expected_target,
                            Pickable::default(),
                            LayoutConfig {
                                use_rounding: false,
                            },
                            expected_node,
                            ChildOf(entity),
                        ))
                        .id()
                };
                ordered.push(input_entity);
                tracked_inputs.push((key, input_entity));
            }
        }
        for (_, input) in reusable_inputs.drain() {
            commands.entity(input).despawn();
        }
        if existing_children
            .is_none_or(|children| !children.iter().copied().eq(ordered.iter().copied()))
        {
            commands.entity(entity).replace_children(ordered);
        }
        if existing_overlays.map(|nodes| nodes.0.as_slice()) != Some(tracked_overlays.as_slice()) {
            commands
                .entity(entity)
                .insert(SurfaceOverlayNodes(tracked_overlays.clone()));
        }
        if existing_inputs.map(|nodes| nodes.0.as_slice()) != Some(tracked_inputs.as_slice()) {
            commands
                .entity(entity)
                .insert(SurfaceInputNodes(tracked_inputs.clone()));
        }
    }
}

fn input_node(layer_position: Vec2, rectangle: SurfaceInputRect) -> Node {
    Node {
        position_type: PositionType::Absolute,
        left: px(layer_position.x + rectangle.position.x),
        top: px(layer_position.y + rectangle.position.y),
        width: px(rectangle.size.x),
        height: px(rectangle.size.y),
        ..Default::default()
    }
}

fn overlay_node(layer: &SurfaceLayerContent, coordinate_origin: Vec2) -> Node {
    Node {
        position_type: PositionType::Absolute,
        left: px(layer.position.x - coordinate_origin.x),
        top: px(layer.position.y - coordinate_origin.y),
        width: px(layer.view.logical_width),
        height: px(layer.view.logical_height),
        ..Default::default()
    }
}

fn validate_snapshot(snapshot: &SurfaceTreeSnapshot) -> bool {
    let mut large_layers =
        (snapshot.buffers.len() > 8).then(|| HashSet::with_capacity(snapshot.buffers.len()));
    let valid_buffers = snapshot.buffers.iter().enumerate().all(|(index, buffer)| {
        let unique = match &mut large_layers {
            Some(layers) => layers.insert(buffer.layer),
            None => !snapshot.buffers[..index]
                .iter()
                .any(|previous| previous.layer == buffer.layer),
        };
        unique
            && buffer.width > 0
            && buffer.height > 0
            && match &buffer.content {
                SurfaceBufferContent::Pixels(pixels) => {
                    buffer
                        .width
                        .checked_mul(buffer.height)
                        .and_then(|count| count.checked_mul(4))
                        .and_then(|bytes| usize::try_from(bytes).ok())
                        == Some(pixels.len())
                }
                SurfaceBufferContent::Retained
                | SurfaceBufferContent::RenderImage(_)
                | SurfaceBufferContent::UploadedImage(_) => true,
            }
    });
    let valid_geometry = match (snapshot.root, snapshot.window_geometry) {
        (Some(_), Some(geometry)) => geometry.origin.is_finite(),
        (None, None) => true,
        _ => false,
    };
    valid_buffers
        && valid_geometry
        && snapshot.inputs.iter().all(|input| {
            let has_layer = match &large_layers {
                Some(layers) => layers.contains(&input.layer),
                None => snapshot
                    .buffers
                    .iter()
                    .any(|buffer| buffer.layer == input.layer),
            };
            has_layer
                && input.position.is_finite()
                && input.regions.iter().all(|region| {
                    region.position.is_finite()
                        && region.size.is_finite()
                        && region.size.x > 0.0
                        && region.size.y > 0.0
                })
        })
}

fn validate_view(view: SurfaceContentView, width: u32, height: u32) -> bool {
    let values = [
        view.source_x,
        view.source_y,
        view.source_width,
        view.source_height,
        view.logical_width,
        view.logical_height,
    ];
    values.into_iter().all(f32::is_finite)
        && view.source_x >= 0.0
        && view.source_y >= 0.0
        && view.source_width > 0.0
        && view.source_height > 0.0
        && view.logical_width > 0.0
        && view.logical_height > 0.0
        && view.source_x + view.source_width <= width as f32
        && view.source_y + view.source_height <= height as f32
}

fn surface_material(
    layer: &SurfaceLayerContent,
    view: SurfaceContentView,
    buffer: &SurfaceBufferAsset,
) -> SurfaceUiMaterial {
    let (source_encoding, y_inverted) = if let Some(displayed) = &buffer.displayed_dmabuf {
        (displayed.encoding, displayed.y_inverted)
    } else if buffer.encoding != SurfaceImageEncoding::Unbound {
        (buffer.encoding, false)
    } else {
        (SurfaceImageEncoding::Unbound, false)
    };
    let encoding = encoding_flag(source_encoding);
    SurfaceUiMaterial {
        image: layer.image.clone(),
        parameters: SurfaceMaterialParameters {
            source_rect: Vec4::new(
                view.source_x,
                view.source_y,
                view.source_width,
                view.source_height,
            ),
            buffer_size: Vec2::new(layer.pixel_size.0 as f32, layer.pixel_size.1 as f32),
            flags: UVec2::new(encoding, u32::from(y_inverted)),
            clip: clip::ClipParameters::default(),
        },
    }
}

const fn encoding_flag(encoding: SurfaceImageEncoding) -> u32 {
    match encoding {
        SurfaceImageEncoding::Unbound => 3,
        SurfaceImageEncoding::EncodedPremultiplied => 1,
        SurfaceImageEncoding::EncodedOpaque => 2,
    }
}

fn update_surface_material(
    materials: &mut ResMut<'_, Assets<SurfaceUiMaterial>>,
    selectors: &mut ResMut<'_, MaterialSelectorRegistry>,
    node: &mut Mut<'_, MaterialNode<SurfaceUiMaterial>>,
    mut expected: SurfaceUiMaterial,
    surface: SurfaceId,
    layer: SurfaceLayerId,
) {
    let needs_update = if let Some(current) = materials.get(&node.0) {
        expected.parameters.clip = current.parameters.clip;
        *current != expected
    } else {
        selectors.0.remove(&node.0.id());
        let parameters = expected.parameters.into();
        node.0 = materials.add(expected);
        selectors.0.insert(
            node.0.id(),
            MaterialSelector {
                surface,
                layer,
                parameters,
            },
        );
        return;
    };
    let parameters = expected.parameters.into();
    if needs_update && let Some(mut material) = materials.get_mut(&node.0) {
        *material = expected;
    }
    let selector = MaterialSelector {
        surface,
        layer,
        parameters,
    };
    if selectors.0.get(&node.0.id()) != Some(&selector) {
        selectors.0.insert(node.0.id(), selector);
    }
}

fn clear_surface_material(
    materials: &mut ResMut<'_, Assets<SurfaceUiMaterial>>,
    selectors: &mut ResMut<'_, MaterialSelectorRegistry>,
    node: &mut Mut<'_, MaterialNode<SurfaceUiMaterial>>,
) {
    if node.0 != Handle::default() {
        selectors.0.remove(&node.0.id());
        materials.remove(node.0.id());
        node.0 = Handle::default();
    }
}

fn surface_image(extent: Extent3d, pixels: Vec<u8>) -> Image {
    Image::new(
        extent,
        TextureDimension::D2,
        pixels,
        TextureFormat::Bgra8Unorm,
        RenderAssetUsages::RENDER_WORLD,
    )
}

fn transparent_surface_image() -> Image {
    surface_image(
        Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        vec![0, 0, 0, 0],
    )
}

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(feature = "test-support")]
    use bevy::render::render_resource::{BindGroupId, BufferId};
    use bevy::{app::App, asset::AssetApp, ecs::change_detection::DetectChanges};

    use super::*;

    #[cfg(feature = "test-support")]
    pub(crate) fn binding_cache_allocations(
        app: &App,
    ) -> (HashSet<BindGroupId>, HashSet<BufferId>) {
        binding::tests::cache_allocations(app)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn set_surface_encoding(
        app: &mut App,
        surface: SurfaceId,
        encoding: SurfaceImageEncoding,
    ) {
        let mut registry = app.world_mut().resource_mut::<SurfaceRegistry>();
        let entry = registry
            .entries
            .get_mut(&surface)
            .expect("diagnostic surface");
        for buffer in entry.buffers.values_mut() {
            buffer.encoding = encoding;
        }
    }

    fn test_app() -> App {
        let mut app = App::new();
        app.add_plugins((
            bevy::app::TaskPoolPlugin::default(),
            bevy::asset::AssetPlugin::default(),
        ));
        app.init_asset::<Shader>()
            .insert_resource(Assets::<Image>::default())
            .add_plugins(SurfacePlugin);
        app
    }

    fn full_view(width: f32, height: f32) -> SurfaceContentView {
        SurfaceContentView {
            source_x: 0.0,
            source_y: 0.0,
            source_width: width,
            source_height: height,
            logical_width: width,
            logical_height: height,
        }
    }

    fn placement(layer: u64, position: Vec2) -> SurfaceLayerPlacement {
        SurfaceLayerPlacement {
            layer: SurfaceLayerId::new(layer),
            position,
            view: full_view(1.0, 1.0),
        }
    }

    fn buffer(layer: u64, pixel: Option<[u8; 4]>) -> SurfaceBufferUpdate {
        SurfaceBufferUpdate {
            layer: SurfaceLayerId::new(layer),
            width: 1,
            height: 1,
            content: pixel
                .map(Vec::from)
                .map(SurfaceBufferContent::Pixels)
                .unwrap_or(SurfaceBufferContent::Retained),
            opaque: true,
        }
    }

    fn root_snapshot(pixel: Option<[u8; 4]>) -> SurfaceTreeSnapshot {
        SurfaceTreeSnapshot {
            revision: None,
            client_mapped: true,
            alpha_mode: Default::default(),
            root: Some(placement(1, Vec2::ZERO)),
            window_geometry: Some(SurfaceWindowGeometry {
                origin: Vec2::ZERO,
                view: full_view(1.0, 1.0),
            }),
            overlays: Vec::new(),
            inputs: Vec::new(),
            buffers: vec![buffer(1, pixel)],
        }
    }

    fn snapshot_event(surface: SurfaceId, snapshot: SurfaceTreeSnapshot) -> HostSurfaceEvent {
        HostSurfaceEvent {
            surface,
            kind: HostSurfaceEventKind::Commit(snapshot),
        }
    }

    fn register_window(app: &mut App, surface: SurfaceId) {
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface,
                kind: HostSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Toplevel(
                    weld_client::ToplevelState {
                        parent: None,
                        decoration: WindowDecoration::ClientSide,
                        hints: Default::default(),
                    },
                )),
            },
        );
    }

    #[test]
    fn metadata_waits_for_a_role_and_updates_without_creating_a_window() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(910);
        let metadata = weld_client::ClientSurfaceMetadata::new("demo".into(), "Editor".into())
            .expect("metadata");
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface,
                kind: HostSurfaceEventKind::Metadata(metadata.clone()),
            },
        );
        app.update();
        assert!(app.world().resource::<SurfaceRegistry>().entries.is_empty());
        register_window(&mut app, surface);
        app.update();
        let entity = app.world().resource::<SurfaceRegistry>().entries[&surface].entity;
        assert_eq!(
            app.world().get::<ClientWindowMetadata>(entity),
            Some(&ClientWindowMetadata(metadata.clone()))
        );
        app.world_mut().clear_trackers();
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface,
                kind: HostSurfaceEventKind::Metadata(metadata),
            },
        );
        app.update();
        assert!(
            !app.world()
                .entity(entity)
                .get_ref::<ClientWindowMetadata>()
                .expect("metadata")
                .is_changed()
        );
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface,
                kind: HostSurfaceEventKind::Destroyed,
            },
        );
        app.update();
        assert!(app.world().get_entity(entity).is_err());
        assert!(
            app.world()
                .resource::<SurfaceRegistry>()
                .pending_metadata
                .is_empty()
        );
    }

    #[test]
    fn rendered_panel_retains_popup_parent_across_content_updates() {
        use crate::{
            layer_shell,
            output::{OutputId, RendersOutput, WeldOutput},
        };
        let mut app = test_app();
        layer_shell::register(&mut app);
        let output = app
            .world_mut()
            .spawn(WeldOutput {
                id: OutputId::new(1),
            })
            .id();
        app.world_mut().spawn(RendersOutput(output));
        let panel = SurfaceId::for_test(920);
        let popup = SurfaceId::for_test(921);
        for (surface, role) in [
            (
                panel,
                weld_client::ClientSurfaceRole::Layer(weld_client::LayerSurfaceState {
                    output: weld_client::ClientOutputId::new(1),
                    position: weld_client::LogicalPoint::new(0.0, 570.0),
                    layer: weld_client::DesktopLayer::Top,
                    keyboard: weld_client::LayerKeyboardInteractivity::None,
                    stack_index: 0,
                }),
            ),
            (
                popup,
                weld_client::ClientSurfaceRole::Popup(weld_client::PopupState {
                    owner: panel,
                    position: weld_client::LogicalPoint::new(25.0, -150.0),
                    stack_index: 1,
                }),
            ),
        ] {
            enqueue_surface_event(
                app.world_mut(),
                HostSurfaceEvent {
                    surface,
                    kind: HostSurfaceEventKind::Role(role),
                },
            );
            enqueue_surface_event(
                app.world_mut(),
                snapshot_event(surface, root_snapshot(Some([255; 4]))),
            );
        }
        for _ in 0..3 {
            app.update();
        }
        let roots = app
            .world_mut()
            .query::<(&SurfaceNode, &ChildOf)>()
            .iter(app.world())
            .map(|(node, parent)| (node.surface, parent.parent()))
            .collect::<HashMap<_, _>>();
        let panel_root = roots[&panel];
        let popup_root = roots[&popup];
        assert!(app.world().get::<SurfaceNode>(panel_root).is_none());
        assert_eq!(
            app.world()
                .get::<ChildOf>(popup_root)
                .expect("popup parent")
                .parent(),
            panel_root
        );
        assert_eq!(
            app.world()
                .get::<Node>(panel_root)
                .expect("panel position")
                .top,
            px(570.0)
        );
        assert_eq!(
            app.world()
                .get::<Node>(popup_root)
                .expect("popup position")
                .top,
            px(-150.0)
        );
        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(panel, root_snapshot(Some([0; 4]))),
        );
        app.update();
        app.update();
        assert_eq!(
            app.world()
                .get::<ChildOf>(popup_root)
                .expect("parent after redraw")
                .parent(),
            panel_root
        );
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface: panel,
                kind: HostSurfaceEventKind::Destroyed,
            },
        );
        app.update();
        assert!(app.world().get_entity(popup_root).is_err());
    }

    #[test]
    fn registered_source_provenance_reaches_toplevels_and_popups() {
        let mut app = test_app();
        let source = ClientSourceId::new(7);
        assert!(register_client_source(
            app.world_mut(),
            ClientSourceDescriptor::new(source, ClientProvenance::Relocated)
        ));
        let client = weld_client::ClientId::new(source, 1);
        let toplevel = SurfaceId::new(client, 1);
        let popup = SurfaceId::new(client, 2);
        register_window(&mut app, toplevel);
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface: popup,
                kind: HostSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Popup(
                    weld_client::PopupState {
                        owner: toplevel,
                        position: weld_client::LogicalPoint::new(0.0, 0.0),
                        stack_index: 1,
                    },
                )),
            },
        );

        app.update();

        let sources = app
            .world_mut()
            .query::<(&ClientSurface, &ClientSource)>()
            .iter(app.world())
            .map(|(surface, source)| (surface.surface, *source))
            .collect::<HashMap<_, _>>();
        assert_eq!(sources[&toplevel].provenance, ClientProvenance::Relocated);
        assert_eq!(sources[&popup].provenance, ClientProvenance::Relocated);
    }

    #[test]
    fn toplevel_parent_ingress_tracks_runtime_relationship_changes() {
        let mut app = test_app();
        let child = SurfaceId::for_test(4);
        let first_parent = SurfaceId::for_test(2);
        let second_parent = SurfaceId::for_test(3);
        register_window(&mut app, first_parent);
        register_window(&mut app, second_parent);
        register_window(&mut app, child);
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface: child,
                kind: HostSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Toplevel(
                    weld_client::ToplevelState {
                        parent: Some(first_parent),
                        decoration: WindowDecoration::ClientSide,
                        hints: Default::default(),
                    },
                )),
            },
        );
        app.update();
        let child_entity = app
            .world_mut()
            .query::<(Entity, &ClientToplevel)>()
            .iter(app.world())
            .find_map(|(entity, toplevel)| (toplevel.surface == child).then_some(entity))
            .expect("child toplevel should exist");
        assert_eq!(
            app.world().get::<ClientToplevelParent>(child_entity),
            Some(&ClientToplevelParent {
                surface: first_parent,
            })
        );

        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface: child,
                kind: HostSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Toplevel(
                    weld_client::ToplevelState {
                        parent: Some(second_parent),
                        decoration: WindowDecoration::ClientSide,
                        hints: Default::default(),
                    },
                )),
            },
        );
        app.update();
        assert_eq!(
            app.world().get::<ClientToplevelParent>(child_entity),
            Some(&ClientToplevelParent {
                surface: second_parent,
            })
        );

        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface: child,
                kind: HostSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Toplevel(
                    weld_client::ToplevelState {
                        parent: None,
                        decoration: WindowDecoration::ClientSide,
                        hints: Default::default(),
                    },
                )),
            },
        );
        app.update();
        assert!(
            app.world()
                .get::<ClientToplevelParent>(child_entity)
                .is_none()
        );
    }

    #[test]
    fn root_updates_reuse_the_bevy_image() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(7);
        register_window(&mut app, surface);
        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(Some([3, 2, 1, 255]))),
        );
        app.update();
        let first_handle = {
            let mut query = app.world_mut().query::<&SurfaceContent>();
            query
                .single(app.world())
                .expect("root image should exist")
                .root
                .image
                .clone()
        };

        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(Some([7, 6, 5, 255]))),
        );
        app.update();
        let mut query = app.world_mut().query::<&SurfaceContent>();
        let content = query
            .single(app.world())
            .expect("updated root should exist");
        assert_eq!(content.root.image, first_handle);
    }

    #[test]
    fn desktop_roles_render_without_becoming_toplevels_and_cannot_change_role() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(55);
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface,
                kind: HostSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Layer(
                    weld_client::LayerSurfaceState {
                        output: weld_client::ClientOutputId::new(1),
                        position: weld_client::LogicalPoint::new(0.0, 0.0),
                        layer: weld_client::DesktopLayer::Top,
                        keyboard: weld_client::LayerKeyboardInteractivity::None,
                        stack_index: 0,
                    },
                )),
            },
        );
        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(Some([1, 2, 3, 255]))),
        );
        app.update();
        assert_eq!(
            app.world_mut()
                .query::<&MappedSurface>()
                .iter(app.world())
                .count(),
            1
        );
        assert_eq!(
            app.world_mut()
                .query::<&ClientToplevel>()
                .iter(app.world())
                .count(),
            0
        );
        register_window(&mut app, surface);
        app.update();
        assert_eq!(
            app.world_mut()
                .query::<&ClientToplevel>()
                .iter(app.world())
                .count(),
            0
        );
        assert_eq!(
            app.world_mut()
                .query::<&crate::layer_shell::ClientLayerSurface>()
                .iter(app.world())
                .count(),
            1
        );
    }

    #[test]
    fn a_snapshot_waits_for_its_popup_role_without_becoming_a_window() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(8);
        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(Some([3, 2, 1, 255]))),
        );
        app.update();

        let mut windows = app.world_mut().query::<&ClientToplevel>();
        assert_eq!(windows.iter(app.world()).count(), 0);

        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface,
                kind: HostSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Popup(
                    weld_client::PopupState {
                        owner: SurfaceId::for_test(1),
                        position: weld_client::LogicalPoint::new(10.0, 20.0),
                        stack_index: 1,
                    },
                )),
            },
        );
        app.update();

        let mut popups = app
            .world_mut()
            .query::<(&ClientPopup, &MappedSurface, Option<&ClientDecorated>)>();
        let (popup, mapped, decoration) = popups
            .single(app.world())
            .expect("the queued popup snapshot should map after role registration");
        assert_eq!(popup.owner, SurfaceId::for_test(1));
        assert_eq!(mapped.logical_size, Vec2::ONE);
        assert!(decoration.is_none());
    }

    #[test]
    fn protocol_unmap_retains_copied_buffers_for_remapping() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(11);
        register_window(&mut app, surface);
        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(Some([3, 2, 1, 255]))),
        );
        app.update();
        let first_handle = {
            let mut query = app.world_mut().query::<&SurfaceContent>();
            query
                .single(app.world())
                .expect("mapped root should exist")
                .root
                .image
                .clone()
        };

        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(
                surface,
                SurfaceTreeSnapshot {
                    revision: None,
                    client_mapped: false,
                    alpha_mode: Default::default(),
                    root: None,
                    window_geometry: None,
                    overlays: Vec::new(),
                    inputs: Vec::new(),
                    buffers: vec![buffer(1, None)],
                },
            ),
        );
        app.update();
        assert!(!has_surface_frame(app.world()));
        assert!(
            app.world()
                .resource::<Assets<Image>>()
                .get(&first_handle)
                .is_some()
        );

        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(None)),
        );
        app.update();
        let mut query = app.world_mut().query::<&SurfaceContent>();
        let remapped = query.single(app.world()).expect("root should remap");
        assert_eq!(remapped.root.image, first_handle);
    }

    #[test]
    fn pre_role_state_preserves_unseen_pixels_and_drops_removed_layers() {
        let surface = SurfaceId::for_test(1);
        let mut registry = SurfaceRegistry::default();
        let mut first = root_snapshot(Some([1, 1, 1, 255]));
        first.buffers.push(buffer(2, Some([2, 2, 2, 255])));
        first.overlays.push(placement(2, Vec2::ZERO));
        queue_pending_snapshot(&mut registry, surface, first);

        let mut next = root_snapshot(None);
        next.buffers.push(buffer(3, Some([3, 3, 3, 255])));
        next.overlays.push(placement(3, Vec2::ZERO));
        queue_pending_snapshot(&mut registry, surface, next);

        let snapshot = &registry.pending_snapshots[&surface];
        assert_eq!(snapshot.buffers.len(), 2);
        assert_eq!(
            match &snapshot.buffers[0].content {
                SurfaceBufferContent::Pixels(pixels) => Some(pixels.as_slice()),
                _ => None,
            },
            Some([1, 1, 1, 255].as_slice())
        );
        assert_eq!(snapshot.buffers[1].layer, SurfaceLayerId::new(3));
    }

    #[test]
    fn pre_role_state_preserves_an_unseen_imported_render_image() {
        let surface = SurfaceId::for_test(1);
        let image = SurfaceRenderImage {
            import: ImportId::for_test(7),
            image: Handle::default(),
            encoding: SurfaceImageEncoding::EncodedPremultiplied,
            y_inverted: true,
            promoted: false,
        };
        let mut first = root_snapshot(None);
        first.buffers[0].content = SurfaceBufferContent::RenderImage(image.clone());
        let mut registry = SurfaceRegistry::default();
        queue_pending_snapshot(&mut registry, surface, first);
        queue_pending_snapshot(&mut registry, surface, root_snapshot(None));

        let snapshot = &registry.pending_snapshots[&surface];
        let SurfaceBufferContent::RenderImage(carried) = &snapshot.buffers[0].content else {
            panic!("the pending imported image should survive a retained update");
        };
        assert_eq!(carried, &image);
    }

    #[test]
    fn prepared_commits_preserve_admitted_mapping_transitions() {
        let surface = SurfaceId::for_test(1);
        let mut events = SurfaceEventQueue::default();
        for mapped in [true, false, true] {
            let mut snapshot = root_snapshot(None);
            snapshot.client_mapped = mapped;
            events.push(snapshot_event(surface, snapshot));
        }
        let mapped: Vec<_> = events
            .0
            .into_iter()
            .map(|event| {
                let HostSurfaceEventKind::Commit(snapshot) = event.kind else {
                    panic!("commit fixture");
                };
                snapshot.client_mapped
            })
            .collect();
        assert_eq!(mapped, [true, false, true]);
    }

    #[test]
    fn snapshot_validation_accepts_imported_images_but_checks_copied_pixel_lengths() {
        let mut imported = root_snapshot(None);
        imported.buffers[0].content = SurfaceBufferContent::RenderImage(SurfaceRenderImage {
            import: ImportId::for_test(8),
            image: Handle::default(),
            encoding: SurfaceImageEncoding::EncodedOpaque,
            y_inverted: false,
            promoted: false,
        });
        assert!(validate_snapshot(&imported));

        let mut malformed_copy = root_snapshot(None);
        malformed_copy.buffers[0].content = SurfaceBufferContent::Pixels(vec![0; 3]);
        assert!(!validate_snapshot(&malformed_copy));
    }

    #[test]
    fn a_pre_role_snapshot_keeps_its_dma_import_referenced() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(31);
        let import = ImportId::for_test(11);
        let mut snapshot = root_snapshot(None);
        snapshot.buffers[0].content = SurfaceBufferContent::RenderImage(SurfaceRenderImage {
            import,
            image: Handle::default(),
            encoding: SurfaceImageEncoding::EncodedOpaque,
            y_inverted: false,
            promoted: false,
        });
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot));
        app.update();

        assert_eq!(referenced_dmabuf_ids(app.world()), HashSet::from([import]));
    }

    #[test]
    fn a_content_only_commit_advances_commit_state_without_changing_surface_components() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(32);
        register_window(&mut app, surface);
        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(Some([1, 2, 3, 255]))),
        );
        app.update();
        let entity = app
            .world_mut()
            .query_filtered::<Entity, With<ClientSurface>>()
            .single(app.world())
            .expect("surface should exist");
        let content_tick = app
            .world()
            .entity(entity)
            .get_ref::<SurfaceContent>()
            .expect("surface content should exist")
            .last_changed();
        let mapped_tick = app
            .world()
            .entity(entity)
            .get_ref::<MappedSurface>()
            .expect("mapped state should exist")
            .last_changed();
        let revision = app
            .world()
            .resource::<SurfaceCommitRevisions>()
            .revision(surface);

        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(Some([4, 5, 6, 255]))),
        );
        app.update();

        assert_eq!(
            app.world()
                .entity(entity)
                .get_ref::<SurfaceContent>()
                .expect("surface content should remain")
                .last_changed(),
            content_tick
        );
        assert_eq!(
            app.world()
                .entity(entity)
                .get_ref::<MappedSurface>()
                .expect("mapped state should remain")
                .last_changed(),
            mapped_tick
        );
        assert_eq!(
            app.world()
                .resource::<SurfaceCommitRevisions>()
                .revision(surface),
            revision + 1
        );
    }

    #[test]
    fn uploaded_pixels_retain_identity_across_dmabuf_transitions() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(34);
        register_window(&mut app, surface);
        let uploaded = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(transparent_surface_image());
        let imported = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(transparent_surface_image());
        let pixels = || {
            let mut snapshot = root_snapshot(None);
            snapshot.buffers[0].content = SurfaceBufferContent::UploadedImage(uploaded.clone());
            snapshot
        };
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, pixels()));
        assert!(prepare_surface_events(app.world_mut()));
        app.update();
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, pixels()));
        assert!(!prepare_surface_events(app.world_mut()));

        let import = ImportId::for_test(42);
        let mut snapshot = pixels();
        let layer = snapshot.buffers[0].layer;
        snapshot.buffers[0].content = SurfaceBufferContent::RenderImage(SurfaceRenderImage {
            import,
            image: imported,
            encoding: SurfaceImageEncoding::EncodedOpaque,
            y_inverted: false,
            promoted: false,
        });
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot));
        prepare_surface_events(app.world_mut());
        let buffer = &app.world().resource::<SurfaceRegistry>().entries[&surface].buffers[&layer];
        assert_eq!(
            buffer.image, uploaded,
            "SHM remains the fallback before promotion"
        );
        assert!(
            app.world()
                .resource::<Assets<Image>>()
                .get(&uploaded)
                .is_some()
        );
        promote_dmabuf_sources(app.world_mut(), &[import]);
        assert!(
            app.world().resource::<SurfaceRegistry>().entries[&surface].buffers[&layer]
                .displayed_dmabuf
                .is_some()
        );

        enqueue_surface_event(app.world_mut(), snapshot_event(surface, pixels()));
        prepare_surface_events(app.world_mut());
        let buffer = &app.world().resource::<SurfaceRegistry>().entries[&surface].buffers[&layer];
        assert_eq!(buffer.image, uploaded);
        assert!(buffer.displayed_dmabuf.is_none() && buffer.pending_dmabuf.is_none());
        let mut translucent = pixels();
        translucent.buffers[0].opaque = false;
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, translucent));
        assert!(
            prepare_surface_events(app.world_mut()),
            "opacity changes still reach policy"
        );
    }

    #[test]
    fn imported_content_ingress_only_requests_policy_for_structural_changes() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(33);
        register_window(&mut app, surface);
        let image = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(transparent_surface_image());
        let snapshot = || {
            let mut snapshot = root_snapshot(None);
            snapshot.buffers[0].content = SurfaceBufferContent::RenderImage(SurfaceRenderImage {
                import: ImportId::for_test(12),
                image: image.clone(),
                encoding: SurfaceImageEncoding::EncodedOpaque,
                y_inverted: false,
                promoted: false,
            });
            snapshot
        };
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot()));
        assert!(prepare_surface_events(app.world_mut()));
        app.update();
        let revision = app
            .world()
            .resource::<SurfaceCommitRevisions>()
            .revision(surface);
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot()));
        assert!(!prepare_surface_events(app.world_mut()));
        assert_eq!(
            app.world()
                .resource::<SurfaceCommitRevisions>()
                .revision(surface),
            revision + 1
        );
        app.world_mut()
            .resource_mut::<SurfaceActionQueue>()
            .push(SurfaceAction::Resize {
                surface,
                layout: weld_client::ToplevelLayout::Tiled,
                logical_size: bevy::math::UVec2::ONE,
                resizing: false,
                fullscreen: false,
            });
        assert_eq!(take_surface_actions(app.world_mut()).len(), 1);
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot()));
        assert!(
            prepare_surface_events(app.world_mut()),
            "same-size resize acknowledgements reach policy"
        );
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot()));
        assert!(
            !prepare_surface_events(app.world_mut()),
            "resize observation is one-shot"
        );
        let mut resized = snapshot();
        resized.window_geometry.as_mut().expect("geometry").origin.x = 1.;
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, resized));
        assert!(
            prepare_surface_events(app.world_mut()),
            "geometry changes reach policy"
        );
        let mut unmapped = snapshot();
        unmapped.client_mapped = false;
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, unmapped));
        assert!(
            prepare_surface_events(app.world_mut()),
            "unmap reaches policy"
        );
        assert!(!prepare_surface_events(app.world_mut()));
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn diagnostic_roots_keep_displayed_images_until_promotion_and_drop_unmapped_roots() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(32);
        register_window(&mut app, surface);
        let first = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(transparent_surface_image());
        let second = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(transparent_surface_image());
        for (index, image) in [first.clone(), second.clone()].into_iter().enumerate() {
            let mut snapshot = root_snapshot(None);
            snapshot.buffers[0].content = SurfaceBufferContent::RenderImage(SurfaceRenderImage {
                import: ImportId::for_test(index as u64 + 1),
                image,
                encoding: SurfaceImageEncoding::EncodedOpaque,
                y_inverted: false,
                promoted: index == 0,
            });
            enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot));
            app.update();
            assert_eq!(benchmark_root_images(app.world()), [first.id()]);
        }
        promote_dmabuf_sources(app.world_mut(), &[ImportId::for_test(2)]);
        assert_eq!(benchmark_root_images(app.world()), [second.id()]);
        let earlier = SurfaceId::for_test(1);
        register_window(&mut app, earlier);
        let mut earlier_snapshot = root_snapshot(None);
        earlier_snapshot.buffers[0].content =
            SurfaceBufferContent::RenderImage(SurfaceRenderImage {
                import: ImportId::for_test(3),
                image: first.clone(),
                encoding: SurfaceImageEncoding::EncodedOpaque,
                y_inverted: false,
                promoted: true,
            });
        enqueue_surface_event(app.world_mut(), snapshot_event(earlier, earlier_snapshot));
        app.update();
        assert_eq!(
            benchmark_root_images(app.world()),
            [first.id(), second.id()]
        );
        let mut unmapped = root_snapshot(None);
        unmapped.client_mapped = false;
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, unmapped));
        app.update();
        assert_eq!(benchmark_root_images(app.world()), [first.id()]);
        enqueue_surface_event(
            app.world_mut(),
            HostSurfaceEvent {
                surface: earlier,
                kind: HostSurfaceEventKind::Destroyed,
            },
        );
        app.update();
        assert!(benchmark_root_images(app.world()).is_empty());
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn hidden_replacements_retire_old_imports_once_and_preserve_unchanged_layers() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(33);
        register_window(&mut app, surface);
        let mut snapshot = root_snapshot(None);
        snapshot.buffers.push(buffer(2, None));
        for (index, buffer) in snapshot.buffers.iter_mut().enumerate() {
            let image = app
                .world_mut()
                .resource_mut::<Assets<Image>>()
                .add(transparent_surface_image());
            buffer.content = SurfaceBufferContent::RenderImage(SurfaceRenderImage {
                import: ImportId::for_test(index as u64 + 1),
                image,
                encoding: SurfaceImageEncoding::EncodedOpaque,
                y_inverted: false,
                promoted: true,
            });
        }
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot));
        app.update();
        assert_eq!(referenced_dmabuf_ids(app.world()).len(), 2);
        let replaced = SurfaceLayerId::new(1);
        assert_eq!(
            retire_hidden_dmabuf_replacements(app.world_mut(), surface, [replaced].into_iter()),
            [replaced],
        );
        assert_eq!(
            referenced_dmabuf_ids(app.world()),
            HashSet::from([ImportId::for_test(2)])
        );
        assert!(
            retire_hidden_dmabuf_replacements(app.world_mut(), surface, [replaced].into_iter())
                .is_empty(),
            "later hidden commits need no further GPU retirement opportunity",
        );
        let registry = app.world().resource::<SurfaceRegistry>();
        let entry = registry
            .entries
            .get(&surface)
            .expect("surface remains mapped");
        assert_eq!(
            entry.buffers[&replaced].encoding,
            SurfaceImageEncoding::Unbound
        );
        assert!(app.world().get::<MappedSurface>(entry.entity).is_some());
    }

    #[test]
    fn cropped_opaque_mount_keeps_scaled_sampling_and_surface_local_input() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(73);
        register_window(&mut app, surface);
        let mount = app
            .world_mut()
            .spawn((
                SurfaceNode {
                    surface,
                    view: SurfaceView::WindowGeometry,
                },
                Node {
                    overflow: bevy::ui::Overflow::clip(),
                    ..Default::default()
                },
            ))
            .id();
        let mut snapshot = root_snapshot(None);
        snapshot.alpha_mode = SurfaceAlphaMode::Discarded;
        snapshot.root.as_mut().expect("root").view = SurfaceContentView {
            source_x: 0.0,
            source_y: 0.0,
            source_width: 200.0,
            source_height: 160.0,
            logical_width: 100.0,
            logical_height: 80.0,
        };
        snapshot.window_geometry = Some(SurfaceWindowGeometry {
            origin: Vec2::new(10.0, 5.0),
            view: SurfaceContentView {
                source_x: 20.0,
                source_y: 10.0,
                source_width: 160.0,
                source_height: 120.0,
                logical_width: 80.0,
                logical_height: 60.0,
            },
        });
        snapshot.buffers[0].width = 200;
        snapshot.buffers[0].height = 160;
        snapshot.buffers[0].content = SurfaceBufferContent::Pixels(vec![255; 200 * 160 * 4]);
        snapshot.inputs.push(SurfaceInputPlacement {
            layer: SurfaceLayerId::new(1),
            position: Vec2::ZERO,
            regions: vec![SurfaceInputRect {
                position: Vec2::new(10.0, 5.0),
                size: Vec2::new(80.0, 60.0),
            }],
        });
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot));
        app.update();
        let material = app
            .world()
            .get::<MaterialNode<SurfaceUiMaterial>>(mount)
            .expect("mount material");
        let parameters = app
            .world()
            .resource::<Assets<SurfaceUiMaterial>>()
            .get(&material.0)
            .expect("sampling parameters")
            .parameters;
        assert_eq!(parameters.source_rect, Vec4::new(20.0, 10.0, 160.0, 120.0));
        let (input, node) = app
            .world_mut()
            .query::<(&SurfaceInputNode, &Node)>()
            .single(app.world())
            .expect("one input region");
        assert_eq!(input.surface, surface);
        assert_eq!(input.local_origin, Vec2::new(10.0, 5.0));
        assert_eq!((node.left, node.top), (px(0.0), px(0.0)));
        assert_eq!((node.width, node.height), (px(80.0), px(60.0)));
    }

    #[test]
    fn overlays_reuse_entities_and_release_removed_assets() {
        let mut app = test_app();
        let surface = SurfaceId::for_test(29);
        register_window(&mut app, surface);
        app.world_mut().spawn((
            SurfaceNode {
                surface,
                view: SurfaceView::WindowGeometry,
            },
            Node::default(),
        ));
        let mut snapshot = root_snapshot(Some([1, 1, 1, 255]));
        snapshot.buffers.push(buffer(2, Some([2, 2, 2, 255])));
        snapshot.overlays.push(placement(2, Vec2::new(4.0, 5.0)));
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, snapshot));
        app.update();

        let first_overlay = {
            let mut query = app
                .world_mut()
                .query_filtered::<Entity, With<SurfaceOverlayNode>>();
            query.single(app.world()).expect("overlay should exist")
        };
        let overlay_image = app
            .world()
            .get::<MaterialNode<SurfaceUiMaterial>>(first_overlay)
            .and_then(|node| {
                app.world()
                    .resource::<Assets<SurfaceUiMaterial>>()
                    .get(&node.0)
            })
            .expect("overlay should own a surface material")
            .image
            .clone();

        let mut moved = root_snapshot(None);
        moved.buffers.push(buffer(2, None));
        moved.overlays.push(placement(2, Vec2::new(8.0, 9.0)));
        enqueue_surface_event(app.world_mut(), snapshot_event(surface, moved));
        app.update();
        let mut query = app
            .world_mut()
            .query_filtered::<Entity, With<SurfaceOverlayNode>>();
        assert_eq!(
            query.single(app.world()).expect("overlay should be reused"),
            first_overlay
        );

        enqueue_surface_event(
            app.world_mut(),
            snapshot_event(surface, root_snapshot(None)),
        );
        app.update();
        let mut query = app
            .world_mut()
            .query_filtered::<Entity, With<SurfaceOverlayNode>>();
        assert_eq!(query.iter(app.world()).count(), 0);
        assert!(
            app.world()
                .resource::<Assets<Image>>()
                .get(&overlay_image)
                .is_none()
        );
    }

    #[test]
    fn encoded_premultiplied_path_preserves_previous_linear_color_with_more_precision() {
        fn srgb_to_linear(channel: f32) -> f32 {
            if channel <= 0.04045 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        }

        fn old_linear(channel: u8, alpha: u8) -> f32 {
            if alpha == 0 {
                return 0.0;
            }
            let straight = (u32::from(channel) * 255 + u32::from(alpha) / 2) / u32::from(alpha);
            srgb_to_linear(straight.min(255) as f32 / 255.0)
        }

        fn encoded_linear(channel: u8, alpha: u8) -> f32 {
            if alpha == 0 {
                return 0.0;
            }
            srgb_to_linear((f32::from(channel) / f32::from(alpha)).min(1.0))
        }

        assert_eq!(old_linear(17, 85), encoded_linear(17, 85));
        for (channel, alpha) in [(25, 128), (50, 128), (75, 128), (1, 7), (1, 255)] {
            assert!((old_linear(channel, alpha) - encoded_linear(channel, alpha)).abs() < 0.004);
        }
    }
}
