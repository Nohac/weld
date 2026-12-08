use super::*;
use bevy::color::Color;

#[derive(Component)]
struct Style(u8);

#[test]
fn border_recolor_preserves_asset_and_structure_settlement() {
    let mut app = App::new();
    app.init_resource::<SceneDiff>()
        .init_resource::<Messages<AssetEvent<Image>>>()
        .add_systems(CheckUiChanges, (detect_components, detect_assets::<Image>));
    let entity = app
        .world_mut()
        .spawn((Node::default(), BorderColor::default()))
        .id();
    assert!(check(&mut app));
    app.world_mut()
        .get_mut::<BorderColor>(entity)
        .expect("border")
        .set_all(Color::srgb(1., 0., 0.));
    app.world_mut().run_schedule(CheckUiChanges);
    let diff = std::mem::take(&mut *app.world_mut().resource_mut::<SceneDiff>());
    assert_eq!(diff, SceneDiff::SinglePassRebuild);

    app.world_mut()
        .get_mut::<BorderColor>(entity)
        .expect("border")
        .set_all(Color::srgb(0., 1., 0.));
    app.world_mut()
        .resource_mut::<Messages<AssetEvent<Image>>>()
        .write(AssetEvent::Modified {
            id: Default::default(),
        });
    app.world_mut().run_schedule(CheckUiChanges);
    let diff = std::mem::take(&mut *app.world_mut().resource_mut::<SceneDiff>());
    assert_eq!(diff, SceneDiff::StructuralRebuild);

    app.world_mut().entity_mut(entity).remove::<BorderColor>();
    app.world_mut().run_schedule(CheckUiChanges);
    let diff = *app.world().resource::<SceneDiff>();
    assert_eq!(diff, SceneDiff::StructuralRebuild);
}

#[test]
fn expired_asset_events_still_invalidate_the_cached_scene() {
    let mut app = App::new();
    app.init_resource::<SceneDiff>()
        .init_resource::<Messages<AssetEvent<Image>>>()
        .add_systems(CheckUiChanges, detect_assets::<Image>);
    assert!(!check(&mut app));
    {
        let mut messages = app
            .world_mut()
            .resource_mut::<Messages<AssetEvent<Image>>>();
        messages.write(AssetEvent::Modified {
            id: Default::default(),
        });
        for _ in 0..5 {
            messages.update();
        }
    }
    assert!(check(&mut app));
    assert!(!check(&mut app));
}

fn check(app: &mut App) -> bool {
    app.world_mut().run_schedule(CheckUiChanges);
    let diff = std::mem::take(&mut *app.world_mut().resource_mut::<SceneDiff>());
    app.world_mut().clear_trackers();
    diff.is_dirty()
}

#[test]
fn detects_style_and_removals_across_multiple_main_updates() {
    let mut app = App::new();
    app.init_resource::<SceneDiff>()
        .add_systems(CheckUiChanges, detect_components);
    let entity = app.world_mut().spawn((Node::default(), Style(0))).id();
    assert!(check(&mut app));
    assert!(!check(&mut app));
    app.world_mut().get_mut::<Style>(entity).expect("style").0 = 1;
    assert!(check(&mut app));
    assert!(!check(&mut app));
    app.world_mut().entity_mut(entity).remove::<Style>();
    for _ in 0..5 {
        app.world_mut().clear_trackers();
    }
    assert!(check(&mut app));
    assert!(!check(&mut app));
    app.world_mut().entity_mut(entity).despawn();
    app.world_mut().spawn(Node::default());
    assert!(
        check(&mut app),
        "replacement is detected even when entity counts match"
    );
    assert!(!check(&mut app));
}

#[test]
fn retired_batches_leave_persistent_entities_alive() {
    let mut world = World::new();
    let transient = world.spawn(TemporaryRenderEntity::default()).id();
    let persistent = world
        .spawn(UiBatch {
            range: 0..6,
            image: Default::default(),
        })
        .id();
    let mut schedule = Schedule::default();
    schedule.add_systems(retain_entities);
    schedule.run(&mut world);
    assert!(world.get::<TemporaryRenderEntity>(transient).is_none());
    assert!(world.get::<RetainedRenderEntity>(transient).is_some());
    retire_entities(&mut world);
    assert!(world.get_entity(transient).is_err());
    assert!(world.get_entity(persistent).is_ok());
    assert!(
        world.get::<UiBatch>(persistent).is_none(),
        "rebuilds must strip stale UiBatch from persistent ExtractedUiNodes entities"
    );
}

#[test]
fn detects_pending_text_layout_retries() {
    let mut world = World::new();
    assert!(!has_pending_text_layout(&mut world));
    // Newly spawned ComputedTextBlock defaults to needs_rerender = true.
    world.spawn(ComputedTextBlock::default());
    assert!(has_pending_text_layout(&mut world));
    world.clear_trackers();
    assert!(
        !has_pending_text_layout(&mut world),
        "unchanged failed text must not spin forever"
    );
}

