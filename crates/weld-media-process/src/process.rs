use std::{
    cell::RefCell,
    env,
    fs::File,
    io,
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use rustix::{
    event::{PollFd, PollFlags, poll},
    io::Errno,
    net::sockopt::{socket_peercred, socket_type},
    net::{AddressFamily, SocketFlags, SocketType, socketpair},
    process::{Pid, PidfdFlags, Signal, getppid, pidfd_open, set_parent_process_death_signal},
};
use tarpc::{
    client, context,
    server::{BaseChannel, Channel},
};
use tokio::runtime::{Builder, Runtime};
use tokio_serde::formats::MessagePack;
use tokio_util::codec::LengthDelimitedCodec;
use tracing_subscriber::EnvFilter;
use weld_media::VideoCodec;
use weld_media_vaapi::probe_vaapi_device;
use weld_system::{DescriptorReservation, packet};

use crate::decode::Decoding;
use crate::encode::Encoding;
use crate::wire::{Capabilities, Media, MediaClient, Operation, Reply};

const WORKER_ARG: &str = "--internal-media-worker";
const RPC_LIMIT: usize = 256 * 1024;
const JOB_TIMEOUT: Duration = Duration::from_secs(10);
type Inspector = fn(File, File) -> Result<File>;

fn runtime() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

fn send(socket: &OwnedFd, serial: u64, descriptors: &[OwnedFd]) -> Result<()> {
    if !descriptors.is_empty() {
        let tag = serial.to_le_bytes();
        ensure!(
            packet::send(socket, &tag, descriptors)? == tag.len(),
            "short descriptor packet"
        );
    }
    Ok(())
}

fn receive(socket: &OwnedFd, serial: u64, count: usize) -> Result<Vec<OwnedFd>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut tag = [0; 8];
    let (size, descriptors) = packet::receive(socket, &mut tag)?;
    ensure!(
        size == tag.len() && u64::from_le_bytes(tag) == serial && descriptors.len() == count,
        "mismatched descriptor packet"
    );
    Ok(descriptors)
}

/// Called at executable entry. Returns true after serving a worker invocation.
pub fn dispatch(inspector: Inspector) -> Result<bool> {
    if env::args_os().nth(1).as_deref() != Some(WORKER_ARG.as_ref()) {
        return Ok(false);
    }
    ensure!(env::args_os().len() == 2, "unexpected worker arguments");
    set_parent_process_death_signal(Some(Signal::KILL))?;
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let socket = io::stdout().as_fd().try_clone_to_owned()?;
    let parent = getppid().context("media parent exited during startup")?;
    ensure!(
        socket_type(&stream)? == SocketType::STREAM
            && socket_type(&socket)? == SocketType::SEQPACKET
            && socket_peercred(&stream)?.pid == parent
            && socket_peercred(&socket)?.pid == parent,
        "expected private media channels from the parent"
    );
    // Stdout is the descriptor channel. Worker diagnostics belong on stderr.
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .try_init()
        .map_err(|error| anyhow::anyhow!("initializing media worker logging: {error}"))?;
    stream.set_nonblocking(true)?;
    let service = Server(Rc::new(RefCell::new(State {
        socket,
        inspector,
        encoder: Encoding::default(),
        decoder: Decoding::default(),
    })));
    runtime()?.block_on(async {
        let stream = tokio::net::UnixStream::from_std(stream)?;
        let framed = LengthDelimitedCodec::builder()
            .max_frame_length(RPC_LIMIT)
            .new_framed(stream);
        let transport = tarpc::serde_transport::new(framed, MessagePack::default());
        BaseChannel::with_defaults(transport)
            .execute(service.serve())
            .for_each(|request| request)
            .await;
        Ok::<_, anyhow::Error>(true)
    })
}

#[derive(Clone)]
struct Server(Rc<RefCell<State>>);

struct State {
    socket: OwnedFd,
    inspector: Inspector,
    encoder: Encoding,
    decoder: Decoding,
}

