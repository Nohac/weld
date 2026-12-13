use std::time::Duration;

use bevy::{
    prelude::{
        BackgroundColor, BorderColor, BorderRadius, ChildOf, Color, PositionType, UiRect, px,
    },
    text::TextFont,
    time::TimeUpdateStrategy,
    ui::{Node, UiTargetCamera, widget::Text},
};
use weld_client::{
    ClientCommitRevision, ClientSurfaceCommit, ClientSurfaceEvent, ClientSurfaceEventKind,
};
use weld_core::{
    CompositionDemand, OutputConfiguration, OutputId, OutputScale,
    host::{CompositionDestination, CompositionOutputRequest},
    surface::{
        Extent, LogicalPoint, SurfaceContentView, SurfaceId, SurfaceLayerId, SurfaceLayerPlacement,
        SurfaceWindowGeometry, WindowDecoration,
    },
};

use super::{AppShell, PRIMARY_OUTPUT_ID};
use crate::surface::{RoundedSurfaceClip, SurfaceNode, SurfaceView};

#[test]
fn border_recolor_prepares_once_and_replays_matching_pixels() {
    let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
        vec![diagnostic_output(
            PRIMARY_OUTPUT_ID,
            LogicalPoint::ZERO,
            true,
            0.0,
        )],
        |_| {},
    )
    .expect("diagnostic GPU shell");
    let border = shell
        .app
        .world_mut()
        .spawn((
            Node {
                width: px(32),
                height: px(32),
                border: UiRect::all(px(4)),
                ..Default::default()
            },
            BorderColor::all(Color::srgb(1., 0., 0.)),
        ))
        .id();
    for tick in 0..8 {
        shell.advance_main(tick);
        render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }
    let before = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    shell
        .app
        .world_mut()
        .get_mut::<BorderColor>(border)
        .expect("border")
        .set_all(Color::srgb(0., 1., 0.));
    shell.advance_main(10);
    let changed = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    assert_ne!(
        before, changed,
        "focus color reaches the first changed frame"
    );
    assert!(
        shell
            .app
            .world()
            .resource::<crate::retained_ui::RetainedUiStats>()
            .last_prepared
    );
    let replay = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    let stats = *shell
        .app
        .world()
        .resource::<crate::retained_ui::RetainedUiStats>();
    assert!(
        !stats.last_prepared,
        "a border recolor has no render assets to settle on another frame"
    );
    assert!(
        stats.native_replayed_frames > 0,
        "unchanged replay should bypass Bevy RenderApp via the native fast path"
    );
    assert_eq!(changed, replay);
    shell
        .app
        .world_mut()
        .resource_mut::<crate::retained_ui::RetainedUiSettings>()
        .enabled = false;
    let reference = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    assert_eq!(replay, reference, "replay matches full preparation");
}

#[test]
fn native_replay_updates_client_surface_pixels_and_reports_sampled_commits() {
    let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
        vec![diagnostic_output(
            PRIMARY_OUTPUT_ID,
            LogicalPoint::ZERO,
            true,
            0.0,
        )],
        |_| {},
    )
    .expect("diagnostic GPU shell");
    let surface = SurfaceId::for_test(42);
    install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
    shell.app.world_mut().spawn((
        SurfaceNode {
            surface,
            view: SurfaceView::FullSurface,
        },
        Node::default(),
    ));
    for tick in 0..8 {
        shell.advance_main(tick);
        render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }
    let before_stats = *shell
        .app
        .world()
        .resource::<crate::retained_ui::RetainedUiStats>();
    assert!(
        before_stats.native_replayed_frames > 0,
        "settled scene should already be using native direct replay"
    );

    // Update client content without calling advance_main (pure content-only frame).
    update_diagnostic_surface(&mut shell, surface, [255, 0, 0, 255]);
    let mut frames = Vec::new();
    assert!(
        !shell.prepare_presentation(),
        "same-size content update should not require main policy update"
    );
    shell
        .render_outputs(
            &[CompositionOutputRequest {
                output: PRIMARY_OUTPUT_ID,
                destination: CompositionDestination::Owned,
            }],
            &mut frames,
        )
        .expect("native replay render");
    let after_stats = *shell
        .app
        .world()
        .resource::<crate::retained_ui::RetainedUiStats>();
    assert_eq!(
        after_stats.prepared_frames, before_stats.prepared_frames,
        "content-only update must not trigger full UI preparation"
    );
    assert_eq!(
        after_stats.native_replayed_frames,
        before_stats.native_replayed_frames + 1,
        "content-only update must take the native RenderApp-bypass fast path"
    );
    assert_eq!(frames.len(), 1);
    assert!(
        frames[0]
            .surfaces
            .iter()
            .any(|sampled| sampled.surface == surface),
        "native replay must still report sampled client commits for presentation feedback"
    );
    let replayed = weld_core::renderer::read_owned_frame_rgba(&device, &queue, &frames[0].frame)
        .expect("read native replayed pixels");
    assert!(
        replayed
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[2] > 200 && pixel[1] == 0),
        "native replay must display the updated client buffer pixels"
    );

    shell
        .app
        .world_mut()
        .resource_mut::<crate::retained_ui::RetainedUiSettings>()
        .enabled = false;
    let reference = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    assert_eq!(
        replayed, reference,
        "native replay pixels must match full Bevy RenderApp output bit-for-bit"
    );
}

