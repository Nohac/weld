//! Shared Smithay output-manager ownership and batched physical presentation.

use std::{collections::HashMap, path::Path, time::Duration};

use anyhow::{Context, Result};
use smithay::{
    backend::drm::{
        DrmError,
        compositor::{FrameError, FrameFlags, PrimaryPlaneElement, RenderFrameError},
        output::DrmOutputRenderElements,
    },
    reexports::drm::control::crtc,
};
use tracing::warn;

use crate::{
    OutputId, OutputScale,
    cursor::{CursorConfiguration, CursorImage},
    dmabuf::DmabufReleaseId,
    host::{CompositionFrame, CompositionHost, ScanoutCandidate, SurfacePresentation},
    input::InputPosition,
    server::ServerState,
    surface::SurfaceId,
};
use smithay::backend::renderer::utils::Buffer as WaylandBuffer;
use weld_client::{ClientCommitRevision, SurfaceLayerId};

use crate::runtime::callbacks::{CallbackLedger, complete_callback_batches, stage_callback_batch};

use super::{
    cursor::{CursorResources, CursorState},
    device::{OutputManager, PhysicalOutput, SubmittedFrame},
    output::SelectedOutput,
    renderer::{
        BatchFinish, CompositionElement, DrmRenderState, DrmRenderer, OutputElement, ScanoutSlot,
    },
    schedule::OutputDemand,
};

pub(super) struct FrameDelivery<'a> {
    pub server: &'a mut ServerState,
    pub callbacks: &'a mut CallbackLedger,
    pub capture_worker: &'a crate::renderer::capture_task::CaptureWorker,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum DeferredPresent {
    #[default]
    None,
    Pending,
}

