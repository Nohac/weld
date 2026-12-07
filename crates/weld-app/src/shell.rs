//! Bevy-owned compositor scene rendered into a Weld-owned wgpu texture.

mod diagnostics;
mod presentation;

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use bevy::{
    animation::AnimationPlugin,
    app::{App, Plugin, PluginGroup, PluginGroupBuilder, PostUpdate, TerminalCtrlCHandlerPlugin},
    camera::{
        Camera, Camera2d, ClearColorConfig, CompositingSpace, ManualTextureViewHandle,
        NormalizedRenderTarget, RenderTarget,
    },
    ecs::{
        change_detection::DetectChangesMut,
        message::{MessageCursor, Messages},
        resource::Resource,
        schedule::IntoScheduleConfigs,
        system::{Commands, Query},
        world::World,
    },
    gizmos::GizmoPlugin,
    image::TextureAtlasPlugin,
    log::LogPlugin,
    math::{UVec2, Vec2},
    prelude::{ChildOf, Color, DefaultPlugins, Entity, LayoutConfig, Node, With, Without},
    remote::RemoteLast,
    render::{
        ExtractSchedule, RenderApp, RenderPlugin,
        renderer::{RenderAdapter, RenderAdapterInfo, RenderDevice, RenderInstance, RenderQueue},
        settings::RenderCreation,
        texture::{ManualTextureView, ManualTextureViews},
    },
    sprite::SpritePlugin,
    sprite_render::{SpriteAssetEvents, SpriteRenderPlugin, extract_sprite_events},
    time::TimeReceiver,
    ui::{IsDefaultUiCamera, UiScale, UiSystems},
    window::{ExitCondition, RequestRedraw, WindowPlugin},
};

use crate::client::ClientAdapterCommandQueue;
use crate::cursor::{CursorHostTracker, CursorPlugin, take_cursor_update};
use crate::debug::{complete_capture, take_capture_request};
use crate::desktop_window::{
    DesktopWindow, DesktopWindowRequest, DesktopWindowRequests, DesktopWindows,
};
use crate::dmabuf::DmabufImporter;
use crate::input::{
    ApplicationInputBuffer, InputBridgePlugin, InputOutputTarget, enqueue_application_input_batch,
    set_input_update_time, take_host_commands, take_input_effects,
    take_virtual_terminal_switch_request,
};
use crate::output::{
    OutputGeometry, OutputId, OutputInfo, OutputPlacement, OutputPosition, OutputPreferencesReader,
    PrimaryOutput, RendersOutput, WeldOutput,
};
use crate::retained_ui::{MainUiCheck, RetainedUiReaders, SettlementStatus};
use crate::shm::ShmImages;
use crate::surface::{
    HostSurfaceEvent, HostSurfaceEventKind, SampledCommitsReader, SurfaceAction,
    SurfaceBindingPublisher, SurfaceBufferContent, SurfaceBufferUpdate, SurfaceContentView,
    SurfaceInputPlacement, SurfaceInputRect, SurfaceLayerPlacement, SurfaceTreeSnapshot,
    SurfaceWindowGeometry, enqueue_surface_event, has_surface_frame, take_surface_actions,
};
use crate::workspace::{
    DesktopWorkspace, DesktopWorkspaceActivation, DesktopWorkspaceId, DesktopWorkspaces,
};
use weld_client::{
    ClientFocusRequest, ClientImporterRegistration, ClientOutputId, ClientPresentationInbox,
    ClientRequest, ClientSourceId, ClientSurfaceEvent, ClientSurfaceEventKind,
    ClientSurfaceRequest, ClientSurfaceRequestKind, PresentationDemand, SurfaceBufferChange,
};
use weld_core::host::{
    CaptureRequest, CompositionDestination, CompositionFrame, CompositionOutputFrame,
    CompositionOutputRequest, CompositionTargetView, RenderContext,
};
use weld_core::input::RawSeatEvent;
use weld_core::runtime::HostCommand;
use weld_core::surface::Extent;
use weld_core::{
    ApplicationHost, CompositionDemand, CompositionHost, HostPolicy, OutputConfiguration,
    OutputHead, dmabuf::DirectClientBufferAccess,
};
use weld_input::{KeyboardSettingsReader, PointerDeviceSettingsReader};

use presentation::LocalPresentationState;

#[cfg(test)]
const PRIMARY_OUTPUT_ID: OutputId = OutputId::new(1);

