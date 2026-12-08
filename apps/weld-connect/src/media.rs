//! Stream admission, presenter lifecycle, and frame publication on the session worker.
use anyhow::{Context, Result, ensure};
use std::{
    cell::RefCell,
    collections::HashSet,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use weld_client::{
    ClientBufferId, ClientBufferLease, ClientBufferMetadata, ClientBufferUseId, ClientFocusRequest,
    ClientPointerRoute, ClientPresentationInbox, ClientRequest, ClientRuntime, ClientSourceId,
    ClientSurfaceEventKind, ClientSurfaceId, ClientSurfaceRequest, ClientSurfaceRequestKind,
    ClientSurfaceRole, Extent, InitialPresentation, InputPosition, PresentationMailbox,
    PresentationRate, RuntimeInputEvent, RuntimeInputEventKind, SurfaceBufferChange,
    SurfaceContentView, SurfaceInputGeometry, TouchEvent, WindowPreference,
};
use weld_hoist_encoded::{DecodedFramePublisher, destination_registration_with_backend};
use weld_hoist_iroh::IrohDestinationPeer;
use weld_hoist_protocol::device::ApplicationInfo;
use weld_video_gles as video;

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;

pub struct Frame {
    pub ready_at: Instant,
    pub image: video::Image,
    pub view: SurfaceContentView,
    pub input: SurfaceInputGeometry,
    pub epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PresenterId(u64);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowFocus {
    #[default]
    Focused,
    Unfocused,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InputReset {
    #[default]
    Clean,
    Pending,
}

#[derive(Default)]
enum PresenterState {
    #[default]
    Detached,
    Paused {
        owner: PresenterId,
        redraw: Arc<dyn Fn() + Send + Sync>,
    },
    Active {
        owner: PresenterId,
        redraw: Arc<dyn Fn() + Send + Sync>,
    },
}

enum PresenterEvent {
    Activate {
        owner: PresenterId,
        redraw: Arc<dyn Fn() + Send + Sync>,
    },
    Pause {
        owner: PresenterId,
    },
    Detach {
        owner: PresenterId,
    },
    SetFocus(WindowFocus),
    RequestInputReset,
}

#[derive(Default)]
struct PresenterGate {
    state: PresenterState,
    focus: WindowFocus,
    input_reset: InputReset,
}

impl PresenterGate {
    fn apply(&mut self, event: PresenterEvent) {
        match event {
            PresenterEvent::Activate { owner, redraw } => {
                self.state = PresenterState::Active { owner, redraw };
            }
            PresenterEvent::Pause { owner } => {
                let current = std::mem::replace(&mut self.state, PresenterState::Detached);
                self.state = match current {
                    PresenterState::Active {
                        owner: active_owner,
                        redraw,
                    } if active_owner == owner => {
                        self.input_reset = InputReset::Pending;
                        PresenterState::Paused {
                            owner: active_owner,
                            redraw,
                        }
                    }
                    other => other,
                };
            }
            PresenterEvent::Detach { owner } => {
                let is_owner = match &self.state {
                    PresenterState::Active { owner: current, .. }
                    | PresenterState::Paused { owner: current, .. } => *current == owner,
                    PresenterState::Detached => false,
                };
                if is_owner {
                    self.state = PresenterState::Detached;
                    self.input_reset = InputReset::Pending;
                }
            }
            PresenterEvent::SetFocus(focus) => {
                if self.focus != focus {
                    self.focus = focus;
                    self.input_reset = InputReset::Pending;
                }
            }
            PresenterEvent::RequestInputReset => {
                self.input_reset = InputReset::Pending;
            }
        }
    }

    fn is_presenting(&self) -> bool {
        matches!(self.state, PresenterState::Active { .. }) && self.focus == WindowFocus::Focused
    }

    fn redraw_callback(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        match &self.state {
            PresenterState::Active { redraw, .. } | PresenterState::Paused { redraw, .. } => {
                Some(redraw.clone())
            }
            PresenterState::Detached => None,
        }
    }

    fn take_input_reset(&mut self) -> InputReset {
        std::mem::replace(&mut self.input_reset, InputReset::Clean)
    }
}

pub struct Shared {
    pub frames: Mutex<PresentationMailbox<Frame>>,
    pub epoch: AtomicU64,
    pub preference: Mutex<Option<WindowPreference>>,
    next_presenter: AtomicU64,
    presenter: Mutex<PresenterGate>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            frames: Mutex::new(PresentationMailbox::smoothing(
                PresentationRate::HZ_60.interval(),
            )),
            epoch: AtomicU64::new(0),
            preference: Mutex::new(None),
            next_presenter: AtomicU64::new(1),
            presenter: Mutex::new(PresenterGate::default()),
        }
    }
}

impl Shared {
    pub fn allocate_presenter(&self) -> PresenterId {
        PresenterId(self.next_presenter.fetch_add(1, Ordering::Relaxed))
    }

    pub fn activate_presenter(&self, owner: PresenterId, redraw: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut gate) = self.presenter.lock() {
            gate.apply(PresenterEvent::Activate { owner, redraw });
        }
    }

    pub fn pause_presenter(&self, owner: PresenterId) {
        if let Ok(mut gate) = self.presenter.lock() {
            gate.apply(PresenterEvent::Pause { owner });
        }
    }

    pub fn detach_presenter(&self, owner: PresenterId) {
        if let Ok(mut gate) = self.presenter.lock() {
            gate.apply(PresenterEvent::Detach { owner });
        }
    }

    pub fn set_window_focus(&self, focus: WindowFocus) {
        if let Ok(mut gate) = self.presenter.lock() {
            gate.apply(PresenterEvent::SetFocus(focus));
        }
    }

    pub fn request_input_reset(&self) {
        if let Ok(mut gate) = self.presenter.lock() {
            gate.apply(PresenterEvent::RequestInputReset);
        }
    }

    pub fn input_reset_pending(&self) -> bool {
        self.presenter
            .lock()
            .is_ok_and(|gate| gate.input_reset == InputReset::Pending)
    }

    fn take_input_reset(&self) -> InputReset {
        self.presenter
            .lock()
            .map_or(InputReset::Clean, |mut gate| gate.take_input_reset())
    }

    fn is_presenting(&self) -> bool {
        self.presenter.lock().is_ok_and(|gate| gate.is_presenting())
    }

    pub fn redraw(&self) {
        let redraw = self
            .presenter
            .lock()
            .ok()
            .and_then(|gate| gate.redraw_callback());
        if let Some(redraw) = redraw {
            redraw();
        }
    }

    pub fn clear(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let retired = self.frames.lock().ok().map(|mut frames| frames.drain());
        drop(retired);
        self.request_input_reset();
        self.redraw();
    }
}

