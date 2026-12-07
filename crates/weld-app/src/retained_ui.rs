//! Reuses prepared UI geometry while scene dependencies remain unchanged.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use bevy::{
    app::{App, Inherited, Propagate},
    asset::{Asset, AssetEvent, AssetId},
    camera::{
        Camera, Camera2d, Camera3d, CameraOutputMode, ClearColor, ClearColorConfig,
        CompositingSpace, Hdr, ManualTextureViewHandle, RenderTarget, visibility::VisibleEntities,
    },
    color::LinearRgba,
    ecs::{
        change_detection::{DetectChanges, Tick},
        component::{Component, Components},
        entity::Entity,
        message::{MessageCursor, Messages},
        query::{Changed, Has, Or, QueryState, With, Without},
        resource::{IsResource, Resource},
        schedule::{
            IntoScheduleConfigs, Schedule, ScheduleCleanupPolicy, ScheduleLabel,
            SingleThreadedExecutor,
        },
        system::{Commands, Local, Query, Res, ResMut, SystemChangeTick},
        world::{EntityRef, World},
    },
    image::{Image, TextureAtlasLayout},
    math::UVec2,
    mesh::{Mesh2d, Mesh3d},
    picking::hover::PickingInteraction,
    render::{
        ExtractSchedule, Render, RenderApp, RenderStartup, RenderSystems,
        camera::{ExtractedCamera, SortedCameras},
        gpu_readback::Readback,
        render_asset::RenderAssets,
        render_phase::{TrackedRenderPass, ViewSortedRenderPhases},
        render_resource::{PipelineCache, TextureView},
        renderer::{RenderDevice, RenderQueue},
        sync_world::{RenderEntity, TemporaryRenderEntity},
        texture::{GpuImage, ManualTextureViews},
        view::{ExtractedView, RetainedViewEntity, ViewTarget, screenshot::Screenshot},
    },
    shader::Shader,
    sprite::Sprite,
    text::{ComputedTextBlock, Font, TextSpan},
    ui::{
        BorderColor, ComputedUiRenderTargetInfo, ComputedUiTargetCamera, Node, UiScale,
        widget::ViewportNode,
    },
    ui_render::{
        RenderUiSystems, TransparentUi, UiBatch, UiCameraView, UiViewTarget, clear_batches,
    },
};

/// Requests full preparation for custom rendering driven by external state or time.
///
/// Attach to an entity while its renderer requires preparation on every frame.
#[derive(Component, Default)]
pub struct ContinuousUiPreparation;

/// Controls retained UI presentation. Disable when installing a custom render pipeline.
#[derive(Resource)]
pub struct RetainedUiSettings {
    /// Reuse prepared drawing data and skip policy updates for stable content.
    pub enabled: bool,
}

/// Preparation counters for diagnostics and render-path validation.
#[derive(Resource, Default, Clone, Copy, Debug)]
pub struct RetainedUiStats {
    /// Frames submitted through full UI extraction and preparation.
    pub prepared_frames: u64,
    /// Frames submitted with retained UI batches.
    pub reused_frames: u64,
    /// Subset of `reused_frames` submitted directly on `wgpu` without running Bevy's `RenderApp`.
    pub native_replayed_frames: u64,
    /// Whether the latest frame selected full preparation.
    pub last_prepared: bool,
}

impl Default for RetainedUiSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Resource, Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
enum SceneDiff {
    #[default]
    Unchanged,
    /// Visual-only update (e.g. border color) extracted directly into the
    /// current frame's vertices without introducing assets or pipelines to settle.
    SinglePassRebuild,
    /// Structural, asset, resource, or continuous update requiring follow-up
    /// settling passes so newly spawned GPU assets and pipelines finish compiling.
    StructuralRebuild,
}

impl SceneDiff {
    fn escalate(&mut self, incoming: Self) {
        *self = (*self).max(incoming);
    }

    const fn is_dirty(self) -> bool {
        !matches!(self, Self::Unchanged)
    }

    const fn requires_settling(self) -> bool {
        matches!(self, Self::StructuralRebuild)
    }
}

