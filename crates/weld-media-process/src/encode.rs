//! Each backend has one serial supervisor. It can block on the GPU worker,
//! output space and child reaping without ever holding a host-loop borrow.

use std::{
    fs::File,
    os::{fd::OwnedFd, unix::fs::FileExt},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use weld_media::{
    EncodedAccessUnit, MediaFrameId, MediaStreamId, StreamGeneration, VideoCodec, WorkerSubmitError,
};
use weld_media_shm::{OutputPool, Reservation};
use weld_media_vaapi::{
    EncodedPacket, Encoder, VaapiEncodeInput, VaapiEncodeRequest, VaapiEncoderSettings,
};

use crate::{
    buffer::{Imports, Input, Registry},
    process::{ExitWatch, Worker},
    wire::{Operation, Reply},
};

type Key = (MediaStreamId, StreamGeneration);
type Wake = Arc<dyn Fn() + Send + Sync>;

// Per worker, including older generations retained by transport readers.
const STORAGE_BUDGET: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Frame {
    token: u64,
    frame: MediaFrameId,
    timestamp_micros: u64,
    codec: VideoCodec,
    bitrate: u64,
    rate: u32,
    interval: u32,
    input: Input,
    retire: Vec<Key>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Grant {
    token: u64,
    generation: u64,
    offset: u64,
    length: usize,
}

/// Child-owned device, persistent contexts and one outstanding FFmpeg packet.
#[derive(Default)]
pub(crate) struct Encoding {
    packet: Option<(u64, EncodedPacket)>,
    encoder: Option<Encoder>,
    inputs: Imports,
    output: Option<(u64, File)>,
}

impl Encoding {
    pub(crate) fn open(&mut self, node: PathBuf, dump: Option<PathBuf>) -> Result<Reply> {
        ensure!(self.encoder.is_none(), "encoder already open");
        self.encoder = Some(Encoder::open(&node, dump)?);
        Ok(Reply::Ready)
    }

    pub(crate) fn encode(&mut self, frame: Frame, fds: Vec<OwnedFd>) -> Result<Reply> {
        ensure!(self.packet.is_none(), "previous packet pending");
        let encoder = self.encoder.as_mut().context("encoder not open")?;
        for (stream, generation) in frame.retire {
            encoder.retire(stream, generation);
        }
        let packet = encoder.encode(VaapiEncodeRequest {
            token: frame.token,
            frame: frame.frame,
            timestamp_micros: frame.timestamp_micros,
            settings: VaapiEncoderSettings::try_new_millihertz(
                frame.codec,
                frame.bitrate,
                frame.rate,
                frame.interval,
            )?,
            input: self.inputs.resolve(frame.input, fds)?,
        })?;
        let response = Reply::Encoded(frame.token, packet.bytes()?.len(), packet.kind);
        self.packet = Some((frame.token, packet));
        Ok(response)
    }

    pub(crate) fn publish(&mut self, grant: Grant, fds: Vec<OwnedFd>) -> Result<Reply> {
        let (token, packet) = self.packet.take().context("missing encoded packet")?;
        let bytes = packet.bytes()?;
        ensure!(
            token == grant.token && bytes.len() == grant.length,
            "mismatched output grant"
        );
        if !fds.is_empty() {
            let [fd] = fds
                .try_into()
                .map_err(|_| anyhow::anyhow!("expected one output descriptor"))?;
            ensure!(
                self.output
                    .as_ref()
                    .is_none_or(|(g, _)| *g < grant.generation),
                "stale output registration"
            );
            self.output = Some((grant.generation, File::from(fd)));
        }
        let (generation, output) = self.output.as_ref().context("output not registered")?;
        ensure!(*generation == grant.generation, "wrong output generation");
        // pwrite copies the live AVPacket directly into the shared memfd.
        // A short write or error prevents publication. The reply fences reuse.
        output.write_all_at(bytes, grant.offset)?;
        Ok(Reply::Published(token))
    }
}

struct Session {
    // Drop order is significant. After an interrupted publication, reap the
    // only possible writer before releasing the outstanding reservation.
    worker: Worker,
    writing: Option<Reservation>,
    registry: Registry,
    pool: OutputPool,
    registered: Option<u64>,
}

impl Session {
    fn new(node: PathBuf, dump: Option<PathBuf>, bitrate: u64) -> Result<Self> {
        let mut worker = Worker::spawn()?;
        ensure!(
            matches!(
                worker.call(Operation::OpenEncoder(node, dump), vec![])?.0,
                Reply::Ready
            ),
            "unexpected encoder startup response"
        );
        let supervisor = thread::current();
        let pool = OutputPool::new(bitrate, STORAGE_BUDGET, move || supervisor.unpark())?;
        Ok(Self {
            worker,
            writing: None,
            registry: Registry::default(),
            pool,
            registered: None,
        })
    }

    fn encode(
        &mut self,
        request: VaapiEncodeRequest,
        retire: Vec<Key>,
        stop: &AtomicBool,
    ) -> Result<EncodedAccessUnit> {
        let (input, fds) = self.registry.export(request.input)?;
        let token = request.token;
        let frame = Frame {
            token,
            frame: request.frame,
            timestamp_micros: request.timestamp_micros,
            codec: request.settings.codec(),
            bitrate: request.settings.bitrate_bits(),
            rate: request.settings.frame_rate_millihertz(),
            interval: request.settings.keyframe_interval(),
            input,
            retire,
        };
        let (Reply::Encoded(received, length, kind), _) =
            self.worker
                .cancellable(Operation::Encode(frame), fds, stop)?
        else {
            bail!("unexpected encoded response");
        };
        ensure!(received == token, "encoder returned wrong token");
        let deadline = Instant::now() + Duration::from_secs(10);
        let reservation = loop {
            ensure!(!stop.load(Ordering::Acquire), "encoder cancelled");
            if let Some(reservation) = self.pool.try_reserve(length)? {
                break reservation;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "encoded output remained backpressured"
            );
            thread::park_timeout(remaining);
        };
        let generation = reservation.generation();
        let mut descriptors = Vec::new();
        if self.registered != Some(generation) {
            // SAFETY: The private worker writes only the single RPC grant that
            // matches its pending packet. The supervisor serializes writes and
            // destroys the entire session on any failed or cancelled exchange.
            descriptors.push(unsafe { reservation.writer_descriptor()? });
        }
        let grant = Grant {
            token,
            generation,
            offset: reservation.range().start as u64,
            length,
        };
        self.writing = Some(reservation);
        let (reply, _) = self
            .worker
            .cancellable(Operation::Publish(grant), descriptors, stop)?;
        ensure!(
            matches!(reply, Reply::Published(id) if id == token),
            "unexpected publication response"
        );
        self.registered = Some(generation);
        Ok(EncodedAccessUnit {
            frame: request.frame,
            codec: request.settings.codec(),
            kind,
            timestamp_micros: request.timestamp_micros,
            payload: self
                .writing
                .take()
                .context("missing output grant")?
                .publish(),
        })
    }
}

/// Retains host-side GPU inputs independently of cancellation and RPC failure.
#[derive(Clone, Default)]
pub struct ReadComplete(Arc<AtomicBool>);

impl ReadComplete {
    pub fn ready(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn signal(&self) {
        self.0.store(true, Ordering::Release);
    }
}

fn input_idle(fd: &OwnedFd, deadline: Instant) -> Result<()> {
    let mut fds = [PollFd::new(fd, PollFlags::OUT)];
    loop {
        let timeout = Timespec::try_from(deadline.saturating_duration_since(Instant::now()))?;
        match poll(&mut fds, Some(&timeout)) {
            Err(Errno::INTR) if Instant::now() < deadline => continue,
            result => {
                ensure!(
                    result? > 0 && fds[0].revents().contains(PollFlags::OUT),
                    "DMA-BUF is still busy or invalid"
                );
                return Ok(());
            }
        }
    }
}

struct Job {
    request: VaapiEncodeRequest,
    read: ReadComplete,
}

pub struct EncodeCompletion {
    pub token: u64,
    pub result: Result<EncodedAccessUnit>,
}

pub struct EncoderWorker {
    commands: SyncSender<Job>,
    retirements: Arc<Mutex<Vec<Key>>>,
    completions: Receiver<EncodeCompletion>,
    stop: Arc<AtomicBool>,
    supervisor: thread::Thread,
    pending: Option<u64>,
    exit: ExitWatch,
}

impl EncoderWorker {
    pub fn spawn(
        node: PathBuf,
        dump: Option<PathBuf>,
        bitrate: u64,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let (commands, receiver) = mpsc::sync_channel::<Job>(1);
        let (sender, completions) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let retirements = Arc::new(Mutex::new(Vec::new()));
        let worker_retirements = retirements.clone();
        let cancelled = stop.clone();
        let wake: Wake = Arc::new(notify);
        let exit = ExitWatch::default();
        let watch = exit.clone();
        let supervisor = thread::Builder::new()
            .name("weld-encode-ipc".into())
            .spawn(move || {
                let mut session = None;
                let mut startup = Some((node, dump));
                while let Ok(Job { request, read }) = receiver.recv() {
                    let token = request.token;
                    let retired = std::mem::take(
                        &mut *worker_retirements
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                    let mut input = None;
                    let result = (|| {
                        if let Some((node, dump)) = startup.take() {
                            let started = Session::new(node, dump, bitrate)?;
                            watch.watch(&started.worker, wake.clone())?;
                            session = Some(started);
                        }
                        if let VaapiEncodeInput::Dmabuf(buffer) = &request.input {
                            input = Some(buffer.try_clone()?);
                        }
                        session
                            .as_mut()
                            .context("missing encoder")?
                            .encode(request, retired, &cancelled)
                    })().context("encoder worker failed");
                    if result.is_err() {
                        cancelled.store(true, Ordering::Release);
                        // A terminal result lets the relay reclaim immediately.
                        // The independent GPU lease waits for reaping and fences.
                        let _ = sender.send(EncodeCompletion { token, result });
                        wake();
                        drop(session.take());
                        if let Some(input) = input {
                            let deadline = Instant::now() + Duration::from_secs(5);
                            for object in input.objects {
                                if let Err(error) = input_idle(&object.file_descriptor, deadline) {
                                    tracing::error!(%error, token, "quarantining encoder input after unresolved DMA-BUF fence");
                                    return;
                                }
                            }
                        }
                        read.signal();
                        wake();
                        break;
                    }
                    read.signal();
                    let sent = sender.send(EncodeCompletion { token, result });
                    wake();
                    if sent.is_err() {
                        break;
                    }
                }
            })?
            .thread()
            .clone();
        Ok(Self {
            commands,
            retirements,
            completions,
            stop,
            supervisor,
            pending: None,
            exit,
        })
    }

    pub fn try_encode(
        &mut self,
        request: VaapiEncodeRequest,
    ) -> Result<ReadComplete, WorkerSubmitError<VaapiEncodeRequest>> {
        if self.stop.load(Ordering::Acquire) {
            return Err(WorkerSubmitError::Stopped(Box::new(request)));
        }
        if self.pending.is_some() {
            return Err(WorkerSubmitError::Busy(Box::new(request)));
        }
        let token = request.token;
        let read = ReadComplete::default();
        match self.commands.try_send(Job {
            request,
            read: read.clone(),
        }) {
            Ok(()) => {
                self.pending = Some(token);
                Ok(read)
            }
            Err(TrySendError::Full(job)) => Err(WorkerSubmitError::Busy(Box::new(job.request))),
            Err(TrySendError::Disconnected(job)) => {
                Err(WorkerSubmitError::Stopped(Box::new(job.request)))
            }
        }
    }

    /// An active request reports its own detailed RPC failure.
    pub fn check_health(&self) -> Result<()> {
        ensure!(
            self.pending.is_some() || !self.exit.exited(),
            "encoder child exited"
        );
        Ok(())
    }

    pub fn retire(&self, stream: MediaStreamId, generation: StreamGeneration) {
        self.retirements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((stream, generation));
    }

    pub fn drain(&mut self) -> impl Iterator<Item = EncodeCompletion> {
        let completion = match self.completions.try_recv() {
            Ok(completion) => {
                self.pending = None;
                Some(completion)
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending.take().map(|token| EncodeCompletion {
                    token,
                    result: Err(anyhow::anyhow!("encoder supervisor stopped")),
                })
            }
            Err(mpsc::TryRecvError::Empty) => None,
        };
        completion.into_iter()
    }
}

impl Drop for EncoderWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.supervisor.unpark();
    }
}
