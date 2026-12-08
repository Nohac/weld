//! GPU capture destinations and bounded asynchronous completion. Protocol objects
//! stay on the host; submitted imports remain owned until GPU work completes.
use super::CompositionBlitter;
use crate::{
    dmabuf::target::{
        ForeignImageBarrier, ImportedRenderTarget, import_capture_target,
        record_foreign_image_barrier,
    },
    host::ClientRuntimeNotifier,
};
use anyhow::{Context, Result, ensure};
use smithay::backend::allocator::dmabuf::{Dmabuf, WeakDmabuf};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
};

const MAX_IN_FLIGHT: usize = 8;
pub(crate) struct GpuCapture {
    device: wgpu::Device,
    queue: wgpu::Queue,
    imports: HashMap<WeakDmabuf, ImportedRenderTarget>,
    blitter: CompositionBlitter,
    cursor_blitter: CompositionBlitter,
    jobs: SyncSender<Completion>,
    active: Arc<AtomicUsize>,
    format: wgpu::TextureFormat,
}
pub(crate) struct GpuCaptureTask(Receiver<Result<(), String>>);
struct Completion {
    device: wgpu::Device,
    submission: wgpu::SubmissionIndex,
    _texture: wgpu::Texture,
    _buffer: Dmabuf,
    done: SyncSender<Result<(), String>>,
    _slot: Slot,
}
struct Slot(Arc<AtomicUsize>);
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl GpuCapture {
    pub(crate) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        wake: ClientRuntimeNotifier,
    ) -> Result<Self> {
        Self::with_format(device, queue, wake, wgpu::TextureFormat::Bgra8UnormSrgb)
    }

    pub(crate) fn with_format(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        wake: ClientRuntimeNotifier,
        format: wgpu::TextureFormat,
    ) -> Result<Self> {
        let (jobs, receiver) = mpsc::sync_channel::<Completion>(MAX_IN_FLIGHT);
        thread::Builder::new()
            .name("weld-capture-gpu".into())
            .spawn(move || {
                for work in receiver {
                    // Even a cancelled request retains its allocation until the write
                    // completes. Cancellation must never release an in-flight import.
                    let result = work
                        .device
                        .poll(wgpu::PollType::Wait {
                            submission_index: Some(work.submission.clone()),
                            timeout: None,
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    let _ = work.done.send(result);
                    drop(work);
                    let _ = wake.notify();
                }
            })
            .context("starting GPU capture completion worker")?;
        Ok(Self {
            format,
            device: device.clone(),
            queue: queue.clone(),
            imports: HashMap::new(),
            blitter: CompositionBlitter::new(device, format),
            cursor_blitter: CompositionBlitter::straight_alpha(device, format),
            jobs,
            active: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub(crate) fn prune(&mut self) {
        self.imports.retain(|buffer, _| !buffer.is_gone());
    }

    pub(crate) fn submit(
        &mut self,
        buffer: &Dmabuf,
        source: &wgpu::TextureView,
        overlay: impl FnOnce(
            &CompositionBlitter,
            &wgpu::TextureView,
            &mut wgpu::CommandEncoder,
        ) -> Result<()>,
    ) -> Result<GpuCaptureTask> {
        let device = self.device.clone();
        self.submit_render(
            buffer,
            |_, _| Ok(()),
            |blitter, cursor, target, encoder| {
                let binding = blitter.create_bind_group(&device, "capture composition", source);
                blitter.encode(encoder, "output capture copy", target, &binding);
                overlay(cursor, target, encoder)
            },
        )
    }

    /// Sources and destination acquire/release on the same queue submission.
    pub(crate) fn submit_render(
        &mut self,
        buffer: &Dmabuf,
        source_barriers: impl Fn(&mut wgpu::CommandEncoder, bool) -> Result<()>,
        render: impl FnOnce(
            &CompositionBlitter,
            &CompositionBlitter,
            &wgpu::TextureView,
            &mut wgpu::CommandEncoder,
        ) -> Result<()>,
    ) -> Result<GpuCaptureTask> {
        let reserved = self
            .active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_IN_FLIGHT).then_some(count + 1)
            });
        ensure!(reserved.is_ok(), "GPU capture queue is full");
        let slot = Slot(self.active.clone());
        self.prune();
        let key = buffer.weak();
        if !self.imports.contains_key(&key) {
            ensure!(self.imports.len() < 64, "capture import cache is full");
            self.imports.insert(
                key.clone(),
                import_capture_target(&self.device, buffer, self.format)?,
            );
        }
        let target = self
            .imports
            .get(&key)
            .context("capture import disappeared")?;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("DMA-BUF image capture"),
            });
        render(
            &self.blitter,
            &self.cursor_blitter,
            &target.view,
            &mut encoder,
        )?;
        // SAFETY: the imported image and raw device belong to this wgpu device.
        // The completion job retains the allocation through acquire/draw/release.
        // The host has waited for foreign readers before calling submit.
        let (acquire, release) = unsafe {
            let raw = self
                .device
                .as_hal::<wgpu::hal::api::Vulkan>()
                .context("capture device is not Vulkan")?;
            let mut acquire = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("capture source and destination acquire"),
                });
            source_barriers(&mut acquire, true)?;
            record_foreign_image_barrier(
                &mut acquire,
                raw.raw_device(),
                raw.queue_family_index(),
                target.image,
                true,
                ForeignImageBarrier::Acquire,
            )?;
            let mut release = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("capture destination and source release"),
                });
            record_foreign_image_barrier(
                &mut release,
                raw.raw_device(),
                raw.queue_family_index(),
                target.image,
                true,
                ForeignImageBarrier::Release,
            )?;
            source_barriers(&mut release, false)?;
            (acquire.finish(), release.finish())
        };
        // wgpu 30 separates raw HAL recording from its deferred draw encoding.
        // Group transitions on each side of the draw without mixing those APIs.
        let submission = self.queue.submit([acquire, encoder.finish(), release]);
        let (done, result) = mpsc::sync_channel(1);
        let work = Completion {
            device: self.device.clone(),
            submission,
            _texture: target.texture.clone(),
            _buffer: buffer.clone(),
            done,
            _slot: slot,
        };
        // Every queued job owns a reserved slot; capacity cannot be exhausted.
        // If the worker terminated, retain the job until wgpu reports completion.
        if let Err(error) = self.jobs.try_send(work) {
            let (mpsc::TrySendError::Full(work) | mpsc::TrySendError::Disconnected(work)) = error;
            self.queue.on_submitted_work_done(move || {
                let _ = work.done.send(Ok(()));
                drop(work);
            });
        }
        Ok(GpuCaptureTask(result))
    }
}
impl GpuCaptureTask {
    pub(crate) fn poll(&self) -> Option<Result<(), String>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                Some(Err("capture completion worker disconnected".into()))
            }
        }
    }
}
