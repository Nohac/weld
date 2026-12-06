//! Foreign window identities and on-demand views shared with phone streaming.

use super::{CaptureTarget, FrameWork};
use crate::{
    WAYLAND_CLIENT_SOURCE,
    dmabuf::{
        DmabufCapabilities,
        composition::image_capture::{ImageCaptureTask, WindowImageCapture},
    },
    renderer::capture_task::CaptureWorker,
    server::ServerState,
    surface::{Extent, SurfaceId},
};
use anyhow::{Context, Result};
use smithay::{
    reexports::wayland_server::DisplayHandle,
    wayland::{
        foreign_toplevel_list::{
            ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
        },
        image_capture_source::{
            ImageCaptureSource, ToplevelCaptureSourceHandler, ToplevelCaptureSourceState,
        },
        image_copy_capture::{CaptureFailureReason, ImageCopyCaptureHandler, SessionRef},
    },
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::Instant,
};
use weld_client::{
    ClientCursor, ClientSurfaceEvent, ClientSurfaceEventKind, ClientSurfaceMetadata,
    ClientSurfaceRole, ComposedBuffer, CompositionCursor, LogicalPoint, PopupState, SourceViews,
    SurfaceBufferChange, SurfaceStreamMode, ToplevelState,
};

#[derive(Clone, Debug, PartialEq)]
pub(super) struct WindowContent {
    revision: u64,
    cursor: Option<CompositionCursor>,
}

#[derive(Default)]
struct DeliveredWindowContent(RefCell<Option<WindowContent>>);

impl WindowContent {
    fn was_delivered(&self, session: &SessionRef) -> bool {
        session
            .user_data()
            .get::<DeliveredWindowContent>()
            .is_some_and(|last| last.0.borrow().as_ref() == Some(self))
    }

    pub(super) fn delivered(self, session: &SessionRef) {
        session
            .user_data()
            .insert_if_missing(DeliveredWindowContent::default);
        if let Some(last) = session.user_data().get::<DeliveredWindowContent>() {
            *last.0.borrow_mut() = Some(self);
        }
    }
}

pub(super) struct WindowSources {
    list: ForeignToplevelListState,
    sources: ToplevelCaptureSourceState,
    handles: HashMap<SurfaceId, ForeignToplevelHandle>,
    metadata: HashMap<SurfaceId, ClientSurfaceMetadata>,
    members: HashSet<SurfaceId>,
    toplevel_roles: HashMap<SurfaceId, ToplevelState>,
    popup_roles: HashMap<SurfaceId, PopupState>,
    viewports: HashMap<SurfaceId, Extent>,
    demand: HashSet<SurfaceId>,
    revisions: HashMap<SurfaceId, u64>,
    views: SourceViews,
    retaining_views: bool,
    render_node: Option<PathBuf>,
    renderer: Option<WindowImageCapture>,
}

