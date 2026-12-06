use std::{
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use weld_app::{benchmark, input::GlobalShortcutPlugin};
use weld_client::{
    ClientBufferId, ClientBufferLease, ClientBufferMetadata, ClientBufferUseId,
    ClientCommitRevision, ClientSurfaceCommit, ClientSurfaceEvent, ClientSurfaceEventKind,
    ClientSurfaceRole, SurfaceBufferChange, SurfaceBufferUpdate, ToplevelState,
};
use weld_core::{
    OutputId,
    host::{CompositionDestination, CompositionOutputRequest, HostPolicy},
    input::{ButtonState, InputPosition, LinuxButtonCode, RawSeatEvent, RawSeatEventKind},
    surface::{
        LogicalPoint, LogicalSize, SurfaceContentView, SurfaceId, SurfaceInputPlacement,
        SurfaceInputRect, SurfaceLayerId, SurfaceLayerPlacement, SurfaceWindowGeometry,
        WindowDecoration,
    },
};
use weld_float::FloatPlugin;
use weld_ssd::SsdPlugin;
use weld_window::WindowPlugin;
use weld_window_ui::WindowUiPlugin;

const OUTPUT: OutputId = OutputId::new(1);
const CLIENT_SURFACE: SurfaceId = SurfaceId::for_test(1);
const CLIENT_LAYER: SurfaceLayerId = SurfaceLayerId::new(1);
const CLIENT_WIDTH: u32 = 900;
const CLIENT_HEIGHT: u32 = 600;
const BENCHMARK_BUTTON: LinuxButtonCode = LinuxButtonCode(0x117);

#[derive(Clone, Copy)]
enum InputWorkload {
    None,
    MotionBurst,
    Interleaved,
}

impl InputWorkload {
    const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::MotionBurst => "motion-burst",
            Self::Interleaved => "interleaved",
        }
    }

    fn events(self) -> Vec<RawSeatEvent> {
        match self {
            Self::None => Vec::new(),
            Self::MotionBurst => pointer_events(16),
            Self::Interleaved => interleaved_pointer_events(8),
        }
    }
}

fn main() -> Result<()> {
    if std::env::var_os("WELD_RENDER_BENCH_SHM_UPDATES").is_some() {
        return run_shm_updates();
    }
    if std::env::var_os("WELD_RENDER_BENCH_CACHE_AGING").is_some() {
        return run_cache_aging();
    }
    let frames = environment_usize("WELD_RENDER_BENCH_FRAMES", 600);
    let warmup_frames = environment_usize("WELD_RENDER_BENCH_WARMUP", 30);
    for (mapped_client, retained_client_commit, input) in [
        (false, false, InputWorkload::None),
        (false, false, InputWorkload::MotionBurst),
        (true, false, InputWorkload::None),
        (true, false, InputWorkload::MotionBurst),
        (true, false, InputWorkload::Interleaved),
        (true, true, InputWorkload::None),
        (true, true, InputWorkload::MotionBurst),
    ] {
        run_case(
            frames,
            warmup_frames,
            mapped_client,
            retained_client_commit,
            input,
        )?;
    }
    Ok(())
}