impl Media for Server {
    async fn execute(
        self,
        _: context::Context,
        serial: u64,
        descriptors: usize,
        operation: Operation,
    ) -> Result<(Reply, usize), String> {
        let mut state = self.0.borrow_mut();
        let result = (|| {
            let incoming = receive(&state.socket, serial, descriptors)?;
            let (reply, outgoing) = state.handle(operation, incoming)?;
            send(&state.socket, serial, &outgoing)?;
            Ok::<_, anyhow::Error>((reply, outgoing.len()))
        })();
        result.map_err(|error| format!("{error:#}"))
    }
}

impl State {
    fn handle(
        &mut self,
        operation: Operation,
        incoming: Vec<OwnedFd>,
    ) -> Result<(Reply, Vec<OwnedFd>)> {
        match operation {
            Operation::OpenEncoder(node, dump) => Ok((self.encoder.open(node, dump)?, vec![])),
            Operation::Encode(frame) => Ok((self.encoder.encode(frame, incoming)?, vec![])),
            Operation::Publish(grant) => Ok((self.encoder.publish(grant, incoming)?, vec![])),
            Operation::OpenDecoder(node, depth) => Ok((self.decoder.open(node, depth)?, vec![])),
            Operation::Decode(frame) => Ok((self.decoder.submit(frame, incoming)?, vec![])),
            Operation::Finish => self.decoder.finish(),
            Operation::Retire(stream, generation) => {
                Ok((self.decoder.retire(stream, generation)?, vec![]))
            }
            Operation::Probe(path) => {
                ensure!(incoming.is_empty(), "unexpected probe descriptors");
                let media = probe_vaapi_device(&path)?;
                let codecs = [VideoCodec::Av1, VideoCodec::H264];
                let encode = codecs
                    .into_iter()
                    .filter(|codec| media.supports_encode(*codec))
                    .collect();
                let decode = codecs
                    .into_iter()
                    .filter(|codec| media.supports_decode(*codec))
                    .collect();
                Ok((
                    Reply::Probed(Capabilities {
                        vendor: media.vendor,
                        encode,
                        decode,
                    }),
                    vec![],
                ))
            }
            Operation::Inspect => {
                let [manifest, spool] = incoming
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("missing inspection files"))?;
                let result = (self.inspector)(File::from(manifest), File::from(spool))?;
                Ok((Reply::Inspected, vec![result.into()]))
            }
        }
    }
}

/// Codec threads sleep waiting for input when idle. Watch the kernel process
/// handle independently so a dead child wakes the adapter even for a static
/// window. Reaping remains exclusively with the supervisor that owns Worker.
#[derive(Clone, Default)]
pub(crate) struct ExitWatch(Arc<AtomicBool>);

impl ExitWatch {
    pub(crate) fn watch(&self, worker: &Worker, notify: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        let pidfd = pidfd_open(Pid::from_child(&worker.child), PidfdFlags::empty())?;
        let exited = self.0.clone();
        thread::Builder::new()
            .name("weld-media-exit".into())
            .spawn(move || {
                let mut fds = [PollFd::new(&pidfd, PollFlags::IN)];
                while let Err(Errno::INTR) = poll(&mut fds, None) {}
                exited.store(true, Ordering::Release);
                notify();
            })?;
        Ok(())
    }