#[test]
fn retained_ui_replays_clipping_transparency_and_rebuilds_after_resize() {
    let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
        vec![diagnostic_output(
            PRIMARY_OUTPUT_ID,
            LogicalPoint::ZERO,
            true,
            0.0,
        )],
        |_| {},
    )
    .expect("diagnostic GPU shell");
    let surface = SurfaceId::for_test(1);
    install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
    let parent = shell
        .app
        .world_mut()
        .spawn((
            RoundedSurfaceClip,
            Node {
                width: px(32),
                height: px(32),
                overflow: bevy::ui::Overflow::clip(),
                border_radius: BorderRadius::all(px(8)),
                ..Default::default()
            },
            BackgroundColor(Color::srgb(0., 0., 1.)),
        ))
        .id();
    shell.app.world_mut().spawn((
        SurfaceNode {
            surface,
            view: SurfaceView::FullSurface,
        },
        Node {
            flex_shrink: 0.,
            ..Default::default()
        },
        ChildOf(parent),
    ));
    let overlay = shell
        .app
        .world_mut()
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                left: px(10),
                top: px(10),
                width: px(20),
                height: px(20),
                ..Default::default()
            },
            BackgroundColor(Color::srgba(1., 0., 0., 0.5)),
            bevy::ui::GlobalZIndex(10),
        ))
        .id();
    // Settle initial uploads and pipelines before comparing retained and full renders.
    for tick in 0..8 {
        shell.advance_main(tick);
        render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }
    assert!(
        shell
            .app
            .world()
            .resource::<crate::retained_ui::RetainedUiStats>()
            .reused_frames
            > 0,
        "main-world updates must preserve unchanged prepared UI"
    );
    crate::benchmark::retained::install(&mut shell.app, &device, &queue).expect("install probe");
    let mut images = Vec::new();
    for size in [32, 48] {
        {
            let mut node = shell
                .app
                .world_mut()
                .get_mut::<Node>(parent)
                .expect("frame");
            node.width = px(size);
            node.height = px(size);
        }
        update_diagnostic_surface_extent(&mut shell, surface, 64, |_, _| [0, 255, 0, 255]);
        shell.advance_main(10);
        crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
        for _ in 0..4 {
            // The probe compares replay with full preparation and a rotated output target.
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        images.push(render_owned_output(
            &mut shell,
            &device,
            &queue,
            PRIMARY_OUTPUT_ID,
        ));
    }
    assert_ne!(images[0], images[1], "rebuild applies the resized clip");
    assert!(
        images[1]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[1] > 200 && pixel[0] == 0),
        "surface is drawn"
    );
    assert!(
        images[1]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0] > 100 && pixel[1] > 100),
        "overlay blends with surface"
    );
    update_diagnostic_surface_extent(&mut shell, surface, 64, |_, _| [255, 0, 0, 255]);
    for tick in 0..6 {
        shell.advance_main(tick);
        render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }
    crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
    for _ in 0..4 {
        render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }
    let changed = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    assert_ne!(
        changed, images[1],
        "new surface pixels reach retained batches"
    );
    assert!(
        changed
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[2] > 200 && pixel[1] == 0),
        "new blue content is visible"
    );
    let label = shell
        .app
        .world_mut()
        .spawn((
            Text::new("ABC"),
            TextFont::from_font_size(12.).with_family("monospace"),
            Node {
                position_type: PositionType::Absolute,
                top: px(48),
                ..Default::default()
            },
        ))
        .id();
    let mut labels = Vec::new();
    for text in ["ABC", "XYZ"] {
        shell
            .app
            .world_mut()
            .get_mut::<Text>(label)
            .expect("label")
            .0 = text.into();
        for tick in 0..6 {
            shell.advance_main(tick);
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
        for _ in 0..4 {
            render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        }
        labels.push(render_owned_output(
            &mut shell,
            &device,
            &queue,
            PRIMARY_OUTPUT_ID,
        ));
    }
    assert_ne!(
        labels[0], labels[1],
        "text changes update cached glyph batches"
    );
    shell.app.world_mut().entity_mut(label).despawn();
    shell.app.world_mut().entity_mut(overlay).despawn();
    shell.app.world_mut().entity_mut(parent).despawn();
    shell.advance_main(11);
    crate::benchmark::retained::tests::refresh_and_validate(&mut shell.app);
    for _ in 0..4 {
        render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }
    assert!(
        shell
            .app
            .world()
            .resource::<crate::retained_ui::RetainedUiStats>()
            .reused_frames
            > 0,
        "stable fixture must exercise reuse"
    );
}