/// Exercise real SHM ingress and the production policy-admission decision. A
/// second owner models the host retaining its latest snapshot while we present.
fn run_shm_updates() -> Result<()> {
    let (mut shell, adapter) = benchmark::rendering_shell(configure_shell)?;
    map_synthetic_client(&mut shell);
    let requests = output_request();
    let mut compositions = Vec::new();
    for tick in 0..30 {
        shell.advance_main(tick);
        shell.render_outputs(&requests, &mut compositions)?;
    }
    shell.wait_for_gpu_for_benchmark()?;
    let _ = HostPolicy::take_policy_wake(&mut shell);
    let clock = std::process::Command::new("getconf")
        .arg("CLK_TCK")
        .output()?;
    ensure!(clock.status.success(), "getconf CLK_TCK failed");
    let ticks_per_second = std::str::from_utf8(&clock.stdout)?.trim().parse::<f64>()?;
    ensure!(ticks_per_second > 0., "invalid CPU clock frequency");
    let frames = environment_usize("WELD_RENDER_BENCH_FRAMES", 600);
    let cpu_before = cpu_ticks()?;
    let started = Instant::now();
    let mut main_updates = 0;
    for frame in 0..frames {
        let snapshot = surface_snapshot_with_size(
            SyntheticContent::Pixels(vec![
                frame.to_le_bytes()[0];
                (CLIENT_WIDTH * CLIENT_HEIGHT * 4) as usize
            ]),
            CLIENT_WIDTH,
            CLIENT_HEIGHT,
        );
        shell.enqueue_client_event(snapshot.clone());
        let policy =
            HostPolicy::prepare_presentation(&mut shell) | HostPolicy::take_policy_wake(&mut shell);
        if policy {
            shell.advance_main(frame as u32);
            main_updates += 1;
        }
        shell.render_outputs(&requests, &mut compositions)?;
        shell.wait_for_gpu_for_benchmark()?;
        drop(snapshot);
    }
    let elapsed = started.elapsed();
    let cpu_seconds = (cpu_ticks()? - cpu_before) as f64 / ticks_per_second;
    println!(
        "SHM_UPDATES adapter={:?} frames={frames} main_updates={main_updates} cpu_us_per_frame={:.3} wall_us_per_frame={:.3}",
        adapter.name,
        cpu_seconds * 1e6 / frames as f64,
        micros_per_frame(elapsed, frames)
    );
    Ok(())
}

/// Separate historical SHM updates from the cost of drawing unchanged content.
/// Small images keep the unfixed cache-growth control bounded in memory.
fn run_cache_aging() -> Result<()> {
    let (mut shell, adapter) = benchmark::rendering_shell(configure_shell)?;
    map_synthetic_client_with_size(&mut shell, 64, 64);
    let requests = output_request();
    let mut compositions = Vec::new();
    for tick in 0..10 {
        shell.advance_main(tick);
        shell.render_outputs(&requests, &mut compositions)?;
    }
    let ticks_per_second = std::process::Command::new("getconf")
        .arg("CLK_TCK")
        .output()?;
    ensure!(ticks_per_second.status.success(), "getconf CLK_TCK failed");
    let ticks_per_second = std::str::from_utf8(&ticks_per_second.stdout)?
        .trim()
        .parse::<f64>()?;
    ensure!(ticks_per_second > 0.0, "invalid CPU clock frequency");
    let frames = environment_usize("WELD_RENDER_BENCH_FRAMES", 1000);
    let mut previous = 0;
    for updates in [0_u32, 256, 1024, 4096] {
        for generation in previous..updates {
            shell.enqueue_client_event(surface_snapshot_with_size(
                SyntheticContent::Pixels(vec![generation.to_le_bytes()[0]; 64 * 64 * 4]),
                64,
                64,
            ));
            shell.advance_main(generation);
            shell.render_outputs(&requests, &mut compositions)?;
            shell.wait_for_gpu_for_benchmark()?;
        }
        previous = updates;
        for _ in 0..5 {
            shell.render_outputs(&requests, &mut compositions)?;
        }
        shell.wait_for_gpu_for_benchmark()?;
        let cpu_before = cpu_ticks()?;
        let started = Instant::now();
        for _ in 0..frames {
            shell.render_outputs(&requests, &mut compositions)?;
            shell.wait_for_gpu_for_benchmark()?;
        }
        let elapsed = started.elapsed();
        let cpu_seconds = (cpu_ticks()? - cpu_before) as f64 / ticks_per_second;
        println!(
            "CACHE_AGING adapter={:?} shm_updates={updates} unchanged_frames={frames} cpu_us_per_frame={:.3} wall_us_per_frame={:.3}",
            adapter.name,
            cpu_seconds * 1e6 / frames as f64,
            micros_per_frame(elapsed, frames),
        );
    }
    Ok(())
}

fn cpu_ticks() -> Result<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat")?;
    let (_, fields) = stat
        .rsplit_once(')')
        .context("invalid process CPU counters")?;
    let mut fields = fields.split_whitespace();
    let user = fields
        .nth(11)
        .context("missing user CPU counter")?
        .parse::<u64>()?;
    let system = fields
        .next()
        .context("missing system CPU counter")?
        .parse::<u64>()?;
    Ok(user + system)
}