impl DeferredPresent {
    pub(super) const fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }

    pub(super) const fn into_demand(self) -> OutputDemand {
        match self {
            Self::None => OutputDemand::Clean,
            Self::Pending => OutputDemand::PresentOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RetiredFrame {
    pub(super) lock_generation: Option<u64>,
    pub(super) presentation_id: Option<u64>,
    pub(super) deferred_present: DeferredPresent,
}

enum FlipState {
    Idle,
    InFlight {
        presentation_id: Option<u64>,
        deferred: DeferredPresent,
        queued_scanout_release: Option<DmabufReleaseId>,
        feedback: Option<crate::server::presentation_time::OutputFeedback>,
    },
}

enum OutputLifecycle {
    Active {
        generation: u64,
        active_scanout_release: Option<DmabufReleaseId>,
        active_overlay: Option<(SurfaceId, SurfaceLayerId)>,
        flip: FlipState,
    },
    Unavailable,
}

enum OutputLifecycleEvent {
    DeferPresent,
    QueueFrame {
        presentation_id: Option<u64>,
        queued_scanout_release: Option<DmabufReleaseId>,
        feedback: Option<crate::server::presentation_time::OutputFeedback>,
    },
    RetireFrame {
        submitted_generation: u64,
        lock_generation: Option<u64>,
    },
    SetActiveOverlay(Option<(SurfaceId, SurfaceLayerId)>),
    Pause,
    Activate,
    MarkUnavailable,
}

enum OutputLifecycleEffect {
    None,
    Queued {
        stale_release: Option<DmabufReleaseId>,
    },
    Retired {
        frame: RetiredFrame,
        retired_scanout_release: Option<DmabufReleaseId>,
        feedback: Option<crate::server::presentation_time::OutputFeedback>,
    },
    Releases(Vec<DmabufReleaseId>),
}

impl OutputLifecycle {
    const fn new() -> Self {
        Self::Active {
            generation: 0,
            active_scanout_release: None,
            active_overlay: None,
            flip: FlipState::Idle,
        }
    }

    const fn is_available(&self) -> bool {
        matches!(self, Self::Active { .. })
    }

    const fn is_idle(&self) -> bool {
        matches!(
            self,
            Self::Active {
                flip: FlipState::Idle,
                ..
            }
        )
    }

    const fn generation(&self) -> Option<u64> {
        match self {
            Self::Active { generation, .. } => Some(*generation),
            Self::Unavailable => None,
        }
    }

    const fn active_overlay(&self) -> Option<(SurfaceId, SurfaceLayerId)> {
        match self {
            Self::Active { active_overlay, .. } => *active_overlay,
            Self::Unavailable => None,
        }
    }

    fn apply(&mut self, event: OutputLifecycleEvent) -> OutputLifecycleEffect {
        match (self, event) {
            (Self::Unavailable, _) => OutputLifecycleEffect::None,
            (state, OutputLifecycleEvent::MarkUnavailable) => {
                let previous = std::mem::replace(state, Self::Unavailable);
                let mut releases = Vec::new();
                if let Self::Active {
                    active_scanout_release,
                    flip,
                    ..
                } = previous
                {
                    if let FlipState::InFlight {
                        queued_scanout_release,
                        ..
                    } = flip
                    {
                        releases.extend(queued_scanout_release);
                    }
                    releases.extend(active_scanout_release);
                }
                OutputLifecycleEffect::Releases(releases)
            }
            (
                Self::Active {
                    flip: FlipState::InFlight { deferred, .. },
                    ..
                },
                OutputLifecycleEvent::DeferPresent,
            ) => {
                *deferred = DeferredPresent::Pending;
                OutputLifecycleEffect::None
            }
            (
                Self::Active {
                    flip: FlipState::Idle,
                    ..
                },
                OutputLifecycleEvent::DeferPresent,
            ) => OutputLifecycleEffect::None,
            (
                Self::Active { flip, .. },
                OutputLifecycleEvent::QueueFrame {
                    presentation_id,
                    queued_scanout_release,
                    feedback,
                },
            ) => {
                let previous = std::mem::replace(
                    flip,
                    FlipState::InFlight {
                        presentation_id,
                        deferred: DeferredPresent::None,
                        queued_scanout_release,
                        feedback,
                    },
                );
                let stale_release = match previous {
                    FlipState::Idle => None,
                    FlipState::InFlight {
                        queued_scanout_release,
                        ..
                    } => queued_scanout_release,
                };
                OutputLifecycleEffect::Queued { stale_release }
            }
            (
                Self::Active {
                    generation,
                    active_scanout_release,
                    flip,
                    ..
                },
                OutputLifecycleEvent::RetireFrame {
                    submitted_generation,
                    lock_generation,
                },
            ) => {
                // A delayed pre-suspend flip must leave the resumed frame's admission
                // and feedback intact while Smithay advances its scanout queue.
                if *generation != submitted_generation {
                    return OutputLifecycleEffect::None;
                }
                let previous = std::mem::replace(flip, FlipState::Idle);
                match previous {
                    FlipState::InFlight {
                        presentation_id,
                        deferred,
                        queued_scanout_release,
                        feedback,
                    } => {
                        let retired_scanout_release =
                            std::mem::replace(active_scanout_release, queued_scanout_release);
                        OutputLifecycleEffect::Retired {
                            frame: RetiredFrame {
                                lock_generation,
                                presentation_id,
                                deferred_present: deferred,
                            },
                            retired_scanout_release,
                            feedback,
                        }
                    }
                    FlipState::Idle => {
                        let retired_scanout_release = active_scanout_release.take();
                        OutputLifecycleEffect::Retired {
                            frame: RetiredFrame {
                                lock_generation,
                                presentation_id: None,
                                deferred_present: DeferredPresent::None,
                            },
                            retired_scanout_release,
                            feedback: None,
                        }
                    }
                }
            }
            (
                Self::Active { active_overlay, .. },
                OutputLifecycleEvent::SetActiveOverlay(overlay),
            ) => {
                *active_overlay = overlay;
                OutputLifecycleEffect::None
            }
            (
                Self::Active {
                    active_scanout_release,
                    active_overlay,
                    flip,
                    ..
                },
                OutputLifecycleEvent::Pause,
            ) => {
                *active_overlay = None;
                let mut releases = Vec::new();
                if let FlipState::InFlight {
                    queued_scanout_release,
                    feedback,
                    ..
                } = flip
                {
                    *feedback = None;
                    releases.extend(queued_scanout_release.take());
                }
                releases.extend(active_scanout_release.take());
                OutputLifecycleEffect::Releases(releases)
            }
            (
                Self::Active {
                    generation, flip, ..
                },
                OutputLifecycleEvent::Activate,
            ) => {
                *generation = generation.wrapping_add(1);
                let mut releases = Vec::new();
                if let FlipState::InFlight {
                    queued_scanout_release,
                    ..
                } = std::mem::replace(flip, FlipState::Idle)
                {
                    releases.extend(queued_scanout_release);
                }
                OutputLifecycleEffect::Releases(releases)
            }
        }
    }
}

fn complete_queued_callbacks(
    presentation_id: Option<u64>,
    output: OutputId,
    callbacks: &mut CallbackLedger,
) -> Vec<u64> {
    // Successful submission opens the client's next draw opportunity while
    // this physical frame remains admitted until its page-flip completes.
    presentation_id.map_or_else(Vec::new, |id| callbacks.retire(id, output))
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct PhysicalRenderOutcome {
    pub(super) queued: Vec<OutputId>,
    pub(super) empty: Vec<OutputId>,
    pub(super) busy: Vec<OutputId>,
    pub(super) retry: Vec<OutputId>,
    pub(super) inactive: bool,
}

struct PhysicalOutputState {
    frame_interval: Duration,
    id: OutputId,
    crtc: crtc::Handle,
    output: PhysicalOutput,
    gamma: Option<super::gamma::GammaDevice>,
    composition: CompositionElement,
    scanout: ScanoutSlot,
    cursor: CursorState,
    lifecycle: OutputLifecycle,
    logical_origin: crate::surface::LogicalPoint,
    extent: crate::surface::Extent,
    scale: OutputScale,
}

impl PhysicalOutputState {
    fn disable(&mut self, releases: &mut Vec<DmabufReleaseId>) {
        self.scanout.clear();
        if let OutputLifecycleEffect::Releases(output_releases) =
            self.lifecycle.apply(OutputLifecycleEvent::MarkUnavailable)
        {
            releases.extend(output_releases);
        }
    }
}

pub(super) struct PhysicalDesktop {
    lock_composition: crate::renderer::session_lock::LockComposition,
    manager: OutputManager,
    render_state: DrmRenderState,
    outputs: Vec<PhysicalOutputState>,
}

impl PhysicalDesktop {
    pub(super) fn new(
        mut manager: OutputManager,
        mut render_state: DrmRenderState,
        selected_outputs: &[SelectedOutput],
        server: &ServerState,
    ) -> Result<Self> {
        let mut outputs = Vec::with_capacity(selected_outputs.len());
        let cursor_resources = CursorResources::default();
        for selected in selected_outputs {
            let native_output = server
                .native_output(selected.id)
                .context("Wayland server did not install a selected DRM output")?;
            let output = {
                let mut renderer = render_state.renderer(selected.id);
                let render_elements: DrmOutputRenderElements<
                    DrmRenderer<'_>,
                    OutputElement<DrmRenderer<'_>>,
                > = DrmOutputRenderElements::default();
                manager
                    .lock()
                    .initialize_output(
                        selected.crtc,
                        selected.mode,
                        &[selected.connector.handle()],
                        &native_output,
                        None,
                        &mut renderer,
                        &render_elements,
                    )
                    .with_context(|| {
                        format!("Smithay failed to initialize DRM output {:?}", selected.id)
                    })?
            };
            let gamma = output
                .with_compositor(|compositor| {
                    let surface = compositor.surface();
                    super::gamma::GammaDevice::new(
                        surface.device_fd().clone(),
                        surface.crtc(),
                        surface.is_legacy(),
                    )
                })
                .unwrap_or_else(|error| {
                    tracing::warn!(output = ?selected.id, %error, "output gamma unavailable");
                    None
                });
            outputs.push(PhysicalOutputState {
                gamma,
                frame_interval: selected.configuration.presentation_rate().interval(),
                id: selected.id,
                crtc: selected.crtc,
                output,
                composition: CompositionElement::new(selected.id, selected.configuration.extent())?,
                scanout: ScanoutSlot::new(),
                cursor: CursorState::new(
                    CursorConfiguration::default(),
                    selected.configuration.scale().value(),
                    cursor_resources.clone(),
                )?,
                lifecycle: OutputLifecycle::new(),
                logical_origin: selected.configuration.position(),
                extent: selected.configuration.extent(),
                scale: selected.configuration.scale(),
            });
        }
        if let Some(first) = selected_outputs.first() {
            let mut renderer = render_state.renderer(first.id);
            let render_elements: DrmOutputRenderElements<
                DrmRenderer<'_>,
                OutputElement<DrmRenderer<'_>>,
            > = DrmOutputRenderElements::default();
            manager
                .lock()
                .try_to_restore_modifiers(&mut renderer, &render_elements)
                .context("Smithay failed to restore explicit output modifiers")?;
        }
        Ok(Self {
            lock_composition: crate::renderer::session_lock::LockComposition::new(
                render_state.device().clone(),
                render_state.queue().clone(),
            ),
            manager,
            render_state,
            outputs,
        })
    }

    pub(super) fn gamma_capabilities(&self) -> Vec<(OutputId, u32)> {
        self.outputs
            .iter()
            .filter_map(|output| output.gamma.as_ref().map(|gamma| (output.id, gamma.size())))
            .collect()
    }

    pub(super) fn service_gamma(&mut self, server: &mut ServerState) {
        for output in &mut self.outputs {
            if !output.lifecycle.is_available() {
                server.remove_gamma_output(output.id);
                if let Some(gamma) = output.gamma.take()
                    && let Err(error) = gamma.apply(None)
                {
                    tracing::warn!(output = ?output.id, %error, "could not restore unavailable output gamma");
                }
                continue;
            }
            if !output.lifecycle.is_idle() {
                continue;
            }
            let Some(gamma) = &output.gamma else {
                continue;
            };
            if let Err(error) = server.service_gamma(output.id, |ramp| gamma.apply(ramp)) {
                tracing::warn!(output = ?output.id, %error, "output gamma control failed");
                if let Err(error) = gamma.apply(None) {
                    tracing::warn!(%error, "could not restore output gamma after failure");
                }
                output.gamma = None;
            }
        }
    }

    /// Called before releasing the DRM device; the protocol retains its desired
    /// table separately for reapplication on the next activation.
    pub(super) fn restore_gamma(&self) {
        for output in &self.outputs {
            if let Some(gamma) = &output.gamma
                && let Err(error) = gamma.apply(None)
            {
                tracing::warn!(output = ?output.id, %error, "could not restore original output gamma");
            }
        }
    }

    pub(super) fn request_all_compositions(&mut self) {
        for output in &mut self.outputs {
            output.composition.mark_dirty();
        }
    }

    /// Marks composition elements dirty, skipping outputs whose sole change is
    /// an already-active hardware overlay surface so the primary plane can stay
    /// untouched while the overlay plane flips.
    pub(super) fn request_compositions_for_content(&mut self, sole_committed: Option<SurfaceId>) {
        for output in &mut self.outputs {
            let overlay_only = sole_committed.is_some_and(|surface| {
                output
                    .lifecycle
                    .active_overlay()
                    .is_some_and(|(overlay_surface, _)| overlay_surface == surface)
            });
            if !overlay_only {
                output.composition.mark_dirty();
            }
        }
    }

    pub(super) fn unavailable_output_ids(&self) -> impl Iterator<Item = OutputId> + '_ {
        self.outputs
            .iter()
            .filter(|output| !output.lifecycle.is_available())
            .map(|output| output.id)
    }

    pub(super) fn set_cursor_position(&mut self, position: InputPosition) -> Vec<OutputId> {
        const CURSOR_OVERLAP_MARGIN: f64 = 256.0;
        let mut touched = Vec::new();
        for output in &mut self.outputs {
            let previous = output.cursor.position();
            let next = InputPosition::new(
                position.x - f64::from(output.logical_origin.x),
                position.y - f64::from(output.logical_origin.y),
            );
            output.cursor.set_position(next);
            let width = f64::from(output.extent.width) / output.scale.value();
            let height = f64::from(output.extent.height) / output.scale.value();
            let near = |point: InputPosition| {
                point.x >= -CURSOR_OVERLAP_MARGIN
                    && point.x <= width + CURSOR_OVERLAP_MARGIN
                    && point.y >= -CURSOR_OVERLAP_MARGIN
                    && point.y <= height + CURSOR_OVERLAP_MARGIN
            };
            if near(previous) || near(next) {
                touched.push(output.id);
            }
        }
        touched
    }

    pub(super) fn set_cursor_image(&mut self, image: CursorImage) -> Result<()> {
        for output in &mut self.outputs {
            output.cursor.set_image(image.clone())?;
        }
        Ok(())
    }

    pub(super) fn set_cursor_configuration(
        &mut self,
        configuration: CursorConfiguration,
    ) -> Result<()> {
        for output in &mut self.outputs {
            output.cursor.set_configuration(configuration.clone())?;
        }
        Ok(())
    }

    pub(super) fn update_configurations(
        &mut self,
        configurations: &[crate::OutputConfiguration],
    ) -> Result<()> {
        let prepared = configurations
            .iter()
            .map(|configuration| {
                let index = self
                    .outputs
                    .iter()
                    .position(|output| output.id == configuration.id())
                    .context("updated output is not physically available")?;
                let cursor = self.outputs[index]
                    .cursor
                    .with_scale(configuration.scale().value())?;
                Ok((index, configuration, cursor))
            })
            .collect::<Result<Vec<_>>>()?;
        for (index, configuration, cursor) in prepared {
            let output = &mut self.outputs[index];
            output.logical_origin = configuration.position();
            output.extent = configuration.extent();
            output.scale = configuration.scale();
            output.cursor = cursor;
        }
        Ok(())
    }

    pub(super) fn render(
        &mut self,
        requested_outputs: &[OutputId],
        host: &mut dyn CompositionHost,
        delivery: FrameDelivery<'_>,
        vblank_phases: &HashMap<OutputId, Duration>,
        stage_callbacks: bool,
    ) -> Result<PhysicalRenderOutcome> {
        let FrameDelivery {
            server,
            callbacks,
            capture_worker,
        } = delivery;
        let mut outcome = PhysicalRenderOutcome::default();
        let mut indices = Vec::with_capacity(requested_outputs.len());
        for output_id in requested_outputs {
            let Some(index) = self
                .outputs
                .iter()
                .position(|output| output.id == *output_id && output.lifecycle.is_available())
            else {
                continue;
            };
            if !self.outputs[index].lifecycle.is_idle() {
                self.outputs[index]
                    .lifecycle
                    .apply(OutputLifecycleEvent::DeferPresent);
                outcome.busy.push(*output_id);
            } else {
                indices.push(index);
            }
        }
        if indices.is_empty() {
            return Ok(outcome);
        }

        self.render_state.begin_batch()?;
        let lock_generation = server.lock_generation();
        let scanouts = indices
            .iter()
            .map(|&index| {
                let output_id = self.outputs[index].id;
                if lock_generation.is_some() || server.has_active_output_capture(output_id) {
                    return None;
                }
                let candidate = host.scanout_candidate(output_id)?;
                let resolved = server.resolve_scanout_buffer(&candidate)?;
                Some(ResolvedScanout {
                    candidate,
                    buffer: resolved.buffer,
                    opaque: resolved.opaque,
                })
            })
            .collect::<Vec<_>>();
        let mut failed_releases = Vec::new();
        let prepared = match self.prepare_outputs(
            &indices,
            &scanouts,
            lock_generation.is_some(),
            &mut failed_releases,
        ) {
            PrepareBatch::Ready(prepared) => {
                server.complete_scanout_releases(failed_releases);
                prepared
            }
            PrepareBatch::Inactive => {
                server.complete_scanout_releases(failed_releases);
                self.render_state.abort_batch();
                outcome.inactive = true;
                return Ok(outcome);
            }
        };
        let mut feedback = HashMap::new();
        let result = if lock_generation.is_some() {
            self.lock_composition.update(server.lock_images());
            self.render_state.finish_batch(|requests, frames| {
                self.lock_composition.render_outputs(requests, frames)
            })?
        } else {
            self.lock_composition.update(HashMap::new());
            let device = self.render_state.device().clone();
            let queue = self.render_state.queue().clone();
            self.render_state.finish_batch(|requests, frames| {
                host.render_outputs(requests, frames)?;
                for frame in frames {
                    tracing::trace!(target: "weld_capture", output = ?frame.output, "completed output composition");
                    server.capture_output_frame(
                        frame.output,
                        &frame.frame,
                        &device,
                        &queue,
                        capture_worker,
                    );
                    if let Some(batch) =
                        server.take_presentation_feedback(frame.output, &frame.surfaces)
                    {
                        feedback.insert(frame.output, batch);
                    }
                }
                Ok(())
            })?
        };
        match result {
            BatchFinish::Complete => {}
            BatchFinish::CompositionFailed(error) => {
                warn!(%error, "native output composition failed; retaining output damage for retry");
                outcome
                    .retry
                    .extend(indices.iter().map(|index| self.outputs[*index].id));
                return Ok(outcome);
            }
        }

        let candidates = prepared
            .iter()
            .filter(|frame| !frame.empty)
            .map(|frame| self.outputs[frame.index].id)
            .collect::<Vec<_>>();
        let presentation_id = (stage_callbacks && lock_generation.is_none())
            .then(|| stage_callback_batch(callbacks, server, candidates.iter().copied()))
            .flatten();
        for frame in prepared {
            let output = &mut self.outputs[frame.index];
            if frame.empty {
                outcome.empty.push(output.id);
                continue;
            }
            if lock_generation.is_none()
                && !feedback.contains_key(&output.id)
                && let Some(active) = &frame.direct_scanout
                && let Some(batch) =
                    server.take_presentation_feedback(output.id, &[active.presentation])
            {
                feedback.insert(output.id, batch);
            }
            let Some(generation) = output.lifecycle.generation() else {
                continue;
            };
            let queued_release = frame
                .direct_scanout
                .as_ref()
                .and_then(|active| server.register_scanout_use(&active.buffer));
            match output.output.queue_frame(SubmittedFrame {
                generation,
                presentation_id,
                lock_generation: lock_generation
                    .filter(|_| self.render_state.composition_drawn(output.id)),
            }) {
                Ok(()) => {
                    if let OutputLifecycleEffect::Queued { stale_release } =
                        output.lifecycle.apply(OutputLifecycleEvent::QueueFrame {
                            presentation_id,
                            queued_scanout_release: queued_release,
                            feedback: feedback.remove(&output.id),
                        })
                    {
                        server.complete_scanout_releases(stale_release);
                    }
                    let completed =
                        complete_queued_callbacks(presentation_id, output.id, callbacks);
                    complete_callback_batches(server, completed);
                    outcome.queued.push(output.id);
                    tracing::trace!(
                        target: "weld_drm_pacing",
                        output = ?output.id,
                        batch_outputs = requested_outputs.len(),
                        hardware_cursor = frame.hardware_cursor,
                        primary_scanout = frame.primary_scanout,
                        overlay_scanout = frame.overlay_scanout,
                        composition_drawn = self.render_state.composition_drawn(output.id),
                        needs_sync = frame.needs_sync,
                        gpu_wait_micros = self.render_state.last_gpu_wait().as_micros(),
                        vblank_phase_micros = vblank_phases.get(&output.id).map(Duration::as_micros),
                        "queued physical frame"
                    );
                }
                Err(FrameError::EmptyFrame) => {
                    server.complete_scanout_releases(queued_release);
                    outcome.empty.push(output.id);
                    let completed = callbacks.remove_output(output.id);
                    complete_callback_batches(server, completed);
                }
                Err(FrameError::DrmError(DrmError::DeviceInactive)) => {
                    server.complete_scanout_releases(queued_release);
                    outcome.inactive = true;
                    let completed = callbacks.remove_output(output.id);
                    complete_callback_batches(server, completed);
                }
                Err(error) => {
                    server.complete_scanout_releases(queued_release);
                    let mut failed_releases = Vec::new();
                    output.disable(&mut failed_releases);
                    server.complete_scanout_releases(failed_releases);
                    let completed = callbacks.remove_output(output.id);
                    complete_callback_batches(server, completed);
                    warn!(output = ?output.id, ?error, "disabled a failed physical output");
                }
            }
        }
        Ok(outcome)
    }

    fn prepare_outputs(
        &mut self,
        indices: &[usize],
        scanouts: &[Option<ResolvedScanout>],
        locked: bool,
        failed_releases: &mut Vec<DmabufReleaseId>,
    ) -> PrepareBatch {
        let mut prepared = Vec::with_capacity(indices.len());
        for (&index, resolved_scanout) in indices.iter().zip(scanouts) {
            let output = &mut self.outputs[index];
            let mut renderer = self.render_state.renderer(output.id);
            let cursor = match if locked {
                Ok(None)
            } else {
                output.cursor.render_element(&mut renderer)
            } {
                Ok(cursor) => cursor,
                Err(error) => {
                    output.disable(failed_releases);
                    warn!(output = ?output.id, %error, "disabled output after cursor import failed");
                    continue;
                }
            };
            let mut elements: Vec<OutputElement<DrmRenderer<'_>>> = Vec::with_capacity(3);
            if let Some(cursor) = cursor {
                elements.push(OutputElement::from(cursor));
            }
            let mode = match resolved_scanout {
                Some(resolved) if resolved.candidate.covers_output && resolved.opaque => {
                    let element = output.scanout.element(
                        output.id,
                        output.extent,
                        resolved.buffer.clone(),
                        &resolved.candidate,
                        resolved.opaque,
                    );
                    elements.push(OutputElement::from(element));
                    ScanoutMode::PrimaryScanout
                }
                Some(resolved) if resolved.opaque => {
                    let element = output.scanout.element(
                        output.id,
                        output.extent,
                        resolved.buffer.clone(),
                        &resolved.candidate,
                        resolved.opaque,
                    );
                    elements.push(OutputElement::from(element));
                    elements.push(OutputElement::from(output.composition.clone()));
                    ScanoutMode::OverlayScanout
                }
                _ => {
                    output.scanout.clear();
                    elements.push(OutputElement::from(output.composition.clone()));
                    ScanoutMode::CompositionOnly
                }
            };
            let result = match output.output.render_frame(
                &mut renderer,
                &elements,
                smithay::backend::renderer::Color32F::BLACK,
                frame_flags_for_scanout(mode),
            ) {
                Ok(result) => result,
                Err(RenderFrameError::PrepareFrame(FrameError::DrmError(
                    DrmError::DeviceInactive,
                ))) => return PrepareBatch::Inactive,
                Err(error) => {
                    output.disable(failed_releases);
                    warn!(output = ?output.id, ?error, "disabled a failed physical output");
                    continue;
                }
            };
            let needs_sync = result.needs_sync();
            if needs_sync
                && let PrimaryPlaneElement::Swapchain(primary) = &result.primary_element
                && let Err(error) = primary.sync.wait()
            {
                output.disable(failed_releases);
                warn!(output = ?output.id, %error, "disabled output after render synchronization failed");
                continue;
            }
            let primary_scanout = matches!(result.primary_element, PrimaryPlaneElement::Element(_));
            let overlay_scanout = !result.overlay_elements.is_empty();
            let direct_scanout = if primary_scanout || overlay_scanout {
                resolved_scanout.as_ref().map(|resolved| ActiveScanout {
                    buffer: resolved.buffer.clone(),
                    presentation: SurfacePresentation {
                        surface: resolved.candidate.surface,
                        layer: resolved.candidate.layer,
                        revision: ClientCommitRevision::new(resolved.candidate.revision),
                    },
                })
            } else {
                None
            };
            let next_overlay = if overlay_scanout {
                resolved_scanout
                    .as_ref()
                    .map(|resolved| (resolved.candidate.surface, resolved.candidate.layer))
            } else {
                None
            };
            output
                .lifecycle
                .apply(OutputLifecycleEvent::SetActiveOverlay(next_overlay));
            prepared.push(PreparedOutput {
                index,
                empty: result.is_empty,
                hardware_cursor: result.cursor_element.is_some(),
                primary_scanout,
                overlay_scanout,
                direct_scanout,
                needs_sync,
            });
        }
        PrepareBatch::Ready(prepared)
    }

    pub(super) fn retire(
        &mut self,
        crtc: crtc::Handle,
        metadata: Option<smithay::backend::drm::DrmEventMetadata>,
        server: &mut ServerState,
    ) -> Result<Option<(OutputId, RetiredFrame)>> {
        let Some(output) = self.outputs.iter_mut().find(|output| output.crtc == crtc) else {
            return Ok(None);
        };
        let submitted = output
            .output
            .frame_submitted()
            .with_context(|| format!("Smithay failed to retire output {:?}", output.id))?;
        let Some(submitted) = submitted else {
            return Ok(None);
        };
        let OutputLifecycleEffect::Retired {
            frame,
            retired_scanout_release,
            feedback,
        } = output.lifecycle.apply(OutputLifecycleEvent::RetireFrame {
            submitted_generation: submitted.generation,
            lock_generation: submitted.lock_generation,
        })
        else {
            return Ok(None);
        };
        server.complete_scanout_releases(retired_scanout_release);
        if let Some(feedback) = feedback {
            feedback.presented(crate::server::presentation_time::PresentationTiming::drm(
                metadata,
                output.frame_interval,
            ));
        }
        if submitted.presentation_id != frame.presentation_id {
            warn!(
                output = ?output.id,
                queued = ?frame.presentation_id,
                submitted = ?submitted.presentation_id,
                "physical frame callback identity diverged"
            );
        }
        Ok(Some((output.id, frame)))
    }

    pub(super) fn pause(&mut self) -> Vec<DmabufReleaseId> {
        let mut releases = Vec::new();
        for output in &mut self.outputs {
            output.scanout.clear();
            if let OutputLifecycleEffect::Releases(output_releases) =
                output.lifecycle.apply(OutputLifecycleEvent::Pause)
            {
                releases.extend(output_releases);
            }
        }
        self.manager.pause();
        releases
    }

    pub(super) fn activate(&mut self) -> Result<Vec<DmabufReleaseId>> {
        self.manager
            .lock()
            .activate(true)
            .context("failed to reactivate the Smithay DRM output manager")?;
        let mut releases = Vec::new();
        for output in &mut self.outputs {
            if let OutputLifecycleEffect::Releases(output_releases) =
                output.lifecycle.apply(OutputLifecycleEvent::Activate)
            {
                releases.extend(output_releases);
            }
            output.composition.mark_dirty();
        }
        Ok(releases)
    }

    pub(super) fn capture_protocol_output(
        &self,
        server: &mut crate::server::ServerState,
        output: &crate::host::CompositionOutputFrame,
        worker: &crate::renderer::capture_task::CaptureWorker,
    ) {
        server.capture_output_frame(
            output.output,
            &output.frame,
            self.render_state.device(),
            self.render_state.queue(),
            worker,
        );
    }

    pub(super) fn capture_cached_outputs(
        &self,
        server: &mut ServerState,
        worker: &crate::renderer::capture_task::CaptureWorker,
    ) {
        server.capture_cached_outputs(
            self.render_state.device(),
            self.render_state.queue(),
            worker,
        );
    }

    pub(super) fn capture_owned(
        &self,
        frame: &CompositionFrame,
        path: &Path,
        worker: &crate::renderer::capture_task::CaptureWorker,
    ) -> Result<crate::renderer::capture_task::CaptureTask> {
        crate::renderer::capture_owned_frame_async(
            self.render_state.device(),
            self.render_state.queue(),
            frame,
            path,
            worker,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScanoutMode {
    CompositionOnly,
    PrimaryScanout,
    OverlayScanout,
}

fn frame_flags_for_scanout(mode: ScanoutMode) -> FrameFlags {
    match mode {
        ScanoutMode::CompositionOnly => FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT,
        ScanoutMode::PrimaryScanout => {
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        }
        ScanoutMode::OverlayScanout => {
            FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        }
    }
}

struct ResolvedScanout {
    candidate: ScanoutCandidate,
    buffer: WaylandBuffer,
    opaque: bool,
}

struct ActiveScanout {
    buffer: WaylandBuffer,
    presentation: SurfacePresentation,
}

struct PreparedOutput {
    index: usize,
    empty: bool,
    hardware_cursor: bool,
    primary_scanout: bool,
    overlay_scanout: bool,
    direct_scanout: Option<ActiveScanout>,
    needs_sync: bool,
}

enum PrepareBatch {
    Ready(Vec<PreparedOutput>),
    Inactive,
}

#[cfg(test)]
mod tests {
    use super::{
        CallbackLedger, DeferredPresent, DmabufReleaseId, FrameFlags, OutputId, OutputLifecycle,
        OutputLifecycleEffect, OutputLifecycleEvent, RetiredFrame, ScanoutMode,
        complete_queued_callbacks, frame_flags_for_scanout,
    };

    #[test]
    fn scanout_modes_select_matching_drm_plane_flags() {
        assert_eq!(
            frame_flags_for_scanout(ScanoutMode::CompositionOnly),
            FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        );
        assert_eq!(
            frame_flags_for_scanout(ScanoutMode::PrimaryScanout),
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        );
        assert_eq!(
            frame_flags_for_scanout(ScanoutMode::OverlayScanout),
            FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        );
    }

    #[test]
    fn queued_frame_opens_client_callback_without_releasing_scanout_admission() {
        let output = OutputId::new(1);
        let mut callbacks = CallbackLedger::default();
        assert!(callbacks.push(7, [output]).is_empty());
        let mut lifecycle = OutputLifecycle::new();
        assert!(matches!(
            lifecycle.apply(OutputLifecycleEvent::QueueFrame {
                presentation_id: Some(7),
                queued_scanout_release: None,
                feedback: None,
            }),
            OutputLifecycleEffect::Queued {
                stale_release: None
            }
        ));
        assert_eq!(
            complete_queued_callbacks(Some(7), output, &mut callbacks),
            vec![7]
        );
        assert!(!lifecycle.is_idle(), "scanout still owns the queued frame");
        lifecycle.apply(OutputLifecycleEvent::DeferPresent);
        assert!(matches!(
            lifecycle.apply(OutputLifecycleEvent::RetireFrame {
                submitted_generation: 0,
                lock_generation: None,
            }),
            OutputLifecycleEffect::Retired {
                frame: RetiredFrame {
                    lock_generation: None,
                    presentation_id: Some(7),
                    deferred_present: DeferredPresent::Pending,
                },
                retired_scanout_release: None,
                feedback: None,
            }
        ));
        assert!(lifecycle.is_idle());
        assert!(
            callbacks.retire(7, output).is_empty(),
            "callback completes once"
        );
    }

    #[test]
    fn callback_batch_waits_for_each_output_submission_but_not_their_vblanks() {
        let first = OutputId::new(1);
        let second = OutputId::new(2);
        let mut callbacks = CallbackLedger::default();
        callbacks.push(7, [first, second]);
        let mut a = OutputLifecycle::new();
        let mut b = OutputLifecycle::new();
        a.apply(OutputLifecycleEvent::QueueFrame {
            presentation_id: Some(7),
            queued_scanout_release: None,
            feedback: None,
        });
        assert!(complete_queued_callbacks(Some(7), first, &mut callbacks).is_empty());
        b.apply(OutputLifecycleEvent::QueueFrame {
            presentation_id: Some(7),
            queued_scanout_release: None,
            feedback: None,
        });
        assert_eq!(
            complete_queued_callbacks(Some(7), second, &mut callbacks),
            vec![7]
        );
        assert!(!a.is_idle() && !b.is_idle());
        assert!(matches!(
            a.apply(OutputLifecycleEvent::RetireFrame {
                submitted_generation: 0,
                lock_generation: None,
            }),
            OutputLifecycleEffect::Retired { .. }
        ));
        assert!(!b.is_idle(), "outputs retain independent scanout admission");
    }

    #[test]
    fn scanout_releases_advance_on_retire_and_drain_on_pause_or_failure() {
        let first = DmabufReleaseId::new(1);
        let second = DmabufReleaseId::new(2);
        let mut lifecycle = OutputLifecycle::new();

        lifecycle.apply(OutputLifecycleEvent::QueueFrame {
            presentation_id: None,
            queued_scanout_release: Some(first),
            feedback: None,
        });
        assert!(matches!(
            lifecycle.apply(OutputLifecycleEvent::RetireFrame {
                submitted_generation: 0,
                lock_generation: None,
            }),
            OutputLifecycleEffect::Retired {
                retired_scanout_release: None,
                ..
            }
        ));

        lifecycle.apply(OutputLifecycleEvent::QueueFrame {
            presentation_id: None,
            queued_scanout_release: Some(second),
            feedback: None,
        });
        assert!(matches!(
            lifecycle.apply(OutputLifecycleEvent::MarkUnavailable),
            OutputLifecycleEffect::Releases(releases) if releases == vec![second, first]
        ));
        assert!(!lifecycle.is_available());
        assert_eq!(lifecycle.generation(), None);
    }

    #[test]
    fn activate_advances_generation_so_stale_pre_suspend_vblanks_are_ignored() {
        let mut lifecycle = OutputLifecycle::new();
        lifecycle.apply(OutputLifecycleEvent::QueueFrame {
            presentation_id: Some(11),
            queued_scanout_release: None,
            feedback: None,
        });
        lifecycle.apply(OutputLifecycleEvent::Pause);
        lifecycle.apply(OutputLifecycleEvent::Activate);
        assert_eq!(lifecycle.generation(), Some(1));
        assert!(lifecycle.is_idle());

        assert!(matches!(
            lifecycle.apply(OutputLifecycleEvent::RetireFrame {
                submitted_generation: 0,
                lock_generation: None,
            }),
            OutputLifecycleEffect::None
        ));
    }
}
