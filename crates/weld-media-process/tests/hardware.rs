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
use weld_media_process::{DecoderWorker, EncoderWorker, dispatch, probe};
use weld_media_vaapi::{
    FfmpegDecoder, FfmpegVaapiDevice, VaapiDecodeRequest, VaapiDevice, VaapiEncodeInput,
    VaapiEncodeRequest, VaapiEncoderSettings,
};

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
    let (notify, wake) = mpsc::channel();
    let mut decoder = DecoderWorker::spawn(node.to_owned(), move || {
        let _ = notify.send(());
    });
    let mut images = Vec::new();
    for chunk in frames.chunks(2) {
        for packet in chunk {
            decoder
                .try_decode(VaapiDecodeRequest {
                    token: packet.frame.sequence + 1,
                    access_unit: packet.clone(),
                    visible_width: width,
                    visible_height: height,
                    xrgb_modifiers: vec![0],
                })
                .expect("admit");
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let target = images.len() + chunk.len();
        while images.len() < target {
            wake.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            let (completed, failure) = decoder.drain();
            if let Some(error) = failure {
                return Err(error);
            }
            for completion in completed {
                let mut output = completion.result?;
                let frame = output.pop().context("no decoded image")?;
                ensure!(frame.frame == frames[images.len()].frame);
                images.push(frame.dmabuf);
            }
        }
    }
    let snapshot = vpp.read_bgra(&images[0], width, height)?;
    eprintln!(
        "pre-exit BGRA {:?}, source {:?}",
        &snapshot[..4],
        &pixels[..4]
    );
    decoder.retire(MediaStreamId::new(1), StreamGeneration::new(1))?;
    drop(decoder);
    // The last sender belongs to the supervisor until it has reaped its child.
    while wake.recv_timeout(Duration::from_secs(5)) != Err(mpsc::RecvTimeoutError::Disconnected) {
        ensure!(
            start.elapsed() < Duration::from_secs(20),
            "decoder did not exit"
        );
    }
    let reference_device = FfmpegVaapiDevice::open(node)?;
    let mut reference = FfmpegDecoder::new(codec, &reference_device, 2)?;
    for (index, (image, packet)) in images.iter().zip(&frames).enumerate() {
        let output = vpp.read_bgra(image, width, height)?;
        if index == 0 {
            ensure!(
                snapshot == output,
                "decoded image changed after decoder exit"
            );
        }
        let decoded = reference
            .submit(&packet.payload, packet.timestamp_micros)?
            .finish(width, height, &[0], &vpp)?;
        let expected = vpp.read_bgra(&decoded.dmabuf, width, height)?;
        ensure!(
            output == expected,
            "worker output differs from direct decoding on frame {index}"
        );
        ensure!(output.iter().any(|byte| *byte != 0), "empty decoded output");
    }
    eprintln!(
        "{codec:?}: {} decoded DMA-BUFs readable after worker exit",
        images.len()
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