#[cfg(feature = "test-support")]
type BenchmarkPresentation = fn(&mut App, &[CompositionOutputFrame]) -> Result<bool>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PresentationPhase {
    #[default]
    AwaitingIngress,
    Prepared,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum AssetWakeState {
    #[default]
    Idle,
    Pending,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SurfaceIngressChange {
    Unchanged,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShellSyncEvent {
    PresentationPrepared(SurfaceIngressChange),
    AdvanceMainStarted,
    RenderOutputsStarted,
    MainWorldMutated,
    SurfaceBindingsChanged,
    AssetsPending,
    RenderCompleted(SettlementStatus),
}

/// Coordinates per-frame presentation ingress, main-world UI dirty checking,
/// asset policy wakes, and render settlement without scattered booleans.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ShellSyncState {
    // A native frame selects jitter-buffered content once, even when ingress
    // escalates that frame to a full application update.
    presentation: PresentationPhase,
    main_ui_check: MainUiCheck,
    asset_wake: AssetWakeState,
    settlement: SettlementStatus,
}

impl ShellSyncState {
    const fn initial() -> Self {
        Self {
            presentation: PresentationPhase::AwaitingIngress,
            main_ui_check: MainUiCheck::Run,
            asset_wake: AssetWakeState::Idle,
            settlement: SettlementStatus::Settled,
        }
    }

    const fn presentation_prepared(self) -> bool {
        matches!(self.presentation, PresentationPhase::Prepared)
    }

    fn apply(&mut self, event: ShellSyncEvent) {
        match event {
            ShellSyncEvent::PresentationPrepared(change) => {
                self.presentation = PresentationPhase::Prepared;
                if change == SurfaceIngressChange::Changed {
                    self.main_ui_check = MainUiCheck::Run;
                }
            }
            ShellSyncEvent::AdvanceMainStarted => {
                self.presentation = PresentationPhase::AwaitingIngress;
                self.main_ui_check = MainUiCheck::Run;
                self.asset_wake = AssetWakeState::Idle;
            }
            ShellSyncEvent::RenderOutputsStarted => {
                self.presentation = PresentationPhase::AwaitingIngress;
            }
            ShellSyncEvent::MainWorldMutated => {
                self.main_ui_check = MainUiCheck::Run;
            }
            ShellSyncEvent::SurfaceBindingsChanged => {
                self.main_ui_check = MainUiCheck::Run;
                self.asset_wake = AssetWakeState::Pending;
            }
            ShellSyncEvent::AssetsPending => {
                self.asset_wake = AssetWakeState::Pending;
            }
            ShellSyncEvent::RenderCompleted(status) => {
                self.settlement = status;
            }
        }
    }

    fn take_main_ui_check(&mut self) -> MainUiCheck {
        std::mem::replace(&mut self.main_ui_check, MainUiCheck::Skip)
    }

    fn take_asset_wake(&mut self) -> AssetWakeState {
        std::mem::replace(&mut self.asset_wake, AssetWakeState::Idle)
    }

    fn take_settlement(&mut self) -> SettlementStatus {
        std::mem::replace(&mut self.settlement, SettlementStatus::Settled)
    }
}

pub struct AppShell {
    app: App,
    #[cfg(feature = "test-support")]
    pub(crate) benchmark_presentation: Option<BenchmarkPresentation>,
    keyboard_settings: KeyboardSettingsReader,
    pointer_device_settings: PointerDeviceSettingsReader,
    output_preferences: OutputPreferencesReader,
    retained_ui_readers: RetainedUiReaders,
    surface_bindings: SurfaceBindingPublisher,
    sampled_commits: SampledCommitsReader,
    frame_cameras: Vec<Option<Entity>>,
    empty_images: HashSet<bevy::asset::AssetId<bevy::image::Image>>,
    device: wgpu::Device,
    outputs: HashMap<OutputId, AppOutput>,
    redraw_requests: RedrawRequests,
    dmabuf_importer: Option<DmabufImporter>,
    shm_images: ShmImages,
    pending_surfaces: ClientPresentationInbox,
    local_presentation: LocalPresentationState,
    sync: ShellSyncState,
    last_presentation_report: Option<Instant>,
    diagnostics: HashMap<
        ClientSourceId,
        (
            weld_diagnostics::Recorder,
            weld_client::PresentationQueueStats,
        ),
    >,
    cursor: CursorHostTracker,
    pending_input: ApplicationInputBuffer,
    client_importers: HashSet<ClientSourceId>,
}

struct AppOutput {
    configuration: OutputConfiguration,
    entity: Entity,
    camera: Entity,
    view: ManualTextureViewHandle,
    owned_target: OwnedCompositionTarget,
}

#[derive(Clone, Resource)]
struct CompositionViews(HashMap<OutputId, ManualTextureViewHandle>);

struct OwnedCompositionTarget {
    texture: wgpu::Texture,
    target: CompositionTargetView,
}

#[derive(Clone, Copy)]
struct CompositionTargetContract {
    extent: Extent,
    format: wgpu::TextureFormat,
}

enum ClientBufferAccessResolution {
    Direct(Rc<DirectClientBufferAccess>),
    Unregistered,
    SourceMismatch,
    Unsupported,
}

fn resolve_client_buffer_access(
    importers: &HashSet<ClientSourceId>,
    surface: crate::surface::SurfaceId,
    lease: &weld_client::ClientBufferLease,
) -> ClientBufferAccessResolution {
    if !importers.contains(&surface.source()) {
        return ClientBufferAccessResolution::Unregistered;
    }
    if lease.buffer().source() != surface.source() {
        return ClientBufferAccessResolution::SourceMismatch;
    }
    lease
        .access_rc::<DirectClientBufferAccess>()
        .map(ClientBufferAccessResolution::Direct)
        .unwrap_or(ClientBufferAccessResolution::Unsupported)
}

fn validate_external_target(
    output: OutputId,
    expected: CompositionTargetContract,
    actual: CompositionTargetContract,
) -> Result<()> {
    if actual.extent != expected.extent {
        bail!(
            "external composition target for {output:?} has extent {:?}, expected {:?}",
            actual.extent,
            expected.extent
        );
    }
    if actual.format != expected.format {
        bail!(
            "external composition target for {output:?} has format {:?}, expected {:?}",
            actual.format,
            expected.format
        );
    }
    Ok(())
}

impl OwnedCompositionTarget {
    fn new(device: &wgpu::Device, extent: Extent, format: wgpu::TextureFormat) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("weld Bevy composition target"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            texture,
            target: CompositionTargetView::new(view, extent, format),
        }
    }

    fn frame(&self) -> CompositionFrame {
        CompositionFrame::owned(self.target.clone(), self.texture.clone())
    }
}

/// Installs Weld's application model without selecting a window policy.
pub(crate) struct WeldAppPlugin {
    outputs: Vec<OutputConfiguration>,
    output_info: HashMap<OutputId, OutputInfo>,
    views: CompositionViews,
}

impl WeldAppPlugin {
    pub(crate) fn new(outputs: Vec<OutputConfiguration>, heads: Vec<OutputHead>) -> Result<Self> {
        let primary = outputs
            .iter()
            .copied()
            .find(|output| output.is_primary())
            .map(OutputConfiguration::id)
            .context("render context contains no primary output")?;
        let views = outputs
            .iter()
            .enumerate()
            .map(|(index, output)| {
                let handle = u32::try_from(index + 1)
                    .context("too many outputs for Bevy manual texture-view handles")?;
                Ok((output.id(), ManualTextureViewHandle(handle)))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        views
            .get(&primary)
            .context("primary output has no composition view")?;
        let mut output_info = HashMap::with_capacity(heads.len());
        for head in heads {
            let id = head.id();
            if output_info
                .insert(id, OutputInfo::from_head(&head))
                .is_some()
            {
                bail!("render context contains duplicate output head {id:?}");
            }
        }
        if output_info.len() != outputs.len()
            || outputs
                .iter()
                .any(|output| !output_info.contains_key(&output.id()))
        {
            bail!("render context output heads do not match enabled outputs");
        }
        Ok(Self {
            outputs,
            output_info,
            views: CompositionViews(views),
        })
    }
}

impl Plugin for WeldAppPlugin {
    fn build(&self, app: &mut App) {
        for output in &self.outputs {
            let mut entity = app.world_mut().spawn((
                WeldOutput { id: output.id() },
                self.output_info[&output.id()].clone(),
                OutputGeometry::from_configuration(*output),
                OutputPlacement::from_configuration(*output),
                OutputPosition(Vec2::new(output.position().x, output.position().y)),
            ));
            if output.is_primary() {
                entity.insert(PrimaryOutput);
            }
        }
        let input_targets = self
            .outputs
            .iter()
            .map(|configuration| InputOutputTarget {
                configuration: *configuration,
                target: NormalizedRenderTarget::TextureView(self.views.0[&configuration.id()]),
            })
            .collect();
        app.insert_resource(self.views.clone());
        app.init_resource::<ClientAdapterCommandQueue>();
        app.add_plugins((
            CursorPlugin,
            crate::surface::SurfacePlugin,
            InputBridgePlugin::new(input_targets),
        ))
        .add_systems(
            PostUpdate,
            disable_ui_rounding_on_roots.before(UiSystems::Layout),
        )
        .insert_resource(UiScale(1.0));
    }
}

/// Shared compositor UI assembly for the live shell and main-only benchmarks.
pub(crate) fn compositor_plugins() -> PluginGroupBuilder {
    weld_presenter::presentation_plugins(DefaultPlugins.build())
        .disable::<AnimationPlugin>()
        .disable::<GizmoPlugin>()
        .add_before::<SpritePlugin>(TextureAtlasPlugin)
        .disable::<SpritePlugin>()
        .disable::<SpriteRenderPlugin>()
        .disable::<LogPlugin>()
        .disable::<TerminalCtrlCHandlerPlugin>()
}

/// Install Bevy's renderer against the device opened by the native backend.
pub fn configure_rendering(app: &mut App, context: &RenderContext) {
    let render_creation = RenderCreation::manual(
        RenderDevice::from(context.device.clone()),
        RenderQueue::new(context.queue.clone()),
        RenderAdapterInfo::new(context.adapter.get_info()),
        RenderAdapter::new(context.adapter.clone()),
        RenderInstance::new(context.instance.clone()),
    );
    let render_plugin = RenderPlugin {
        render_creation,
        synchronous_pipeline_compilation: true,
        ..Default::default()
    };
    let window_plugin = WindowPlugin {
        primary_window: None,
        exit_condition: ExitCondition::DontExit,
        ..Default::default()
    };

    app.add_plugins(compositor_plugins().set(window_plugin).set(render_plugin));
    // UI's ordinary-image and sliced-image pipelines consume these events to
    // invalidate texture bindings. Keep that shared part of SpriteRenderPlugin.
    if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
        render_app
            .init_resource::<SpriteAssetEvents>()
            .add_systems(ExtractSchedule, extract_sprite_events);
    }
    diagnostics::install(app);
    crate::border::install(app);
    crate::retained_ui::install(app);
}

impl AppShell {
    pub fn new(
        mut app: App,
        context: RenderContext,
        importers: Vec<ClientImporterRegistration>,
    ) -> Result<Self> {
        let _startup_span =
            tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_app_shell_startup").entered();

        let mut client_importers = HashSet::new();
        let mut diagnostics = HashMap::new();
        let mut pending_surfaces = ClientPresentationInbox::default();
        let interval = context
            .outputs
            .iter()
            .map(|output| output.presentation_rate().interval())
            .min()
            .unwrap_or_else(|| weld_client::PresentationRate::HZ_60.interval());
        for importer in importers {
            let source = importer.descriptor.id;
            if let Some(recorder) = importer.diagnostics {
                diagnostics.insert(source, (recorder, Default::default()));
            }
            if importer.descriptor.provenance == weld_client::ClientProvenance::Relocated {
                pending_surfaces.smooth_source(source, interval);
            }
            if !crate::surface::register_client_source(app.world_mut(), importer.descriptor) {
                bail!(
                    "client source {} is registered more than once",
                    source.raw()
                );
            }
            if importer
                .importer
                .is::<weld_core::server::WaylandClientImporter>()
                || importer
                    .importer
                    .is::<weld_client::PassthroughClientImporter>()
                || importer
                    .importer
                    .is::<weld_core::dmabuf::DirectClientBufferImporter>()
            {
                client_importers.insert(source);
            } else if importer
                .importer
                .is::<weld_client::ControlOnlyClientImporter>()
            {
            } else {
                tracing::warn!(
                    source = source.raw(),
                    "registered client source has no supported buffer importer"
                );
            }
        }

        app.finish();
        app.cleanup();
        crate::retained_ui::configure_batch_cleanup(&mut app)?;
        app.get_sub_app(RenderApp).context(
            "Bevy RenderPlugin did not create the non-pipelined RenderApp required by Weld",
        )?;
        disconnect_render_time(&mut app)?;

        let output_entities = output_entities(app.world_mut())?;
        let views = app
            .world()
            .get_resource::<CompositionViews>()
            .cloned()
            .context("WeldAppPlugin did not register composition views")?;
        let mut outputs = HashMap::with_capacity(context.outputs.len());
        for configuration in &context.outputs {
            let output = configuration.id();
            let entity = output_entities
                .get(&output)
                .copied()
                .with_context(|| format!("WeldAppPlugin did not create output {output:?}"))?;
            let view = views.0.get(&output).copied().with_context(|| {
                format!("WeldAppPlugin did not assign output {output:?} a view")
            })?;
            let owned_target = OwnedCompositionTarget::new(
                &context.device,
                configuration.extent(),
                context.composition_format,
            );
            insert_manual_view(
                &mut app,
                view,
                &owned_target.target,
                configuration.scale().value(),
            );
            let camera =
                spawn_compositor_camera(app.world_mut(), entity, view, configuration.is_primary());
            outputs.insert(
                output,
                AppOutput {
                    configuration: *configuration,
                    entity,
                    camera,
                    view,
                    owned_target,
                },
            );
        }

        let redraw_requests = app
            .world()
            .get_resource::<Messages<RequestRedraw>>()
            .map(RedrawRequests::new)
            .context("Bevy WindowPlugin did not register redraw messages")?;
        let dmabuf_importer =
            DmabufImporter::new(&context.device, &context.queue, &context.dmabuf)?;
        let shm_images = ShmImages::new(&mut app, &context.device, &context.queue)?;
        let keyboard_settings = KeyboardSettingsReader::new(app.world_mut());
        let pointer_device_settings = PointerDeviceSettingsReader::new(app.world_mut());
        let output_preferences = OutputPreferencesReader::new(app.world_mut());
        let retained_ui_readers = RetainedUiReaders::new(app.world_mut());
        let sampled_commits = SampledCommitsReader::new(app.world_mut());

        Ok(Self {
            app,
            #[cfg(feature = "test-support")]
            benchmark_presentation: None,
            keyboard_settings,
            pointer_device_settings,
            output_preferences,
            retained_ui_readers,
            surface_bindings: SurfaceBindingPublisher::default(),
            sampled_commits,
            frame_cameras: Vec::new(),
            empty_images: HashSet::new(),
            shm_images,
            device: context.device,
            outputs,
            redraw_requests,
            dmabuf_importer,
            pending_surfaces,
            local_presentation: LocalPresentationState::default(),
            sync: ShellSyncState::initial(),
            last_presentation_report: None,
            diagnostics,
            cursor: CursorHostTracker::default(),
            pending_input: ApplicationInputBuffer::default(),
            client_importers,
        })
    }

    /// Advance Bevy policy once for the composition frame being prepared.
    pub fn advance_main(&mut self, input_time: u32) -> bool {
        let _advance_span =
            tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_app_advance_composition")
                .entered();
        if !self.sync.presentation_prepared() {
            self.prepare_presentation();
        }
        self.sync.apply(ShellSyncEvent::AdvanceMainStarted);
        enqueue_application_input_batch(self.app.world_mut(), &mut self.pending_input);
        set_input_update_time(self.app.world_mut(), input_time);
        let redraw = advance_main_app(&mut self.app, &mut self.redraw_requests);
        self.pending_input.refresh_fast_path(self.app.world());
        redraw
            || self.pending_surfaces.has_pending()
            || self
                .retained_ui_readers
                .has_pending_text_layout(self.app.world_mut())
    }

    fn prepare_presentation(&mut self) -> bool {
        let mut pending = std::mem::take(&mut self.pending_surfaces);
        for event in pending.drain() {
            self.apply_client_event(event);
        }
        self.pending_surfaces = pending;
        let now = Instant::now();
        if self
            .last_presentation_report
            .is_none_or(|previous| now.duration_since(previous) >= Duration::from_secs(1))
        {
            let stats = self.pending_surfaces.stats();
            for (source, (recorder, previous)) in &mut self.diagnostics {
                let current = self.pending_surfaces.stats_for_source(*source);
                recorder.record(weld_diagnostics::Observation::Stage {
                    stage: weld_diagnostics::Stage::Presentation,
                    sample: weld_diagnostics::StageSample {
                        interval_us: self
                            .last_presentation_report
                            .map_or(0, |last| weld_diagnostics::micros(now.duration_since(last))),
                        completed: current.selected.saturating_sub(previous.selected),
                        superseded: current.superseded.saturating_sub(previous.superseded),
                        stale: current.stale.saturating_sub(previous.stale),
                        ..Default::default()
                    },
                });
                *previous = current;
            }
            tracing::debug!(target: "weld_media_diag",
                submitted_total = stats.submitted, selected_total = stats.selected,
                superseded_total = stats.superseded, stale_total = stats.stale,
                invalidated_total = stats.invalidated,
                "desktop presentation handoff observations");
            self.last_presentation_report = Some(now);
        }
        let changed = crate::surface_impl::prepare_surface_events(self.app.world_mut());
        if changed {
            self.pending_input.invalidate_fast_path();
        }
        self.sync
            .apply(ShellSyncEvent::PresentationPrepared(if changed {
                SurfaceIngressChange::Changed
            } else {
                SurfaceIngressChange::Unchanged
            }));
        changed
            || self.pending_surfaces.has_pending()
            || self
                .retained_ui_readers
                .requires_main_update(self.app.world_mut())
    }

    pub fn service_remote_debug(&mut self) {
        self.sync.apply(ShellSyncEvent::MainWorldMutated);
        let _ = self.app.world_mut().try_run_schedule(RemoteLast);
    }

    /// Advance and finish a main-only frame for the opt-in diagnostic host.
    #[cfg(feature = "test-support")]
    pub fn advance_main_only_for_benchmark(&mut self) {
        self.advance_main(0);
        self.app.world_mut().clear_trackers();
    }

    /// Extract the preceding main-world advance and render Weld's composition.
    ///
    /// Construction pins Weld to Bevy's current non-pipelined [`RenderApp`].
    /// Normal frames clear main-world trackers after extraction; diagnostic
    /// direct-draw probes clear them after drawing. `frames` retains its allocation across
    /// calls and contains a complete composition only when this returns `Ok`.
    pub fn render_outputs(
        &mut self,
        requests: &[CompositionOutputRequest],
        frames: &mut Vec<CompositionOutputFrame>,
    ) -> Result<()> {
        self.sync.apply(ShellSyncEvent::RenderOutputsStarted);
        let _composition_span =
            tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_render_composition")
                .entered();

        frames.clear();
        if requests.is_empty() {
            bail!("composition contains no output requests");
        }
        for output in self.outputs.values() {
            let Some(mut camera) = self.app.world_mut().get_mut::<Camera>(output.camera) else {
                bail!(
                    "composition camera for output {:?} disappeared",
                    output.configuration.id()
                );
            };
            let active = requests
                .iter()
                .any(|request| request.output == output.configuration.id());
            if camera.is_active != active {
                camera.is_active = active;
                self.sync.apply(ShellSyncEvent::MainWorldMutated);
            }
        }
        for (index, request) in requests.iter().enumerate() {
            if requests[..index]
                .iter()
                .any(|previous| previous.output == request.output)
            {
                bail!(
                    "composition requested output {:?} more than once",
                    request.output
                );
            }
            let output = self.outputs.get(&request.output).with_context(|| {
                format!("composition requested unknown output {:?}", request.output)
            })?;
            let frame = match &request.destination {
                CompositionDestination::Owned => output.owned_target.frame(),
                CompositionDestination::External(target) => {
                    validate_external_target(
                        request.output,
                        CompositionTargetContract {
                            extent: output.configuration.extent(),
                            format: output.owned_target.target.format(),
                        },
                        CompositionTargetContract {
                            extent: target.extent(),
                            format: target.format(),
                        },
                    )?;
                    CompositionFrame::external(target.clone())
                }
            };
            insert_manual_view(
                &mut self.app,
                output.view,
                frame.target(),
                output.configuration.scale().value(),
            );
            frames.push(CompositionOutputFrame {
                output: request.output,
                frame,
                surfaces: Vec::new(),
            });
        }
        {
            let _prepare_span =
                tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_prepare_dmabuf_imports")
                    .entered();
            if let Some(importer) = &mut self.dmabuf_importer {
                importer.prepare_render(&mut self.app)?;
            }
        }
        let installed_images = self
            .dmabuf_importer
            .as_ref()
            .map_or(&self.empty_images, DmabufImporter::installed_image_ids);
        let bindings_changed = self
            .surface_bindings
            .publish(&mut self.app, installed_images);
        if bindings_changed {
            self.sync.apply(ShellSyncEvent::SurfaceBindingsChanged);
        }
        {
            let _bevy_render_span =
                tracing::trace_span!(target: crate::PROFILE_TARGET, "bevy_render_composition")
                    .entered();
            #[cfg(feature = "test-support")]
            let replaced = if let Some(render) = self.benchmark_presentation {
                render(&mut self.app, frames)?
            } else {
                false
            };
            #[cfg(not(feature = "test-support"))]
            let replaced = false;
            if !replaced {
                let check = self.sync.take_main_ui_check();
                let settlement = crate::retained_ui::render_with_main_check(&mut self.app, check)?;
                self.sync.apply(ShellSyncEvent::RenderCompleted(settlement));
            }
        }
        {
            let _finish_span =
                tracing::trace_span!(target: crate::PROFILE_TARGET, "weld_finish_dmabuf_imports")
                    .entered();
            if let Some(importer) = &mut self.dmabuf_importer {
                importer.finish_render(&mut self.app)?;
            }
        }
        self.frame_cameras.clear();
        self.frame_cameras.extend(
            frames
                .iter()
                .map(|frame| self.outputs.get(&frame.output).map(|output| output.camera)),
        );
        self.sampled_commits
            .collect_for_cameras(&mut self.app, &self.frame_cameras, frames);
        Ok(())
    }

    pub fn should_exit(&self) -> bool {
        self.app.should_exit().is_some()
    }

    pub fn update_output_topology(&mut self, configurations: &[OutputConfiguration]) {
        self.sync.apply(ShellSyncEvent::MainWorldMutated);
        self.pending_input.invalidate_fast_path();
        if let Some(interval) = configurations
            .iter()
            .map(|output| output.presentation_rate().interval())
            .min()
        {
            self.pending_surfaces.set_interval(interval);
        }
        crate::input::update_output_configurations(self.app.world_mut(), configurations);
        for configuration in configurations {
            let Some(output) = self.outputs.get_mut(&configuration.id()) else {
                tracing::warn!(
                    output = ?configuration.id(),
                    "dynamic output addition requires restarting Weld"
                );
                continue;
            };
            if output.owned_target.target.extent() != configuration.extent() {
                output.owned_target = OwnedCompositionTarget::new(
                    &self.device,
                    configuration.extent(),
                    output.owned_target.target.format(),
                );
            }
            output.configuration = *configuration;
            insert_manual_view(
                &mut self.app,
                output.view,
                &output.owned_target.target,
                configuration.scale().value(),
            );
            if let Some(mut geometry) = self
                .app
                .world_mut()
                .get_mut::<OutputGeometry>(output.entity)
            {
                geometry.set_if_neq(OutputGeometry::from_configuration(*configuration));
            }
            if let Some(mut position) = self
                .app
                .world_mut()
                .get_mut::<OutputPosition>(output.entity)
            {
                position.set_if_neq(OutputPosition(Vec2::new(
                    configuration.position().x,
                    configuration.position().y,
                )));
            }
            if let Some(mut placement) = self
                .app
                .world_mut()
                .get_mut::<OutputPlacement>(output.entity)
            {
                placement.set_if_neq(OutputPlacement::from_configuration(*configuration));
            }
        }
    }

    pub fn enqueue_client_event(&mut self, event: ClientSurfaceEvent) -> CompositionDemand {
        let deferred = self.local_presentation.defer_content(&event)
            && self
                .app
                .world()
                .get_resource::<crate::surface::SurfaceCommitRevisions>()
                .is_some_and(|revisions| !revisions.awaits_commit(event.surface));
        if deferred && let ClientSurfaceEventKind::Commit(commit) = event.kind {
            let retired = crate::surface_impl::retire_hidden_dmabuf_replacements(
                self.app.world_mut(),
                event.surface,
                commit.buffers.iter().filter_map(|buffer| {
                    matches!(buffer.change, SurfaceBufferChange::Replaced { .. })
                        .then_some(buffer.layer)
                }),
            );
            // Retire a previously displayed allocation through the normal GPU
            // completion path once. Keeping it alongside the newest deferred
            // lease could otherwise exhaust a double-buffered hidden client.
            if !retired.is_empty() {
                self.sync.apply(ShellSyncEvent::AssetsPending);
            }
            if let Some(importer) = &mut self.dmabuf_importer {
                for layer in retired {
                    importer.remove_layer(event.surface, layer);
                }
            }
            self.local_presentation.defer(event.surface, commit);
            return CompositionDemand::Deferred;
        }
        if let Some(previous) = self.local_presentation.take_deferred(event.surface) {
            self.pending_surfaces.push(previous);
        }
        match self.pending_surfaces.push(event) {
            PresentationDemand::Content => CompositionDemand::Content,
            PresentationDemand::Structure => CompositionDemand::Settle,
        }
    }

    fn apply_client_event(&mut self, event: ClientSurfaceEvent) {
        self.local_presentation.admit(&event);
        let ClientSurfaceEvent { surface, kind } = event;
        match kind {
            ClientSurfaceEventKind::Metadata(metadata) => enqueue_surface_event(
                self.app.world_mut(),
                HostSurfaceEvent {
                    surface,
                    kind: HostSurfaceEventKind::Metadata(metadata),
                },
            ),
            ClientSurfaceEventKind::Commit(commit) => {
                let _ingress_span = tracing::trace_span!(
                    target: crate::PROFILE_TARGET,
                    "weld_surface_snapshot_ingress"
                )
                .entered();
                let snapshot = self.prepare_surface_commit(surface, commit);
                enqueue_surface_event(
                    self.app.world_mut(),
                    HostSurfaceEvent {
                        surface,
                        kind: HostSurfaceEventKind::Commit(snapshot),
                    },
                );
            }
            ClientSurfaceEventKind::Destroyed => {
                self.shm_images.remove_surface(&mut self.app, surface);
                if let Some(importer) = &mut self.dmabuf_importer {
                    importer.remove_surface(surface);
                }
                enqueue_surface_event(
                    self.app.world_mut(),
                    HostSurfaceEvent {
                        surface,
                        kind: HostSurfaceEventKind::Destroyed,
                    },
                );
            }
            ClientSurfaceEventKind::Role(role) => enqueue_surface_event(
                self.app.world_mut(),
                HostSurfaceEvent {
                    surface,
                    kind: HostSurfaceEventKind::Role(role),
                },
            ),
            ClientSurfaceEventKind::Interaction(request) => enqueue_surface_event(
                self.app.world_mut(),
                HostSurfaceEvent {
                    surface,
                    kind: HostSurfaceEventKind::Interaction(request),
                },
            ),
            ClientSurfaceEventKind::StateRequest(request) => enqueue_surface_event(
                self.app.world_mut(),
                HostSurfaceEvent {
                    surface,
                    kind: HostSurfaceEventKind::StateRequest(request),
                },
            ),
        }
    }

    fn prepare_surface_commit(
        &mut self,
        surface: crate::surface::SurfaceId,
        commit: weld_client::ClientSurfaceCommit,
    ) -> SurfaceTreeSnapshot {
        let weld_client::ClientSurfaceState {
            revision,
            alpha_mode,
            mapped,
            root,
            window_geometry,
            overlays,
            inputs,
            buffers,
        } = commit.into_state();
        let mut imported_all = true;
        let retained = buffers
            .iter()
            .filter(|buffer| !matches!(buffer.change, SurfaceBufferChange::Removed))
            .map(|buffer| buffer.layer)
            .collect();
        if let Some(importer) = &mut self.dmabuf_importer {
            importer.retain_surface_layers(surface, &retained);
        }
        self.shm_images
            .retain_layers(&mut self.app, surface, &retained);
        let buffers = buffers
            .into_iter()
            .filter_map(|buffer| {
                let metadata = buffer.change.metadata()?;
                let content = match buffer.change {
                    SurfaceBufferChange::Retained { .. } => SurfaceBufferContent::Retained,
                    SurfaceBufferChange::Removed => return None,
                    SurfaceBufferChange::Replaced { buffer: lease, .. } => {
                        match resolve_client_buffer_access(
                            &self.client_importers,
                            surface,
                            &lease,
                        ) {
                            ClientBufferAccessResolution::Direct(access)
                                if matches!(access.as_ref(), DirectClientBufferAccess::Shm(_)) =>
                            {
                                if let Some(importer) = &mut self.dmabuf_importer {
                                    importer.remove_layer(surface, buffer.layer);
                                }
                                let DirectClientBufferAccess::Shm(snapshot) = access.as_ref() else {
                                    return None;
                                };
                                match self.shm_images.upload(
                                    &mut self.app,
                                    surface,
                                    buffer.layer,
                                    metadata.extent,
                                    &snapshot.bgra_pixels,
                                    snapshot.damage.as_deref(),
                                ) {
                                    Ok(image) => SurfaceBufferContent::UploadedImage(image),
                                    Err(error) => {
                                        imported_all = false;
                                        tracing::warn!(%error, ?surface, layer = ?buffer.layer, "failed to upload client SHM pixels");
                                        SurfaceBufferContent::Retained
                                    }
                                }
                            }
                            ClientBufferAccessResolution::Direct(access)
                                if matches!(access.as_ref(), DirectClientBufferAccess::Dmabuf(_)) =>
                            {
                                let imported = if let Some(importer) = &mut self.dmabuf_importer {
                                    importer
                                        .import(
                                            &mut self.app,
                                            surface,
                                            buffer.layer,
                                            lease,
                                            metadata.opaque,
                                        )
                                        .map_err(|error| {
                                            tracing::warn!(
                                                %error,
                                                ?surface,
                                                layer = ?buffer.layer,
                                                "failed to import a committed DMA-BUF"
                                            );
                                        })
                                        .ok()
                                } else {
                                    tracing::warn!(?surface, layer = ?buffer.layer, "received a DMA-BUF without an importer");
                                    None
                                };
                                imported
                                    .map(SurfaceBufferContent::RenderImage)
                                    .unwrap_or_else(|| { imported_all = false; SurfaceBufferContent::Retained })
                            }
                            ClientBufferAccessResolution::Unregistered => {
                                imported_all = false;
                                tracing::warn!(?surface, layer = ?buffer.layer, "dropped a client-buffer lease without a registered importer");
                                SurfaceBufferContent::Retained
                            }
                            ClientBufferAccessResolution::SourceMismatch => {
                                imported_all = false;
                                tracing::warn!(?surface, layer = ?buffer.layer, "dropped a client-buffer lease from another source");
                                SurfaceBufferContent::Retained
                            }
                            ClientBufferAccessResolution::Unsupported
                            | ClientBufferAccessResolution::Direct(_) => {
                                imported_all = false;
                                tracing::warn!(?surface, layer = ?buffer.layer, "client-buffer lease carried unsupported access");
                                SurfaceBufferContent::Retained
                            }
                        }
                    }
                };
                Some(SurfaceBufferUpdate {
                    layer: buffer.layer,
                    width: metadata.extent.width,
                    height: metadata.extent.height,
                    content,
                    opaque: metadata.opaque,
                })
            })
            .collect();
        SurfaceTreeSnapshot {
            revision: imported_all.then_some(revision),
            client_mapped: mapped,
            alpha_mode,
            root: root.map(app_layer_placement),
            window_geometry: window_geometry.map(app_window_geometry),
            overlays: overlays.into_iter().map(app_layer_placement).collect(),
            inputs: inputs.into_iter().map(app_input_placement).collect(),
            buffers,
        }
    }

    pub fn enqueue_input_event(&mut self, event: RawSeatEvent) -> weld_core::InputDisposition {
        self.pending_input.enqueue(self.app.world_mut(), event)
    }

    pub fn take_pointer_route_updates(&mut self) -> Vec<weld_client::ClientPointerRouteUpdate> {
        take_input_effects(self.app.world_mut())
    }

    pub fn take_cursor_update(&mut self) -> weld_core::cursor::CursorHostUpdate {
        take_cursor_update(self.app.world(), &mut self.cursor)
    }

    pub fn take_host_commands(&mut self) -> Vec<HostCommand> {
        take_host_commands(self.app.world_mut())
    }

    pub fn take_virtual_terminal_switch_request(&mut self) -> Option<i32> {
        take_virtual_terminal_switch_request(self.app.world_mut())
    }

    pub fn take_client_requests(&mut self) -> Vec<ClientRequest> {
        let mut requests = Vec::new();
        for action in take_surface_actions(self.app.world_mut()) {
            if let Some(event) = self.local_presentation.apply(&action) {
                self.pending_surfaces.push(event);
                // Visibility is published after the main schedule. Rearm the
                // next opportunity even when the client produces no new frame.
                self.sync.apply(ShellSyncEvent::AssetsPending);
            }
            requests.push(client_request(action));
        }
        requests
    }

    pub fn take_adapter_commands(&mut self) -> Vec<weld_client::ClientAdapterCommandEnvelope> {
        self.app
            .world_mut()
            .get_resource_mut::<ClientAdapterCommandQueue>()
            .map(|mut commands| commands.take().into_iter().collect())
            .unwrap_or_default()
    }

    pub fn complete_dmabuf_uses(&mut self, uses: &[weld_client::ClientBufferUseId]) {
        if let Some(importer) = &mut self.dmabuf_importer {
            importer.complete_gpu_uses(uses);
        }
    }

    pub fn has_surface_frame(&self) -> bool {
        has_surface_frame(self.app.world())
    }

    pub fn take_capture_request(&mut self) -> Option<CaptureRequest> {
        take_capture_request(self.app.world_mut())
    }

    pub fn complete_capture(&mut self, request_id: u64, result: Result<(), String>) {
        self.sync.apply(ShellSyncEvent::MainWorldMutated);
        complete_capture(self.app.world_mut(), request_id, result);
    }

    pub fn take_render_settlement(&mut self) -> bool {
        self.sync.take_settlement().needs_follow_up()
    }

    /// Waits until all submitted render work has completed.
    ///
    /// Normal compositor operation synchronizes through presentation and
    /// client-buffer lifetimes. Headless benchmarks use this explicit wait to
    /// distinguish CPU submission cost from end-to-end GPU completion.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn wait_for_gpu_for_benchmark(&self) -> Result<()> {
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(5)),
            })
            .context("headless render benchmark GPU wait timed out")?;
        Ok(())
    }
}

