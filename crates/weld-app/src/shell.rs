//! Bevy-owned compositor scene rendered into a Weld-owned wgpu texture.

mod diagnostics;
mod fonts;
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
    text::TextPlugin,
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
        .add_after::<TextPlugin>(fonts::FontAtlasSources)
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
        crate::retained_ui::configure_render_lifetimes(&mut app)?;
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
            let replaced = if let Some(render) = self.benchmark_presentation {
                render(&mut self.app, frames)?
            } else {
                false
            };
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
#[path = "shell_tests.rs"]
mod tests;