/// Externally bound client-surface placeholder image IDs whose lifecycle is
/// managed by `SurfaceBindingCache` rather than Bevy UI extraction.
#[derive(Resource, Default)]
struct IgnoredImageAssets(HashSet<AssetId<Image>>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MainUiCheck {
    Skip,
    Run,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SettlementStatus {
    #[default]
    Settled,
    NeedsFollowUp,
}

impl SettlementStatus {
    pub(crate) const fn needs_follow_up(self) -> bool {
        matches!(self, Self::NeedsFollowUp)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PipelineReadiness {
    Ready,
    Waiting,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RenderDependencyObservation {
    images_tick: Option<Tick>,
    pipelines: PipelineReadiness,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderDependencyDelta {
    Stable,
    ImagesChanged,
    PipelinesWaiting,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SettleRemaining {
    OnePass,
    TwoPasses,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ModeChange {
    Unchanged,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreparationNeed {
    Reuse,
    Rebuild,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderReadiness {
    /// Newly added assets, pipelines, or structural UI changes still require
    /// follow-up full preparation passes before batches are safe to retain.
    Settling {
        images_tick: Option<Tick>,
        remaining: SettleRemaining,
    },
    /// Render-world images and pipelines match the retained UI batches.
    Ready { images_tick: Option<Tick> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderReadinessEvent {
    ExternalImagesSynced {
        before: Option<Tick>,
        after: Option<Tick>,
    },
    PrepareFrame {
        scene: SceneDiff,
        observation: RenderDependencyObservation,
        mode_change: ModeChange,
    },
}

impl RenderReadiness {
    const fn initial() -> Self {
        Self::Settling {
            images_tick: None,
            remaining: SettleRemaining::TwoPasses,
        }
    }

    const fn images_tick(self) -> Option<Tick> {
        match self {
            Self::Settling { images_tick, .. } | Self::Ready { images_tick } => images_tick,
        }
    }

    fn observe_delta(self, observation: RenderDependencyObservation) -> RenderDependencyDelta {
        if observation.pipelines == PipelineReadiness::Waiting {
            RenderDependencyDelta::PipelinesWaiting
        } else if observation.images_tick != self.images_tick() {
            RenderDependencyDelta::ImagesChanged
        } else {
            RenderDependencyDelta::Stable
        }
    }

    fn settlement_status(self, observation: RenderDependencyObservation) -> SettlementStatus {
        match (self, self.observe_delta(observation)) {
            (Self::Ready { .. }, RenderDependencyDelta::Stable) => SettlementStatus::Settled,
            _ => SettlementStatus::NeedsFollowUp,
        }
    }

    fn apply(&mut self, event: RenderReadinessEvent) -> PreparationNeed {
        match event {
            RenderReadinessEvent::ExternalImagesSynced { before, after } => {
                if self.images_tick() == before {
                    *self = match *self {
                        Self::Settling { remaining, .. } => Self::Settling {
                            images_tick: after,
                            remaining,
                        },
                        Self::Ready { .. } => Self::Ready { images_tick: after },
                    };
                }
                PreparationNeed::Reuse
            }
            RenderReadinessEvent::PrepareFrame {
                scene,
                observation,
                mode_change,
            } => {
                let delta = self.observe_delta(observation);
                let render_dirty =
                    delta != RenderDependencyDelta::Stable || mode_change == ModeChange::Changed;
                let reset_settling = scene.requires_settling() || render_dirty;
                let next_before_consume = if reset_settling {
                    Self::Settling {
                        images_tick: observation.images_tick,
                        remaining: SettleRemaining::TwoPasses,
                    }
                } else {
                    match *self {
                        Self::Settling { remaining, .. } => Self::Settling {
                            images_tick: observation.images_tick,
                            remaining,
                        },
                        Self::Ready { .. } => Self::Ready {
                            images_tick: observation.images_tick,
                        },
                    }
                };
                let need = match next_before_consume {
                    Self::Settling { .. } => PreparationNeed::Rebuild,
                    Self::Ready { .. } => {
                        if scene.is_dirty() {
                            PreparationNeed::Rebuild
                        } else {
                            PreparationNeed::Reuse
                        }
                    }
                };
                *self = match next_before_consume {
                    Self::Settling {
                        images_tick,
                        remaining: SettleRemaining::TwoPasses,
                    } => Self::Settling {
                        images_tick,
                        remaining: SettleRemaining::OnePass,
                    },
                    Self::Settling {
                        images_tick,
                        remaining: SettleRemaining::OnePass,
                    }
                    | Self::Ready { images_tick } => Self::Ready { images_tick },
                };
                need
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetainedUiMode {
    Disabled,
    Enabled,
}

impl RetainedUiMode {
    const fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrameExecution {
    Rebuild,
    Reuse,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderPassOutcome {
    NativeReplayed,
    RenderAppReused,
    Rebuilt,
}

#[derive(Resource, Clone, Copy, Debug, Eq, PartialEq)]
enum PreparedUi {
    /// Retained UI is disabled: rebuild and clear batches every frame.
    Bypass { readiness: RenderReadiness },
    /// Retained UI is enabled and this frame rebuilds and retains batches.
    RetainedRebuild { readiness: RenderReadiness },
    /// Retained UI is enabled and this frame reuses previously retained batches.
    RetainedReuse { readiness: RenderReadiness },
}

impl PreparedUi {
    const fn initial() -> Self {
        Self::Bypass {
            readiness: RenderReadiness::initial(),
        }
    }

    const fn reset_for_mode(mode: RetainedUiMode) -> Self {
        match mode {
            RetainedUiMode::Disabled => Self::Bypass {
                readiness: RenderReadiness::initial(),
            },
            RetainedUiMode::Enabled => Self::RetainedRebuild {
                readiness: RenderReadiness::initial(),
            },
        }
    }

    const fn mode(self) -> RetainedUiMode {
        match self {
            Self::Bypass { .. } => RetainedUiMode::Disabled,
            Self::RetainedRebuild { .. } | Self::RetainedReuse { .. } => RetainedUiMode::Enabled,
        }
    }

    const fn readiness(self) -> RenderReadiness {
        match self {
            Self::Bypass { readiness }
            | Self::RetainedRebuild { readiness }
            | Self::RetainedReuse { readiness } => readiness,
        }
    }

    fn readiness_mut(&mut self) -> &mut RenderReadiness {
        match self {
            Self::Bypass { readiness }
            | Self::RetainedRebuild { readiness }
            | Self::RetainedReuse { readiness } => readiness,
        }
    }

    const fn needs_preparation(self) -> bool {
        matches!(self, Self::Bypass { .. } | Self::RetainedRebuild { .. })
    }

    const fn retains_preparation(self) -> bool {
        matches!(self, Self::RetainedRebuild { .. })
    }

    const fn clears_batches(self) -> bool {
        matches!(self, Self::Bypass { .. })
    }

    fn sync_external_images(&mut self, before: Option<Tick>, after: Option<Tick>) {
        self.readiness_mut()
            .apply(RenderReadinessEvent::ExternalImagesSynced { before, after });
    }

    fn prepare_frame(
        &mut self,
        mode: RetainedUiMode,
        scene: SceneDiff,
        observation: RenderDependencyObservation,
    ) -> FrameExecution {
        let mode_change = if self.mode() == mode {
            ModeChange::Unchanged
        } else {
            ModeChange::Changed
        };
        let mut readiness = self.readiness();
        let need = readiness.apply(RenderReadinessEvent::PrepareFrame {
            scene,
            observation,
            mode_change,
        });
        match (mode, need) {
            (RetainedUiMode::Disabled, _) => {
                *self = Self::Bypass { readiness };
                FrameExecution::Rebuild
            }
            (RetainedUiMode::Enabled, PreparationNeed::Rebuild) => {
                *self = Self::RetainedRebuild { readiness };
                FrameExecution::Rebuild
            }
            (RetainedUiMode::Enabled, PreparationNeed::Reuse) => {
                *self = Self::RetainedReuse { readiness };
                FrameExecution::Reuse
            }
        }
    }
}

fn observe_render_dependencies(world: &World) -> RenderDependencyObservation {
    let images_tick = world
        .get_resource_ref::<RenderAssets<GpuImage>>()
        .map(|images| images.last_changed());
    let pipelines = if world
        .get_resource::<PipelineCache>()
        .is_some_and(|cache| cache.waiting_pipelines().next().is_some())
    {
        PipelineReadiness::Waiting
    } else {
        PipelineReadiness::Ready
    };
    RenderDependencyObservation {
        images_tick,
        pipelines,
    }
}

#[derive(Component)]
struct RetainedRenderEntity;

#[derive(ScheduleLabel, Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct CheckUiChanges;

pub(crate) fn install(app: &mut App) {
    let mut check = Schedule::new(CheckUiChanges);
    check.set_executor(SingleThreadedExecutor::new());
    check.add_systems((
        detect_components,
        detect_image_assets,
        detect_assets::<Shader>,
        detect_assets::<Font>,
        detect_assets::<TextureAtlasLayout>,
        detect_resource::<UiScale>,
        detect_resource::<ClearColor>,
    ));
    app.init_resource::<RetainedUiSettings>()
        .init_resource::<SceneDiff>()
        .init_resource::<IgnoredImageAssets>()
        .init_resource::<RetainedUiStats>()
        .add_schedule(check);
    let replay_state = NativeReplayState::new(app.world_mut());
    app.insert_resource(replay_state);
    let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
        return;
    };
    render_app.insert_resource(PreparedUi::initial());
    for set in [
        RenderUiSystems::ExtractChanges,
        RenderUiSystems::ExtractCameraViews,
        RenderUiSystems::ExtractBoxShadows,
        RenderUiSystems::ExtractBackgrounds,
        RenderUiSystems::ExtractImages,
        RenderUiSystems::ExtractTextureSlice,
        RenderUiSystems::ExtractBorders,
        RenderUiSystems::ExtractViewportNodes,
        RenderUiSystems::ExtractTextBackgrounds,
        RenderUiSystems::ExtractTextShadows,
        RenderUiSystems::ExtractText,
        RenderUiSystems::ExtractCursor,
        RenderUiSystems::ExtractDebug,
        RenderUiSystems::ExtractGradient,
        RenderUiSystems::ExtractInlineImages,
    ] {
        render_app.configure_sets(ExtractSchedule, set.run_if(needs_preparation));
    }
    for set in [
        RenderSystems::Queue,
        RenderSystems::PhaseSort,
        RenderSystems::PrepareBindGroups,
    ] {
        render_app.configure_sets(Render, set.run_if(needs_preparation));
    }
    render_app
        .add_systems(RenderStartup, reset_renderer)
        .add_systems(
            Render,
            retain_entities
                .after(RenderSystems::Render)
                .before(RenderSystems::PostCleanup)
                .run_if(retains_preparation),
        );
}

pub(crate) fn watch_asset<A: Asset>(app: &mut App) {
    app.add_systems(CheckUiChanges, detect_assets::<A>);
}

/// Preserve UI draw batches across content-only frames, rebuilding them with the scene.
pub(crate) fn configure_batch_cleanup(app: &mut App) -> Result<()> {
    let render = app
        .get_sub_app_mut(RenderApp)
        .context("UI batch retention requires RenderApp")?;
    render
        .world_mut()
        .try_schedule_scope(Render, |world, schedule| -> Result<()> {
            let removed = schedule
                .remove_systems_in_set(
                    clear_batches,
                    world,
                    ScheduleCleanupPolicy::RemoveSystemsOnly,
                )
                .context("replace UI batch cleanup")?;
            ensure!(removed == 1, "expected one Bevy UI batch cleanup system");
            schedule.add_systems(
                clear_batches
                    .in_set(RenderSystems::Cleanup)
                    .run_if(|state: Res<PreparedUi>| state.clears_batches()),
            );
            Ok(())
        })
        .context("configure UI batch cleanup schedule")??;
    Ok(())
}

pub(crate) fn ignore_external_image_asset(world: &mut World, id: AssetId<Image>) {
    if let Some(mut ignored) = world.get_resource_mut::<IgnoredImageAssets>() {
        ignored.0.insert(id);
    }
}

/// Syncs `PreparedUi`'s GPU-image baseline across external DMA-BUF installs or
/// prunes so client buffer rotations do not force full UI rebuilds.
pub(crate) fn acknowledge_external_gpu_images(app: &mut App, before: Option<Tick>) {
    let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
        return;
    };
    let after = render_app
        .world()
        .get_resource_ref::<RenderAssets<GpuImage>>()
        .map(|images| images.last_changed());
    if let Some(mut state) = render_app.world_mut().get_resource_mut::<PreparedUi>() {
        state.sync_external_images(before, after);
    }
}

fn detect_image_assets(
    messages: Option<Res<Messages<AssetEvent<Image>>>>,
    mut cursor: Local<MessageCursor<AssetEvent<Image>>>,
    mut ignored: Option<ResMut<IgnoredImageAssets>>,
    mut diff: ResMut<SceneDiff>,
) {
    let Some(messages) = messages else {
        return;
    };
    if cursor.missed_messages(&messages) > 0 {
        diff.escalate(SceneDiff::StructuralRebuild);
        tracing::trace!(target: "weld_render_cache", asset = std::any::type_name::<Image>(), "UI asset events overflowed");
    }
    for event in cursor.read(&messages) {
        let (id, removed) = match *event {
            AssetEvent::Added { id }
            | AssetEvent::Modified { id }
            | AssetEvent::LoadedWithDependencies { id } => (id, false),
            AssetEvent::Removed { id } => (id, true),
            AssetEvent::Unused { .. } => continue,
        };
        let external = ignored.as_mut().is_some_and(|ignored| {
            if removed {
                ignored.0.remove(&id)
            } else {
                ignored.0.contains(&id)
            }
        });
        if external {
            continue;
        }
        diff.escalate(SceneDiff::StructuralRebuild);
        tracing::trace!(target: "weld_render_cache", asset = std::any::type_name::<Image>(), "UI asset changed");
    }
}

fn detect_assets<A: Asset>(
    messages: Option<Res<Messages<AssetEvent<A>>>>,
    mut cursor: Local<MessageCursor<AssetEvent<A>>>,
    mut diff: ResMut<SceneDiff>,
) {
    if let Some(messages) = messages {
        if cursor.len(&messages) > 0 || cursor.missed_messages(&messages) > 0 {
            diff.escalate(SceneDiff::StructuralRebuild);
            tracing::trace!(target: "weld_render_cache", asset = std::any::type_name::<A>(), "UI asset changed");
        }
        cursor.clear(&messages);
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum ResourcePresence {
    #[default]
    Absent,
    Present,
}

fn detect_resource<R: Resource>(
    resource: Option<Res<R>>,
    mut presence: Local<ResourcePresence>,
    mut diff: ResMut<SceneDiff>,
) {
    let current = if resource.is_some() {
        ResourcePresence::Present
    } else {
        ResourcePresence::Absent
    };
    if resource.as_ref().is_some_and(|value| value.is_changed()) || current != *presence {
        diff.escalate(SceneDiff::StructuralRebuild);
        tracing::trace!(target: "weld_render_cache", resource = std::any::type_name::<R>(), "UI dependency changed");
    }
    *presence = current;
}

type VisualEntities<'w, 's> = Query<
    'w,
    's,
    EntityRef<'static>,
    (
        Or<(With<Node>, With<Camera>, With<TextSpan>)>,
        Without<IsResource>,
    ),
>;

type ContinuousRender = Or<(
    With<ContinuousUiPreparation>,
    With<Camera3d>,
    With<ViewportNode>,
    With<Mesh2d>,
    With<Mesh3d>,
    With<Sprite>,
)>;

/// Cached main-world queries used across host frames by [`crate::AppShell`].
pub(crate) struct RetainedUiReaders {
    continuous: QueryState<(), ContinuousRender>,
    pending_text: QueryState<&'static ComputedTextBlock, Changed<ComputedTextBlock>>,
}

impl RetainedUiReaders {
    pub(crate) fn new(world: &mut World) -> Self {
        Self {
            continuous: world.query_filtered::<(), ContinuousRender>(),
            pending_text: world.query_filtered::<&ComputedTextBlock, Changed<ComputedTextBlock>>(),
        }
    }

    pub(crate) fn requires_main_update(&mut self, world: &mut World) -> bool {
        if !world.resource::<RetainedUiSettings>().enabled {
            return true;
        }
        self.continuous.iter(world).next().is_some()
    }

    pub(crate) fn has_pending_text_layout(&mut self, world: &mut World) -> bool {
        self.pending_text
            .iter(world)
            .any(|block| block.needs_rerender(false, false))
    }
}

fn detect_components(
    entities: VisualEntities,
    components: &Components,
    ticks: SystemChangeTick,
    mut counts: Local<(usize, usize)>,
    mut diff: ResMut<SceneDiff>,
    continuous: Query<(), ContinuousRender>,
) {
    // Bevy rewrites propagation intermediates every update. Their final computed
    // components carry meaningful change ticks. UI extraction uses its own stack;
    // VisibleEntities is the mesh/sprite visibility list, rebuilt each update.
    let intermediates = [
        components.component_id::<VisibleEntities>(),
        components.component_id::<PickingInteraction>(),
        components.component_id::<Propagate<ComputedUiTargetCamera>>(),
        components.component_id::<Inherited<ComputedUiTargetCamera>>(),
        components.component_id::<Propagate<ComputedUiRenderTargetInfo>>(),
        components.component_id::<Inherited<ComputedUiRenderTargetInfo>>(),
    ];
    let border_color = components.component_id::<BorderColor>();
    let mut current = (0, 0);
    for entity in &entities {
        current.0 += 1;
        for &component in entity.archetype().components() {
            current.1 += 1;
            if intermediates.contains(&Some(component)) {
                continue;
            }
            if entity
                .get_change_ticks_by_id(component)
                .is_some_and(|change| change.is_changed(ticks.last_run(), ticks.this_run()))
            {
                // Border colors are extracted directly into the current frame's
                // vertices. They introduce no assets or pipelines to settle.
                let next = if Some(component) == border_color {
                    SceneDiff::SinglePassRebuild
                } else {
                    SceneDiff::StructuralRebuild
                };
                diff.escalate(next);
                tracing::trace!(target: "weld_render_cache", component = ?components.get_info(component).map(|info| info.name()), "UI dependency changed");
            }
        }
    }
    if current != *counts || !continuous.is_empty() {
        diff.escalate(SceneDiff::StructuralRebuild);
        tracing::trace!(target: "weld_render_cache", structural = (current != *counts), continuous = !continuous.is_empty(), "UI preparation requirement");
    }
    *counts = current;
}

fn needs_preparation(state: Res<PreparedUi>) -> bool {
    state.needs_preparation()
}

fn retains_preparation(state: Res<PreparedUi>) -> bool {
    state.retains_preparation()
}

fn retain_entities(mut commands: Commands, entities: Query<Entity, With<TemporaryRenderEntity>>) {
    for entity in &entities {
        commands
            .entity(entity)
            .remove::<TemporaryRenderEntity>()
            .insert(RetainedRenderEntity);
    }
}

#[cfg(test)]
pub(crate) fn has_pending_text_layout(world: &mut World) -> bool {
    RetainedUiReaders::new(world).has_pending_text_layout(world)
}

pub(crate) fn settlement_status(app: &App) -> SettlementStatus {
    let Some(render_app) = app.get_sub_app(RenderApp) else {
        return SettlementStatus::Settled;
    };
    let world = render_app.world();
    let Some(state) = world.get_resource::<PreparedUi>() else {
        return SettlementStatus::Settled;
    };
    state
        .readiness()
        .settlement_status(observe_render_dependencies(world))
}

fn retire_entities(world: &mut World) {
    let mut query = world.query_filtered::<Entity, With<RetainedRenderEntity>>();
    let mut entities: Vec<_> = query.iter(world).collect();
    entities.sort_unstable_by_key(|entity| entity.index());
    for entity in entities.into_iter().rev() {
        world.despawn(entity);
    }
    // Persistent Bevy 0.20 ExtractedUiNodes entities carry UiBatch across
    // retained frames while clear_batches is suppressed. Strip stale batches
    // before every rebuild so shifted batch boundaries cannot leave orphan
    // UiBatch components behind.
    let mut batches = world.query_filtered::<Entity, With<UiBatch>>();
    let batched: Vec<_> = batches.iter(world).collect();
    for entity in batched {
        world.entity_mut(entity).remove::<UiBatch>();
    }
}

fn reset_renderer(world: &mut World) {
    retire_entities(world);
    let mode = world.resource::<PreparedUi>().mode();
    world.insert_resource(PreparedUi::reset_for_mode(mode));
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn render(app: &mut App) -> Result<()> {
    let _ = render_with_main_check(app, MainUiCheck::Run)?;
    Ok(())
}

type ReplayCameraQuery = (
    &'static Camera,
    &'static RenderTarget,
    Option<&'static RenderEntity>,
    Option<&'static Hdr>,
    Option<&'static CompositingSpace>,
    Has<Camera2d>,
);

struct ReplayTarget {
    handle: ManualTextureViewHandle,
    render_camera: Entity,
    out_view: TextureView,
    out_size: UVec2,
    out_format: wgpu::TextureFormat,
    clear_color: wgpu::Color,
}

#[derive(Resource)]
struct NativeReplayState {
    continuous: QueryState<(), ContinuousRender>,
    readbacks: QueryState<(), Or<(With<Screenshot>, With<Readback>)>>,
    cameras: QueryState<ReplayCameraQuery>,
    targets: Vec<ReplayTarget>,
    resolved_views: Vec<(Entity, RetainedViewEntity)>,
}

impl NativeReplayState {
    fn new(world: &mut World) -> Self {
        Self {
            continuous: world.query_filtered::<(), ContinuousRender>(),
            readbacks: world.query_filtered::<(), Or<(With<Screenshot>, With<Readback>)>>(),
            cameras: world.query::<ReplayCameraQuery>(),
            targets: Vec::with_capacity(4),
            resolved_views: Vec::with_capacity(4),
        }
    }
}

fn try_replay_prepared_ui(app: &mut App) -> bool {
    if tracing::enabled!(target: "weld_render_state", tracing::Level::DEBUG) {
        return false;
    }
    if !app.world().contains_resource::<NativeReplayState>()
        || !app.world().contains_resource::<ManualTextureViews>()
    {
        return false;
    }
    let Some(mut state) = app.world_mut().remove_resource::<NativeReplayState>() else {
        return false;
    };
    let replayed = replay_prepared_ui_with_state(app, &mut state);
    app.world_mut().insert_resource(state);
    replayed
}

fn replay_prepared_ui_with_state(app: &mut App, state: &mut NativeReplayState) -> bool {
    state.targets.clear();
    state.resolved_views.clear();

    {
        let main_world = app.world();
        if state.continuous.iter(main_world).next().is_some()
            || state.readbacks.iter(main_world).next().is_some()
        {
            return false;
        }
        let default_clear = main_world
            .get_resource::<ClearColor>()
            .map(|clear| clear.0)
            .unwrap_or_else(|| ClearColor::default().0);
        let manual_views = main_world.resource::<ManualTextureViews>();
        for (camera, render_target, render_entity, hdr, compositing_space, is_2d) in
            state.cameras.iter(main_world)
        {
            if !camera.is_active {
                continue;
            }
            if !is_2d
                || hdr.is_some()
                || !matches!(compositing_space, None | Some(CompositingSpace::Linear))
            {
                return false;
            }
            let RenderTarget::TextureView(handle) = *render_target else {
                return false;
            };
            if state
                .targets
                .iter()
                .any(|existing| existing.handle == handle)
            {
                return false;
            }
            let CameraOutputMode::Write {
                blend_state: None, ..
            } = camera.output_mode
            else {
                return false;
            };
            let clear_color = match camera.clear_color {
                ClearColorConfig::Default => LinearRgba::from(default_clear).into(),
                ClearColorConfig::Custom(color) => LinearRgba::from(color).into(),
                ClearColorConfig::None => return false,
            };
            let Some(render_camera) = render_entity.map(RenderEntity::id) else {
                return false;
            };
            let Some(manual_view) = manual_views.get(&handle) else {
                return false;
            };
            state.targets.push(ReplayTarget {
                handle,
                render_camera,
                out_view: manual_view.texture_view.clone(),
                out_size: manual_view.size,
                out_format: manual_view.view_format,
                clear_color,
            });
        }
    }
    if state.targets.is_empty() {
        return false;
    }

    let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
        return false;
    };
    let render_world = render_app.world_mut();
    if !crate::surface_impl::prepare_surface_bindings_direct(render_world) {
        return false;
    }

    let Some(sorted_cameras) = render_world.get_resource::<SortedCameras>() else {
        return false;
    };
    if sorted_cameras.0.len() != state.targets.len() {
        return false;
    }
    let (Some(pipeline_cache), Some(transparent_phases)) = (
        render_world.get_resource::<PipelineCache>(),
        render_world.get_resource::<ViewSortedRenderPhases<TransparentUi>>(),
    ) else {
        return false;
    };

    for target in &state.targets {
        let Ok(camera_ref) = render_world.get_entity(target.render_camera) else {
            return false;
        };
        let (Some(extracted_camera), Some(view_target), Some(ui_camera_view)) = (
            camera_ref.get::<ExtractedCamera>(),
            camera_ref.get::<ViewTarget>(),
            camera_ref.get::<UiCameraView>(),
        ) else {
            return false;
        };
        if extracted_camera.hdr
            || extracted_camera.viewport.is_some()
            || extracted_camera.physical_target_size != Some(target.out_size)
            || view_target.main_texture_format() != target.out_format
        {
            return false;
        }
        let Ok(ui_view_ref) = render_world.get_entity(ui_camera_view.0) else {
            return false;
        };
        let (Some(extracted_view), Some(ui_view_target)) = (
            ui_view_ref.get::<ExtractedView>(),
            ui_view_ref.get::<UiViewTarget>(),
        ) else {
            return false;
        };
        if ui_view_target.0 != target.render_camera {
            return false;
        }
        let Some(phase) = transparent_phases.get(&extracted_view.retained_view_entity) else {
            return false;
        };
        if phase
            .items
            .values()
            .any(|item| pipeline_cache.get_render_pipeline(item.pipeline).is_none())
        {
            return false;
        }
        state
            .resolved_views
            .push((ui_camera_view.0, extracted_view.retained_view_entity));
    }

    let _replay_span = tracing::trace_span!(
        target: crate::PROFILE_TARGET,
        "weld_native_retained_ui_replay"
    )
    .entered();
    let render_device = render_world.resource::<RenderDevice>();
    let mut encoder = render_device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("weld native retained ui replay"),
    });
    for (target, &(ui_view_entity, retained_view_entity)) in
        state.targets.iter().zip(&state.resolved_views)
    {
        let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("weld native retained ui"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &target.out_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(target.clear_color),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let mut tracked_pass = TrackedRenderPass::new(render_device, pass);
        let Some(phase) = transparent_phases.get(&retained_view_entity) else {
            return false;
        };
        if !phase.items.is_empty()
            && let Err(error) = phase.render(&mut tracked_pass, render_world, ui_view_entity)
        {
            tracing::warn!(
                ?error,
                "native retained UI replay failed; falling back to RenderApp"
            );
            return false;
        }
    }
    render_world
        .resource::<RenderQueue>()
        .submit([encoder.finish()]);
    true
}

pub(crate) fn render_with_main_check(
    app: &mut App,
    check_main_world: MainUiCheck,
) -> Result<SettlementStatus> {
    let scene = match check_main_world {
        MainUiCheck::Run => {
            app.world_mut().run_schedule(CheckUiChanges);
            std::mem::take(&mut *app.world_mut().resource_mut::<SceneDiff>())
        }
        MainUiCheck::Skip => SceneDiff::Unchanged,
    };
    let mode = RetainedUiMode::from_enabled(app.world().resource::<RetainedUiSettings>().enabled);
    let render_app = app
        .get_sub_app_mut(RenderApp)
        .context("retained UI requires RenderApp")?;
    let observation = observe_render_dependencies(render_app.world());
    let delta = render_app
        .world()
        .resource::<PreparedUi>()
        .readiness()
        .observe_delta(observation);
    tracing::trace!(
        target: "weld_render_cache",
        ?scene,
        ?delta,
        ?mode,
        "UI render dependencies"
    );
    let execution = render_app
        .world_mut()
        .resource_mut::<PreparedUi>()
        .prepare_frame(mode, scene, observation);
    if execution == FrameExecution::Rebuild {
        retire_entities(render_app.world_mut());
    }
    tracing::trace!(target: "weld_render_cache", ?execution, ?scene, "UI preparation decision");
    let outcome = match execution {
        FrameExecution::Reuse if try_replay_prepared_ui(app) => RenderPassOutcome::NativeReplayed,
        FrameExecution::Reuse | FrameExecution::Rebuild => {
            app.update_sub_app_by_label(RenderApp);
            if app
                .sub_app(RenderApp)
                .world()
                .resource::<PreparedUi>()
                .needs_preparation()
            {
                RenderPassOutcome::Rebuilt
            } else {
                RenderPassOutcome::RenderAppReused
            }
        }
    };
    let mut stats = app.world_mut().resource_mut::<RetainedUiStats>();
    match outcome {
        RenderPassOutcome::Rebuilt => {
            stats.last_prepared = true;
            stats.prepared_frames = stats.prepared_frames.saturating_add(1);
        }
        RenderPassOutcome::RenderAppReused => {
            stats.last_prepared = false;
            stats.reused_frames = stats.reused_frames.saturating_add(1);
        }
        RenderPassOutcome::NativeReplayed => {
            stats.last_prepared = false;
            stats.reused_frames = stats.reused_frames.saturating_add(1);
            stats.native_replayed_frames = stats.native_replayed_frames.saturating_add(1);
        }
    }
    if check_main_world == MainUiCheck::Run {
        app.world_mut().clear_trackers();
    }
    Ok(settlement_status(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::color::Color;

    #[derive(Component)]
    struct Style(u8);

    #[test]
    fn border_recolor_preserves_asset_and_structure_settlement() {
        let mut app = App::new();
        app.init_resource::<SceneDiff>()
            .init_resource::<Messages<AssetEvent<Image>>>()
            .add_systems(CheckUiChanges, (detect_components, detect_assets::<Image>));
        let entity = app
            .world_mut()
            .spawn((Node::default(), BorderColor::default()))
            .id();
        assert!(check(&mut app));
        app.world_mut()
            .get_mut::<BorderColor>(entity)
            .expect("border")
            .set_all(Color::srgb(1., 0., 0.));
        app.world_mut().run_schedule(CheckUiChanges);
        let diff = std::mem::take(&mut *app.world_mut().resource_mut::<SceneDiff>());
        assert_eq!(diff, SceneDiff::SinglePassRebuild);

        app.world_mut()
            .get_mut::<BorderColor>(entity)
            .expect("border")
            .set_all(Color::srgb(0., 1., 0.));
        app.world_mut()
            .resource_mut::<Messages<AssetEvent<Image>>>()
            .write(AssetEvent::Modified {
                id: Default::default(),
            });
        app.world_mut().run_schedule(CheckUiChanges);
        let diff = std::mem::take(&mut *app.world_mut().resource_mut::<SceneDiff>());
        assert_eq!(diff, SceneDiff::StructuralRebuild);

        app.world_mut().entity_mut(entity).remove::<BorderColor>();
        app.world_mut().run_schedule(CheckUiChanges);
        let diff = *app.world().resource::<SceneDiff>();
        assert_eq!(diff, SceneDiff::StructuralRebuild);
    }

    #[test]
    fn expired_asset_events_still_invalidate_the_cached_scene() {
        let mut app = App::new();
        app.init_resource::<SceneDiff>()
            .init_resource::<Messages<AssetEvent<Image>>>()
            .add_systems(CheckUiChanges, detect_assets::<Image>);
        assert!(!check(&mut app));
        {
            let mut messages = app
                .world_mut()
                .resource_mut::<Messages<AssetEvent<Image>>>();
            messages.write(AssetEvent::Modified {
                id: Default::default(),
            });
            for _ in 0..5 {
                messages.update();
            }
        }
        assert!(check(&mut app));
        assert!(!check(&mut app));
    }

    fn check(app: &mut App) -> bool {
        app.world_mut().run_schedule(CheckUiChanges);
        let diff = std::mem::take(&mut *app.world_mut().resource_mut::<SceneDiff>());
        app.world_mut().clear_trackers();
        diff.is_dirty()
    }

    #[test]
    fn detects_style_and_removals_across_multiple_main_updates() {
        let mut app = App::new();
        app.init_resource::<SceneDiff>()
            .add_systems(CheckUiChanges, detect_components);
        let entity = app.world_mut().spawn((Node::default(), Style(0))).id();
        assert!(check(&mut app));
        assert!(!check(&mut app));
        app.world_mut().get_mut::<Style>(entity).expect("style").0 = 1;
        assert!(check(&mut app));
        assert!(!check(&mut app));
        app.world_mut().entity_mut(entity).remove::<Style>();
        for _ in 0..5 {
            app.world_mut().clear_trackers();
        }
        assert!(check(&mut app));
        assert!(!check(&mut app));
        app.world_mut().entity_mut(entity).despawn();
        app.world_mut().spawn(Node::default());
        assert!(
            check(&mut app),
            "replacement is detected even when entity counts match"
        );
        assert!(!check(&mut app));
    }

    #[test]
    fn retired_batches_leave_persistent_entities_alive() {
        let mut world = World::new();
        let transient = world.spawn(TemporaryRenderEntity::default()).id();
        let persistent = world
            .spawn(UiBatch {
                range: 0..6,
                image: Default::default(),
            })
            .id();
        let mut schedule = Schedule::default();
        schedule.add_systems(retain_entities);
        schedule.run(&mut world);
        assert!(world.get::<TemporaryRenderEntity>(transient).is_none());
        assert!(world.get::<RetainedRenderEntity>(transient).is_some());
        retire_entities(&mut world);
        assert!(world.get_entity(transient).is_err());
        assert!(world.get_entity(persistent).is_ok());
        assert!(
            world.get::<UiBatch>(persistent).is_none(),
            "rebuilds must strip stale UiBatch from persistent ExtractedUiNodes entities"
        );
    }

    #[test]
    fn detects_pending_text_layout_retries() {
        let mut world = World::new();
        assert!(!has_pending_text_layout(&mut world));
        // Newly spawned ComputedTextBlock defaults to needs_rerender = true.
        world.spawn(ComputedTextBlock::default());
        assert!(has_pending_text_layout(&mut world));
        world.clear_trackers();
        assert!(
            !has_pending_text_layout(&mut world),
            "unchanged failed text must not spin forever"
        );
    }

    #[test]
    fn hover_picking_interaction_does_not_invalidate_retained_ui() {
        let mut app = App::new();
        app.init_resource::<SceneDiff>()
            .add_systems(CheckUiChanges, detect_components);
        let entity = app
            .world_mut()
            .spawn((Node::default(), PickingInteraction::None))
            .id();
        assert!(check(&mut app));
        assert!(!check(&mut app));
        *app.world_mut()
            .get_mut::<PickingInteraction>(entity)
            .expect("picking interaction") = PickingInteraction::Hovered;
        assert!(
            !check(&mut app),
            "hover transitions alone must not invalidate retained UI"
        );
        *app.world_mut()
            .get_mut::<PickingInteraction>(entity)
            .expect("picking interaction") = PickingInteraction::Pressed;
        assert!(
            !check(&mut app),
            "press transitions alone must not invalidate retained UI"
        );
    }

    #[test]
    fn ignored_external_image_assets_do_not_invalidate_retained_ui() {
        use bevy::asset::{AssetApp, AssetPlugin, Assets, RenderAssetUsages};

        let mut app = App::new();
        app.add_plugins((bevy::app::TaskPoolPlugin::default(), AssetPlugin::default()))
            .init_asset::<Image>()
            .init_resource::<SceneDiff>()
            .init_resource::<IgnoredImageAssets>()
            .add_systems(CheckUiChanges, detect_image_assets);

        let placeholder = Image::new_uninit(
            wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            wgpu::TextureDimension::D2,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::MAIN_WORLD,
        );
        let handle = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(placeholder);
        ignore_external_image_asset(app.world_mut(), handle.id());

        app.update();
        assert!(
            !check(&mut app),
            "ignored DMA-BUF placeholder creation must not invalidate retained UI"
        );

        let id = handle.id();
        app.world_mut().resource_mut::<Assets<Image>>().remove(id);
        drop(handle);
        app.update();
        assert!(
            !check(&mut app),
            "ignored DMA-BUF placeholder removal must not invalidate retained UI"
        );
        app.update();
        assert!(
            !check(&mut app),
            "subsequent asset tracking after placeholder drop must stay clean"
        );

        let _ui_icon = app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(Image::default());
        app.update();
        assert!(
            check(&mut app),
            "ordinary UI image asset additions must still invalidate retained UI"
        );
    }

    #[test]
    fn cached_continuous_render_reader_tracks_dynamic_entities() {
        let mut world = World::new();
        world.init_resource::<RetainedUiSettings>();
        let mut readers = RetainedUiReaders::new(&mut world);
        assert!(!readers.requires_main_update(&mut world));

        let entity = world.spawn(ContinuousUiPreparation).id();
        assert!(readers.requires_main_update(&mut world));

        world.despawn(entity);
        assert!(!readers.requires_main_update(&mut world));
    }

    #[test]
    fn prepared_ui_state_machine_settles_reuses_and_tracks_external_images() {
        let tick_a = Tick::new(1);
        let tick_b = Tick::new(2);
        let obs_a = RenderDependencyObservation {
            images_tick: Some(tick_a),
            pipelines: PipelineReadiness::Ready,
        };
        let obs_b = RenderDependencyObservation {
            images_tick: Some(tick_b),
            pipelines: PipelineReadiness::Ready,
        };
        let obs_waiting = RenderDependencyObservation {
            images_tick: Some(tick_b),
            pipelines: PipelineReadiness::Waiting,
        };

        let mut prepared = PreparedUi::initial();
        assert!(prepared.clears_batches());

        // Pass 1: enabling retained mode triggers two-pass settling and retains batches.
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
            FrameExecution::Rebuild
        );
        assert!(prepared.retains_preparation());
        assert!(!prepared.clears_batches());
        assert_eq!(
            prepared.readiness().settlement_status(obs_a),
            SettlementStatus::NeedsFollowUp
        );

        // Pass 2: finishes settling and becomes ready for reuse.
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
            FrameExecution::Rebuild
        );
        assert_eq!(
            prepared.readiness().settlement_status(obs_a),
            SettlementStatus::Settled
        );

        // Pass 3: unchanged scene reuses prepared batches.
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
            FrameExecution::Reuse
        );
        assert!(!prepared.needs_preparation());
        assert!(!prepared.retains_preparation());

        // Border recolor rebuilds once without re-entering settling.
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::SinglePassRebuild, obs_a),
            FrameExecution::Rebuild
        );
        assert_eq!(
            prepared.readiness().settlement_status(obs_a),
            SettlementStatus::Settled
        );
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
            FrameExecution::Reuse
        );

        // External DMA-BUF rotation syncs images_tick without invalidating readiness.
        prepared.sync_external_images(Some(tick_a), Some(tick_b));
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_b),
            FrameExecution::Reuse
        );

        // Waiting pipelines force settling again.
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_waiting),
            FrameExecution::Rebuild
        );
        assert_eq!(
            prepared.readiness().settlement_status(obs_b),
            SettlementStatus::NeedsFollowUp
        );

        // Disabling retained mode bypasses retention and restores batch cleanup.
        assert_eq!(
            prepared.prepare_frame(RetainedUiMode::Disabled, SceneDiff::Unchanged, obs_b),
            FrameExecution::Rebuild
        );
        assert!(prepared.clears_batches());
        assert!(!prepared.retains_preparation());
    }
}