fn output_entities(world: &mut World) -> Result<HashMap<OutputId, Entity>> {
    let mut query = world.query::<(Entity, &WeldOutput, &OutputGeometry)>();
    let mut entities = HashMap::new();
    for (entity, output, _) in query.iter(world) {
        if entities.insert(output.id, entity).is_some() {
            bail!("Weld application contains duplicate output {:?}", output.id);
        }
    }
    if entities.is_empty() {
        bail!("WeldAppPlugin did not create any outputs");
    }
    Ok(entities)
}

fn spawn_compositor_camera(
    world: &mut World,
    output: Entity,
    view: ManualTextureViewHandle,
    primary: bool,
) -> Entity {
    let mut camera = world.spawn((
        Camera2d,
        Camera {
            // Direct GBM scanout has no later full-output clear. Keeping this
            // explicit also guarantees the cursor pass loads initialized pixels.
            clear_color: ClearColorConfig::Custom(Color::linear_rgba(0.025, 0.032, 0.045, 1.0)),
            ..Default::default()
        },
        RenderTarget::TextureView(view),
        // Bevy UI shaders emit linear RGB. The manual sRGB target performs
        // the transfer encoding when those values are written.
        CompositingSpace::Linear,
        RendersOutput(output),
    ));
    if primary {
        camera.insert(IsDefaultUiCamera);
    }
    camera.id()
}

impl HostPolicy for AppShell {
    fn picked_window(&self) -> Option<(weld_client::InputPosition, crate::surface::SurfaceId)> {
        let (position, surface) = crate::input::picked_window(self.app.world())?;
        let position = self
            .pending_input
            .latest_pointer_position()
            .unwrap_or(position);
        Some((position, surface))
    }
    fn update_toplevel_drag(&mut self, drag: Option<weld_core::host::ToplevelDrag>) {
        self.pending_input.invalidate_fast_path();
        if let Some(drag) = drag {
            self.app
                .world_mut()
                .insert_resource(crate::surface::LocalToplevelDrag(drag));
        } else {
            self.app
                .world_mut()
                .remove_resource::<crate::surface::LocalToplevelDrag>();
        }
    }

    fn prepare_presentation(&mut self) -> bool {
        AppShell::prepare_presentation(self)
    }
    fn take_policy_wake(&mut self) -> bool {
        let pending = matches!(self.sync.take_asset_wake(), AssetWakeState::Pending);
        pending
            | self
                .app
                .world()
                .get_resource::<crate::wake::PolicyWake>()
                .is_some_and(crate::wake::PolicyWake::take)
    }
    fn enqueue_client_event(&mut self, event: ClientSurfaceEvent) -> CompositionDemand {
        AppShell::enqueue_client_event(self, event)
    }

    fn enqueue_input_event(&mut self, event: RawSeatEvent) -> weld_core::InputDisposition {
        AppShell::enqueue_input_event(self, event)
    }

    fn restore_input_focus(&mut self) {
        self.pending_input.invalidate_fast_path();
        crate::layer_shell::restore_input_focus(self.app.world_mut());
    }

    fn suppressed_local_modifiers(&self) -> weld_input::SeatModifiers {
        self.app
            .world()
            .get_resource::<weld_input::GlobalShortcutRegistry>()
            .map(weld_input::GlobalShortcutRegistry::suppressed_modifiers)
            .unwrap_or_default()
    }

    fn advance_main(&mut self, input_time: u32) -> bool {
        AppShell::advance_main(self, input_time)
    }

    fn service_remote_debug(&mut self) {
        AppShell::service_remote_debug(self);
    }

    fn update_output_topology(&mut self, outputs: &[OutputConfiguration]) {
        AppShell::update_output_topology(self, outputs);
    }

    fn take_desktop_windows(&mut self) -> Option<Vec<DesktopWindow>> {
        self.app
            .world_mut()
            .get_resource_mut::<DesktopWindows>()?
            .take()
    }

    fn request_desktop_windows(&mut self, requests: Vec<DesktopWindowRequest>) {
        self.app
            .world_mut()
            .write_message(DesktopWindowRequests(requests));
    }

    fn take_desktop_workspaces(&mut self) -> Option<Vec<DesktopWorkspace>> {
        self.app
            .world_mut()
            .get_resource_mut::<DesktopWorkspaces>()?
            .take()
    }

    fn activate_desktop_workspaces(&mut self, workspaces: Vec<DesktopWorkspaceId>) {
        self.app
            .world_mut()
            .write_message(DesktopWorkspaceActivation(workspaces));
    }

    fn update_output_work_area(
        &mut self,
        output: weld_core::OutputId,
        area: weld_core::geometry::LogicalRect,
    ) {
        let Some(entity) = self.outputs.get(&output).map(|output| output.entity) else {
            return;
        };
        let world = self.app.world_mut();
        let value = crate::output::OutputWorkArea {
            position: Vec2::new(area.min_x() as f32, area.min_y() as f32),
            size: Vec2::new(area.width() as f32, area.height() as f32),
        };
        if world.get::<crate::output::OutputWorkArea>(entity) != Some(&value) {
            world.entity_mut(entity).insert(value);
        }
    }

    fn should_exit(&self) -> bool {
        AppShell::should_exit(self)
    }

