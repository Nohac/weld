//! Keep the existing stream-affine scheduling and depth in the caller. Each
//! lazily created lane owns a child that submits and finishes hardware jobs.

use std::{
    os::fd::OwnedFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use weld_media::{
    EncodedAccessUnit, EncodedFrameKind, MediaFrameId, MediaStreamId, StreamGeneration, VideoCodec,
    WorkerSubmitError,
    decode::{DecodePool, DecodePoolLimits, DecodeProcessor},
};
use weld_media_shm::import_sealed_packet;
use weld_media_vaapi::{
    NativeProcessor, VaapiDecodeCompletion, VaapiDecodeRequest, VaapiDecodedFrame,
};

use crate::{
    buffer::{Layout, sealed},
    process::{ExitWatch, Worker},
    wire::{Operation, Reply},
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Decode {
    token: u64,
    frame: MediaFrameId,
    codec: VideoCodec,
    kind: EncodedFrameKind,
    timestamp_micros: u64,
    length: usize,
    width: u32,
    height: u32,
    modifiers: Vec<u64>,
}

#[derive(Default)]
pub(crate) struct Decoding(Option<NativeProcessor>);

impl Decoding {
    fn processor(&mut self) -> Result<&mut NativeProcessor> {
        self.0.as_mut().context("decoder is not open")
    }

    pub(crate) fn open(&mut self, node: PathBuf, depth: usize) -> Result<Reply> {
        ensure!(self.0.is_none(), "decoder already open");
        self.0 = Some(NativeProcessor::open(&node, depth)?);
        Ok(Reply::Ready)
    }

    pub(crate) fn submit(&mut self, request: Decode, descriptors: Vec<OwnedFd>) -> Result<Reply> {
        let [fd] = descriptors
            .try_into()
            .map_err(|_| anyhow::anyhow!("expected one compressed frame descriptor"))?;
        self.processor()?.submit(VaapiDecodeRequest {
            token: request.token,
            access_unit: EncodedAccessUnit {
                frame: request.frame,
                codec: request.codec,
                kind: request.kind,
                timestamp_micros: request.timestamp_micros,
                payload: import_sealed_packet(fd, request.length)?,
            },
            visible_width: request.width,
            visible_height: request.height,
            xrgb_modifiers: request.modifiers,
        });
        Ok(Reply::Ready)
    }

    pub(crate) fn finish(&mut self) -> Result<(Reply, Vec<OwnedFd>)> {
        let Poll::Ready(mut frames) = self.processor()?.poll()? else {
            bail!("native decoder did not complete its synchronous output");
        };
        ensure!(frames.len() == 1, "unexpected decoder output count");
        let frame = frames.pop().context("decoder returned no frame")?;
        let (layout, fds) = Layout::export(frame.dmabuf);
        Ok((Reply::Decoded(frame.frame, layout), fds))
    }

    pub(crate) fn retire(
        &mut self,
        stream: MediaStreamId,
        generation: StreamGeneration,
    ) -> Result<Reply> {
        self.processor()?.retire(stream, generation);
        Ok(Reply::Ready)
    }
}

struct Lane {
    worker: Worker,
    stop: Arc<AtomicBool>,
    failure: Option<String>,
}

impl Lane {
    fn open(node: PathBuf, depth: usize, stop: Arc<AtomicBool>) -> Result<Self> {
        let mut worker = Worker::spawn()?;
        let (reply, _) =
            worker.cancellable(Operation::OpenDecoder(node, depth), Vec::new(), &stop)?;
        ensure!(matches!(reply, Reply::Ready), "decoder startup failed");
        Ok(Self {
            worker,
            stop,
            failure: None,
        })
    }

    fn issue(&mut self, operation: Operation, descriptors: Vec<OwnedFd>) -> Result<()> {
        let (reply, _) = self
            .worker
            .cancellable(operation, descriptors, &self.stop)?;
        ensure!(
            matches!(reply, Reply::Ready),
            "unexpected decoder acknowledgement"
        );
        Ok(())
    }

    fn submit_frame(&mut self, request: VaapiDecodeRequest) -> Result<()> {
        let unit = request.access_unit;
        let input = sealed(&unit.payload)?;
        self.issue(
            Operation::Decode(Decode {
                token: request.token,
                frame: unit.frame,
                codec: unit.codec,
                kind: unit.kind,
                timestamp_micros: unit.timestamp_micros,
                length: unit.payload.len(),
                width: request.visible_width,
                height: request.visible_height,
                modifiers: request.xrgb_modifiers,
            }),
            vec![input],
        )
    }

    fn finish(&mut self) -> Result<Poll<Vec<VaapiDecodedFrame>>> {
        let (Reply::Decoded(frame, layout), fds) =
            self.worker
                .cancellable(Operation::Finish, vec![], &self.stop)?
        else {
            bail!("unexpected decoder response");
        };
        Ok(Poll::Ready(vec![VaapiDecodedFrame {
            frame,
            dmabuf: layout.import(fds)?,
        }]))
    }
}

impl DecodeProcessor for Lane {
    const DETACH_ON_DROP: bool = true;
    type Request = VaapiDecodeRequest;
    type Output = VaapiDecodedFrame;

    fn submit(&mut self, request: Self::Request) {
        if self.failure.is_none()
            && let Err(error) = self.submit_frame(request)
        {
            self.failure = Some(format!("{error:#}"));
        }
    }
    fn poll(&mut self) -> Result<Poll<Vec<Self::Output>>> {
        if let Some(message) = &self.failure {
            bail!("{message}");
        }
        let result = self.finish();
        if let Err(error) = &result {
            self.failure = Some(format!("{error:#}"));
        }
        result
    }
    fn retire(&mut self, stream: MediaStreamId, generation: StreamGeneration) {
        if self.failure.is_none()
            && let Err(error) = self.issue(Operation::Retire(stream, generation), vec![])
        {
            self.failure = Some(format!("{error:#}"));
        }
    }
}

/// Nonblocking destination adapter. Child teardown stays on the pool threads.
pub struct DecoderWorker {
    pool: DecodePool<Lane>,
    exit: ExitWatch,
    stop: Arc<AtomicBool>,
}

impl DecoderWorker {
    pub fn spawn(node: PathBuf, notify: impl Fn() + Send + Sync + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let limits = DecodePoolLimits::default();
        let exit = ExitWatch::default();
        let watch = exit.clone();
        let notify = Arc::new(notify);
        let wake = notify.clone();
        let pool = DecodePool::new(
            limits,
            move || {
                let lane = Lane::open(node.clone(), limits.depth(), cancelled.clone())?;
                watch.watch(&lane.worker, wake.clone())?;
                Ok(lane)
            },
            move || notify(),
        );
        Self { pool, stop, exit }
    }
    pub fn try_decode(
        &mut self,
        request: VaapiDecodeRequest,
    ) -> Result<(), WorkerSubmitError<VaapiDecodeRequest>> {
        self.pool.try_decode(request)
    }
    pub fn drain(&mut self) -> (Vec<VaapiDecodeCompletion>, Option<anyhow::Error>) {
        let (outputs, mut failure) = self.pool.drain();
        if self.exit.exited() && failure.is_none() {
            failure = Some(anyhow::anyhow!("decoder child exited"));
        }
        (outputs, failure)
    }
    pub fn retire(&mut self, stream: MediaStreamId, generation: StreamGeneration) -> Result<()> {
        self.pool.retire(stream, generation)
    }
}

impl Drop for DecoderWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