fn run_case(
    frames: usize,
    warmup_frames: usize,
    mapped_client: bool,
    retained_client_commit: bool,
    input: InputWorkload,
) -> Result<()> {
    let (mut shell, adapter) = benchmark::rendering_shell(configure_shell)?;
    if mapped_client {
        map_synthetic_client(&mut shell);
    }
    let events = input.events();
    let requests = output_request();
    let mut compositions = Vec::with_capacity(requests.len());
    for frame in 0..warmup_frames {
        enqueue_events(&mut shell, &events);
        if retained_client_commit {
            enqueue_retained_commit(&mut shell);
        }
        shell.advance_main(frame as u32);
        shell.render_outputs(&requests, &mut compositions)?;
        compositions.clear();
    }
    shell.wait_for_gpu_for_benchmark()?;

    let mut ingress = Duration::ZERO;
    let mut surface_commit = Duration::ZERO;
    let mut main = Duration::ZERO;
    let mut render_submit = Duration::ZERO;
    let mut gpu_completion = Duration::ZERO;
    for frame in 0..frames {
        ingress += elapsed(|| enqueue_events(&mut shell, &events));
        if retained_client_commit {
            surface_commit += elapsed(|| enqueue_retained_commit(&mut shell));
        }
        main += elapsed(|| {
            shell.advance_main(frame as u32);
        });
        render_submit += elapsed_result(|| {
            shell.render_outputs(&requests, &mut compositions)?;
            compositions.clear();
            Ok(())
        })?;
        gpu_completion += elapsed_result(|| shell.wait_for_gpu_for_benchmark())?;
    }

    println!(
        "adapter={:?} backend={:?} device={:?} mapped-client={} retained-client-commit={} input={} events/frame={} frames={} input-ingress={:.3} surface-ingress={:.3} main={:.3} render-submit={:.3} gpu-wait={:.3} total={:.3} us/frame",
        adapter.name,
        adapter.backend,
        adapter.device_type,
        mapped_client,
        retained_client_commit,
        input.label(),
        events.len(),
        frames,
        micros_per_frame(ingress, frames),
        micros_per_frame(surface_commit, frames),
        micros_per_frame(main, frames),
        micros_per_frame(render_submit, frames),
        micros_per_frame(gpu_completion, frames),
        micros_per_frame(
            ingress + surface_commit + main + render_submit + gpu_completion,
            frames,
        ),
    );
    Ok(())
}

fn configure_shell(app: &mut bevy::app::App) {
    app.add_plugins((
        WindowPlugin,
        WindowUiPlugin,
        SsdPlugin,
        FloatPlugin,
        GlobalShortcutPlugin,
    ));
}

fn map_synthetic_client(shell: &mut benchmark::AppShell) {
    map_synthetic_client_with_size(shell, CLIENT_WIDTH, CLIENT_HEIGHT);
}

fn map_synthetic_client_with_size(shell: &mut benchmark::AppShell, width: u32, height: u32) {
    std::hint::black_box(shell.enqueue_client_event(ClientSurfaceEvent {
        surface: CLIENT_SURFACE,
        kind: ClientSurfaceEventKind::Role(ClientSurfaceRole::Toplevel(ToplevelState {
            parent: None,
            decoration: WindowDecoration::ServerSide,
            hints: Default::default(),
        })),
    }));
    std::hint::black_box(shell.enqueue_client_event(surface_snapshot_with_size(
        SyntheticContent::Pixels(vec![0; width as usize * height as usize * 4]),
        width,
        height,
    )));
}

fn enqueue_retained_commit(shell: &mut benchmark::AppShell) {
    std::hint::black_box(shell.enqueue_client_event(surface_snapshot(SyntheticContent::Retained)));
}

enum SyntheticContent {
    Retained,
    Pixels(Vec<u8>),
}

fn surface_snapshot(content: SyntheticContent) -> ClientSurfaceEvent {
    surface_snapshot_with_size(content, CLIENT_WIDTH, CLIENT_HEIGHT)
}

