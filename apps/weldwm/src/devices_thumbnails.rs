//! Demand-driven, GPU-downscaled window thumbnails for remote browsing.
//!
//! Keeps zero idle GPU/CPU cost: surface scenes are retained passively via [`SourceViews`],
//! [`SourceCapture`] is allocated lazily on the first request, and at most one 320px thumbnail
//! is captured at a time in response to explicit client demand.
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use weld_client::{
    ClientAdapter, ClientAdapterCommandEnvelope, ClientAdapterRegistration, ClientEventQueue,
    ClientInputEvent, ClientProvenance, ClientRequest, ClientSourceDescriptor, ClientSourceId,
    ClientSurfaceEvent, ClientSurfaceEventKind, ClientSurfaceId, ComposedBuffer,
    ControlOnlyClientImporter, SourceViews, SurfaceBufferChange, SurfaceStreamMode,
};
use weld_core::{
    dmabuf::composition::{SourceCapture, SourceCaptureTask},
    host::ClientRuntimeNotifier,
};
use weld_hoist_core::session::{
    Pending, SessionService,
    thumbnail::{ThumbnailCapture, ThumbnailImage, ThumbnailTarget},
};
use weld_hoist_protocol::thumbnail::MAX_EDGE;

pub(crate) fn registration(
    source: ClientSourceId,
    upstream: ClientSourceId,
    services: SessionService,
    render_node: Option<PathBuf>,
    wake: ClientRuntimeNotifier,
    requested: Arc<AtomicBool>,
) -> ClientAdapterRegistration {
    ClientAdapterRegistration::new(
        ClientSourceDescriptor::new(source, ClientProvenance::Relocated),
        ThumbnailAdapter {
            upstream,
            services,
            render_node,
            wake,
            requested,
            views: SourceViews::new(SurfaceStreamMode::Composited),
            capture: None,
            tracked: HashMap::new(),
            state: CaptureState::Idle,
        },
        ControlOnlyClientImporter,
    )
}

enum CaptureState {
    Idle,
    AwaitingTicket(Pending<Option<ThumbnailCapture>>),
    Capturing {
        ticket: ThumbnailCapture,
        width: u32,
        height: u32,
        task: SourceCaptureTask,
    },
}

struct ThumbnailAdapter {
    upstream: ClientSourceId,
    services: SessionService,
    render_node: Option<PathBuf>,
    wake: ClientRuntimeNotifier,
    requested: Arc<AtomicBool>,
    views: SourceViews<()>,
    capture: Option<SourceCapture>,
    tracked: HashMap<ClientSurfaceId, u64>,
    state: CaptureState,
}

impl ThumbnailAdapter {
    fn compose_surface(&mut self, surface: ClientSurfaceId) -> Result<ComposedBuffer> {
        let (_, event) = self
            .views
            .compose(surface)?
            .context("window has no retained scene")?;
        let ClientSurfaceEventKind::Commit(commit) = event.kind else {
            anyhow::bail!("window scene is not a commit");
        };
        commit
            .buffers
            .iter()
            .find_map(|update| match &update.change {
                SurfaceBufferChange::Replaced { buffer, .. } => {
                    buffer.access::<ComposedBuffer>().cloned()
                }
                _ => None,
            })
            .context("window is not mapped")
    }

    fn start_capture(&mut self, ticket: ThumbnailCapture) -> Result<(u32, u32, SourceCaptureTask)> {
        let frame = self.compose_surface(ticket.target.surface)?;
        if self.capture.is_none() {
            let render_node = self
                .render_node
                .as_deref()
                .context("GPU thumbnail capture unavailable")?;
            self.capture = Some(SourceCapture::new(render_node, self.wake.clone())?);
        }
        let capture = self
            .capture
            .as_mut()
            .context("thumbnail capture backend missing")?;
        capture.capture_scaled(&frame, MAX_EDGE)
    }

    fn poll(&mut self) {
        loop {
            match std::mem::replace(&mut self.state, CaptureState::Idle) {
                CaptureState::Idle => {
                    if !self.requested.swap(false, Ordering::AcqRel) {
                        return;
                    }
                    match self.services.take_thumbnail_capture() {
                        Ok(pending) => {
                            self.state = CaptureState::AwaitingTicket(pending);
                        }
                        Err(error) => {
                            tracing::debug!(%error, "could not request thumbnail capture ticket");
                            return;
                        }
                    }
                }
                CaptureState::AwaitingTicket(mut pending) => match pending.poll() {
                    Ok(None) => {
                        self.state = CaptureState::AwaitingTicket(pending);
                        return;
                    }
                    Ok(Some(None)) => {}
                    Ok(Some(Some(ticket))) => match self.start_capture(ticket) {
                        Ok((width, height, task)) => {
                            self.tracked
                                .insert(ticket.target.surface, ticket.target.window);
                            self.state = CaptureState::Capturing {
                                ticket,
                                width,
                                height,
                                task,
                            };
                        }
                        Err(error) => {
                            tracing::debug!(
                                window = ticket.target.window,
                                %error,
                                "thumbnail capture skipped"
                            );
                            let _ = self.services.complete_thumbnail_capture(ticket, None);
                            self.requested.store(true, Ordering::Release);
                        }
                    },
                    Err(error) => {
                        tracing::debug!(%error, "thumbnail capture ticket failed");
                        return;
                    }
                },
                CaptureState::Capturing {
                    ticket,
                    width,
                    height,
                    mut task,
                } => match task.poll() {
                    None => {
                        self.state = CaptureState::Capturing {
                            ticket,
                            width,
                            height,
                            task,
                        };
                        return;
                    }
                    Some(Ok(png)) => {
                        let image = ThumbnailImage::new(width, height, png)
                            .inspect_err(|error| {
                                tracing::warn!(
                                    window = ticket.target.window,
                                    %error,
                                    "thumbnail exceeded protocol bounds"
                                );
                            })
                            .ok();
                        let _ = self.services.complete_thumbnail_capture(ticket, image);
                        // Check once more for another queued window immediately.
                        self.requested.store(true, Ordering::Release);
                    }
                    Some(Err(error)) => {
                        tracing::debug!(
                            window = ticket.target.window,
                            %error,
                            "thumbnail GPU readback failed"
                        );
                        let _ = self.services.complete_thumbnail_capture(ticket, None);
                        self.requested.store(true, Ordering::Release);
                    }
                },
            }
        }
    }
}

impl ClientAdapter for ThumbnailAdapter {
    fn drain_events(&mut self, _events: &mut ClientEventQueue) {
        self.poll();
    }

    fn apply_request(&mut self, _request: ClientRequest) {}
    fn apply_input(&mut self, _event: ClientInputEvent) {}
    fn apply_command(&mut self, _command: ClientAdapterCommandEnvelope) {}
    fn host_focus_lost(&mut self, _time: u32) {}

    fn observe_event(&mut self, event: &ClientSurfaceEvent) {
        if event.surface.source() != self.upstream {
            return;
        }
        let _ = self.views.retain((), event.clone());
        match &event.kind {
            ClientSurfaceEventKind::Commit(_) => {
                if let Some(&window) = self.tracked.get(&event.surface) {
                    let _ = self.services.invalidate_thumbnail(ThumbnailTarget {
                        window,
                        surface: event.surface,
                    });
                }
            }
            ClientSurfaceEventKind::Destroyed => {
                self.tracked.remove(&event.surface);
            }
            _ => {}
        }
    }
}