    fn take_pointer_route_updates(&mut self) -> Vec<weld_client::ClientPointerRouteUpdate> {
        AppShell::take_pointer_route_updates(self)
    }

    fn take_local_input_retirements(&mut self) -> Vec<weld_client::ClientInputRetirement> {
        crate::input::take_input_retirements(self.app.world_mut())
    }

    fn take_cursor_update(&mut self) -> weld_core::cursor::CursorHostUpdate {
        AppShell::take_cursor_update(self)
    }

    fn take_host_commands(&mut self) -> Vec<HostCommand> {
        AppShell::take_host_commands(self)
    }

    fn take_keyboard_settings(&mut self) -> Option<weld_input::KeyboardSettings> {
        self.keyboard_settings.take(self.app.world())
    }
    fn take_pointer_device_settings(&mut self) -> Option<weld_input_config::PointerDeviceSettings> {
        self.pointer_device_settings.take(self.app.world())
    }

    fn take_output_settings(&mut self) -> Option<crate::output::OutputSettings> {
        self.output_preferences.take(self.app.world())
    }

    fn take_virtual_terminal_switch_request(&mut self) -> Option<i32> {
        AppShell::take_virtual_terminal_switch_request(self)
    }

    fn take_client_requests(&mut self) -> Vec<ClientRequest> {
        AppShell::take_client_requests(self)
    }

    fn take_adapter_commands(&mut self) -> Vec<weld_client::ClientAdapterCommandEnvelope> {
        AppShell::take_adapter_commands(self)
    }
}

impl CompositionHost for AppShell {
    fn render_outputs(
        &mut self,
        requests: &[CompositionOutputRequest],
        frames: &mut Vec<CompositionOutputFrame>,
    ) -> Result<()> {
        AppShell::render_outputs(self, requests, frames)
    }

    fn complete_dmabuf_uses(&mut self, uses: &[weld_client::ClientBufferUseId]) {
        AppShell::complete_dmabuf_uses(self, uses);
    }

    fn has_surface_frame(&self) -> bool {
        AppShell::has_surface_frame(self)
    }

    fn take_capture_request(&mut self) -> Option<CaptureRequest> {
        AppShell::take_capture_request(self)
    }

    fn complete_capture(&mut self, request_id: u64, result: Result<(), String>) {
        AppShell::complete_capture(self, request_id, result);
    }

    fn take_render_settlement(&mut self) -> bool {
        AppShell::take_render_settlement(self)
    }

    fn scanout_candidate(&self, output: OutputId) -> Option<weld_core::ScanoutCandidate> {
        let output_state = self.outputs.get(&output)?;
        crate::scanout::scanout_candidate(
            self.app.world(),
            output_state.camera,
            output_state.configuration.extent(),
        )
    }
}

impl ApplicationHost for AppShell {
    fn composition(&mut self) -> Option<&mut dyn CompositionHost> {
        Some(self)
    }
}

fn app_content_view(view: weld_core::surface::SurfaceContentView) -> SurfaceContentView {
    SurfaceContentView {
        source_x: view.source_x,
        source_y: view.source_y,
        source_width: view.source_width,
        source_height: view.source_height,
        logical_width: view.logical_width,
        logical_height: view.logical_height,
    }
}

fn app_layer_placement(
    placement: weld_core::surface::SurfaceLayerPlacement,
) -> SurfaceLayerPlacement {
    SurfaceLayerPlacement {
        layer: placement.layer,
        position: bevy::math::Vec2::new(placement.position.x, placement.position.y),
        view: app_content_view(placement.view),
    }
}

fn app_window_geometry(
    geometry: weld_core::surface::SurfaceWindowGeometry,
) -> SurfaceWindowGeometry {
    SurfaceWindowGeometry {
        origin: bevy::math::Vec2::new(geometry.origin.x, geometry.origin.y),
        view: app_content_view(geometry.view),
    }
}

fn app_input_placement(
    placement: weld_core::surface::SurfaceInputPlacement,
) -> SurfaceInputPlacement {
    SurfaceInputPlacement {
        layer: placement.layer,
        position: bevy::math::Vec2::new(placement.position.x, placement.position.y),
        regions: placement
            .regions
            .into_iter()
            .map(|region| SurfaceInputRect {
                position: bevy::math::Vec2::new(region.position.x, region.position.y),
                size: bevy::math::Vec2::new(region.size.width, region.size.height),
            })
            .collect(),
    }
}

fn client_request(action: SurfaceAction) -> ClientRequest {
    match action {
        SurfaceAction::SetPresentation { surface, rate } => {
            ClientRequest::Surface(ClientSurfaceRequest {
                surface,
                kind: ClientSurfaceRequestKind::SetPresentation { rate },
            })
        }
        SurfaceAction::Close { surface } => ClientRequest::Surface(ClientSurfaceRequest {
            surface,
            kind: ClientSurfaceRequestKind::Close,
        }),
        SurfaceAction::Focus {
            surface: Some(surface),
        } => ClientRequest::Focus(ClientFocusRequest {
            source: surface.source(),
            surface: Some(surface),
        }),
        SurfaceAction::Focus { surface: None } => ClientRequest::ClearFocus,
        SurfaceAction::Resize {
            surface,
            logical_size,
            resizing,
            fullscreen,
            layout,
        } => ClientRequest::Surface(ClientSurfaceRequest {
            surface,
            kind: ClientSurfaceRequestKind::Configure {
                layout,
                logical_size: Extent::new(logical_size.x, logical_size.y),
                resizing,
                fullscreen,
            },
        }),
        SurfaceAction::SetOutputs {
            surface,
            geometry_origin,
            outputs,
            preferred,
            preferred_scale_120,
        } => ClientRequest::Surface(ClientSurfaceRequest {
            surface,
            kind: ClientSurfaceRequestKind::SetOutputs {
                geometry_origin,
                outputs: outputs
                    .into_iter()
                    .map(|output| ClientOutputId::new(output.raw()))
                    .collect(),
                preferred: preferred.map(|output| ClientOutputId::new(output.raw())),
                preferred_scale_120,
            },
        }),
    }
}

fn advance_main_app(app: &mut App, redraw_requests: &mut RedrawRequests) -> bool {
    app.main_mut().run_default_schedule();
    let Some(messages) = app.world().get_resource::<Messages<RequestRedraw>>() else {
        return false;
    };
    redraw_requests.take(messages)
}

fn disconnect_render_time(app: &mut App) -> Result<()> {
    // Weld advances the non-pipelined main world independently of RenderApp,
    // so Automatic time must use its documented main-world clock fallback.
    // Dropping the sole receiver is load-bearing: Bevy 0.19.1's render-side
    // send_time explicitly ignores Disconnected. Re-verify both assumptions
    // when updating Bevy.
    let receiver = app
        .world_mut()
        .remove_resource::<TimeReceiver>()
        .context("Bevy RenderPlugin did not register its main-world TimeReceiver")?;
    drop(receiver);
    Ok(())
}

struct RedrawRequests(MessageCursor<RequestRedraw>);

impl RedrawRequests {
    fn new(messages: &Messages<RequestRedraw>) -> Self {
        Self(messages.get_cursor_current())
    }

    fn take(&mut self, messages: &Messages<RequestRedraw>) -> bool {
        let pending = self.0.len(messages) > 0;
        self.0.clear(messages);
        pending
    }
}

fn insert_manual_view(
    app: &mut App,
    handle: ManualTextureViewHandle,
    target: &CompositionTargetView,
    scale_factor: f64,
) {
    let size = UVec2::new(target.extent().width, target.extent().height);
    let scale_factor = scale_factor as f32;
    let mut views = app.world_mut().resource_mut::<ManualTextureViews>();
    // Render-world extraction is change-gated; keep this comparison read-only.
    if views.get(&handle).is_some_and(|view| {
        &*view.texture_view == target.view()
            && view.size == size
            && view.view_format == target.format()
            && view.scale_factor == scale_factor
    }) {
        return;
    }
    views.insert(
        handle,
        ManualTextureView {
            texture_view: target.view().clone().into(),
            size,
            view_format: target.format(),
            scale_factor,
        },
    );
}

type UnconfiguredUiRoots<'w, 's> =
    Query<'w, 's, Entity, (With<Node>, Without<ChildOf>, Without<LayoutConfig>)>;

