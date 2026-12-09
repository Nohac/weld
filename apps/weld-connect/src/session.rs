//! App-lifetime host connections, pairing, parked windows, and the active stream.
mod connection;
#[cfg(test)]
mod tests;
mod thumbnails;
use crate::{
    media,
    store::{Host, Store},
};
use anyhow::{Context, Result, ensure};
use connection::Connection;
pub use connection::Phase;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use thumbnails::ThumbnailCache;
pub use thumbnails::ThumbnailView;
use weld_client::SurfaceStreamMode;
use weld_hoist_core::session::{pairing::enrollment::PairingProgress, server::SessionRuntime};
use weld_hoist_iroh::{
    IrohConnectionProfile, IrohDnsPolicy, IrohHost, IrohNetwork, IrohNotifier,
    pairing::{DeviceSession, PairingInvitation, PendingDeviceSession, PendingPairing},
};
use weld_hoist_protocol::{device::ApplicationInfo, presentation::ReceiverPreferences};
use weld_media::VideoCodec;

#[derive(Clone, PartialEq, Eq)]
pub struct PeerSnapshot {
    pub phase: Phase,
    pub error: Option<String>,
    pub applications: Vec<ApplicationInfo>,
    pub thumbnails: BTreeMap<u64, ThumbnailView>,
    pub recent: Vec<u64>,
}
impl PeerSnapshot {
    pub fn label(&self) -> &'static str {
        match self.phase {
            Phase::Connecting => "Connecting",
            Phase::Connected => "Connected",
            Phase::Retrying => "Reconnecting",
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct StreamToken(u64);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StreamPhase {
    #[default]
    Idle,
    Starting {
        identity: String,
        window: u64,
    },
    Streaming {
        identity: String,
        window: u64,
    },
    Reconnecting {
        identity: String,
        window: u64,
        message: String,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub hosts: Vec<Host>,
    pub peers: BTreeMap<String, PeerSnapshot>,
    pub status: String,
    pub verification: Option<(String, String)>,
    pub pairing: bool,
    pub stream: StreamPhase,
    pub return_to_apps: Option<(String, u64)>,
    pub navigation_revision: u64,
}
pub enum Command {
    Connection(ConnectionRequest),
    Hoist {
        identity: String,
        window: u64,
        token: StreamToken,
    },
    Park {
        token: StreamToken,
    },
    ReleaseWindow {
        identity: String,
        window: u64,
    },
    ReleaseAll {
        identity: String,
    },
}
pub enum ConnectionRequest {
    Pair {
        invitation: PairingInvitation,
        name: String,
    },
    Connect(String),
    CancelPairing,
}
impl From<ConnectionRequest> for Command {
    fn from(value: ConnectionRequest) -> Self {
        Self::Connection(value)
    }
}
pub struct Session {
    pub snapshot: Arc<Mutex<Snapshot>>,
    pub media: Arc<media::Shared>,
    input: SyncSender<media::Input>,
    commands: SyncSender<Command>,
    next_stream: AtomicU64,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Session {
    pub fn start(directory: PathBuf) -> Result<Self> {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (commands, receiver) = mpsc::sync_channel(16);
        let (input, events) = mpsc::sync_channel(128);
        let media = Arc::new(media::Shared::default());
        let frames = media.clone();
        let shared = snapshot.clone();
        let stop = stopped.clone();
        let worker = thread::Builder::new()
            .name("station-session".into())
            .spawn(move || {
                if let Err(error) = run(directory, &shared, &stop, receiver, frames, events)
                    && let Ok(mut view) = shared.lock()
                {
                    view.status = format!("Client stopped: {error:#}");
                    view.peers.clear();
                    view.stream = StreamPhase::Error {
                        message: view.status.clone(),
                    };
                    view.pairing = false;
                }
            })?;
        Ok(Self {
            snapshot,
            media,
            input,
            commands,
            next_stream: AtomicU64::new(1),
            stopped,
            worker: Some(worker),
        })
    }
    pub fn send(&self, command: impl Into<Command>) -> Result<()> {
        self.commands
            .try_send(command.into())
            .map_err(|_| anyhow::anyhow!("client command queue unavailable"))?;
        self.wake();
        Ok(())
    }
    pub fn hoist(&self, identity: String, window: u64) -> Result<StreamToken> {
        let token = StreamToken(self.next_stream.fetch_add(1, Ordering::Relaxed));
        self.send(Command::Hoist {
            identity,
            window,
            token,
        })?;
        Ok(token)
    }
    pub fn input(&self, input: media::Input) {
        if self.input.try_send(input).is_err() {
            self.media.request_input_reset();
        }
        self.wake();
    }
    pub fn wake(&self) {
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if worker.join().is_err() {
                tracing::error!("client worker panicked");
            }
        }
    }
}
struct Peer {
    profile: IrohConnectionProfile,
    connection: Connection<PendingDeviceSession, DeviceSession>,
    receiver: Option<media::Receiver>,
    thumbnails: ThumbnailCache,
    recent: Vec<u64>,
}
struct Pairing {
    pending: PendingPairing,
    profile: IrohConnectionProfile,
    name: String,
}
#[derive(Clone)]
struct Playback {
    token: StreamToken,
    identity: String,
    window: u64,
    instance: [u8; 16],
    application: ApplicationInfo,
}
impl Playback {
    fn can_resume(&self, instance: [u8; 16], applications: &[ApplicationInfo]) -> bool {
        instance == self.instance
            && applications.iter().any(|app| {
                app.window == self.window
                    && app.surface == self.application.surface
                    && app.app_id == self.application.app_id
                    && (app.available || app.hoisted_here)
            })
    }
}

enum StreamLifecycle {
    Idle,
    Starting {
        token: StreamToken,
        identity: String,
        window: u64,
        until: Instant,
    },
    Streaming(Playback),
    Recovering {
        stream: Playback,
        until: Instant,
    },
    Failed {
        token: StreamToken,
    },
}

impl StreamLifecycle {
    fn token(&self) -> Option<StreamToken> {
        match self {
            Self::Idle => None,
            Self::Starting { token, .. } | Self::Failed { token } => Some(*token),
            Self::Streaming(stream) | Self::Recovering { stream, .. } => Some(stream.token),
        }
    }

    fn active(&self) -> Option<&Playback> {
        match self {
            Self::Streaming(stream) => Some(stream),
            Self::Idle
            | Self::Starting { .. }
            | Self::Recovering { .. }
            | Self::Failed { .. } => None,
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Starting { until, .. } | Self::Recovering { until, .. } => Some(*until),
            Self::Idle | Self::Streaming(_) | Self::Failed { .. } => None,
        }
    }

    fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Starting { .. } | Self::Streaming(_) | Self::Recovering { .. }
        )
    }
}

enum HoistAttempt {
    Started,
    Pending,
}

const START_TIMEOUT: Duration = Duration::from_secs(6);

enum StreamInterruption {
    Fatal(String),
    Recoverable(String),
}

/// One discovery endpoint per network profile, shared by the saved hosts.
struct Endpoints {
    hosts: Vec<(IrohNetwork, IrohHost)>,
    runtime: SessionRuntime,
}
impl Endpoints {
    fn get(&mut self, store: &Store, profile: &IrohConnectionProfile) -> Result<&IrohHost> {
        let network = profile.network();
        if !self.hosts.iter().any(|(kind, _)| *kind == network) {
            let host = IrohHost::bind_client_with_identity_and_dns(
                &self.runtime,
                network,
                &store.identity,
                dns(),
            )?;
            self.hosts.push((network, host));
        }
        self.hosts
            .iter()
            .find(|(kind, _)| *kind == network)
            .map(|(_, host)| host)
            .context("network endpoint unavailable")
    }
}
struct Manager {
    stream: StreamLifecycle,
    pairing: Option<Pairing>,
    peers: BTreeMap<String, Peer>,
    endpoints: Endpoints,
    store: Store,
    view: Snapshot,
    media: Arc<media::Shared>,
    notifier: IrohNotifier,
}
impl Manager {
    fn new(directory: PathBuf, media: Arc<media::Shared>, notifier: IrohNotifier) -> Result<Self> {
        let store = Store::open(&directory)?;
        let mut manager = Self {
            stream: StreamLifecycle::Idle,
            pairing: None,
            peers: BTreeMap::new(),
            endpoints: Endpoints {
                hosts: Vec::new(),
                runtime: SessionRuntime::start()?,
            },
            view: Snapshot {
                hosts: store.hosts.clone(),
                status: "Saved hosts connect automatically".into(),
                ..Default::default()
            },
            store,
            media,
            notifier,
        };
        manager.load_hosts()?;
        Ok(manager)
    }
    fn load_hosts(&mut self) -> Result<()> {
        for host in &self.store.hosts {
            let identity = host.id()?;
            if let Some(peer) = self.peers.get_mut(&identity) {
                peer.profile = host.profile()?;
            } else {
                self.peers.insert(
                    identity,
                    Peer {
                        profile: host.profile()?,
                        connection: Connection::new(Instant::now()),
                        receiver: None,
                        thumbnails: ThumbnailCache::default(),
                        recent: Vec::new(),
                    },
                );
            }
        }
        self.view.hosts = self.store.hosts.clone();
        Ok(())
    }
    fn park_stream(&mut self) {
        let previous = std::mem::replace(&mut self.stream, StreamLifecycle::Idle);
        if let StreamLifecycle::Streaming(playback) = previous
            && let Some(peer) = self.peers.get_mut(&playback.identity)
        {
            if let Some(receiver) = &mut peer.receiver {
                receiver.select(None);
            }
            peer.thumbnails.mark_parked(playback.window, Instant::now());
        }
        self.view.stream = StreamPhase::Idle;
    }
    fn release_all_peers(&mut self) {
        self.park_stream();
        for peer in self.peers.values_mut() {
            peer.recent.clear();
            if let Some(device) = peer.connection.connected() {
                let _ = device.control.release();
            }
            if let Some(receiver) = &mut peer.receiver {
                receiver.select(None);
            }
        }
    }
    fn try_hoist(
        &mut self,
        identity: &str,
        window: u64,
        token: StreamToken,
    ) -> Result<HoistAttempt> {
        let peer = self
            .peers
            .get_mut(identity)
            .context("saved host no longer exists")?;
        let Some(device) = peer.connection.connected() else {
            return Ok(HoistAttempt::Pending);
        };
        let applications = device.control.applications();
        let target = applications.iter().find(|app| app.window == window);
        let Some(application) = target
            .filter(|app| app.available || app.hoisted_here)
            .cloned()
        else {
            // While a previous hoist is still finishing reclaim on the host (or right after a
            // reconnect before the first catalogue arrives), the window is temporarily unavailable.
            let settling = applications.is_empty()
                || applications.iter().any(|app| app.hoisted_here)
                || target.is_some();
            ensure!(settling, "application is no longer available");
            return Ok(HoistAttempt::Pending);
        };
        if peer.receiver.is_none() {
            peer.receiver = Some(media::Receiver::new(
                device.peer.clone(),
                self.media.clone(),
            )?);
        }
        device.control.hoist(window)?;
        if let Some(receiver) = &mut peer.receiver {
            receiver.select(Some(application.clone()));
        }
        peer.recent.retain(|&candidate| candidate != window);
        peer.recent.insert(0, window);
        self.view.stream = StreamPhase::Streaming {
            identity: identity.to_owned(),
            window,
        };
        self.stream = StreamLifecycle::Streaming(Playback {
            token,
            identity: identity.to_owned(),
            window,
            instance: device.instance,
            application,
        });
        Ok(HoistAttempt::Started)
    }