impl WindowSources {
    pub(super) fn new(display: &DisplayHandle, capabilities: Option<&DmabufCapabilities>) -> Self {
        let render_node = capabilities
            .and_then(|caps| caps.external_imports().ok())
            .map(|caps| caps.render_node);
        let supported = render_node.is_some();
        Self {
            list: ForeignToplevelListState::new::<ServerState>(display),
            sources: ToplevelCaptureSourceState::new_with_filter::<ServerState, _>(
                display,
                move |_| supported,
            ),
            handles: HashMap::new(),
            metadata: HashMap::new(),
            members: HashSet::new(),
            toplevel_roles: HashMap::new(),
            popup_roles: HashMap::new(),
            viewports: HashMap::new(),
            demand: HashSet::new(),
            revisions: HashMap::new(),
            views: SourceViews::new(SurfaceStreamMode::Composited),
            retaining_views: false,
            render_node,
            renderer: None,
        }
    }
    pub(super) fn extent(&self, surface: SurfaceId) -> Option<Extent> {
        self.handles.get(&surface)?;
        self.viewports.get(&surface).copied()
    }
    fn root_for(&self, surface: SurfaceId) -> Option<SurfaceId> {
        let mut current = surface;
        for _ in 0..128 {
            if self.toplevel_roles.contains_key(&current) {
                return Some(current);
            }
            current = self.popup_roles.get(&current)?.owner;
        }
        None
    }
    fn ensure_retained_views(&mut self) {
        if self.retaining_views {
            return;
        }
        self.retaining_views = true;
        for (&surface, &role) in &self.toplevel_roles {
            let _ = self.views.retain(
                (),
                ClientSurfaceEvent {
                    surface,
                    kind: ClientSurfaceEventKind::Role(ClientSurfaceRole::Toplevel(role)),
                },
            );
        }
        for (&surface, &role) in &self.popup_roles {
            let _ = self.views.retain(
                (),
                ClientSurfaceEvent {
                    surface,
                    kind: ClientSurfaceEventKind::Role(ClientSurfaceRole::Popup(role)),
                },
            );
        }
    }
    fn clear_retained_views(&mut self) {
        if self.retaining_views {
            self.views = SourceViews::new(SurfaceStreamMode::Composited);
            self.retaining_views = false;
        }
    }
    fn scene(&mut self, surface: SurfaceId) -> Result<ComposedBuffer> {
        let (_, event) = self
            .views
            .compose(surface)?
            .context("window has no current scene")?;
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
}

impl ForeignToplevelListHandler for ServerState {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.capture.windows.list
    }
}
impl ToplevelCaptureSourceHandler for ServerState {
    fn toplevel_capture_source_state(&mut self) -> &mut ToplevelCaptureSourceState {
        &mut self.capture.windows.sources
    }
    fn toplevel_source_created(
        &mut self,
        source: ImageCaptureSource,
        toplevel: ForeignToplevelHandle,
    ) {
        if !toplevel.is_closed()
            && let Some(surface) = toplevel.user_data().get::<SurfaceId>()
        {
            source.user_data().insert_if_missing(|| *surface);
            source.user_data().insert_if_missing(|| toplevel);
        }
    }
}

impl ServerState {
    pub(crate) fn observe_capture_event(&mut self, event: &ClientSurfaceEvent) {
        if event.surface.source() != WAYLAND_CLIENT_SOURCE {
            return;
        }
        let has_window_capture = self.capture.sessions.iter().any(|session| {
            matches!(
                CaptureTarget::of(&session.source()),
                Some(CaptureTarget::Window(_))
            )
        });
        let windows = &mut self.capture.windows;
        let id = event.surface;
        let previous_root = windows.root_for(id);
        match &event.kind {
            ClientSurfaceEventKind::Role(ClientSurfaceRole::Toplevel(role)) => {
                windows.members.insert(id);
                windows.toplevel_roles.insert(id, *role);
                windows.popup_roles.remove(&id);
            }
            ClientSurfaceEventKind::Role(ClientSurfaceRole::Popup(popup)) => {
                windows.members.insert(id);
                windows.toplevel_roles.remove(&id);
                windows.popup_roles.insert(id, *popup);
            }
            ClientSurfaceEventKind::Commit(commit) => {
                if let Some(root) = commit.root.filter(|_| commit.mapped) {
                    let geometry = commit.window_geometry.map_or(root.view, |g| g.view);
                    windows.viewports.insert(
                        id,
                        Extent::new(
                            geometry.source_width.ceil() as u32,
                            geometry.source_height.ceil() as u32,
                        ),
                    );
                } else {
                    windows.viewports.remove(&id);
                }
            }
            ClientSurfaceEventKind::Destroyed => {
                windows.members.remove(&id);
                windows.toplevel_roles.remove(&id);
                windows.popup_roles.remove(&id);
                windows.viewports.remove(&id);
                windows.metadata.remove(&id);
                if let Some(handle) = windows.handles.remove(&id) {
                    handle.send_closed();
                    windows.list.cleanup_closed_handles();
                }
            }
            ClientSurfaceEventKind::Metadata(metadata) => {
                windows.metadata.insert(id, metadata.clone());
            }
            _ => {}
        }
        if !windows.members.contains(&id)
            && !matches!(event.kind, ClientSurfaceEventKind::Destroyed)
        {
            return;
        }
        let current_root = windows.root_for(id);
        if has_window_capture {
            windows.ensure_retained_views();
            if let Err(error) = windows.views.retain((), event.clone()) {
                tracing::warn!(%error, "could not retain capture scene");
            }
        } else {
            windows.clear_retained_views();
        }
        if matches!(
            event.kind,
            ClientSurfaceEventKind::Commit(_)
                | ClientSurfaceEventKind::Role(_)
                | ClientSurfaceEventKind::Destroyed
        ) {
            for root in previous_root
                .into_iter()
                .chain(current_root.filter(|root| Some(*root) != previous_root))
            {
                if root == id && matches!(event.kind, ClientSurfaceEventKind::Destroyed) {
                    windows.revisions.remove(&root);
                } else {
                    let revision = windows.revisions.entry(root).or_default();
                    *revision = revision.wrapping_add(1);
                }
            }
        }
        if current_root == Some(id) && windows.viewports.contains_key(&id) {
            let empty = ClientSurfaceMetadata::default();
            let metadata = windows.metadata.get(&id).unwrap_or(&empty);
            if let Some(handle) = windows.handles.get(&id) {
                if matches!(event.kind, ClientSurfaceEventKind::Metadata(_)) {
                    handle.send_title(metadata.title());
                    handle.send_app_id(metadata.app_id());
                    handle.send_done();
                }
            } else {
                let handle = windows
                    .list
                    .new_toplevel::<Self>(metadata.title(), metadata.app_id());
                handle.user_data().insert_if_missing(|| id);
                windows.handles.insert(id, handle);
            }
        } else if let Some(handle) = windows.handles.remove(&id) {
            handle.send_closed();
            windows.list.cleanup_closed_handles();
        }
    }