    pub(crate) fn exited(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Serialized RPC and FD exchange. A failed exchange always retires the process,
/// so cancellation can never leave an orphan descriptor for a later request.
pub(crate) struct Worker {
    child: Child,
    stream: UnixStream,
    socket: OwnedFd,
    runtime: Runtime,
    client: MediaClient,
    serial: u64,
}

impl Worker {
    pub(crate) fn spawn() -> Result<Self> {
        let _budget = DescriptorReservation::new("launch media worker", 16)?;
        let runtime = runtime()?;
        let (stream, child_stream) = UnixStream::pair()?;
        stream.set_nonblocking(true)?;
        let (socket, child_socket) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        let client = runtime.block_on(async {
            let stream = tokio::net::UnixStream::from_std(stream.try_clone()?)?;
            let framed = LengthDelimitedCodec::builder()
                .max_frame_length(RPC_LIMIT)
                .new_framed(stream);
            let transport = tarpc::serde_transport::new(framed, MessagePack::default());
            Ok::<_, io::Error>(MediaClient::new(client::Config::default(), transport).spawn())
        })?;
        let mut command = Command::new("/proc/self/exe");
        command
            .arg(WORKER_ARG)
            .stdin(Stdio::from(OwnedFd::from(child_stream)))
            .stdout(Stdio::from(child_socket))
            .stderr(Stdio::inherit());
        // SAFETY: after fork only issue a Linux syscall and capture errno.
        // CLOEXEC keeps Rust's exec-error pipe usable until exec succeeds.
        unsafe {
            command.pre_exec(|| {
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().context("launching private media process")?;
        Ok(Self {
            child,
            stream,
            socket,
            runtime,
            client,
            serial: 0,
        })
    }

    pub(crate) fn call(
        &mut self,
        operation: Operation,
        descriptors: Vec<OwnedFd>,
    ) -> Result<(Reply, Vec<OwnedFd>)> {
        self.exchange(operation, descriptors, JOB_TIMEOUT, &|| Ok(()))
    }

    pub(crate) fn cancellable(
        &mut self,
        operation: Operation,
        descriptors: Vec<OwnedFd>,
        stop: &AtomicBool,
    ) -> Result<(Reply, Vec<OwnedFd>)> {
        self.exchange(operation, descriptors, JOB_TIMEOUT, &|| {
            ensure!(!stop.load(Ordering::Acquire), "media session cancelled");
            Ok(())
        })
    }

    fn exchange(
        &mut self,
        operation: Operation,
        descriptors: Vec<OwnedFd>,
        timeout: Duration,
        validate: &dyn Fn() -> Result<()>,
    ) -> Result<(Reply, Vec<OwnedFd>)> {
        validate()?;
        self.serial = self
            .serial
            .checked_add(1)
            .context("worker serial exhausted")?;
        send(&self.socket, self.serial, &descriptors)
            .with_context(|| format!("sending descriptors to media worker {}", self.child.id()))?;
        let mut ctx = context::current();
        ctx.deadline = Instant::now() + timeout;
        let response = self.runtime.block_on(async {
            let call = self
                .client
                .execute(ctx, self.serial, descriptors.len(), operation);
            tokio::pin!(call);
            loop {
                tokio::select! {
                    response = &mut call => return Ok::<_,anyhow::Error>(response?),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => validate()?,
                }
            }
        });
        let (reply, count) = response
            .with_context(|| format!("media worker {} stopped or timed out", self.child.id()))?
            .map_err(anyhow::Error::msg)?;
        Ok((reply, receive(&self.socket, self.serial, count)?))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        tracing::warn!(%status, pid = self.child.id(), "media worker exited abnormally");
                    }
                    return;
                }
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Query driver capabilities during startup in a short-lived child.
pub fn probe(render_node: &Path) -> Result<Capabilities> {
    match Worker::spawn()?
        .call(Operation::Probe(render_node.to_owned()), vec![])?
        .0
    {
        Reply::Probed(caps) => Ok(caps),
        _ => bail!("unexpected probe response"),
    }
}

/// Run on the control service's blocking executor. Keep authorization live
/// during long exports, and close the child on revocation.
pub fn inspect(manifest: File, spool: File, validate: &dyn Fn() -> Result<()>) -> Result<File> {
    let (reply, files) = Worker::spawn()?.exchange(
        Operation::Inspect,
        vec![manifest.into(), spool.into()],
        Duration::from_secs(120),
        validate,
    )?;
    ensure!(
        matches!(reply, Reply::Inspected),
        "unexpected inspection response"
    );
    let [file] = files
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid inspection response"))?;
    Ok(File::from(file))
}