#[test]
fn hover_picking_interaction_does_not_invalidate_retained_ui() {
    let mut app = App::new();
    app.init_resource::<SceneDiff>()
        .add_systems(CheckUiChanges, detect_components);
    let entity = app
        .world_mut()
        .spawn((Node::default(), PickingInteraction::None))
        .id();
    assert!(check(&mut app));
    assert!(!check(&mut app));
    *app.world_mut()
        .get_mut::<PickingInteraction>(entity)
        .expect("picking interaction") = PickingInteraction::Hovered;
    assert!(
        !check(&mut app),
        "hover transitions alone must not invalidate retained UI"
    );
    *app.world_mut()
        .get_mut::<PickingInteraction>(entity)
        .expect("picking interaction") = PickingInteraction::Pressed;
    assert!(
        !check(&mut app),
        "press transitions alone must not invalidate retained UI"
    );
}

#[test]
fn ignored_external_image_assets_do_not_invalidate_retained_ui() {
    use bevy::asset::{AssetApp, AssetPlugin, Assets, RenderAssetUsages};

    let mut app = App::new();
    app.add_plugins((bevy::app::TaskPoolPlugin::default(), AssetPlugin::default()))
        .init_asset::<Image>()
        .init_resource::<SceneDiff>()
        .init_resource::<IgnoredImageAssets>()
        .add_systems(CheckUiChanges, detect_image_assets);

    let placeholder = Image::new_uninit(
        wgpu::Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        wgpu::TextureDimension::D2,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::MAIN_WORLD,
    );
    let handle = app
        .world_mut()
        .resource_mut::<Assets<Image>>()
        .add(placeholder);
    ignore_external_image_asset(app.world_mut(), handle.id());

    app.update();
    assert!(
        !check(&mut app),
        "ignored DMA-BUF placeholder creation must not invalidate retained UI"
    );

    let id = handle.id();
    app.world_mut().resource_mut::<Assets<Image>>().remove(id);
    drop(handle);
    app.update();
    assert!(
        !check(&mut app),
        "ignored DMA-BUF placeholder removal must not invalidate retained UI"
    );
    app.update();
    assert!(
        !check(&mut app),
        "subsequent asset tracking after placeholder drop must stay clean"
    );

    let _ui_icon = app
        .world_mut()
        .resource_mut::<Assets<Image>>()
        .add(Image::default());
    app.update();
    assert!(
        check(&mut app),
        "ordinary UI image asset additions must still invalidate retained UI"
    );
}

#[test]
fn cached_continuous_render_reader_tracks_dynamic_entities() {
    let mut world = World::new();
    world.init_resource::<RetainedUiSettings>();
    let mut readers = RetainedUiReaders::new(&mut world);
    assert!(!readers.requires_main_update(&mut world));

    let entity = world.spawn(ContinuousUiPreparation).id();
    assert!(readers.requires_main_update(&mut world));

    world.despawn(entity);
    assert!(!readers.requires_main_update(&mut world));
}

#[test]
fn prepared_ui_state_machine_settles_reuses_and_tracks_external_images() {
    let tick_a = Tick::new(1);
    let tick_b = Tick::new(2);
    let obs_a = RenderDependencyObservation {
        images_tick: Some(tick_a),
        pipelines: PipelineReadiness::Ready,
    };
    let obs_b = RenderDependencyObservation {
        images_tick: Some(tick_b),
        pipelines: PipelineReadiness::Ready,
    };
    let obs_waiting = RenderDependencyObservation {
        images_tick: Some(tick_b),
        pipelines: PipelineReadiness::Waiting,
    };

    let mut prepared = PreparedUi::initial();
    assert!(prepared.clears_batches());

    // Pass 1: enabling retained mode triggers two-pass settling and retains batches.
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
        FrameExecution::Rebuild
    );
    assert!(prepared.retains_preparation());
    assert!(!prepared.clears_batches());
    assert_eq!(
        prepared.readiness().settlement_status(obs_a),
        SettlementStatus::NeedsFollowUp
    );

    // Pass 2: finishes settling and becomes ready for reuse.
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
        FrameExecution::Rebuild
    );
    assert_eq!(
        prepared.readiness().settlement_status(obs_a),
        SettlementStatus::Settled
    );

    // Pass 3: unchanged scene reuses prepared batches.
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
        FrameExecution::Reuse
    );
    assert!(!prepared.needs_preparation());
    assert!(!prepared.retains_preparation());

    // Border recolor rebuilds once without re-entering settling.
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::SinglePassRebuild, obs_a),
        FrameExecution::Rebuild
    );
    assert_eq!(
        prepared.readiness().settlement_status(obs_a),
        SettlementStatus::Settled
    );
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_a),
        FrameExecution::Reuse
    );

    // External DMA-BUF rotation syncs images_tick without invalidating readiness.
    prepared.sync_external_images(Some(tick_a), Some(tick_b));
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_b),
        FrameExecution::Reuse
    );

    // Waiting pipelines force settling again.
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Enabled, SceneDiff::Unchanged, obs_waiting),
        FrameExecution::Rebuild
    );
    assert_eq!(
        prepared.readiness().settlement_status(obs_b),
        SettlementStatus::NeedsFollowUp
    );

    // Disabling retained mode bypasses retention and restores batch cleanup.
    assert_eq!(
        prepared.prepare_frame(RetainedUiMode::Disabled, SceneDiff::Unchanged, obs_b),
        FrameExecution::Rebuild
    );
    assert!(prepared.clears_batches());
    assert!(!prepared.retains_preparation());
}