    pub(super) fn refresh_capture_demand(&mut self) {
        let has_window_session = self.capture.sessions.iter().any(|session| {
            matches!(
                CaptureTarget::of(&session.source()),
                Some(CaptureTarget::Window(_))
            )
        });
        if !has_window_session {
            self.capture.windows.clear_retained_views();
        }
        // A session may remain open while its recorder is paused. Only admitted
        // frame requests keep hidden applications producing new content.
        let roots: HashSet<_> = self
            .capture
            .pending
            .iter()
            .filter_map(|pending| match pending.target {
                CaptureTarget::Window(id) => Some(id),
                CaptureTarget::Output(_) => None,
            })
            .collect();
        if roots.is_empty() {
            let previous = std::mem::take(&mut self.capture.windows.demand);
            for surface in previous {
                self.set_capture_presentation(surface, false);
            }
            return;
        }
        let next: HashSet<_> = self
            .capture
            .windows
            .members
            .iter()
            .copied()
            .filter(|id| {
                self.capture
                    .windows
                    .root_for(*id)
                    .is_some_and(|root| roots.contains(&root))
            })
            .collect();
        let previous = std::mem::replace(&mut self.capture.windows.demand, next.clone());
        for surface in previous.difference(&next) {
            self.set_capture_presentation(*surface, false);
        }
        for surface in next.difference(&previous) {
            self.set_capture_presentation(*surface, true);
        }
    }