fn diagnostic_output(
    id: OutputId,
    position: LogicalPoint,
    primary: bool,
    physical_x: f64,
) -> OutputConfiguration {
    OutputConfiguration::new(
        id,
        Extent::new(64, 64),
        OutputScale::default(),
        position,
        primary,
        None,
    )
    .and_then(|output| output.with_footprint_position(physical_x, 0.0))
    .expect("diagnostic output should be valid")
}

fn install_diagnostic_surface(shell: &mut AppShell, surface: SurfaceId, bgra: [u8; 4]) {
    shell.enqueue_client_event(ClientSurfaceEvent {
        surface,
        kind: ClientSurfaceEventKind::Role(weld_client::ClientSurfaceRole::Toplevel(
            weld_client::ToplevelState {
                parent: None,
                decoration: WindowDecoration::ClientSide,
                hints: Default::default(),
            },
        )),
    });
    update_diagnostic_surface(shell, surface, bgra);
}

fn update_diagnostic_surface(
    shell: &mut AppShell,
    surface: SurfaceId,
    bgra: [u8; 4],
) -> CompositionDemand {
    update_diagnostic_surface_extent(shell, surface, 32, |_, _| bgra)
}

fn update_diagnostic_surface_extent(
    shell: &mut AppShell,
    surface: SurfaceId,
    size: u32,
    pixel: impl Fn(u32, u32) -> [u8; 4],
) -> CompositionDemand {
    update_diagnostic_surface_scaled(shell, surface, size, size as f32, pixel)
}

fn update_diagnostic_surface_scaled(
    shell: &mut AppShell,
    surface: SurfaceId,
    size: u32,
    logical_size: f32,
    pixel: impl Fn(u32, u32) -> [u8; 4],
) -> CompositionDemand {
    let view = SurfaceContentView {
        source_x: 0.0,
        source_y: 0.0,
        source_width: size as f32,
        source_height: size as f32,
        logical_width: logical_size,
        logical_height: logical_size,
    };
    let layer = SurfaceLayerId::new(1);
    let pixels = (0..size * size)
        .flat_map(|index| pixel(index % size, index / size))
        .collect();
    let metadata = weld_client::ClientBufferMetadata::new(Extent::new(size, size), true);
    let lease = weld_client::ClientBufferLease::new(
        weld_client::ClientBufferId::new(weld_core::WAYLAND_CLIENT_SOURCE, 1),
        weld_client::ClientBufferUseId::new(weld_core::WAYLAND_CLIENT_SOURCE, 1),
        metadata,
        std::rc::Rc::new(weld_core::dmabuf::DirectClientBufferAccess::Shm(
            weld_core::dmabuf::WaylandShmBuffer {
                bgra_pixels: pixels,
                damage: None,
            },
        )),
        |_| {},
    )
    .expect("matching diagnostic buffer source");
    shell.enqueue_client_event(ClientSurfaceEvent {
        surface,
        kind: ClientSurfaceEventKind::Commit(ClientSurfaceCommit::from(
            weld_client::ClientSurfaceState {
                revision: ClientCommitRevision::new(1),
                alpha_mode: Default::default(),
                mapped: true,
                root: Some(SurfaceLayerPlacement {
                    layer,
                    position: LogicalPoint::ZERO,
                    view,
                }),
                window_geometry: Some(SurfaceWindowGeometry {
                    origin: LogicalPoint::ZERO,
                    view,
                }),
                overlays: Vec::new(),
                inputs: Vec::new(),
                buffers: vec![weld_client::SurfaceBufferUpdate {
                    layer,
                    change: weld_client::SurfaceBufferChange::Replaced {
                        metadata,
                        buffer: lease,
                    },
                }],
            },
        )),
    })
}

