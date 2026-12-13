//! Offscreen process-boundary validation with no display or network.
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fs::File,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};
use weld_media::{
    EncodedAccessUnit, EncodedFrameKind, MediaFrameId, MediaStreamId, StreamGeneration, VideoCodec,
};
use weld_media_process::{EncoderWorker, dispatch, probe};
use weld_media_vaapi::{VaapiDevice, VaapiEncodeInput, VaapiEncodeRequest, VaapiEncoderSettings};

fn submit(
    worker: &mut EncoderWorker,
    wake: &mpsc::Receiver<()>,
    settings: VaapiEncoderSettings,
    sequence: u64,
    input: VaapiEncodeInput,
) -> Result<EncodedAccessUnit> {
    let token = sequence + 1;
    let request = VaapiEncodeRequest {
        token,
        input,
        settings,
        timestamp_micros: sequence * 16_667,
        frame: MediaFrameId::new(MediaStreamId::new(1), StreamGeneration::new(1), sequence),
    };
    let read = worker.try_encode(request).expect("accepted");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        wake.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
        if let Some(completion) = worker.drain().next() {
            ensure!(completion.token == token);
            let packet = completion.result?;
            ensure!(read.ready() && !packet.payload.is_empty());
            ensure!(sequence != 0 || packet.kind == EncodedFrameKind::Keyframe);
            return Ok(packet);
        }
    }
}

fn run(node: &Path, codec: VideoCodec) -> Result<()> {
    let device = VaapiDevice::open(node)?;
    let vpp = device.vpp_converter()?;
    let (width, height) = (1280, 720);
    let pixels = [70, 110, 145, 255].repeat((width * height) as usize);
    let input = vpp.upload_bgra(width, height, &pixels)?;
    let settings = VaapiEncoderSettings::try_new(codec, 4_000_000, 60, 32)?;
    let (notify, wake) = mpsc::channel();
    let mut worker =
        EncoderWorker::spawn(node.to_owned(), None, settings.bitrate_bits(), move || {
            let _ = notify.send(());
        })?;
    let mut frames = Vec::new();
    let start = Instant::now();
    for sequence in 0..6 {
        let source = if sequence == 5 {
            VaapiEncodeInput::PackedBgra {
                width,
                height,
                pixels: pixels.clone(),
            }
        } else {
            VaapiEncodeInput::Dmabuf(input.try_clone()?)
        };
        frames.push(submit(&mut worker, &wake, settings, sequence, source)?);
    }
    let elapsed = start.elapsed();
    drop(worker);
    ensure!(frames[0].payload != frames[1].payload);
    eprintln!(
        "{codec:?}: {} frames in {elapsed:?} including process and device startup",
        frames.len()
    );
    Ok(())
}

fn main() -> Result<()> {
    if dispatch(|_: File, _| bail!("unexpected inspection"))? {
        return Ok(());
    }
    let Some(path) = env::var_os("WELD_TEST_RENDER_NODE") else {
        eprintln!("Set WELD_TEST_RENDER_NODE to run the isolated hardware tests");
        return Ok(());
    };
    let node = PathBuf::from(path);
    let capabilities = probe(&node).context("probe child")?;
    for codec in [VideoCodec::H264, VideoCodec::Av1] {
        ensure!(
            capabilities.encode.contains(&codec),
            "unsupported {codec:?} on {}",
            capabilities.vendor
        );
        run(&node, codec)?;
    }
    Ok(())
}