fn disable_ui_rounding_on_roots(mut commands: Commands, roots: UnconfiguredUiRoots) {
    for root in &roots {
        commands.entity(root).insert(LayoutConfig {
            use_rounding: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use bevy::{
        app::{HierarchyPropagatePlugin, PostUpdate, PropagateSet, SubApp, Update},
        camera::{Camera, Projection},
        ecs::{
            change_detection::{DetectChanges, DetectChangesMut},
            message::MessageWriter,
            resource::Resource,
            schedule::{IntoScheduleConfigs, Schedule, ScheduleLabel},
            system::ResMut,
        },
        prelude::{ChildOf, Query, With},
        render::RenderApp,
        time::{Real, Time, TimePlugin, TimeReceiver, create_time_channels},
        ui::{
            ComputedUiTargetCamera, LayoutConfig, Node, UiScale, UiSystems,
            update::propagate_ui_target_cameras,
        },
        window::{ExitCondition, RequestRedraw, WindowPlugin},
    };

    use super::{
        App, AppShell, ClientBufferAccessResolution, CompositionTargetContract,
        ManualTextureViewHandle, ManualTextureViews, Messages, OutputGeometry,
        OwnedCompositionTarget, PRIMARY_OUTPUT_ID, RedrawRequests, UVec2, WeldOutput,
        advance_main_app, disable_ui_rounding_on_roots, disconnect_render_time, insert_manual_view,
        resolve_client_buffer_access, spawn_compositor_camera, validate_external_target,
    };
    use weld_client::{
        ClientCommitRevision, ClientSurfaceCommit, ClientSurfaceEvent, ClientSurfaceEventKind,
    };
    use weld_core::surface::{Extent, SurfaceId};
    use weld_core::{CompositionDemand, HostPolicy};

    use crate::surface_impl::{SurfaceAction, SurfaceActionQueue};

    #[cfg(feature = "test-support")]
    use bevy::{
        asset::{Assets, RenderAssetUsages},
        image::Image,
        math::Vec2,
        prelude::{
            BackgroundColor, BorderColor, BorderRadius, BoxShadow, Color, On, PositionType, UiRect,
            px,
        },
        render::view::Msaa,
        render::{
            gpu_readback::{Readback, ReadbackComplete},
            render_asset::RenderAssets,
            texture::GpuImage,
            view::screenshot::{Screenshot, ScreenshotCaptured},
        },
        text::TextFont,
        ui::{
            UiTargetCamera,
            widget::{ImageNode, NodeImageMode, Text},
        },
    };
    #[cfg(feature = "test-support")]
    use weld_client::{
        ClientOutputId, ClientSurfaceRole, DesktopLayer, LayerKeyboardInteractivity,
        LayerSurfaceState,
    };
    #[cfg(feature = "test-support")]
    use weld_core::{
        OutputConfiguration, OutputId, OutputScale,
        host::{CompositionDestination, CompositionOutputRequest},
        surface::{
            LogicalPoint, SurfaceContentView, SurfaceLayerId, SurfaceLayerPlacement,
            SurfaceWindowGeometry, WindowDecoration,
        },
    };

    #[cfg(feature = "test-support")]
    use crate::surface::{RoundedSurfaceClip, SurfaceNode, SurfaceView};
    #[cfg(feature = "test-support")]
    use crate::surface_impl::{
        SurfaceImageEncoding,
        tests::{binding_cache_allocations, set_surface_encoding},
    };

    #[derive(Resource, Default)]
    struct RenderCount(u32);

    fn request_redraw(mut requests: MessageWriter<RequestRedraw>) {
        requests.write(RequestRedraw);
        requests.write(RequestRedraw);
    }

    fn count_render(mut count: ResMut<RenderCount>) {
        count.0 += 1;
    }

    #[test]
    fn root_rounding_policy_applies_before_layout_and_after_reparenting() {
        let mut app = App::new();
        app.add_systems(
            PostUpdate,
            disable_ui_rounding_on_roots.before(UiSystems::Layout),
        );
        app.add_systems(
            PostUpdate,
            (|roots: Query<&LayoutConfig, With<Node>>| {
                assert!(roots.iter().any(|layout| !layout.use_rounding));
            })
            .in_set(UiSystems::Layout),
        );
        let root = app.world_mut().spawn(Node::default()).id();
        let child = app.world_mut().spawn((Node::default(), ChildOf(root))).id();
        let explicit = app
            .world_mut()
            .spawn((Node::default(), LayoutConfig { use_rounding: true }))
            .id();
        app.update();
        assert!(
            !app.world()
                .get::<LayoutConfig>(root)
                .expect("root policy")
                .use_rounding
        );
        assert!(app.world().get::<LayoutConfig>(child).is_none());
        assert!(
            app.world()
                .get::<LayoutConfig>(explicit)
                .expect("explicit policy")
                .use_rounding
        );
        app.world_mut().entity_mut(child).remove::<ChildOf>();
        app.update();
        assert!(
            !app.world()
                .get::<LayoutConfig>(child)
                .expect("new root policy")
                .use_rounding
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn stable_manual_views_preserve_camera_ticks_but_metric_changes_update_projection() {
        let (mut shell, _, device, _) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        let handle = shell.outputs[&PRIMARY_OUTPUT_ID].view;
        let mut frames = Vec::new();
        for time in 1..=4 {
            shell.advance_main(time);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
                .expect("render");
        }
        let projection_tick = shell
            .app
            .world()
            .entity(camera)
            .get_ref::<Projection>()
            .expect("projection")
            .last_changed();
        let camera_tick = shell
            .app
            .world()
            .entity(camera)
            .get_ref::<Camera>()
            .expect("camera")
            .last_changed();
        let view_tick = shell
            .app
            .world()
            .get_resource_ref::<ManualTextureViews>()
            .expect("views")
            .last_changed();
        let view_id = shell.app.world().resource::<ManualTextureViews>()[&handle]
            .texture_view
            .id();
        for time in 5..=8 {
            shell.advance_main(time);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
                .expect("render");
            assert_eq!(
                shell
                    .app
                    .world()
                    .entity(camera)
                    .get_ref::<Projection>()
                    .expect("projection")
                    .last_changed(),
                projection_tick
            );
            assert_eq!(
                shell
                    .app
                    .world()
                    .entity(camera)
                    .get_ref::<Camera>()
                    .expect("camera")
                    .last_changed(),
                camera_tick
            );
            assert_eq!(
                shell
                    .app
                    .world()
                    .get_resource_ref::<ManualTextureViews>()
                    .expect("views")
                    .last_changed(),
                view_tick
            );
            assert_eq!(
                shell.app.world().resource::<ManualTextureViews>()[&handle]
                    .texture_view
                    .id(),
                view_id
            );
        }
        let format = shell.outputs[&PRIMARY_OUTPUT_ID]
            .owned_target
            .target
            .format();
        let rotated = OwnedCompositionTarget::new(&device, Extent::new(64, 64), format);
        insert_manual_view(&mut shell.app, handle, &rotated.target, 1.0);
        shell.advance_main(9);
        assert_ne!(
            shell.app.world().resource::<ManualTextureViews>()[&handle]
                .texture_view
                .id(),
            view_id
        );
        assert_eq!(
            shell
                .app
                .world()
                .entity(camera)
                .get_ref::<Projection>()
                .expect("projection")
                .last_changed(),
            projection_tick
        );

        insert_manual_view(&mut shell.app, handle, &rotated.target, 2.0);
        shell.advance_main(10);
        assert_eq!(
            shell
                .app
                .world()
                .get::<Camera>(camera)
                .expect("camera")
                .logical_viewport_size(),
            Some(bevy::math::Vec2::splat(32.0))
        );
        let scaled_tick = shell
            .app
            .world()
            .entity(camera)
            .get_ref::<Projection>()
            .expect("projection")
            .last_changed();
        assert_ne!(scaled_tick, projection_tick);

        let resized = OwnedCompositionTarget::new(&device, Extent::new(128, 96), format);
        insert_manual_view(&mut shell.app, handle, &resized.target, 2.0);
        shell.advance_main(11);
        assert_eq!(
            shell
                .app
                .world()
                .get::<Camera>(camera)
                .expect("camera")
                .logical_viewport_size(),
            Some(bevy::math::Vec2::new(64.0, 48.0))
        );
        assert_ne!(
            shell
                .app
                .world()
                .entity(camera)
                .get_ref::<Projection>()
                .expect("projection")
                .last_changed(),
            scaled_tick
        );
        shell
            .app
            .world_mut()
            .get_mut::<Projection>(camera)
            .expect("projection")
            .set_changed();
        let changed = shell
            .app
            .world()
            .entity(camera)
            .get_ref::<Projection>()
            .expect("projection")
            .last_changed();
        shell.advance_main(12);
        assert_ne!(
            shell
                .app
                .world()
                .entity(camera)
                .get_ref::<Projection>()
                .expect("projection")
                .last_changed(),
            changed
        );
    }

    #[test]
    fn external_target_contract_rejects_extent_and_format_mismatches() {
        let expected = CompositionTargetContract {
            extent: Extent::new(1920, 1080),
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
        };
        assert!(
            validate_external_target(PRIMARY_OUTPUT_ID, expected, expected).is_ok(),
            "matching external targets must remain usable"
        );

        let wrong_extent = CompositionTargetContract {
            extent: Extent::new(1280, 720),
            ..expected
        };
        let extent_error = validate_external_target(PRIMARY_OUTPUT_ID, expected, wrong_extent)
            .expect_err("mismatched extent must be rejected");
        assert!(extent_error.to_string().contains("has extent"));

        let wrong_format = CompositionTargetContract {
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            ..expected
        };
        let format_error = validate_external_target(PRIMARY_OUTPUT_ID, expected, wrong_format)
            .expect_err("mismatched format must be rejected");
        assert!(format_error.to_string().contains("has format"));
    }

    #[test]
    fn client_buffer_access_rejects_unknown_sources_and_payloads_before_ecs() {
        use std::{cell::Cell, collections::HashSet, rc::Rc};

        use weld_client::{
            ClientBufferId, ClientBufferLease, ClientBufferMetadata, ClientBufferUseId,
            ClientSourceId,
        };

        let surface = SurfaceId::for_test(1);
        let registered = HashSet::from([surface.source()]);
        let completed = Rc::new(Cell::new(0));
        let lease = |source: ClientSourceId, payload: Rc<String>| {
            let completed = completed.clone();
            ClientBufferLease::new(
                ClientBufferId::new(source, 1),
                ClientBufferUseId::new(source, 1),
                ClientBufferMetadata::new(Extent::new(1, 1), false),
                payload,
                move |_| completed.set(completed.get() + 1),
            )
            .expect("matching lease source")
        };

        let unsupported = lease(surface.source(), Rc::new(String::from("unsupported")));
        assert!(matches!(
            resolve_client_buffer_access(&registered, surface, &unsupported),
            ClientBufferAccessResolution::Unsupported
        ));
        drop(unsupported);

        let foreign_source = ClientSourceId::new(9);
        let foreign = lease(foreign_source, Rc::new(String::from("foreign")));
        assert!(matches!(
            resolve_client_buffer_access(&registered, surface, &foreign),
            ClientBufferAccessResolution::SourceMismatch
        ));
        drop(foreign);

        let foreign_surface =
            weld_client::ClientSurfaceId::new(weld_client::ClientId::new(foreign_source, 1), 1);
        let unregistered = lease(foreign_source, Rc::new(String::from("unregistered")));
        assert!(matches!(
            resolve_client_buffer_access(&registered, foreign_surface, &unregistered),
            ClientBufferAccessResolution::Unregistered
        ));
        drop(unregistered);
        assert_eq!(completed.get(), 3);

        fn assert_send<T: Send>() {}
        assert_send::<crate::surface::HostSurfaceEvent>();
    }

    fn test_app() -> (App, RedrawRequests) {
        let mut app = App::new();
        app.add_plugins(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..Default::default()
        })
        .add_systems(Update, request_redraw);
        let requests = RedrawRequests::new(app.world().resource::<Messages<RequestRedraw>>());
        (app, requests)
    }

    fn snapshot_event(surface: SurfaceId, client_mapped: bool) -> ClientSurfaceEvent {
        ClientSurfaceEvent {
            surface,
            kind: ClientSurfaceEventKind::Commit(ClientSurfaceCommit::from(
                weld_client::ClientSurfaceState {
                    revision: ClientCommitRevision::new(1),
                    alpha_mode: Default::default(),
                    mapped: client_mapped,
                    root: None,
                    window_geometry: None,
                    overlays: Vec::new(),
                    inputs: Vec::new(),
                    buffers: Vec::new(),
                },
            )),
        }
    }

    #[test]
    fn consumes_redraw_requests_once_after_each_app_update() {
        let (mut app, mut requests) = test_app();

        // The full Weld app may retain messages longer through TimePlugin; this
        // minimal app exercises the shorter default per-update retention.
        assert!(advance_main_app(&mut app, &mut requests));
        assert!(!requests.take(app.world().resource::<Messages<RequestRedraw>>()));

        assert!(advance_main_app(&mut app, &mut requests));
    }

    #[test]
    fn main_advance_skips_render_app_until_composition() {
        let (mut app, mut requests) = test_app();
        let mut render_app = SubApp::new();
        render_app
            .world_mut()
            .insert_resource(RenderCount::default());
        let mut render_schedule = Schedule::new(Update);
        render_schedule.add_systems(count_render);
        render_app.world_mut().add_schedule(render_schedule);
        render_app.update_schedule = Some(Update.intern());
        app.insert_sub_app(RenderApp, render_app);

        advance_main_app(&mut app, &mut requests);
        assert_eq!(
            app.sub_app(RenderApp).world().resource::<RenderCount>().0,
            0
        );

        app.update_sub_app_by_label(RenderApp);
        assert_eq!(
            app.sub_app(RenderApp).world().resource::<RenderCount>().0,
            1
        );
    }

    #[test]
    fn disconnected_render_time_uses_the_main_world_clock_fallback() {
        let mut app = App::new();
        app.add_plugins(TimePlugin);
        let (_sender, receiver) = create_time_channels();
        app.insert_resource(receiver);

        disconnect_render_time(&mut app).expect("test receiver should be removed");
        assert!(!app.world().contains_resource::<TimeReceiver>());
        app.update();
        let first_elapsed = app.world().resource::<Time<Real>>().elapsed();
        app.update();
        let second_elapsed = app.world().resource::<Time<Real>>().elapsed();
        assert!(second_elapsed > first_elapsed);
    }

    #[test]
    fn untargeted_ui_roots_use_the_compositor_camera() {
        let mut app = App::new();
        app.init_resource::<UiScale>()
            .add_plugins(HierarchyPropagatePlugin::<ComputedUiTargetCamera>::new(
                PostUpdate,
            ))
            .configure_sets(
                PostUpdate,
                PropagateSet::<ComputedUiTargetCamera>::default(),
            )
            .add_systems(Update, propagate_ui_target_cameras);

        let output = app
            .world_mut()
            .spawn((
                WeldOutput {
                    id: PRIMARY_OUTPUT_ID,
                },
                OutputGeometry::from_physical(UVec2::ONE, 1.0),
            ))
            .id();
        let camera =
            spawn_compositor_camera(app.world_mut(), output, ManualTextureViewHandle(1), true);
        let root = app.world_mut().spawn(Node::default()).id();
        app.update();

        assert_eq!(
            app.world()
                .get::<ComputedUiTargetCamera>(root)
                .and_then(ComputedUiTargetCamera::get),
            Some(camera),
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn remote_jitter_rearms_a_policy_tick_for_the_final_snapshot() {
        let (mut shell, _, _, _) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        for tick in 0..10 {
            shell.advance_main(tick);
        }
        assert!(!shell.advance_main(10), "idle policy requests no more work");
        let surface = SurfaceId::for_test(1);
        shell.pending_surfaces.smooth_source(
            surface.source(),
            weld_client::PresentationRate::HZ_60.interval(),
        );
        // Keep age expiry out of this integration check; the portable queue
        // tests exercise expiry with an explicit clock.
        let arrival = std::time::Instant::now() + std::time::Duration::from_secs(10);
        for _ in 0..2 {
            shell
                .pending_surfaces
                .push_at(snapshot_event(surface, true), arrival);
        }
        assert!(shell.advance_main(11));
        assert!(shell.pending_surfaces.has_pending());
        assert_eq!(shell.pending_surfaces.stats().selected, 1);
        shell.advance_main(12);
        assert!(!shell.pending_surfaces.has_pending());
        assert_eq!(shell.pending_surfaces.stats().selected, 2);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn hidden_content_defers_until_visible_but_resize_acknowledgements_reach_policy() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("off-screen GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
        shell.app.world_mut().spawn((
            SurfaceNode {
                surface,
                view: SurfaceView::FullSurface,
            },
            Node {
                width: px(64),
                height: px(64),
                ..Default::default()
            },
        ));
        for tick in 0..8 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        shell
            .app
            .world_mut()
            .resource_mut::<SurfaceActionQueue>()
            .push(SurfaceAction::SetPresentation {
                surface,
                rate: None,
            });
        shell.take_client_requests();
        let selected = shell.pending_surfaces.stats().selected;
        for _ in 0..16 {
            assert_eq!(
                update_diagnostic_surface(&mut shell, surface, [255, 0, 0, 255]),
                CompositionDemand::Deferred,
            );
        }
        assert_eq!(shell.pending_surfaces.stats().selected, selected);
        assert!(
            !shell.pending_surfaces.has_pending(),
            "hidden content bypasses unrelated presentation opportunities"
        );
        shell.advance_main(8);
        assert_eq!(
            shell.pending_surfaces.stats().selected,
            selected,
            "an unrelated policy update must not admit hidden pixels",
        );
        assert_eq!(
            update_diagnostic_surface_extent(&mut shell, surface, 48, |_, _| [255, 0, 0, 255]),
            CompositionDemand::Content,
            "hidden geometry changes still wake application policy",
        );
        shell.advance_main(8);
        assert_eq!(shell.pending_surfaces.stats().selected, selected + 1);
        shell
            .app
            .world_mut()
            .resource_mut::<SurfaceActionQueue>()
            .push(SurfaceAction::Resize {
                surface,
                layout: weld_client::ToplevelLayout::Tiled,
                logical_size: UVec2::splat(48),
                resizing: false,
                fullscreen: false,
            });
        shell.take_client_requests();
        assert_eq!(
            update_diagnostic_surface_extent(&mut shell, surface, 48, |_, _| [255, 0, 0, 255]),
            CompositionDemand::Content,
            "same-size resize acknowledgements must not be deferred",
        );
        shell.advance_main(9);
        assert_eq!(
            update_diagnostic_surface_extent(&mut shell, surface, 48, |_, _| [255, 0, 0, 255]),
            CompositionDemand::Deferred,
            "resize observation is one-shot",
        );
        shell
            .app
            .world_mut()
            .resource_mut::<SurfaceActionQueue>()
            .push(SurfaceAction::SetPresentation {
                surface,
                rate: Some(weld_client::PresentationRate::HZ_60),
            });
        shell.take_client_requests();
        assert!(
            shell.take_policy_wake(),
            "showing retained content rearms admission without another client commit"
        );
        shell.advance_main(10);
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID),
            [0, 0, 255, 255],
        );
        assert!(!shell.pending_surfaces.has_pending());
        assert_eq!(
            update_diagnostic_surface_extent(&mut shell, surface, 48, |_, _| [0, 255, 0, 255]),
            CompositionDemand::Content,
            "visible content resumes ordinary composition admission",
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn presentation_ingress_defers_buffer_preparation_until_main_advance() {
        use std::cell::Cell;

        use weld_client::{
            ClientBufferId, ClientBufferLease, ClientBufferMetadata, ClientBufferUseId,
        };

        let (mut shell, _, _, _) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let surface = SurfaceId::for_test(1);
        let completed = std::rc::Rc::new(Cell::new(0));
        let metadata = ClientBufferMetadata::new(Extent::new(1, 1), true);
        for revision in 1..=3 {
            let mut event = snapshot_event(surface, true);
            let completed = completed.clone();
            let buffer = ClientBufferLease::new(
                ClientBufferId::new(surface.source(), revision),
                ClientBufferUseId::new(surface.source(), revision),
                metadata,
                std::rc::Rc::new(weld_core::dmabuf::DirectClientBufferAccess::Shm(
                    weld_core::dmabuf::WaylandShmBuffer {
                        bgra_pixels: vec![0; 4],
                        damage: None,
                    },
                )),
                move |_| completed.set(completed.get() + 1),
            )
            .expect("matching source");
            if let ClientSurfaceEventKind::Commit(commit) = &mut event.kind {
                commit
                    .make_mut()
                    .buffers
                    .push(weld_client::SurfaceBufferUpdate {
                        layer: SurfaceLayerId::new(1),
                        change: weld_client::SurfaceBufferChange::Replaced { metadata, buffer },
                    });
            }
            shell.enqueue_client_event(event);
        }
        assert_eq!(
            completed.get(),
            2,
            "latest use awaits presenter preparation"
        );
        shell.advance_main(1);
        assert_eq!(
            completed.get(),
            3,
            "SHM use completes after pixel extraction"
        );
        shell.advance_main(2);
        assert_eq!(completed.get(), 3, "idle updates do not repeat preparation");
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn border_underlap_covers_fractional_content_join_without_changing_layout() {
        use crate::border::BorderUnderlap;
        use bevy::{
            prelude::{BorderColor, FlexDirection, percent},
            ui::{ComputedNode, UiGlobalTransform, UiRect},
        };

        let output = OutputConfiguration::new(
            PRIMARY_OUTPUT_ID,
            Extent::new(64, 64),
            "1.25".parse().expect("scale"),
            LogicalPoint::ZERO,
            true,
            None,
        )
        .expect("output");
        let (mut shell, _, device, queue) =
            crate::benchmark::rendering_shell_with_outputs(vec![output], |_| {})
                .expect("GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [255; 4]);
        update_diagnostic_surface_scaled(&mut shell, surface, 43, 34., |_, _| [255; 4]);
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        let frame = shell
            .app
            .world_mut()
            .spawn((
                Node {
                    position_type: PositionType::Absolute,
                    left: px(5.25),
                    top: px(5.25),
                    width: px(40.),
                    height: px(40.),
                    border: UiRect::all(px(3.)),
                    flex_direction: FlexDirection::Column,
                    border_radius: BorderRadius::all(px(8.)),
                    ..Default::default()
                },
                BorderColor::all(Color::WHITE),
                UiTargetCamera(camera),
            ))
            .id();
        let body = shell
            .app
            .world_mut()
            .spawn((
                Node {
                    width: percent(100),
                    height: percent(100),
                    flex_direction: FlexDirection::Column,
                    overflow: bevy::ui::Overflow::clip(),
                    border_radius: BorderRadius::all(px(5.)),
                    ..Default::default()
                },
                BackgroundColor(Color::srgb(1., 0., 1.)),
                ChildOf(frame),
            ))
            .id();
        let clip = shell
            .app
            .world_mut()
            .spawn((
                RoundedSurfaceClip,
                Node {
                    width: percent(100),
                    height: percent(100),
                    overflow: bevy::ui::Overflow::clip(),
                    border_radius: BorderRadius::all(px(5.)),
                    ..Default::default()
                },
                ChildOf(body),
            ))
            .id();
        let content = shell
            .app
            .world_mut()
            .spawn((
                SurfaceNode {
                    surface,
                    view: SurfaceView::FullSurface,
                },
                Node {
                    flex_shrink: 0.,
                    ..Default::default()
                },
                ChildOf(clip),
            ))
            .id();
        let mut before = None;
        for underlap in [false, true] {
            if underlap {
                shell
                    .app
                    .world_mut()
                    .entity_mut(frame)
                    .insert(BorderUnderlap(body));
            }
            for tick in 0..6 {
                shell.advance_main(tick);
                shell
                    .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                    .expect("settle");
            }
            let geometry = (
                *shell.app.world().get::<ComputedNode>(frame).expect("frame"),
                *shell
                    .app
                    .world()
                    .get::<ComputedNode>(content)
                    .expect("surface"),
                *shell
                    .app
                    .world()
                    .get::<UiGlobalTransform>(content)
                    .expect("transform"),
            );
            let pixels = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            let offset = (31 * 64 + 10) * 4;
            assert_eq!(
                geometry.0.border().min_inset,
                Vec2::splat(3.75),
                "fractional layout insets remain exact"
            );
            if underlap {
                assert_eq!(
                    Some(geometry),
                    before,
                    "paint overlap preserves layout and surface transform"
                );
                assert_eq!(
                    &pixels[offset..offset + 4],
                    &[255; 4],
                    "contrasting backing must not leak through the join"
                );
            } else {
                before = Some(geometry);
            }
        }
        for origin in [5., 5.2, 5.4, 5.6] {
            {
                let mut node = shell.app.world_mut().get_mut::<Node>(frame).expect("frame");
                node.left = px(origin);
                node.top = px(origin);
            }
            for tick in 0..3 {
                shell.advance_main(tick);
                shell
                    .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                    .expect("settle moved frame");
            }
            let pixels = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            for coordinate in 8..55 {
                for (x, y) in [(coordinate, 31), (31, coordinate)] {
                    let offset = (y * 64 + x) * 4;
                    assert_eq!(
                        &pixels[offset..offset + 4],
                        &[255; 4],
                        "seam at ({x}, {y}), logical origin {origin}"
                    );
                }
            }
        }
        update_diagnostic_surface_scaled(&mut shell, surface, 43, 34., |_, _| [0, 255, 0, 255]);
        for tick in 0..3 {
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                .expect("settle contrasting client");
        }
        let pixels = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        let offset = (31 * 64 + 12) * 4;
        assert_eq!(
            &pixels[offset..offset + 4],
            &[0, 255, 0, 255],
            "client covers overlap"
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn snapped_surface_keeps_native_texels_inside_a_smooth_fractional_frame() {
        use crate::pixel_snap::PixelSnap;
        use bevy::{
            math::Vec2,
            ui::{ComputedNode, UiGlobalTransform, UiRect},
        };

        let output = OutputConfiguration::new(
            PRIMARY_OUTPUT_ID,
            Extent::new(64, 64),
            "1.25".parse().expect("scale"),
            LogicalPoint::ZERO,
            true,
            None,
        )
        .expect("output");
        let (mut shell, _, device, queue) =
            crate::benchmark::rendering_shell_with_outputs(vec![output], |_| {})
                .expect("diagnostic GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [0, 0, 0, 255]);
        update_diagnostic_surface_scaled(&mut shell, surface, 19, 15., |x, y| {
            let channel = if (x + y).is_multiple_of(2) { 255 } else { 0 };
            [channel, channel, channel, 255]
        });
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        let frame = shell
            .app
            .world_mut()
            .spawn((
                Node {
                    position_type: PositionType::Absolute,
                    left: px(10.3),
                    top: px(7.4),
                    width: px(32.),
                    height: px(32.),
                    padding: UiRect::all(px(2.2)),
                    ..Default::default()
                },
                BackgroundColor(Color::srgb(0., 0., 1.)),
                UiTargetCamera(camera),
            ))
            .id();
        let clip = shell
            .app
            .world_mut()
            .spawn((
                RoundedSurfaceClip,
                Node {
                    width: px(25.),
                    height: px(25.),
                    border_radius: BorderRadius::all(px(4.)),
                    overflow: bevy::ui::Overflow::clip(),
                    ..Default::default()
                },
                ChildOf(frame),
            ))
            .id();
        let content = shell
            .app
            .world_mut()
            .spawn((
                SurfaceNode {
                    surface,
                    view: SurfaceView::FullSurface,
                },
                Node {
                    flex_shrink: 0.,
                    ..Default::default()
                },
                ChildOf(clip),
            ))
            .id();
        for tick in 0..6 {
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                .expect("settle");
        }
        let world = shell.app.world();
        let node = world.get::<ComputedNode>(content).expect("content");
        let transform = world.get::<UiGlobalTransform>(content).expect("transform");
        let origin = transform.transform_point2(-0.5 * node.size());
        assert!(origin.abs_diff_eq(origin.round(), 0.0001));
        assert!(
            transform
                .transform_vector2(node.size())
                .abs_diff_eq(Vec2::splat(19.), 0.0001)
        );
        let frame_node = world.get::<ComputedNode>(frame).expect("frame");
        let frame_origin = world
            .get::<UiGlobalTransform>(frame)
            .expect("frame transform")
            .transform_point2(-0.5 * frame_node.size());
        assert!(frame_origin.abs_diff_eq(Vec2::new(12.875, 9.25), 0.0001));
        let pixels = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        for y in 5..16 {
            for x in 5..16 {
                let offset =
                    ((origin.y.round() as usize + y) * 64 + origin.x.round() as usize + x) * 4;
                let channel = if (x + y).is_multiple_of(2) { 255 } else { 0 };
                assert_eq!(
                    &pixels[offset..offset + 4],
                    &[channel, channel, channel, 255],
                    "texel {x},{y}"
                );
            }
        }
        shell
            .app
            .world_mut()
            .entity_mut(content)
            .remove::<PixelSnap>();
        for tick in 6..9 {
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                .expect("unsnapped");
        }
        let unaligned = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_ne!(
            unaligned, pixels,
            "removing the marker restores the original filtered presentation"
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn rounded_parent_clips_fitted_and_oversized_surfaces_identically() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        let parent = shell
            .app
            .world_mut()
            .spawn((
                RoundedSurfaceClip,
                Node {
                    width: px(32),
                    height: px(32),
                    overflow: bevy::ui::Overflow::clip(),
                    border_radius: BorderRadius::all(px(8)),
                    ..Default::default()
                },
                BackgroundColor(Color::srgb(0.0, 0.0, 1.0)),
                UiTargetCamera(camera),
            ))
            .id();
        let child = shell
            .app
            .world_mut()
            .spawn((
                SurfaceNode {
                    surface,
                    view: SurfaceView::FullSurface,
                },
                Node {
                    flex_shrink: 0.0,
                    border_radius: BorderRadius::all(px(8)),
                    ..Default::default()
                },
                ChildOf(parent),
            ))
            .id();
        let mut images = Vec::new();
        for size in [32, 64] {
            update_diagnostic_surface_extent(&mut shell, surface, size, |_, _| [0, 255, 0, 255]);
            for tick in 0..6 {
                shell.advance_main(tick);
                shell
                    .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                    .expect("render");
            }
            let clip = shell
                .app
                .world()
                .get::<bevy::ui::CalculatedClip>(child)
                .expect("inherited clip");
            assert!(
                clip.rects()
                    .expect("visible clip")
                    .iter()
                    .any(|clip| clip.rect.size() == Vec2::splat(32.0))
            );
            assert_eq!(
                shell
                    .app
                    .world()
                    .get::<ChildOf>(child)
                    .expect("parent")
                    .parent(),
                parent
            );
            images.push(render_owned_output(
                &mut shell,
                &device,
                &queue,
                PRIMARY_OUTPUT_ID,
            ));
        }
        let differences = images[0]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(images[1].as_chunks::<4>().0)
            .filter(|(a, b)| a != b)
            .count();
        eprintln!(
            "fitted vs oversized: {differences} differing pixels; both inherit the same 32x32 clip"
        );
        assert_eq!(
            differences, 0,
            "rounding follows the inner viewport, preserving the app's independent size"
        );
        shell
            .app
            .world_mut()
            .entity_mut(parent)
            .remove::<RoundedSurfaceClip>();
        for tick in 0..6 {
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                .expect("render without rounded clip");
        }
        assert_ne!(
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID),
            images[0],
            "removing the container clip restores the child's independent rounding"
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn bevy_screenshot_and_readback_complete_after_idle_frames() {
        #[derive(Resource, Default)]
        struct Results {
            screenshot: Option<Image>,
            readback: Option<Vec<u8>>,
        }

        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |app| {
                app.init_resource::<Results>();
            },
        )
        .expect("offscreen GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
        shell.app.world_mut().spawn((
            SurfaceNode {
                surface,
                view: SurfaceView::FullSurface,
            },
            Node::default(),
        ));
        for tick in 0..8 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        let view = shell.outputs[&PRIMARY_OUTPUT_ID].view;
        shell
            .app
            .world_mut()
            .spawn(Screenshot::texture_view(view))
            .observe(
                |capture: On<ScreenshotCaptured>, mut results: ResMut<Results>| {
                    results.screenshot = Some(capture.event().image.clone());
                },
            );
        let mut image = Image::new_fill(
            wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            wgpu::TextureDimension::D2,
            &[23, 45, 67, 255],
            wgpu::TextureFormat::Rgba8Unorm,
            RenderAssetUsages::all(),
        );
        image.texture_descriptor.usage |= wgpu::TextureUsages::COPY_SRC;
        let image = shell
            .app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(image);
        shell
            .app
            .world_mut()
            .spawn(Readback::texture(image))
            .observe(
                |readback: On<ReadbackComplete>, mut results: ResMut<Results>| {
                    results.readback = Some(readback.event().data.clone());
                },
            );
        for tick in 8..108 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            let results = shell.app.world().resource::<Results>();
            if results.screenshot.is_some() && results.readback.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let results = shell.app.world().resource::<Results>();
        let screenshot = results
            .screenshot
            .as_ref()
            .expect("Bevy screenshot completed");
        let size = screenshot.texture_descriptor.size;
        assert_eq!((size.width, size.height), (64, 64));
        let pixels = screenshot.data.as_ref().expect("screenshot pixels");
        assert_eq!(
            &pixels[(16 * 64 + 16) * 4..(16 * 64 + 16) * 4 + 4],
            &[0, 255, 0, 255]
        );
        let readback = results
            .readback
            .as_ref()
            .expect("Bevy texture readback completed");
        assert_eq!(&readback[..4], &[23, 45, 67, 255]);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn late_surface_binding_publication_draws_without_another_policy_update() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("off-screen GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
        let parent = shell
            .app
            .world_mut()
            .spawn((
                RoundedSurfaceClip,
                Node {
                    width: px(64),
                    height: px(64),
                    ..Default::default()
                },
            ))
            .id();
        shell.app.world_mut().spawn((
            SurfaceNode {
                surface,
                view: SurfaceView::FullSurface,
            },
            Node::default(),
            ChildOf(parent),
        ));
        for tick in 0..8 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        let warm = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_eq!(
            &warm[(16 * 64 + 16) * 4..(16 * 64 + 16) * 4 + 4],
            &[0, 255, 0, 255],
            "initial green surface"
        );
        set_surface_encoding(&mut shell.app, surface, SurfaceImageEncoding::Unbound);
        for tick in 8..12 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        // Native image promotion can publish readiness after main-world asset events.
        set_surface_encoding(&mut shell.app, surface, SurfaceImageEncoding::EncodedOpaque);
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID),
            [0, 255, 0, 255],
        );
        let ready_bindings = binding_cache_allocations(&shell.app);
        assert_eq!((ready_bindings.0.len(), ready_bindings.1.len()), (1, 1));
        for tick in 13..20 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            assert_eq!(
                binding_cache_allocations(&shell.app),
                ready_bindings,
                "stable frames reuse both the bind group and parameter buffer"
            );
        }
        let ready = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_eq!(
            &ready[(16 * 64 + 16) * 4..(16 * 64 + 16) * 4 + 4],
            &[0, 255, 0, 255],
            "later material preparation preserves ready parameters"
        );
        update_diagnostic_surface(&mut shell, surface, [255, 0, 0, 255]);
        assert!(
            !shell.prepare_presentation(),
            "same-size SHM pixels need no policy update"
        );
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID),
            [0, 0, 255, 255],
        );
        assert_eq!(
            binding_cache_allocations(&shell.app),
            ready_bindings,
            "SHM uploads preserve the texture, bind group and parameter buffer"
        );
        assert_eq!(
            binding_cache_allocations(&shell.app).0.len(),
            1,
            "pixel updates retain one GPU binding"
        );
        for tick in 21..29 {
            let blue = tick % 2 == 0;
            update_diagnostic_surface(
                &mut shell,
                surface,
                if blue {
                    [255, 0, 0, 255]
                } else {
                    [0, 255, 0, 255]
                },
            );
            assert!(!shell.prepare_presentation(), "content-only SHM frame");
            assert_surface_pixel(
                render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID),
                if blue {
                    [0, 0, 255, 255]
                } else {
                    [0, 255, 0, 255]
                },
            );
            assert_eq!(binding_cache_allocations(&shell.app), ready_bindings);
            assert!(
                !shell
                    .app
                    .world()
                    .resource::<crate::retained_ui::RetainedUiStats>()
                    .last_prepared,
                "changing pixels must replay prepared UI without main updates"
            );
        }
        update_diagnostic_surface_extent(&mut shell, surface, 64, |_, _| [255, 0, 0, 255]);
        assert!(shell.prepare_presentation(), "resize still requests policy");
        for tick in 29..33 {
            shell.advance_main(tick);
            assert_surface_pixel(
                render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID),
                [0, 0, 255, 255],
            );
        }
        let uploaded = shell
            .app
            .sub_app(RenderApp)
            .world()
            .resource::<RenderAssets<GpuImage>>()
            .iter()
            .filter(|(_, image)| image.texture_descriptor.label == Some("Weld retained SHM image"))
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        assert_eq!(
            uploaded.len(),
            1,
            "resize retires the previous uploaded texture"
        );
        shell
            .app
            .world_mut()
            .get_mut::<Node>(parent)
            .expect("parent")
            .display = bevy::ui::Display::None;
        for tick in 29..31 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        shell
            .app
            .world_mut()
            .get_mut::<Node>(parent)
            .expect("parent")
            .display = bevy::ui::Display::Flex;
        for tick in 31..35 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        let restored = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_eq!(
            &restored[(16 * 64 + 16) * 4..(16 * 64 + 16) * 4 + 4],
            &[0, 0, 255, 255],
            "hide/show restores the same image"
        );
        shell.app.world_mut().entity_mut(parent).despawn();
        shell.advance_main(36);
        render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        let retired = binding_cache_allocations(&shell.app);
        assert!(
            retired.0.is_empty() && retired.1.is_empty(),
            "removed selectors release cached GPU resources"
        );
        shell.enqueue_client_event(ClientSurfaceEvent {
            surface,
            kind: ClientSurfaceEventKind::Destroyed,
        });
        assert!(shell.prepare_presentation());
        for id in uploaded {
            assert!(
                shell
                    .app
                    .world()
                    .resource::<Assets<Image>>()
                    .get(id)
                    .is_none()
            );
            assert!(
                shell
                    .app
                    .sub_app(RenderApp)
                    .world()
                    .resource::<RenderAssets<GpuImage>>()
                    .get(id)
                    .is_none(),
                "destroy retires the uploaded GPU image"
            );
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn border_recolor_prepares_once_and_replays_matching_pixels() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let border = shell
            .app
            .world_mut()
            .spawn((
                Node {
                    width: px(32),
                    height: px(32),
                    border: UiRect::all(px(4)),
                    ..Default::default()
                },
                BorderColor::all(Color::srgb(1., 0., 0.)),
            ))
            .id();
        for tick in 0..8 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        let before = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        shell
            .app
            .world_mut()
            .get_mut::<BorderColor>(border)
            .expect("border")
            .set_all(Color::srgb(0., 1., 0.));
        shell.advance_main(10);
        let changed = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_ne!(
            before, changed,
            "focus color reaches the first changed frame"
        );
        assert!(
            shell
                .app
                .world()
                .resource::<crate::retained_ui::RetainedUiStats>()
                .last_prepared
        );
        let replay = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        let stats = *shell
            .app
            .world()
            .resource::<crate::retained_ui::RetainedUiStats>();
        assert!(
            !stats.last_prepared,
            "a border recolor has no render assets to settle on another frame"
        );
        assert!(
            stats.native_replayed_frames > 0,
            "unchanged replay should bypass Bevy RenderApp via the native fast path"
        );
        assert_eq!(changed, replay);
        shell
            .app
            .world_mut()
            .resource_mut::<crate::retained_ui::RetainedUiSettings>()
            .enabled = false;
        let reference = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_eq!(replay, reference, "replay matches full preparation");
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn native_replay_updates_client_surface_pixels_and_reports_sampled_commits() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let surface = SurfaceId::for_test(42);
        install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
        shell.app.world_mut().spawn((
            SurfaceNode {
                surface,
                view: SurfaceView::FullSurface,
            },
            Node::default(),
        ));
        for tick in 0..8 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        let before_stats = *shell
            .app
            .world()
            .resource::<crate::retained_ui::RetainedUiStats>();
        assert!(
            before_stats.native_replayed_frames > 0,
            "settled scene should already be using native direct replay"
        );

        // Update client content without calling advance_main (pure content-only frame).
        update_diagnostic_surface(&mut shell, surface, [255, 0, 0, 255]);
        let mut frames = Vec::new();
        assert!(
            !shell.prepare_presentation(),
            "same-size content update should not require main policy update"
        );
        shell
            .render_outputs(
                &[CompositionOutputRequest {
                    output: PRIMARY_OUTPUT_ID,
                    destination: CompositionDestination::Owned,
                }],
                &mut frames,
            )
            .expect("native replay render");
        let after_stats = *shell
            .app
            .world()
            .resource::<crate::retained_ui::RetainedUiStats>();
        assert_eq!(
            after_stats.prepared_frames, before_stats.prepared_frames,
            "content-only update must not trigger full UI preparation"
        );
        assert_eq!(
            after_stats.native_replayed_frames,
            before_stats.native_replayed_frames + 1,
            "content-only update must take the native RenderApp-bypass fast path"
        );
        assert_eq!(frames.len(), 1);
        assert!(
            frames[0]
                .surfaces
                .iter()
                .any(|sampled| sampled.surface == surface),
            "native replay must still report sampled client commits for presentation feedback"
        );
        let replayed =
            weld_core::renderer::read_owned_frame_rgba(&device, &queue, &frames[0].frame)
                .expect("read native replayed pixels");
        assert!(
            replayed
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[2] > 200 && pixel[1] == 0),
            "native replay must display the updated client buffer pixels"
        );

        shell
            .app
            .world_mut()
            .resource_mut::<crate::retained_ui::RetainedUiSettings>()
            .enabled = false;
        let reference = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_eq!(
            replayed, reference,
            "native replay pixels must match full Bevy RenderApp output bit-for-bit"
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn retained_ui_replays_clipping_transparency_and_rebuilds_after_resize() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
        let parent = shell
            .app
            .world_mut()
            .spawn((
                RoundedSurfaceClip,
                Node {
                    width: px(32),
                    height: px(32),
                    overflow: bevy::ui::Overflow::clip(),
                    border_radius: BorderRadius::all(px(8)),
                    ..Default::default()
                },
                BackgroundColor(Color::srgb(0., 0., 1.)),
            ))
            .id();
        shell.app.world_mut().spawn((
            SurfaceNode {
                surface,
                view: SurfaceView::FullSurface,
            },
            Node {
                flex_shrink: 0.,
                ..Default::default()
            },
            ChildOf(parent),
        ));
        let overlay = shell
            .app
            .world_mut()
            .spawn((
                Node {
                    position_type: PositionType::Absolute,
                    left: px(10),
                    top: px(10),
                    width: px(20),
                    height: px(20),
                    ..Default::default()
                },
                BackgroundColor(Color::srgba(1., 0., 0., 0.5)),
                bevy::ui::GlobalZIndex(10),
            ))
            .id();
        // Settle initial uploads and pipelines before comparing retained and full renders.
        for tick in 0..8 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        assert!(
            shell
                .app
                .world()
                .resource::<crate::retained_ui::RetainedUiStats>()
                .reused_frames
                > 0,
            "main-world updates must preserve unchanged prepared UI"
        );
        crate::benchmark::retained::install(&mut shell.app, &device, &queue)
            .expect("install probe");
        let mut images = Vec::new();
        for size in [32, 48] {
            {
                let mut node = shell
                    .app
                    .world_mut()
                    .get_mut::<Node>(parent)
                    .expect("frame");
                node.width = px(size);
                node.height = px(size);
            }
            update_diagnostic_surface_extent(&mut shell, surface, 64, |_, _| [0, 255, 0, 255]);
            shell.advance_main(10);
            crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
            for _ in 0..4 {
                // The probe compares replay with full preparation and a rotated output target.
                render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            }
            images.push(render_owned_output(
                &mut shell,
                &device,
                &queue,
                PRIMARY_OUTPUT_ID,
            ));
        }
        assert_ne!(images[0], images[1], "rebuild applies the resized clip");
        assert!(
            images[1]
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[1] > 200 && pixel[0] == 0),
            "surface is drawn"
        );
        assert!(
            images[1]
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] > 100 && pixel[1] > 100),
            "overlay blends with surface"
        );
        update_diagnostic_surface_extent(&mut shell, surface, 64, |_, _| [255, 0, 0, 255]);
        for tick in 0..6 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
        for _ in 0..4 {
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        let changed = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_ne!(
            changed, images[1],
            "new surface pixels reach retained batches"
        );
        assert!(
            changed
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[2] > 200 && pixel[1] == 0),
            "new blue content is visible"
        );
        let label = shell
            .app
            .world_mut()
            .spawn((
                Text::new("ABC"),
                TextFont::from_font_size(12.).with_family("monospace"),
                Node {
                    position_type: PositionType::Absolute,
                    top: px(48),
                    ..Default::default()
                },
            ))
            .id();
        let mut labels = Vec::new();
        for text in ["ABC", "XYZ"] {
            shell
                .app
                .world_mut()
                .get_mut::<Text>(label)
                .expect("label")
                .0 = text.into();
            for tick in 0..6 {
                shell.advance_main(tick);
                render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            }
            crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
            for _ in 0..4 {
                render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            }
            labels.push(render_owned_output(
                &mut shell,
                &device,
                &queue,
                PRIMARY_OUTPUT_ID,
            ));
        }
        assert_ne!(
            labels[0], labels[1],
            "text changes update cached glyph batches"
        );
        shell.app.world_mut().entity_mut(label).despawn();
        shell.app.world_mut().entity_mut(overlay).despawn();
        shell.app.world_mut().entity_mut(parent).despawn();
        shell.advance_main(11);
        crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
        for _ in 0..4 {
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        assert!(
            shell
                .app
                .world()
                .resource::<crate::retained_ui::RetainedUiStats>()
                .reused_frames
                > 0,
            "stable fixture must exercise reuse"
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn idle_layer_resize_is_drawn_without_another_client_commit() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let surface = SurfaceId::for_test(1);
        shell.enqueue_client_event(ClientSurfaceEvent {
            surface,
            kind: ClientSurfaceEventKind::Role(ClientSurfaceRole::Layer(LayerSurfaceState {
                output: ClientOutputId::new(PRIMARY_OUTPUT_ID.raw()),
                position: weld_client::LogicalPoint::ZERO,
                layer: DesktopLayer::Top,
                keyboard: LayerKeyboardInteractivity::None,
                stack_index: 0,
            })),
        });
        update_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
        let mut frames = Vec::new();
        // Warm up pipelines once, as an already-visible idle panel would have done.
        for tick in 0..8 {
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
                .expect("warmup");
        }
        for (tick, size) in [(10, 48), (20, 24), (30, 56), (40, 32)] {
            let extent = size * 2;
            shell.update_output_topology(&[OutputConfiguration::new(
                PRIMARY_OUTPUT_ID,
                Extent::new(extent, extent),
                OutputScale::default(),
                LogicalPoint::ZERO,
                true,
                None,
            )
            .expect("resized output")]);
            shell.advance_main(tick - 1);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
                .expect("output resized before panel commit");
            update_diagnostic_surface_extent(&mut shell, surface, size, |_, _| [0, 255, 0, 255]);
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
                .expect("resized panel");
            // Read the submitted frame directly; requesting another render would hide the bug.
            let pixels =
                weld_core::renderer::read_owned_frame_rgba(&device, &queue, &frames[0].frame)
                    .expect("panel readback");
            let offset = (16 * extent as usize + 16) * 4;
            assert_eq!(&pixels[offset..offset + 4], &[0, 255, 0, 255]);
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn resized_hidden_surface_updates_layout_and_pixels_without_target_change() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let surface = SurfaceId::for_test(1);
        install_diagnostic_surface(&mut shell, surface, [0, 0, 255, 255]);
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        let parent = shell
            .app
            .world_mut()
            .spawn((
                Node {
                    width: px(64),
                    height: px(64),
                    display: bevy::ui::Display::None,
                    ..Default::default()
                },
                UiTargetCamera(camera),
            ))
            .id();
        let child = shell
            .app
            .world_mut()
            .spawn((
                SurfaceNode {
                    surface,
                    view: SurfaceView::FullSurface,
                },
                ChildOf(parent),
            ))
            .id();
        let mut frames = Vec::new();
        for tick in 0..5 {
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
                .expect("hidden render");
            assert!(
                frames[0].surfaces.is_empty(),
                "hidden surface cannot receive presentation feedback"
            );
        }
        shell
            .app
            .world_mut()
            .get_mut::<Node>(parent)
            .expect("parent")
            .display = bevy::ui::Display::Flex;
        shell.advance_main(5);
        shell
            .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
            .expect("show old buffer");
        update_diagnostic_surface_extent(&mut shell, surface, 64, |x, _| {
            if x < 32 {
                [0, 255, 0, 255]
            } else {
                [255, 0, 0, 255]
            }
        });
        for tick in 6..10 {
            shell.advance_main(tick);
            shell
                .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
                .expect("resized render");
        }
        assert_eq!(
            frames[0].surfaces,
            vec![weld_core::host::SurfacePresentation {
                surface,
                revision: ClientCommitRevision::new(1),
                layer: SurfaceLayerId::new(1),
            }]
        );
        // Content-only presentation retains the same visible, prepared batch.
        shell
            .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut frames)
            .expect("retained render");
        assert_eq!(frames[0].surfaces.len(), 1);
        assert_eq!(
            shell
                .app
                .world()
                .get::<bevy::ui::ComputedNode>(child)
                .expect("surface layout")
                .size(),
            bevy::math::Vec2::splat(64.0)
        );
        let pixels = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        let offset = (48 * 64 + 48) * 4;
        assert_eq!(&pixels[offset..offset + 4], &[0, 0, 255, 255]);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn sequential_output_passes_preserve_surface_material_updates() {
        let first = OutputId::new(1);
        let second = OutputId::new(2);
        let configurations = vec![
            diagnostic_output(first, LogicalPoint::ZERO, true, 0.0),
            diagnostic_output(second, LogicalPoint::new(64.0, 0.0), false, 20.0),
        ];
        let (mut shell, _, device, queue) =
            match crate::benchmark::rendering_shell_with_outputs(configurations, |_| {}) {
                Ok(shell) => shell,
                Err(error) if error.to_string().contains("no Vulkan adapter is available") => {
                    eprintln!("skipped Vulkan surface composition diagnostic: {error}");
                    return;
                }
                Err(error) => panic!("headless two-output shell should initialize: {error}"),
            };
        let first_surface = SurfaceId::for_test(1);
        let second_surface = SurfaceId::for_test(2);
        install_diagnostic_surface(&mut shell, first_surface, [0, 0, 255, 255]);
        install_diagnostic_surface(&mut shell, second_surface, [0, 255, 0, 255]);
        let first_camera = shell.outputs[&first].camera;
        let second_camera = shell.outputs[&second].camera;
        shell.app.world_mut().spawn((
            SurfaceNode {
                surface: first_surface,
                view: SurfaceView::FullSurface,
            },
            UiTargetCamera(first_camera),
        ));
        shell.app.world_mut().spawn((
            SurfaceNode {
                surface: second_surface,
                view: SurfaceView::FullSurface,
            },
            UiTargetCamera(second_camera),
        ));

        for time in 1..=5 {
            shell.advance_main(time);
            let mut frames = Vec::new();
            shell
                .render_outputs(&[owned_request(first), owned_request(second)], &mut frames)
                .expect("initial surface assets should settle");
        }
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, first),
            [255, 0, 0, 255],
        );
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, second),
            [0, 255, 0, 255],
        );

        update_diagnostic_surface(&mut shell, first_surface, [255, 0, 0, 255]);
        update_diagnostic_surface(&mut shell, second_surface, [0, 255, 255, 255]);
        shell.advance_main(6);
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, first),
            [0, 0, 255, 255],
        );
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, second),
            [255, 255, 0, 255],
        );

        update_diagnostic_surface(&mut shell, first_surface, [255, 0, 255, 255]);
        update_diagnostic_surface(&mut shell, second_surface, [255, 255, 0, 255]);
        shell.advance_main(7);
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, second),
            [0, 255, 255, 255],
        );
        assert_surface_pixel(
            render_owned_output(&mut shell, &device, &queue, first),
            [255, 0, 255, 255],
        );
        let format = shell.outputs[&first].owned_target.target.format();
        for (time, bgra, rgba) in [
            (8, [0, 255, 0, 255], [0, 255, 0, 255]),
            (9, [255, 0, 0, 255], [0, 0, 255, 255]),
        ] {
            let external = OwnedCompositionTarget::new(&device, Extent::new(64, 64), format);
            update_diagnostic_surface(&mut shell, first_surface, bgra);
            shell.advance_main(time);
            shell
                .render_outputs(
                    &[CompositionOutputRequest {
                        output: first,
                        destination: CompositionDestination::External(external.target.clone()),
                    }],
                    &mut Vec::new(),
                )
                .expect("rotated external target");
            assert_surface_pixel(
                weld_core::renderer::read_owned_frame_rgba(&device, &queue, &external.frame())
                    .expect("external target pixels"),
                rgba,
            );
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn compositor_msaa_does_not_change_rounded_translucent_ui_or_shadows() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        shell.app.world_mut().spawn((
            Node {
                position_type: PositionType::Absolute,
                left: px(8.25),
                top: px(5.75),
                width: px(41.5),
                height: px(37.5),
                border_radius: BorderRadius::all(px(9.25)),
                ..Default::default()
            },
            BackgroundColor(Color::srgba(0.2, 0.6, 0.9, 0.8)),
            BoxShadow::new(
                Color::srgba(0.0, 0.0, 0.0, 0.7),
                px(2.5),
                px(3.25),
                px(1.0),
                px(6.0),
            ),
            UiTargetCamera(camera),
        ));
        let mut images = Vec::new();
        for samples in [Msaa::Sample4, Msaa::Off] {
            *shell
                .app
                .world_mut()
                .get_mut::<Msaa>(camera)
                .expect("camera samples") = samples;
            for time in 1..=5 {
                shell.advance_main(time);
                shell
                    .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                    .expect("settle UI");
            }
            images.push(render_owned_output(
                &mut shell,
                &device,
                &queue,
                PRIMARY_OUTPUT_ID,
            ));
        }
        assert!(
            images[0]
                .chunks_exact(4)
                .collect::<std::collections::HashSet<_>>()
                .len()
                > 12,
            "the fixture must include antialiased/shadow pixels"
        );
        let differing_bytes = images[0]
            .iter()
            .zip(&images[1])
            .filter(|(before, after)| before != after)
            .count();
        assert_eq!(
            differing_bytes, 0,
            "UI and shadow antialiasing must be unchanged"
        );
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn compositor_ui_invalidates_regular_and_tiled_image_bindings() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let make_image = |size, color: [u8; 4]| {
            Image::new_fill(
                wgpu::Extent3d {
                    width: size,
                    height: size,
                    depth_or_array_layers: 1,
                },
                wgpu::TextureDimension::D2,
                &color,
                wgpu::TextureFormat::Rgba8UnormSrgb,
                RenderAssetUsages::default(),
            )
        };
        let image = shell
            .app
            .world_mut()
            .resource_mut::<Assets<Image>>()
            .add(make_image(4, [255, 0, 0, 255]));
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        for (left, image_mode) in [
            (0.0, NodeImageMode::Stretch),
            (
                32.0,
                NodeImageMode::Tiled {
                    tile_x: true,
                    tile_y: true,
                    stretch_value: 4.0,
                },
            ),
        ] {
            shell.app.world_mut().spawn((
                Node {
                    position_type: PositionType::Absolute,
                    left: px(left),
                    width: px(32.0),
                    height: px(32.0),
                    ..Default::default()
                },
                ImageNode {
                    image: image.clone(),
                    image_mode,
                    ..Default::default()
                },
                UiTargetCamera(camera),
            ));
        }
        // Resize under the same asset ID to force a new GPU texture rather than
        // an in-place upload. Both UI pipelines must invalidate their bindings.
        for (size, color) in [
            (4, [255, 0, 0, 255]),
            (8, [0, 255, 0, 255]),
            (16, [0, 0, 255, 255]),
        ] {
            *shell
                .app
                .world_mut()
                .resource_mut::<Assets<Image>>()
                .get_mut(&image)
                .expect("fixture image") = make_image(size, color);
            for time in 1..=5 {
                shell.advance_main(time);
                shell
                    .render_outputs(&[owned_request(PRIMARY_OUTPUT_ID)], &mut Vec::new())
                    .expect("settle image upload");
            }
            let pixels = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            for x in [16, 48] {
                let offset = (16 * 64 + x) * 4;
                assert_eq!(&pixels[offset..offset + 4], &color, "UI image at x={x}");
            }
        }
    }

    #[cfg(feature = "test-support")]
    fn diagnostic_output(
        id: OutputId,
        position: LogicalPoint,
        primary: bool,
        physical_x: f64,
    ) -> OutputConfiguration {
        OutputConfiguration::new(
            id,
            Extent::new(64, 64),
            OutputScale::default(),
            position,
            primary,
            None,
        )
        .and_then(|output| output.with_footprint_position(physical_x, 0.0))
        .expect("diagnostic output should be valid")
    }

    #[cfg(feature = "test-support")]
    fn install_diagnostic_surface(shell: &mut AppShell, surface: SurfaceId, bgra: [u8; 4]) {
        shell.enqueue_client_event(ClientSurfaceEvent {
            surface,
            kind: ClientSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Toplevel(
                weld_client::ToplevelState {
                    parent: None,
                    decoration: WindowDecoration::ClientSide,
                    hints: Default::default(),
                },
            )),
        });
        update_diagnostic_surface(shell, surface, bgra);
    }

    #[cfg(feature = "test-support")]
    fn update_diagnostic_surface(
        shell: &mut AppShell,
        surface: SurfaceId,
        bgra: [u8; 4],
    ) -> CompositionDemand {
        update_diagnostic_surface_extent(shell, surface, 32, |_, _| bgra)
    }

    #[cfg(feature = "test-support")]
    fn update_diagnostic_surface_extent(
        shell: &mut AppShell,
        surface: SurfaceId,
        size: u32,
        pixel: impl Fn(u32, u32) -> [u8; 4],
    ) -> CompositionDemand {
        update_diagnostic_surface_scaled(shell, surface, size, size as f32, pixel)
    }

    #[cfg(feature = "test-support")]
    fn update_diagnostic_surface_scaled(
        shell: &mut AppShell,
        surface: SurfaceId,
        size: u32,
        logical_size: f32,
        pixel: impl Fn(u32, u32) -> [u8; 4],
    ) -> CompositionDemand {
        let view = SurfaceContentView {
            source_x: 0.0,
            source_y: 0.0,
            source_width: size as f32,
            source_height: size as f32,
            logical_width: logical_size,
            logical_height: logical_size,
        };
        let layer = SurfaceLayerId::new(1);
        let pixels = (0..size * size)
            .flat_map(|index| pixel(index % size, index / size))
            .collect();
        let metadata = weld_client::ClientBufferMetadata::new(Extent::new(size, size), true);
        let lease = weld_client::ClientBufferLease::new(
            weld_client::ClientBufferId::new(weld_core::WAYLAND_CLIENT_SOURCE, 1),
            weld_client::ClientBufferUseId::new(weld_core::WAYLAND_CLIENT_SOURCE, 1),
            metadata,
            std::rc::Rc::new(weld_core::dmabuf::DirectClientBufferAccess::Shm(
                weld_core::dmabuf::WaylandShmBuffer {
                    bgra_pixels: pixels,
                    damage: None,
                },
            )),
            |_| {},
        )
        .expect("matching diagnostic buffer source");
        shell.enqueue_client_event(ClientSurfaceEvent {
            surface,
            kind: ClientSurfaceEventKind::Commit(ClientSurfaceCommit::from(
                weld_client::ClientSurfaceState {
                    revision: ClientCommitRevision::new(1),
                    alpha_mode: Default::default(),
                    mapped: true,
                    root: Some(SurfaceLayerPlacement {
                        layer,
                        position: LogicalPoint::ZERO,
                        view,
                    }),
                    window_geometry: Some(SurfaceWindowGeometry {
                        origin: LogicalPoint::ZERO,
                        view,
                    }),
                    overlays: Vec::new(),
                    inputs: Vec::new(),
                    buffers: vec![weld_client::SurfaceBufferUpdate {
                        layer,
                        change: weld_client::SurfaceBufferChange::Replaced {
                            metadata,
                            buffer: lease,
                        },
                    }],
                },
            )),
        })
    }

    #[cfg(feature = "test-support")]
    fn owned_request(output: OutputId) -> CompositionOutputRequest {
        CompositionOutputRequest {
            output,
            destination: CompositionDestination::Owned,
        }
    }

    #[cfg(feature = "test-support")]
    fn render_owned_output(
        shell: &mut AppShell,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        output: OutputId,
    ) -> Vec<u8> {
        let mut frames = Vec::new();
        shell
            .render_outputs(&[owned_request(output)], &mut frames)
            .expect("diagnostic output should render");
        let frame = frames
            .first()
            .expect("diagnostic render should return one frame");
        weld_core::renderer::read_owned_frame_rgba(device, queue, &frame.frame)
            .expect("diagnostic output should be readable")
    }

    #[cfg(feature = "test-support")]
    fn assert_surface_pixel(pixels: Vec<u8>, expected: [u8; 4]) {
        const TARGET_WIDTH: usize = 64;
        let offset = (16 * TARGET_WIDTH + 16) * 4;
        assert_eq!(&pixels[offset..offset + 4], expected.as_slice());
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn retained_ui_restores_image_and_text_after_display_none_toggle_with_settlement() {
        let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
            vec![diagnostic_output(
                PRIMARY_OUTPUT_ID,
                LogicalPoint::ZERO,
                true,
                0.0,
            )],
            |_| {},
        )
        .expect("diagnostic GPU shell");
        let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
        let icon = shell
            .app
            .world_mut()
            .resource_mut::<bevy::asset::Assets<bevy::image::Image>>()
            .add(bevy::image::Image::new_fill(
                wgpu::Extent3d {
                    width: 8,
                    height: 8,
                    depth_or_array_layers: 1,
                },
                wgpu::TextureDimension::D2,
                &[255, 0, 0, 255],
                wgpu::TextureFormat::Rgba8UnormSrgb,
                bevy::asset::RenderAssetUsages::RENDER_WORLD,
            ));
        let root = shell
            .app
            .world_mut()
            .spawn((
                Node {
                    display: bevy::ui::Display::Flex,
                    width: px(64),
                    height: px(64),
                    ..Default::default()
                },
                BackgroundColor(Color::srgb(0.0, 0.0, 0.0)),
                UiTargetCamera(camera),
            ))
            .id();
        shell.app.world_mut().spawn((
            bevy::ui::widget::ImageNode::new(icon),
            Node {
                width: px(24),
                height: px(24),
                ..Default::default()
            },
            ChildOf(root),
        ));
        shell.app.world_mut().spawn((
            bevy::ui::widget::Text::new("Title"),
            TextFont::from_font_size(14.0),
            bevy::text::TextColor(Color::WHITE),
            ChildOf(root),
        ));
        for tick in 0..6 {
            shell.advance_main(tick);
            let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        let baseline = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert!(
            baseline.chunks_exact(4).any(|px| px[0] > 200 && px[1] < 20),
            "baseline frame should draw the red icon"
        );

        // Hide the root (workspace switch away) and settle.
        shell
            .app
            .world_mut()
            .get_mut::<Node>(root)
            .expect("root")
            .display = bevy::ui::Display::None;
        shell.advance_main(6);
        let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        while shell.take_render_settlement() {
            let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }

        // Show the root again (workspace switch back) and advance only what
        // redraw / render-settlement wakes request.
        shell
            .app
            .world_mut()
            .get_mut::<Node>(root)
            .expect("root")
            .display = bevy::ui::Display::Flex;
        let mut tick = 7;
        loop {
            let redraw = shell.advance_main(tick);
            tick += 1;
            let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            if !redraw {
                break;
            }
            assert!(tick < 20, "redraw loop did not settle");
        }
        let mut settlement_steps = 0;
        while shell.take_render_settlement() {
            let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
            settlement_steps += 1;
            assert!(settlement_steps < 10, "render settlement did not converge");
        }
        let restored = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        assert_eq!(
            restored, baseline,
            "restored workspace frame must match baseline icon and text pixels"
        );
    }

    #[test]
    fn shell_sync_state_tracks_presentation_checks_wakes_and_settlement() {
        use super::{
            AssetWakeState, MainUiCheck, SettlementStatus, ShellSyncEvent, ShellSyncState,
            SurfaceIngressChange,
        };

        let mut sync = ShellSyncState::initial();
        assert!(!sync.presentation_prepared());
        assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);
        assert_eq!(sync.take_main_ui_check(), MainUiCheck::Skip);

        sync.apply(ShellSyncEvent::PresentationPrepared(
            SurfaceIngressChange::Unchanged,
        ));
        assert!(sync.presentation_prepared());
        assert_eq!(sync.take_main_ui_check(), MainUiCheck::Skip);

        sync.apply(ShellSyncEvent::PresentationPrepared(
            SurfaceIngressChange::Changed,
        ));
        assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);

        sync.apply(ShellSyncEvent::SurfaceBindingsChanged);
        assert_eq!(sync.take_asset_wake(), AssetWakeState::Pending);
        assert_eq!(sync.take_asset_wake(), AssetWakeState::Idle);
        assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);

        sync.apply(ShellSyncEvent::AssetsPending);
        sync.apply(ShellSyncEvent::AdvanceMainStarted);
        assert!(!sync.presentation_prepared());
        assert_eq!(sync.take_asset_wake(), AssetWakeState::Idle);
        assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);

        sync.apply(ShellSyncEvent::RenderCompleted(
            SettlementStatus::NeedsFollowUp,
        ));
        assert!(sync.take_settlement().needs_follow_up());
        assert!(!sync.take_settlement().needs_follow_up());
    }
}