    fn poll_starting(&mut self, now: Instant) {
        let StreamLifecycle::Starting {
            token,
            identity,
            window,
            until,
        } = &self.stream
        else {
            return;
        };
        let token = *token;
        let identity = identity.clone();
        let window = *window;
        let until = *until;
        match self.try_hoist(&identity, window, token) {
            Ok(HoistAttempt::Started) => {}
            Ok(HoistAttempt::Pending) if now >= until => {
                let disconnected = self
                    .peers
                    .get(&identity)
                    .is_some_and(|peer| peer.connection.connected().is_none());
                let message = if disconnected {
                    "Host is reconnecting. Choose an application once it is available."
                } else {
                    "application is no longer available"
                };
                self.stream = StreamLifecycle::Failed { token };
                self.view.stream = StreamPhase::Error {
                    message: message.into(),
                };
            }
            Ok(HoistAttempt::Pending) => {}
            Err(error) => {
                self.stream = StreamLifecycle::Failed { token };
                self.view.stream = StreamPhase::Error {
                    message: format!("{error:#}"),
                };
            }
        }
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Connection(ConnectionRequest::Pair { invitation, name }) => {
                self.pairing = None;
                self.view.verification = None;
                self.view.pairing = false;
                let profile = invitation.profile()?;
                let host_name = invitation.host_name().to_owned();
                let host = self.endpoints.get(&self.store, &profile)?;
                let pending = host.begin_pairing(invitation, name, self.notifier.clone())?;
                self.pairing = Some(Pairing {
                    pending,
                    profile,
                    name: host_name,
                });
                self.view.pairing = true;
                self.view.status = "Waiting for pairing verification".into();
            }
            Command::Connection(ConnectionRequest::CancelPairing) => {
                self.pairing = None;
                self.view.pairing = false;
                self.view.verification = None;
                self.view.status = "Saved hosts connect automatically".into();
            }
            Command::Connection(ConnectionRequest::Connect(identity)) => {
                self.peers
                    .get_mut(&identity)
                    .context("saved host no longer exists")?
                    .connection
                    .retry(Instant::now());
            }
            Command::Hoist {
                identity,
                window,
                token,
            } => {
                match &mut self.stream {
                    StreamLifecycle::Streaming(playback)
                        if playback.identity == identity && playback.window == window =>
                    {
                        playback.token = token;
                        return Ok(());
                    }
                    StreamLifecycle::Starting {
                        token: active,
                        identity: active_identity,
                        window: active_window,
                        ..
                    } if *active_identity == identity && *active_window == window => {
                        *active = token;
                        return Ok(());
                    }
                    _ => {}
                }
                self.park_stream();
                self.view.return_to_apps = None;
                match self.try_hoist(&identity, window, token) {
                    Ok(HoistAttempt::Started) => {}
                    Ok(HoistAttempt::Pending) => {
                        self.view.stream = StreamPhase::Starting {
                            identity: identity.clone(),
                            window,
                        };
                        self.stream = StreamLifecycle::Starting {
                            token,
                            identity,
                            window,
                            until: Instant::now() + START_TIMEOUT,
                        };
                    }
                    Err(error) => {
                        self.stream = StreamLifecycle::Failed { token };
                        self.view.stream = StreamPhase::Error {
                            message: format!("{error:#}"),
                        };
                        return Err(error);
                    }
                }
            }
            Command::Park { token } => {
                if self.stream.token() == Some(token) {
                    self.park_stream();
                }
            }
            Command::ReleaseWindow { identity, window } => {
                let matches_stream = match &self.stream {
                    StreamLifecycle::Starting {
                        identity: id,
                        window: win,
                        ..
                    } => id == &identity && *win == window,
                    StreamLifecycle::Streaming(stream) | StreamLifecycle::Recovering { stream, .. } => {
                        stream.identity == identity && stream.window == window
                    }
                    StreamLifecycle::Idle | StreamLifecycle::Failed { .. } => false,
                };
                if matches_stream {
                    self.park_stream();
                }
                if let Some(peer) = self.peers.get_mut(&identity) {
                    peer.recent.retain(|&candidate| candidate != window);
                    if let Some(device) = peer.connection.connected() {
                        let _ = device.control.release_window(window);
                    }
                }
            }
            Command::ReleaseAll { identity } => {
                let matches_host = match &self.stream {
                    StreamLifecycle::Starting { identity: id, .. } => id == &identity,
                    StreamLifecycle::Streaming(stream) | StreamLifecycle::Recovering { stream, .. } => {
                        stream.identity == identity
                    }
                    StreamLifecycle::Idle | StreamLifecycle::Failed { .. } => false,
                };
                if matches_host {
                    self.park_stream();
                }
                if let Some(peer) = self.peers.get_mut(&identity) {
                    peer.recent.clear();
                    if let Some(device) = peer.connection.connected() {
                        let _ = device.control.release();
                    }
                    if let Some(receiver) = &mut peer.receiver {
                        receiver.select(None);
                    }
                }
            }
        }
        Ok(())
    }
    fn poll(&mut self, now: Instant) {
        if let Some(pairing) = &self.pairing {
            match pairing.pending.progress() {
                PairingProgress::Connecting => {}
                PairingProgress::Verify { host, code } => {
                    self.view.verification = Some((host, code))
                }
                PairingProgress::Approved { .. } => {
                    let saved = self
                        .store
                        .remember(pairing.name.clone(), pairing.profile.clone());
                    self.pairing = None;
                    self.view.pairing = false;
                    self.view.verification = None;
                    self.view.status = match saved.and_then(|_| self.load_hosts()) {
                        Ok(()) => "Paired successfully".into(),
                        Err(error) => format!("Could not save pairing: {error:#}"),
                    };
                }
                PairingProgress::Failed(error) => {
                    self.pairing = None;
                    self.view.pairing = false;
                    self.view.verification = None;
                    self.view.status = format!("Pairing failed: {error}");
                }
            }
        }
        let mut interrupted = None;
        for (identity, peer) in &mut self.peers {
            peer.connection.poll(
                now,
                || {
                    self.endpoints
                        .get(&self.store, &peer.profile)?
                        .begin_device_session(
                            peer.profile.clone(),
                            ReceiverPreferences {
                                codecs: vec![VideoCodec::Av1, VideoCodec::H264],
                                stream_mode: SurfaceStreamMode::Composited,
                            },
                            self.notifier.clone(),
                        )
                },
                PendingDeviceSession::poll,
                |device| {
                    ensure!(
                        device.peer.is_available() && device.control.is_connected(),
                        "host disconnected"
                    );
                    Ok(())
                },
            );
            let active_window = self
                .stream
                .active()
                .filter(|stream| stream.identity == *identity)
                .map(|stream| stream.window);
            let selected = active_window.is_some();
            let applications = if let Some(device) = peer.connection.connected() {
                if let Some(error) = device.control.take_error() {
                    if selected {
                        interrupted = Some(StreamInterruption::Fatal(error));
                    } else {
                        self.view.status = error;
                    }
                }
                let apps = device.control.applications();
                if self.stream.active().is_none() {
                    peer.thumbnails.poll(&device.services, &apps, now);
                }
                apps
            } else {
                peer.receiver = None;
                peer.thumbnails.reset();
                peer.recent.clear();
                if selected {
                    interrupted = Some(StreamInterruption::Recoverable(
                        "Stream interrupted. Reconnecting to the host…".into(),
                    ));
                }
                Vec::new()
            };
            peer.recent.retain(|&window| {
                Some(window) == active_window
                    || applications
                        .iter()
                        .any(|app| app.window == window && app.hoisted_here)
            });
            for app in &applications {
                if app.hoisted_here && !peer.recent.contains(&app.window) {
                    peer.recent.push(app.window);
                }
            }
            if let Some(receiver) = &mut peer.receiver {
                if let Err(error) = receiver.poll() {
                    peer.receiver = None;
                    peer.connection
                        .failed(now, format!("Playback ended: {error:#}"));
                    if selected {
                        interrupted = Some(StreamInterruption::Recoverable(
                            "Playback interrupted. Reconnecting…".into(),
                        ));
                    }
                } else if selected && !receiver.has_stream() {
                    interrupted = Some(StreamInterruption::Fatal(
                        "This application was closed or returned to the host.".into(),
                    ));
                }
            }
            self.view.peers.insert(
                identity.clone(),
                PeerSnapshot {
                    phase: peer.connection.phase(),
                    error: peer.connection.error.clone(),
                    applications,
                    thumbnails: peer.thumbnails.snapshot(),
                    recent: peer.recent.clone(),
                },
            );
        }
        if let Some(interruption) = interrupted
            && let Some(stream) = self.stream.active().cloned()
        {
            self.park_stream();
            match interruption {
                StreamInterruption::Fatal(message) => {
                    self.stream = StreamLifecycle::Failed {
                        token: stream.token,
                    };
                    self.view.stream = StreamPhase::Error { message };
                }
                StreamInterruption::Recoverable(message) => {
                    self.view.stream = StreamPhase::Reconnecting {
                        identity: stream.identity.clone(),
                        window: stream.window,
                        message,
                    };
                    self.stream = StreamLifecycle::Recovering {
                        stream,
                        until: now + Duration::from_secs(10),
                    };
                }
            }
        }
        self.poll_starting(now);
        self.recover_stream(now);
    }
    fn recover_stream(&mut self, now: Instant) {
        let StreamLifecycle::Recovering { stream, until } = &self.stream else {
            return;
        };
        if now >= *until {
            let target = (stream.identity.clone(), stream.window);
            self.park_stream();
            self.view.return_to_apps = Some(target);
            self.view.navigation_revision = self.view.navigation_revision.wrapping_add(1);
            self.view.status =
                "Stream recovery timed out. Choose an app when the host is ready.".into();
            return;
        }
        let ready = self
            .peers
            .get(&stream.identity)
            .and_then(|peer| peer.connection.connected())
            .is_some_and(|device| {
                stream.can_resume(device.instance, &device.control.applications())
            });
        if ready {
            let identity = stream.identity.clone();
            let window = stream.window;
            let token = stream.token;
            if let Err(error) = self.command(Command::Hoist {
                identity: identity.clone(),
                window,
                token,
            }) {
                self.stream = StreamLifecycle::Failed { token };
                self.view.stream = StreamPhase::Error {
                    message: format!("Could not resume: {error:#}"),
                };
                self.view.return_to_apps = Some((identity, window));
                self.view.navigation_revision = self.view.navigation_revision.wrapping_add(1);
            }
        }
    }
}
fn run(
    directory: PathBuf,
    shared: &Mutex<Snapshot>,
    stopped: &AtomicBool,
    commands: Receiver<Command>,
    media: Arc<media::Shared>,
    input: Receiver<media::Input>,
) -> Result<()> {
    let owner = thread::current();
    let notifier = IrohNotifier::new(move || {
        owner.unpark();
        Ok(())
    });
    let mut manager = Manager::new(directory, media.clone(), notifier)?;
    *shared
        .lock()
        .map_err(|_| anyhow::anyhow!("client snapshot poisoned"))? = manager.view.clone();
    while !stopped.load(Ordering::Acquire) {
        for command in commands.try_iter() {
            if let Err(error) = manager.command(command) {
                manager.view.status = format!("{error:#}");
            }
        }
        if media.input_reset_pending() {
            for _ in input.try_iter() {}
        }
        manager.poll(Instant::now());
        let mut current = shared
            .lock()
            .map_err(|_| anyhow::anyhow!("client snapshot poisoned"))?;
        if *current != manager.view {
            *current = manager.view.clone();
        }
        drop(current);
        if let Some(receiver) = manager
            .stream
            .active()
            .and_then(|stream| manager.peers.get_mut(&stream.identity))
            .and_then(|peer| peer.receiver.as_mut())
        {
            if media.input_reset_pending() {
                for _ in input.try_iter() {}
            }
            for event in input.try_iter() {
                receiver.input(event);
            }
        } else {
            for _ in input.try_iter() {}
        }
        let thumbnail_deadline = if manager.stream.active().is_none() {
            manager
                .peers
                .values()
                .filter_map(|peer| peer.thumbnails.deadline())
                .min()
        } else {
            None
        };
        let deadline = manager
            .peers
            .values()
            .filter_map(|peer| peer.connection.deadline())
            .chain(manager.stream.deadline())
            .chain(thumbnail_deadline)
            .chain(
                manager
                    .peers
                    .values()
                    .filter_map(|peer| peer.receiver.as_ref().and_then(media::Receiver::deadline)),
            )
            .min();
        let idle = if manager.stream.is_busy() || manager.pairing.is_some() {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        };
        thread::park_timeout(deadline.map_or(idle, |at| {
            at.saturating_duration_since(Instant::now()).min(idle)
        }));
    }
    manager.release_all_peers();
    Ok(())
}
fn dns() -> IrohDnsPolicy {
    if cfg!(target_os = "android") {
        IrohDnsPolicy::Public
    } else {
        IrohDnsPolicy::System
    }
}