pub struct Input {
    pub epoch: u64,
    pub route: Option<ClientPointerRoute>,
    pub event: TouchEvent,
    pub time: u32,
}

struct Publisher;
impl DecodedFramePublisher for Publisher {
    type Buffer = video::Image;
    type ClientImporter = ();
    fn client_importer(&self) {}
    fn publish(
        &mut self,
        image: Self::Buffer,
        id: ClientBufferId,
        use_id: ClientBufferUseId,
    ) -> Result<ClientBufferLease> {
        let [width, height] = video::extent(&image);
        Ok(ClientBufferLease::new(
            id,
            use_id,
            ClientBufferMetadata::new(Extent::new(width, height), true),
            Rc::new(RefCell::new(Some(image))),
            |_| {},
        )?)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Cadence {
    Paused,
    Running,
}

impl Cadence {
    const fn from_presenting(presenting: bool) -> Self {
        if presenting {
            Self::Running
        } else {
            Self::Paused
        }
    }

    const fn presentation_rate(self) -> Option<PresentationRate> {
        match self {
            Self::Paused => None,
            Self::Running => Some(PresentationRate::HZ_60),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum StreamBinding {
    #[default]
    Idle,
    WaitingForSurface {
        application: ApplicationInfo,
    },
    Bound {
        application: ApplicationInfo,
        surface: ClientSurfaceId,
        cadence: Cadence,
        configured: Option<WindowPreference>,
    },
}

impl StreamBinding {
    fn matches_surface(application: &ApplicationInfo, surface: ClientSurfaceId) -> bool {
        application.surface.client().local() == surface.client().local()
            && application.surface.local() == surface.local()
    }

    fn has_stream(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    fn bound_surface(&self) -> Option<ClientSurfaceId> {
        match self {
            Self::Bound { surface, .. } => Some(*surface),
            Self::Idle | Self::WaitingForSurface { .. } => None,
        }
    }

    fn is_running(&self) -> bool {
        matches!(
            self,
            Self::Bound {
                cadence: Cadence::Running,
                ..
            }
        )
    }
}

pub struct Receiver {
    runtime: ClientRuntime,
    shared: Arc<Shared>,
    known_toplevels: HashSet<ClientSurfaceId>,
    binding: StreamBinding,
    initial: InitialPresentation<Frame>,
    events: ClientPresentationInbox,
}

impl Receiver {
    pub fn new(peer: IrohDestinationPeer, shared: Arc<Shared>) -> Result<Self> {
        let backend = video::backend(peer.codec())?;
        let registration = destination_registration_with_backend(
            peer,
            ClientSourceId::new(0),
            ClientSourceId::new(1),
            Publisher,
            backend,
            None,
        );
        let mut runtime = ClientRuntime::default();
        runtime.register(registration.into_parts().runtime)?;
        Ok(Self {
            runtime,
            shared,
            known_toplevels: HashSet::new(),
            binding: StreamBinding::Idle,
            initial: InitialPresentation::default(),
            events: ClientPresentationInbox::default(),
        })
    }

    pub fn has_stream(&self) -> bool {
        self.binding.has_stream()
    }

    pub fn select(&mut self, application: Option<ApplicationInfo>) {
        if let StreamBinding::Bound {
            surface,
            cadence: Cadence::Running,
            ..
        } = &self.binding
        {
            let _ = self.rate(*surface, Cadence::Paused);
        }
        self.reset_input();
        self.shared.clear();
        self.initial = InitialPresentation::default();
        self.binding = match application {
            None => StreamBinding::Idle,
            Some(application) => {
                if let Some(&surface) = self
                    .known_toplevels
                    .iter()
                    .find(|&&surface| StreamBinding::matches_surface(&application, surface))
                {
                    StreamBinding::Bound {
                        application,
                        surface,
                        cadence: Cadence::Paused,
                        configured: None,
                    }
                } else {
                    StreamBinding::WaitingForSurface { application }
                }
            }
        };
    }

    fn reset_input(&mut self) {
        self.runtime
            .dispatch_unconsumed_input(RuntimeInputEvent::new(
                RuntimeInputEventKind::HostFocusLost,
                0,
            ));
        self.runtime.apply_request(ClientRequest::ClearFocus);
    }

    pub fn input(&mut self, input: Input) {
        if !self.binding.is_running() || input.epoch != self.shared.epoch.load(Ordering::Acquire) {
            return;
        }
        if let Some(route) = input.route {
            if self.binding.bound_surface() != Some(route.surface) {
                return;
            }
            if matches!(input.event, TouchEvent::Down { .. }) {
                self.runtime
                    .apply_request(ClientRequest::Focus(ClientFocusRequest {
                        source: route.surface.source(),
                        surface: Some(route.surface),
                    }));
            }
        }
        self.runtime
            .dispatch_touch(input.route, input.event, input.time);
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.runtime
            .next_deadline()
            .into_iter()
            .chain(self.initial.deadline())
            .min()
    }

    pub fn poll(&mut self) -> Result<()> {
        let mut invalid_events = Vec::new();
        let mut invalid_effects = Vec::new();
        self.runtime
            .drain_events(&mut self.events, &mut invalid_events);
        self.runtime.apply_pending_effects(&mut invalid_effects);
        self.runtime
            .apply_pending_presentations(&mut invalid_effects);
        ensure!(
            invalid_events.is_empty() && invalid_effects.is_empty(),
            "invalid receiver effects"
        );

        while let Some(event) = self.events.pop_front() {
            let surface = event.surface;
            match event.kind {
                ClientSurfaceEventKind::Role(ClientSurfaceRole::Toplevel(_)) => {
                    self.known_toplevels.insert(surface);
                    let newly_bound = match &self.binding {
                        StreamBinding::WaitingForSurface { application }
                            if StreamBinding::matches_surface(application, surface) =>
                        {
                            Some(application.clone())
                        }
                        _ => None,
                    };
                    if let Some(application) = newly_bound {
                        self.binding = StreamBinding::Bound {
                            application,
                            surface,
                            cadence: Cadence::Paused,
                            configured: None,
                        };
                    } else if self.binding.bound_surface() != Some(surface) {
                        self.rate(surface, Cadence::Paused)?;
                    }
                }
                ClientSurfaceEventKind::Commit(commit)
                    if self.binding.bound_surface() == Some(surface) =>
                {
                    let commit = commit.into_state();
                    let Some(root) = commit.root.filter(|_| commit.mapped) else {
                        self.shared.clear();
                        if let StreamBinding::Bound { configured, .. } = &mut self.binding {
                            *configured = None;
                        }
                        self.initial = InitialPresentation::default();
                        self.reset_input();
                        continue;
                    };
                    let view = commit
                        .window_geometry
                        .map_or(root.view, |geometry| geometry.view);
                    let origin =
                        commit
                            .window_geometry
                            .map_or(InputPosition::default(), |geometry| {
                                InputPosition::new(
                                    f64::from(geometry.origin.x),
                                    f64::from(geometry.origin.y),
                                )
                            });
                    for buffer in commit.buffers {
                        if buffer.layer == root.layer
                            && let SurfaceBufferChange::Replaced { buffer: lease, .. } =
                                buffer.change
                        {
                            let slot = lease
                                .access::<RefCell<Option<video::Image>>>()
                                .context("native image lease")?;
                            if let Some(image) = slot.try_borrow_mut()?.take() {
                                let frame = Frame {
                                    ready_at: Instant::now(),
                                    image,
                                    view,
                                    epoch: self.shared.epoch.load(Ordering::Acquire),
                                    input: SurfaceInputGeometry {
                                        surface,
                                        origin,
                                        logical_size: [
                                            f64::from(view.logical_width),
                                            f64::from(view.logical_height),
                                        ],
                                        inputs: commit
                                            .inputs
                                            .iter()
                                            .filter(|input| input.layer == root.layer)
                                            .cloned()
                                            .collect(),
                                    },
                                };
                                if let Some(frame) = self.initial.offer(
                                    frame,
                                    [view.logical_width, view.logical_height],
                                    Instant::now(),
                                ) {
                                    self.publish(frame)?;
                                }
                            }
                        }
                    }
                }
                ClientSurfaceEventKind::Destroyed => {
                    self.known_toplevels.remove(&surface);
                    if self.binding.bound_surface() == Some(surface) {
                        self.select(None);
                    }
                }
                _ => {}
            }
        }

        if self.binding.has_stream() && self.shared.take_input_reset() == InputReset::Pending {
            self.reset_input();
        }
        let desired_cadence =
            Cadence::from_presenting(self.binding.has_stream() && self.shared.is_presenting());
        let preference = *self
            .shared
            .preference
            .lock()
            .map_err(|_| anyhow::anyhow!("viewport poisoned"))?;

        self.sync_bound_surface(desired_cadence, preference)?;

        self.runtime.apply_pending_effects(&mut invalid_effects);
        self.runtime
            .apply_pending_presentations(&mut invalid_effects);
        ensure!(invalid_effects.is_empty(), "invalid receiver effects");

        if let Some(frame) = self.initial.poll(Instant::now()) {
            self.publish(frame)?;
        }
        Ok(())
    }

    fn sync_bound_surface(
        &mut self,
        desired_cadence: Cadence,
        preference: Option<WindowPreference>,
    ) -> Result<()> {
        let (surface, cadence_update, configure_update) = match &self.binding {
            StreamBinding::Bound {
                surface,
                cadence,
                configured,
                ..
            } => (
                *surface,
                (*cadence != desired_cadence).then_some(desired_cadence),
                preference.filter(|pref| *configured != Some(*pref)),
            ),
            StreamBinding::Idle | StreamBinding::WaitingForSurface { .. } => return Ok(()),
        };
        if let Some(next_cadence) = cadence_update {
            self.reset_input();
            self.rate(surface, next_cadence)?;
            if let StreamBinding::Bound { cadence, .. } = &mut self.binding {
                *cadence = next_cadence;
            }
        }
        if let Some(next_preference) = configure_update {
            self.configure(surface, next_preference)?;
            if let StreamBinding::Bound { configured, .. } = &mut self.binding {
                *configured = Some(next_preference);
            }
        }
        Ok(())
    }

    fn configure(&mut self, surface: ClientSurfaceId, preference: WindowPreference) -> Result<()> {
        for kind in preference.requests() {
            ensure!(
                self.runtime
                    .apply_request(ClientRequest::Surface(ClientSurfaceRequest {
                        surface,
                        kind
                    })),
                "sizing rejected"
            );
        }
        self.initial.configure(preference, Instant::now());
        self.shared.request_input_reset();
        Ok(())
    }

    fn rate(&mut self, surface: ClientSurfaceId, cadence: Cadence) -> Result<()> {
        ensure!(
            self.runtime
                .apply_request(ClientRequest::Surface(ClientSurfaceRequest {
                    surface,
                    kind: ClientSurfaceRequestKind::SetPresentation {
                        rate: cadence.presentation_rate()
                    }
                })),
            "cadence rejected"
        );
        Ok(())
    }

    fn publish(&self, frame: Frame) -> Result<()> {
        let mut frames = self
            .shared
            .frames
            .lock()
            .map_err(|_| anyhow::anyhow!("frame mailbox poisoned"))?;
        let retired = if frames.newest().is_some_and(|last| {
            last.epoch != frame.epoch || last.view != frame.view || last.input != frame.input
        }) {
            Some(frames.drain())
        } else {
            None
        };
        let previous = frames.push(frame, Instant::now());
        drop(frames);
        drop(previous);
        drop(retired);
        self.shared.redraw();
        Ok(())
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.reset_input();
        if self.binding.has_stream() {
            self.shared.clear();
        }
    }
}