fn owned_request(output: OutputId) -> CompositionOutputRequest {
    CompositionOutputRequest {
        output,
        destination: CompositionDestination::Owned,
    }
}

fn render_owned_output(
    shell: &mut AppShell,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    output: OutputId,
) -> Vec<u8> {
    let mut frames = Vec::new();
    shell
        .render_outputs(&[owned_request(output)], &mut frames)
        .expect("diagnostic output should render");
    let frame = frames
        .first()
        .expect("diagnostic render should return one frame");
    weld_core::renderer::read_owned_frame_rgba(device, queue, &frame.frame)
        .expect("diagnostic output should be readable")
}

#[test]
fn retained_ui_restores_image_and_text_after_display_none_toggle_with_settlement() {
    let (mut shell, _, device, queue) = crate::benchmark::rendering_shell_with_outputs(
        vec![diagnostic_output(
            PRIMARY_OUTPUT_ID,
            LogicalPoint::ZERO,
            true,
            0.0,
        )],
        |_| {},
    )
    .expect("diagnostic GPU shell");
    let camera = shell.outputs[&PRIMARY_OUTPUT_ID].camera;
    let icon = shell
        .app
        .world_mut()
        .resource_mut::<bevy::asset::Assets<bevy::image::Image>>()
        .add(bevy::image::Image::new_fill(
            wgpu::Extent3d {
                width: 8,
                height: 8,
                depth_or_array_layers: 1,
            },
            wgpu::TextureDimension::D2,
            &[255, 0, 0, 255],
            wgpu::TextureFormat::Rgba8UnormSrgb,
            bevy::asset::RenderAssetUsages::RENDER_WORLD,
        ));
    let root = shell
        .app
        .world_mut()
        .spawn((
            Node {
                display: bevy::ui::Display::Flex,
                width: px(64),
                height: px(64),
                ..Default::default()
            },
            BackgroundColor(Color::srgb(0.0, 0.0, 0.0)),
            UiTargetCamera(camera),
        ))
        .id();
    shell.app.world_mut().spawn((
        bevy::ui::widget::ImageNode::new(icon),
        Node {
            width: px(24),
            height: px(24),
            ..Default::default()
        },
        ChildOf(root),
    ));
    shell.app.world_mut().spawn((
        bevy::ui::widget::Text::new("Title"),
        TextFont::from_font_size(14.0),
        bevy::text::TextColor(Color::WHITE),
        ChildOf(root),
    ));
    for tick in 0..6 {
        shell.advance_main(tick);
        let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }
    let baseline = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    assert!(
        baseline.chunks_exact(4).any(|px| px[0] > 200 && px[1] < 20),
        "baseline frame should draw the red icon"
    );

    // Hide the root (workspace switch away) and settle.
    shell
        .app
        .world_mut()
        .get_mut::<Node>(root)
        .expect("root")
        .display = bevy::ui::Display::None;
    shell.advance_main(6);
    let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    while shell.take_render_settlement() {
        let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    }

    // Show the root again (workspace switch back) and advance only what
    // redraw / render-settlement wakes request.
    shell
        .app
        .world_mut()
        .get_mut::<Node>(root)
        .expect("root")
        .display = bevy::ui::Display::Flex;
    let mut tick = 7;
    loop {
        let redraw = shell.advance_main(tick);
        tick += 1;
        let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        if !redraw {
            break;
        }
        assert!(tick < 20, "redraw loop did not settle");
    }
    let mut settlement_steps = 0;
    while shell.take_render_settlement() {
        let _ = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
        settlement_steps += 1;
        assert!(settlement_steps < 10, "render settlement did not converge");
    }
    let restored = render_owned_output(&mut shell, &device, &queue, PRIMARY_OUTPUT_ID);
    assert_eq!(
        restored, baseline,
        "restored workspace frame must match baseline icon and text pixels"
    );
}