fn surface_snapshot_with_size(
    content: SyntheticContent,
    width: u32,
    height: u32,
) -> ClientSurfaceEvent {
    let view = SurfaceContentView {
        source_x: 0.0,
        source_y: 0.0,
        source_width: width as f32,
        source_height: height as f32,
        logical_width: width as f32,
        logical_height: height as f32,
    };
    let metadata = ClientBufferMetadata::new(weld_client::Extent::new(width, height), true);
    let change = match content {
        SyntheticContent::Retained => SurfaceBufferChange::Retained { metadata },
        SyntheticContent::Pixels(bgra_pixels) => SurfaceBufferChange::Replaced {
            metadata,
            buffer: ClientBufferLease::new(
                ClientBufferId::new(weld_core::WAYLAND_CLIENT_SOURCE, 1),
                ClientBufferUseId::new(weld_core::WAYLAND_CLIENT_SOURCE, 1),
                metadata,
                Rc::new(weld_core::dmabuf::DirectClientBufferAccess::Shm(
                    weld_core::dmabuf::WaylandShmBuffer {
                        bgra_pixels,
                        damage: None,
                    },
                )),
                |_| {},
            )
            .expect("matching benchmark buffer source"),
        },
    };
    ClientSurfaceEvent {
        surface: CLIENT_SURFACE,
        kind: ClientSurfaceEventKind::Commit(ClientSurfaceCommit::from(
            weld_client::ClientSurfaceState {
                revision: ClientCommitRevision::new(1),
                alpha_mode: Default::default(),
                mapped: true,
                root: Some(SurfaceLayerPlacement {
                    layer: CLIENT_LAYER,
                    position: LogicalPoint::ZERO,
                    view,
                }),
                window_geometry: Some(SurfaceWindowGeometry {
                    origin: LogicalPoint::ZERO,
                    view,
                }),
                overlays: Vec::new(),
                inputs: vec![SurfaceInputPlacement {
                    layer: CLIENT_LAYER,
                    position: LogicalPoint::ZERO,
                    regions: vec![SurfaceInputRect {
                        position: LogicalPoint::ZERO,
                        size: LogicalSize::new(CLIENT_WIDTH as f32, CLIENT_HEIGHT as f32),
                    }],
                }],
                buffers: vec![SurfaceBufferUpdate {
                    layer: CLIENT_LAYER,
                    change,
                }],
            },
        )),
    }
}

fn pointer_events(count: usize) -> Vec<RawSeatEvent> {
    (0..count)
        .map(|index| {
            RawSeatEvent::new(
                RawSeatEventKind::PointerMotion {
                    position: InputPosition::new(
                        400.0 + index as f64 * 0.25,
                        300.0 + index as f64 * 0.125,
                    ),
                    relative: None,
                },
                u32::try_from(index).unwrap_or(u32::MAX),
            )
        })
        .collect()
}

fn interleaved_pointer_events(motions: usize) -> Vec<RawSeatEvent> {
    let mut events = Vec::with_capacity(motions.saturating_mul(2));
    for index in 0..motions {
        events.push(RawSeatEvent::new(
            RawSeatEventKind::PointerMotion {
                position: InputPosition::new(
                    400.0 + index as f64 * 0.25,
                    300.0 + index as f64 * 0.125,
                ),
                relative: None,
            },
            u32::try_from(index.saturating_mul(2)).unwrap_or(u32::MAX),
        ));
        events.push(RawSeatEvent::new(
            RawSeatEventKind::PointerButton {
                position: None,
                button: BENCHMARK_BUTTON,
                state: if index % 2 == 0 {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
            },
            u32::try_from(index.saturating_mul(2).saturating_add(1)).unwrap_or(u32::MAX),
        ));
    }
    events
}

fn enqueue_events(shell: &mut benchmark::AppShell, events: &[RawSeatEvent]) {
    for event in events {
        std::hint::black_box(shell.enqueue_input_event(event.clone()));
    }
}

fn output_request() -> [CompositionOutputRequest; 1] {
    [CompositionOutputRequest {
        output: OUTPUT,
        destination: CompositionDestination::Owned,
    }]
}

fn elapsed(run: impl FnOnce()) -> Duration {
    let start = Instant::now();
    run();
    start.elapsed()
}

fn elapsed_result(run: impl FnOnce() -> Result<()>) -> Result<Duration> {
    let start = Instant::now();
    run()?;
    Ok(start.elapsed())
}

fn environment_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn micros_per_frame(duration: Duration, frames: usize) -> f64 {
    duration.as_secs_f64() * 1_000_000.0 / frames as f64
}
