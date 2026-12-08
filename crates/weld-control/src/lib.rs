//! Same-user control of a running Weld session and its device authority.
use weld_hoist_core::session::server::SessionRuntime;
use weld_hoist_core::session::server::SourceSessions;
use weld_hoist_iroh::IrohSourcePeer;
use weld_hoist_protocol::device::DevicePermissions;
use weld_hoist_protocol::device::PairedDevice;
use weld_hoist_protocol::device::PairingCandidate;
pub mod access;
pub mod json;
pub mod launch;
pub mod mcp;
pub mod native;
pub mod rpc;
pub mod windows;
use anyhow::{Context, Result, ensure};
use launch::{LaunchReceipt, LaunchRequest};
use native::NativeOperations;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};
use weld_access::{AccessAuthority, AccessStatus};
use weld_hoist_iroh::{IrohDeviceIdentity, IrohHost, IrohNetwork};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    Access(access::AccessRequest),
    Run(LaunchRequest),
    Drag(native::DragRequest),
    DiagnosticSessions,
    DiagnosticReport(weld_diagnostics::SessionId),
    CollectDiagnostics(weld_diagnostics::SessionId),
    DiagnosticsPermission {
        identity: String,
        enabled: bool,
    },
    Pair,
    Pending,
    Approve {
        identity: String,
        verification: String,
        permissions: DevicePermissions,
    },
    Cancel,
    Devices,
    Revoke(String),
    PickClientToKill,
}
#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    AccessStatus(AccessStatus),
    Launched(LaunchReceipt),
    DiagnosticSessions(
        Vec<(
            weld_diagnostics::SessionId,
            weld_diagnostics::Endpoint,
            bool,
            bool,
        )>,
    ),
    DiagnosticReport(Box<weld_diagnostics::ReportBundle>),
    DiagnosticCollection(Box<weld_diagnostics::collection::DiagnosticCollection>),
    Invitation(String),
    Pending(Option<PairingCandidate>),
    Devices(Vec<PairedDevice>),
    Ok,
    Error(String),
}

pub fn socket_path(session: &str) -> Result<PathBuf> {
    let display = Path::new(session);
    if display.is_absolute() {
        let name = display
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid Wayland socket filename")?;
        validate_session(name)?;
        return Ok(display
            .parent()
            .context("Wayland socket parent absent")?
            .join("weld-control")
            .join(format!("{name}.sock")));
    }
    validate_session(session)?;
    let dirs = xdg::BaseDirectories::with_prefix("weld");
    Ok(dirs
        .get_runtime_directory()?
        .join("weld-control")
        .join(format!("{session}.sock")))
}
pub fn device_directory(session: &str) -> Result<PathBuf> {
    validate_session(session)?;
    let dirs = xdg::BaseDirectories::with_prefix("weld");
    Ok(dirs
        .get_data_home()
        .context("XDG data directory unavailable")?
        .join("devices")
        .join(session))
}
fn validate_session(session: &str) -> Result<()> {
    ensure!(
        !session.is_empty()
            && session.len() <= 64
            && session
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            && session != "."
            && session != "..",
        "invalid Weld session name"
    );
    Ok(())
}

pub fn call(path: &Path, request: &Request) -> Result<Response> {
    let request = request.clone();
    match rpc::call(path, |client, context| async move {
        client.native(context, request).await
    })
    .map_err(anyhow::Error::msg)?
    {
        Response::Error(error) => anyhow::bail!("{error}"),
        response => Ok(response),
    }
}

pub struct ControlService {
    windows: windows::WindowService,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _lock: fs::File,
}
impl ControlService {
    pub fn windows(&self) -> windows::WindowService {
        self.windows.clone()
    }
    pub fn start(
        session: &str,
        directory: PathBuf,
        existing: Option<IrohHost>,
        desktop: SourceSessions<IrohSourcePeer>,
        access: AccessAuthority,
        native: impl Into<NativeOperations>,
    ) -> Result<Self> {
        let socket = socket_path(session)?;
        Self::start_at(
            socket,
            session,
            existing,
            Some(PairingSetup { directory, desktop }),
            access,
            native.into(),
        )
    }

    /// Serves native launch requests, with reports when a transport already exists.
    pub fn start_local(
        session: &str,
        host: Option<IrohHost>,
        access: AccessAuthority,
        native: impl Into<NativeOperations>,
    ) -> Result<Self> {
        Self::start_at(
            socket_path(session)?,
            session,
            host,
            None,
            access,
            native.into(),
        )
    }