#[test]
fn shell_sync_state_tracks_presentation_checks_wakes_and_settlement() {
    use super::{
        AssetWakeState, MainUiCheck, SettlementStatus, ShellSyncEvent, ShellSyncState,
        SurfaceIngressChange,
    };

    let mut sync = ShellSyncState::initial();
    assert!(!sync.presentation_prepared());
    assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);
    assert_eq!(sync.take_main_ui_check(), MainUiCheck::Skip);

    sync.apply(ShellSyncEvent::PresentationPrepared(
        SurfaceIngressChange::Unchanged,
    ));
    assert!(sync.presentation_prepared());
    assert_eq!(sync.take_main_ui_check(), MainUiCheck::Skip);

    sync.apply(ShellSyncEvent::PresentationPrepared(
        SurfaceIngressChange::Changed,
    ));
    assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);

    sync.apply(ShellSyncEvent::SurfaceBindingsChanged);
    assert_eq!(sync.take_asset_wake(), AssetWakeState::Pending);
    assert_eq!(sync.take_asset_wake(), AssetWakeState::Idle);
    assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);

    sync.apply(ShellSyncEvent::AssetsPending);
    sync.apply(ShellSyncEvent::AdvanceMainStarted);
    assert!(!sync.presentation_prepared());
    assert_eq!(sync.take_asset_wake(), AssetWakeState::Idle);
    assert_eq!(sync.take_main_ui_check(), MainUiCheck::Run);

    sync.apply(ShellSyncEvent::RenderCompleted(
        SettlementStatus::NeedsFollowUp,
    ));
    assert!(sync.take_settlement().needs_follow_up());
    assert!(!sync.take_settlement().needs_follow_up());
}

#[test]
fn startup_shader_events_survive_policy_updates_between_physical_frames() {
    let extent = Extent::new(160, 100);
    let output = OutputConfiguration::new(
        PRIMARY_OUTPUT_ID,
        extent,
        OutputScale::new(1.25).expect("valid scale"),
        LogicalPoint::ZERO,
        true,
        None,
    )
    .expect("valid output");
    let (mut shell, _, device, queue) =
        crate::benchmark::rendering_shell_with_outputs(vec![output], |_| {}).expect("GPU shell");
    let targets = [0, 1, 2].map(|_| {
        super::OwnedCompositionTarget::new(&device, extent, wgpu::TextureFormat::Bgra8UnormSrgb)
    });
    shell
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            20,
        )));
    let mut frames = Vec::new();
    let surface = SurfaceId::for_test(42);
    for tick in 0..9 {
        if tick == 1 {
            // Render startup requests embedded shaders. Advance the fixed clock
            // beyond Bevy's normal message lifetime before the next extraction,
            // as when the first modeset delays the page flip.
            for delayed in 1..=5 {
                shell.advance_main(delayed * 20);
            }
            install_diagnostic_surface(&mut shell, surface, [0, 255, 0, 255]);
            shell.app.world_mut().spawn((
                SurfaceNode {
                    surface,
                    view: SurfaceView::FullSurface,
                },
                Node::default(),
            ));
        }
        let target = &targets[tick as usize % targets.len()];
        shell.advance_main(if tick == 0 { 0 } else { (tick + 5) * 20 });
        shell
            .render_outputs(
                &[CompositionOutputRequest {
                    output: PRIMARY_OUTPUT_ID,
                    destination: CompositionDestination::External(target.target.clone()),
                }],
                &mut frames,
            )
            .expect("external composition");
        let settling = shell.take_render_settlement();
        if tick >= 6 {
            let pixels =
                weld_core::renderer::read_owned_frame_rgba(&device, &queue, &target.frame())
                    .expect("read external image");
            assert_eq!(&pixels[..4], &[0, 255, 0, 255], "frame {tick}");
            assert!(
                frames[0]
                    .surfaces
                    .iter()
                    .any(|sample| sample.surface == surface)
            );
            assert!(!settling, "startup pipelines should be ready");
        }
    }
}