    pub(crate) fn capture_windows(&mut self, worker: &CaptureWorker) {
        if let Some(renderer) = &mut self.capture.windows.renderer {
            renderer.prune();
        }
        if self
            .capture
            .windows
            .renderer
            .as_ref()
            .is_some_and(WindowImageCapture::is_idle)
            && !self.capture.sessions.iter().any(|session| {
                matches!(
                    CaptureTarget::of(&session.source()),
                    Some(CaptureTarget::Window(_))
                )
            })
        {
            self.capture.windows.renderer = None;
        }
        if self.session_locked() {
            return;
        }
        let requests: Vec<_> = self
            .capture
            .pending
            .iter()
            .enumerate()
            .filter_map(|(index, pending)| match pending.target {
                CaptureTarget::Window(id)
                    if matches!(pending.work, FrameWork::Waiting)
                        && !pending.frame.has_failed()
                        && pending
                            .writable
                            .as_ref()
                            .is_none_or(|fence| fence.ready.get()) =>
                {
                    Some((index, id))
                }
                _ => None,
            })
            .collect();
        for (index, id) in requests {
            let source = self.capture.pending[index].session.source();
            let extent = self.capture.pending[index].extent;
            let Some(constraints) = self.capture_constraints(&source) else {
                self.capture.pending[index].work = FrameWork::Failed(CaptureFailureReason::Stopped);
                continue;
            };
            if (constraints.size.w as u32, constraints.size.h as u32)
                != (extent.width, extent.height)
            {
                self.capture.pending[index].work =
                    FrameWork::Failed(CaptureFailureReason::BufferConstraints);
                continue;
            }
            let content = WindowContent {
                revision: self
                    .capture
                    .windows
                    .revisions
                    .get(&id)
                    .copied()
                    .unwrap_or_default(),
                cursor: self
                    .window_capture_cursor(id, self.capture.pending[index].session.draw_cursor()),
            };
            if content.was_delivered(&self.capture.pending[index].session) {
                // ext-image-copy-capture permits waiting indefinitely for source
                // changes after the first frame. Recorder demand alone is not
                // new content and must not drive repeated GPU copies.
                self.capture.pending[index].waiting_for_change = true;
                continue;
            }
            if self.capture.windows.views.viewport(id).is_none() {
                if !self.capture.pending[index].waiting_for_change
                    && let Some(toplevel) = self.toplevels.get(id)
                    && let crate::server::window::WindowSurface::Xdg(surface) = &toplevel.surface
                {
                    surface.send_configure();
                }
                self.capture.pending[index].waiting_for_change = true;
                continue;
            }
            self.capture.pending[index].waiting_for_change = false;
            let result = (|| -> Result<ImageCaptureTask> {
                let mut scene = self.capture.windows.scene(id)?;
                scene.cursor = self
                    .window_capture_cursor(id, self.capture.pending[index].session.draw_cursor());
                self.capture.pending[index].window_content = Some(WindowContent {
                    revision: content.revision,
                    cursor: scene.cursor.clone(),
                });
                anyhow::ensure!(
                    scene.extent == self.capture.pending[index].extent,
                    "window capture size changed"
                );
                if self.capture.windows.renderer.is_none() {
                    let path = self
                        .capture
                        .windows
                        .render_node
                        .as_ref()
                        .context("window capture requires a render node")?;
                    self.capture.windows.renderer =
                        Some(WindowImageCapture::new(path, worker.notifier())?);
                }
                let buffer = smithay::wayland::dmabuf::get_dmabuf(
                    &self.capture.pending[index].frame.buffer(),
                )
                .ok()
                .cloned();
                self.capture
                    .windows
                    .renderer
                    .as_mut()
                    .context("window renderer unavailable")?
                    .submit(&scene, buffer.as_ref(), worker)
            })();
            let pending = &mut self.capture.pending[index];
            pending.writable = None;
            pending.deadline = Instant::now() + super::FRAME_TIMEOUT;
            pending.sampled_at = smithay::utils::Clock::<smithay::utils::Monotonic>::new()
                .now()
                .into();
            pending.work = match result {
                Ok(ImageCaptureTask::Gpu(task)) => {
                    tracing::trace!(target: "weld_capture", ?id, "submitted window capture");
                    FrameWork::Gpu(task)
                }
                Ok(ImageCaptureTask::Readback(task)) => {
                    tracing::trace!(target: "weld_capture", ?id, "submitted window capture");
                    FrameWork::Readback(task)
                }
                Err(error) => {
                    tracing::warn!(%error, "could not capture window");
                    FrameWork::Failed(CaptureFailureReason::Unknown)
                }
            };
        }
    }

    fn window_capture_cursor(&self, id: SurfaceId, draw: bool) -> Option<CompositionCursor> {
        if !draw {
            return None;
        }
        let image = self.presented_cursor.clone().unwrap_or_default();
        if matches!(image, ClientCursor::Hidden) {
            return None;
        }
        let hit = self.local_input.pointer_target.get()?;
        let origin = self
            .capture
            .windows
            .views
            .input_origin(id, hit.surface, hit.layer)?;
        Some(CompositionCursor {
            image,
            position: LogicalPoint::new(
                origin.x + hit.local_position.x as f32,
                origin.y + hit.local_position.y as f32,
            ),
        })
    }
}