    fn start_at(
        socket: PathBuf,
        session: &str,
        existing: Option<IrohHost>,
        pairing: Option<PairingSetup>,
        access: AccessAuthority,
        native: impl Into<NativeOperations>,
    ) -> Result<Self> {
        let native = native.into();
        let parent = socket.parent().context("control socket parent absent")?;
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = fs::symlink_metadata(parent)?;
        ensure!(
            metadata.is_dir()
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.mode() & 0o777 == 0o700,
            "control directory must be private and owned by this user"
        );
        // A per-instance lock protects stale socket recovery and shutdown unlink.
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(socket.with_extension("lock"))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .context("Weld control session already running")?;
        if socket.try_exists()? {
            ensure!(
                UnixStream::connect(&socket).is_err(),
                "control socket is already active"
            );
            fs::remove_file(&socket)?;
        }
        let listener = UnixListener::bind(&socket)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let session = session.to_owned();
        let windows = windows::WindowService::default();
        let window_queries = windows.clone();
        let worker = thread::Builder::new()
            .name("weld-control".into())
            .spawn(move || {
                let mut owner = Owner {
                    host: existing,
                    enabled: false,
                    pairing,
                    name: session,
                    native,
                    access: access.clone(),
                };
                if owner
                    .pairing
                    .as_ref()
                    .is_some_and(|setup| setup.directory.join("devices.json").is_file())
                {
                    // Persisted approval also consents to listening on later starts.
                    // This worker never blocks the compositor's event loop.
                    if let Err(error) = owner.host() {
                        eprintln!("could not restore Weld device service: {error:#}");
                    }
                }
                let owner = Arc::new(Mutex::new(owner));
                let mut connections: Vec<JoinHandle<()>> = Vec::new();
                for stream in listener.incoming() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else {
                        break;
                    };
                    let mut index = 0;
                    while index < connections.len() {
                        if connections[index].is_finished() {
                            let _ = connections.swap_remove(index).join();
                        } else {
                            index += 1;
                        }
                    }
                    if connections.len() >= 16 {
                        continue;
                    }
                    let owner = owner.clone();
                    let access = access.clone();
                    let windows = window_queries.clone();
                    let stop = stopped.clone();
                    match thread::Builder::new()
                        .name("weld-control-request".into())
                        .spawn(move || {
                            if let Err(error) = rpc::serve(
                                stream,
                                rpc::Service {
                                    owner,
                                    access,
                                    windows,
                                },
                                stop,
                            ) {
                                eprintln!("control connection failed: {error:#}");
                            }
                        }) {
                        Ok(connection) => connections.push(connection),
                        Err(error) => eprintln!("could not start control request: {error}"),
                    }
                }
                for connection in connections {
                    let _ = connection.join();
                }
                if let Ok(owner) = owner.lock()
                    && owner.enabled
                    && let Some(host) = &owner.host
                {
                    host.pairing().shutdown();
                }
            })?;
        Ok(Self {
            windows,
            socket,
            stop,
            worker: Some(worker),
            _lock: lock,
        })
    }
}

impl Drop for ControlService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.windows.close();
        let _ = UnixStream::connect(&self.socket);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

struct PairingSetup {
    directory: PathBuf,
    desktop: SourceSessions<IrohSourcePeer>,
}
pub(crate) struct Owner {
    access: AccessAuthority,
    native: NativeOperations,
    host: Option<IrohHost>,
    enabled: bool,
    pairing: Option<PairingSetup>,
    name: String,
}
impl Owner {
    fn host(&mut self) -> Result<&IrohHost> {
        let setup = self
            .pairing
            .as_ref()
            .context("device enrollment unavailable for this instance")?;
        if !self.enabled {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(
                setup
                    .directory
                    .parent()
                    .context("device directory parent absent")?,
            )?;
        }
        if self.host.is_none() {
            let identity = IrohDeviceIdentity::load_or_create(&setup.directory)?;
            self.host = Some(IrohHost::bind_with_identity(
                &SessionRuntime::start()?,
                IrohNetwork::N0,
                &identity,
            )?);
        }
        let host = self.host.as_ref().context("device endpoint unavailable")?;
        if !self.enabled {
            let identity = IrohDeviceIdentity::load_or_create(&setup.directory)?;
            ensure!(
                host.connection_profile()?.peer() == &identity.public_id(),
                "existing endpoint requires its matching device directory"
            );
            host.pairing().enable(&setup.directory)?;
            host.pairing().set_listener(setup.desktop.clone())?;
            self.enabled = true;
        }
        Ok(host)
    }
    fn request(&mut self, request: Request) -> Result<Response> {
        Ok(match request {
            Request::Access(request) => request.execute(&self.access)?,
            Request::Run(request) => Response::Launched((self.native.launch)(request)?),
            Request::PickClientToKill => {
                (self.native.pick_client_to_kill)()?;
                Response::Ok
            }
            Request::Drag(request) => {
                (self.native.drag)(request)?;
                Response::Ok
            }
            Request::DiagnosticSessions => Response::DiagnosticSessions(
                self.host
                    .as_ref()
                    .map(|host| {
                        host.diagnostics()
                            .list()
                            .into_iter()
                            .map(|bundle| {
                                (
                                    bundle.local.session,
                                    bundle.local.endpoint,
                                    bundle.local.ended,
                                    bundle.peer.is_some(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            Request::DiagnosticReport(id) => Response::DiagnosticReport(Box::new(
                self.host
                    .as_ref()
                    .and_then(|host| host.diagnostics().get(id))
                    .context("diagnostic session unavailable or evicted")?,
            )),
            Request::CollectDiagnostics(id) => Response::DiagnosticCollection(Box::new(
                self.host
                    .as_ref()
                    .context("no diagnostic sessions recorded yet")?
                    .collect_diagnostics(id)?,
            )),
            Request::DiagnosticsPermission { identity, enabled } => {
                self.host()?.pairing().set_diagnostics(&identity, enabled)?;
                Response::Ok
            }
            Request::Pair => {
                let name = self.name.clone();
                let host = self.host()?;
                Response::Invitation(
                    host.pairing()
                        .invite(&host.connection_profile()?, name)?
                        .link()?,
                )
            }
            Request::Pending => Response::Pending(self.host()?.pairing().pending()?),
            Request::Approve {
                identity,
                verification,
                permissions,
            } => {
                self.host()?
                    .pairing()
                    .approve(&identity, &verification, permissions)?;
                Response::Ok
            }
            Request::Cancel => {
                self.host()?.pairing().cancel()?;
                Response::Ok
            }
            Request::Devices => Response::Devices(self.host()?.pairing().devices()?),
            Request::Revoke(identity) => {
                self.host()?.pairing().revoke(&identity)?;
                Response::Ok
            }
        })
    }
}

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;
