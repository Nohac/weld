use std::time::{Duration, Instant};
use weld_ssd_config::BorderStyle;
use weld_window_config::{FullscreenAction, FullscreenMode};

use bevy::{
    app::App,
    asset::{AssetApp, AssetPlugin, Assets},
    image::Image,
    math::{UVec2, Vec2},
    prelude::{BorderColor, Color, Node, Text, UiRect, Val},
    scene::ScenePlugin,
    ui::UiScale,
    window::RequestRedraw,
};
use weld_app::{
    client::ClientAdapterCommandQueue,
    output::{OutputGeometry, OutputId, OutputPosition, PrimaryOutput, WeldOutput},
    surface::{
        ClientProvenance, ClientSource, ClientToplevel, ClientWindowMetadata, HostSurfaceEvent,
        HostSurfaceEventKind, SurfaceBufferContent, SurfaceBufferUpdate, SurfaceContentView,
        SurfaceId, SurfaceLayerId, SurfaceLayerPlacement, SurfacePlugin, SurfaceTreeSnapshot,
        SurfaceWindowGeometry, WindowDecoration, enqueue_surface_event, register_client_source,
    },
};
use weld_client::{
    ClientId, ClientSourceDescriptor, ClientSourceId, ClientSurfaceMetadata, ClientSurfaceRole,
    ToplevelState,
};
use weld_float::FloatPlugin;
use weld_ssd::{SsdPlugin, SsdSettings, WindowShellContent};
use weld_window::fullscreen::{FullscreenPlugin, FullscreenRequest};
use weld_window::{
    OccupiesWindow, PrimaryWindowPresentation, WindowAdmissionHold, WindowCommand,
    WindowCommandKind, WindowGeometry, WindowOccupant, WindowPlugin,
};
use weld_window_ui::WindowUiPlugin;

use crate::{
    HoistEndpointRegistry, HoistPlaceholder, HoistPlugin, HoistSession, HoistWindow, ReclaimHoist,
    SessionState, loopback_registration,
};

const LOCAL_SOURCE: ClientSourceId = ClientSourceId::new(0);
const LOOPBACK_SOURCE: ClientSourceId = ClientSourceId::new(1);

#[test]
fn hoisted_content_keeps_shared_focus_style_fullscreen_and_peer_identity() {
    let (mut app, endpoint) = test_app();
    app.add_plugins(FullscreenPlugin);
    let local = surface(LOCAL_SOURCE, 77);
    let client = map_surface(&mut app, local, None, WindowDecoration::ServerSide);
    app.world_mut()
        .entity_mut(client)
        .insert(ClientWindowMetadata(
            ClientSurfaceMetadata::new("org.test.Editor".into(), "Edited document".into())
                .expect("metadata"),
        ));
    let window = window_for_client(&mut app, client);
    let (_, receiver) = begin_hoist(
        &mut app,
        endpoint,
        window,
        local,
        WindowDecoration::ServerSide,
    );
    app.update();
    let placeholder = app
        .world()
        .get::<HoistPlaceholder>(window)
        .expect("placeholder");
    assert_eq!(placeholder.application, "Edited document");
    assert_eq!(placeholder.destination, "Local preview");
    assert!(app.world().get::<WindowShellContent>(window).is_some());
    assert!(
        app.world_mut()
            .query::<&Text>()
            .iter(app.world())
            .any(|text| text
                .0
                .contains("Edited document\n\nHoisted to\nLocal preview"))
    );

    let focused = Color::srgb(0.1, 0.7, 0.3);
    let unfocused = Color::srgb(0.3, 0.2, 0.5);
    {
        let mut settings = app.world_mut().resource_mut::<SsdSettings>();
        settings.floating = BorderStyle::Pixel(4);
        settings.focused.child_border = focused;
        settings.unfocused.child_border = unfocused;
        settings.corner_radius = 15;
    }
    for (target, expected) in [(window, focused), (receiver, unfocused)] {
        app.world_mut().trigger(WindowCommand {
            window: target,
            kind: WindowCommandKind::Focus,
        });
        app.update();
        let root = app
            .world()
            .get::<PrimaryWindowPresentation>(window)
            .expect("shared frame")
            .entity();
        assert_eq!(
            *app.world().get::<BorderColor>(root).expect("border"),
            BorderColor::all(expected)
        );
        assert_eq!(
            app.world().get::<Node>(root).expect("node").border,
            UiRect::all(Val::Px(4.0))
        );
    }
    app.world_mut().trigger(FullscreenRequest {
        window: Some(window),
        action: FullscreenAction::Enable(FullscreenMode::Normal),
    });
    app.update();
    app.update();
    let root = app
        .world()
        .get::<PrimaryWindowPresentation>(window)
        .expect("fullscreen frame")
        .entity();
    assert_eq!(
        app.world().get::<Node>(root).expect("node").border,
        UiRect::all(Val::Px(0.0))
    );
    assert_eq!(
        app.world()
            .get::<WindowGeometry>(window)
            .expect("geometry")
            .size,
        Vec2::new(1_000.0, 800.0)
    );
}

fn test_app() -> (App, weld_hoist_core::LoopbackEndpoint) {
    let (_, endpoint) = loopback_registration(LOCAL_SOURCE, LOOPBACK_SOURCE);
    let mut app = App::new();
    app.add_plugins((
        bevy::app::TaskPoolPlugin::default(),
        AssetPlugin::default(),
        ScenePlugin,
    ));
    app.init_asset::<bevy::shader::Shader>()
        .insert_resource(Assets::<Image>::default())
        .insert_resource(UiScale(1.0))
        .insert_resource(ClientAdapterCommandQueue::default())
        .insert_resource(HoistEndpointRegistry::with_default(endpoint))
        .add_message::<RequestRedraw>()
        .add_plugins((
            SurfacePlugin,
            WindowPlugin,
            WindowUiPlugin,
            SsdPlugin,
            FloatPlugin,
            HoistPlugin,
        ));
    assert!(register_client_source(
        app.world_mut(),
        ClientSourceDescriptor::new(LOOPBACK_SOURCE, ClientProvenance::Relocated),
    ));
    app.world_mut().spawn((
        WeldOutput {
            id: OutputId::new(1),
        },
        OutputGeometry::from_physical(UVec2::new(1_000, 800), 1.0),
        OutputPosition::default(),
        PrimaryOutput,
    ));
    (app, endpoint)
}

fn surface(source: ClientSourceId, local: u64) -> SurfaceId {
    surface_for_client(source, 1, local)
}

fn surface_for_client(source: ClientSourceId, client_local: u64, local: u64) -> SurfaceId {
    SurfaceId::new(ClientId::new(source, client_local), local)
}

fn map_surface(
    app: &mut App,
    surface: SurfaceId,
    parent: Option<SurfaceId>,
    decoration: WindowDecoration,
) -> bevy::ecs::entity::Entity {
    enqueue_surface_event(
        app.world_mut(),
        HostSurfaceEvent {
            surface,
            kind: HostSurfaceEventKind::Role(ClientSurfaceRole::Toplevel(ToplevelState {
                parent,
                decoration,
                hints: Default::default(),
            })),
        },
    );
    enqueue_surface_event(app.world_mut(), commit_event(surface, UVec2::new(320, 240)));
    app.update();
    app.world_mut()
        .query::<(bevy::ecs::entity::Entity, &ClientToplevel)>()
        .iter(app.world())
        .find_map(|(entity, toplevel)| (toplevel.surface == surface).then_some(entity))
        .expect("mapped client entity")
}

fn commit_event(surface: SurfaceId, size: UVec2) -> HostSurfaceEvent {
    let view = SurfaceContentView {
        source_x: 0.0,
        source_y: 0.0,
        source_width: size.x as f32,
        source_height: size.y as f32,
        logical_width: size.x as f32,
        logical_height: size.y as f32,
    };
    HostSurfaceEvent {
        surface,
        kind: HostSurfaceEventKind::Commit(SurfaceTreeSnapshot {
            revision: None,
            client_mapped: true,
            alpha_mode: Default::default(),
            root: Some(SurfaceLayerPlacement {
                layer: SurfaceLayerId::new(1),
                position: Vec2::ZERO,
                view,
            }),
            window_geometry: Some(SurfaceWindowGeometry {
                origin: Vec2::ZERO,
                view,
            }),
            overlays: Vec::new(),
            inputs: Vec::new(),
            buffers: vec![SurfaceBufferUpdate {
                layer: SurfaceLayerId::new(1),
                width: size.x,
                height: size.y,
                content: SurfaceBufferContent::Pixels(vec![
                    0;
                    size.x as usize * size.y as usize * 4
                ]),
                opaque: true,
            }],
        }),
    }
}

fn window_for_client(
    app: &mut App,
    client: bevy::ecs::entity::Entity,
) -> bevy::ecs::entity::Entity {
    app.world()
        .get::<OccupiesWindow>(client)
        .map(|occupancy| occupancy.0)
        .expect("client should occupy a window")
}

fn begin_hoist(
    app: &mut App,
    endpoint: weld_hoist_core::LoopbackEndpoint,
    source_window: bevy::ecs::entity::Entity,
    source_surface: SurfaceId,
    decoration: WindowDecoration,
) -> (bevy::ecs::entity::Entity, bevy::ecs::entity::Entity) {
    app.world_mut().write_message(HoistWindow {
        endpoint: None,
        window: source_window,
    });
    app.update();
    let session = app
        .world_mut()
        .query::<(bevy::ecs::entity::Entity, &HoistSession)>()
        .iter(app.world())
        .find_map(|(entity, session)| (session.surface() == source_surface).then_some(entity))
        .expect("hoist session");
    let destination = endpoint.destination(source_surface);
    let _destination_client = map_surface(app, destination, None, decoration);
    app.update();
    let receiver = app
        .world()
        .get::<HoistSession>(session)
        .and_then(HoistSession::receiver)
        .expect("relocated receiver window");
    (session, receiver)
}

fn destroy_surface(app: &mut App, surface: SurfaceId) {
    enqueue_surface_event(
        app.world_mut(),
        HostSurfaceEvent {
            surface,
            kind: HostSurfaceEventKind::Destroyed,
        },
    );
}

#[test]
fn hoist_uses_an_independent_relocated_client_and_restores_after_ordered_unmap() {
    let (mut app, endpoint) = test_app();
    let source_surface = surface(LOCAL_SOURCE, 1);
    let source_client = map_surface(&mut app, source_surface, None, WindowDecoration::ServerSide);
    let source_window = window_for_client(&mut app, source_client);
    app.world_mut().write_message(HoistWindow {
        endpoint: None,
        window: source_window,
    });
    app.update();

    assert!(
        app.world()
            .get::<WindowAdmissionHold>(source_client)
            .is_some()
    );
    assert!(app.world().get::<OccupiesWindow>(source_client).is_none());
    assert!(app.world().get::<HoistPlaceholder>(source_window).is_some());
    let (session_entity, destination) = app
        .world_mut()
        .query::<(bevy::ecs::entity::Entity, &HoistSession)>()
        .single(app.world())
        .map(|(entity, session)| (entity, session.destination()))
        .expect("hoist session");
    assert_eq!(destination, endpoint.destination(source_surface));

    let destination_client = map_surface(&mut app, destination, None, WindowDecoration::ServerSide);
    app.update();
    let receiver = app
        .world()
        .get::<HoistSession>(session_entity)
        .and_then(HoistSession::receiver)
        .expect("relocated receiver window");
    assert_ne!(destination_client, source_client);
    assert_ne!(receiver, source_window);
    assert_eq!(
        app.world()
            .get::<ClientSource>(destination_client)
            .map(|source| source.provenance),
        Some(ClientProvenance::Relocated)
    );
    assert!(app.world().get::<WindowOccupant>(receiver).is_some());
    assert!(
        app.world()
            .get::<PrimaryWindowPresentation>(receiver)
            .is_some()
    );

    app.world_mut().write_message(ReclaimHoist {
        session: session_entity,
    });
    app.update();
    if let Some(mut session) = app.world_mut().get_mut::<HoistSession>(session_entity)
        && let SessionState::Reclaiming {
            scope,
            target_size,
            target,
            ..
        } = session.state
    {
        session.state = SessionState::Reclaiming {
            scope,
            target_size,
            target,
            deadline: Instant::now() - Duration::from_millis(1),
        };
    }
    app.update();
    assert!(matches!(
        app.world()
            .get::<HoistSession>(session_entity)
            .map(|session| session.state),
        Some(SessionState::Unmapping)
    ));
    assert!(app.world().get::<OccupiesWindow>(source_client).is_none());

    enqueue_surface_event(
        app.world_mut(),
        HostSurfaceEvent {
            surface: destination,
            kind: HostSurfaceEventKind::Destroyed,
        },
    );
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .get::<OccupiesWindow>(source_client)
            .map(|occupancy| occupancy.0),
        Some(source_window)
    );
    assert!(
        app.world()
            .get::<WindowAdmissionHold>(source_client)
            .is_none()
    );
    assert!(app.world().get::<HoistPlaceholder>(source_window).is_none());
    assert!(
        app.world()
            .get::<WindowShellContent>(source_window)
            .is_none()
    );
    assert!(!app.world().entities().contains(session_entity));
}

#[test]
fn reclaim_is_atomic_for_independent_same_client_peers_and_allows_a_new_family() {
    let (mut app, endpoint) = test_app();
    let root_surface = surface_for_client(LOCAL_SOURCE, 13, 67);
    let peer_surface = surface_for_client(LOCAL_SOURCE, 13, 68);
    let root_client = map_surface(&mut app, root_surface, None, WindowDecoration::ServerSide);
    let peer_client = map_surface(&mut app, peer_surface, None, WindowDecoration::ServerSide);
    let root_window = window_for_client(&mut app, root_client);
    let peer_window = window_for_client(&mut app, peer_client);
    app.world_mut().write_message(HoistWindow {
        endpoint: None,
        window: root_window,
    });
    app.update();

    let root_destination = endpoint.destination(root_surface);
    let peer_destination = endpoint.destination(peer_surface);
    let _root_destination_client = map_surface(
        &mut app,
        root_destination,
        None,
        WindowDecoration::ServerSide,
    );
    let _peer_destination_client = map_surface(
        &mut app,
        peer_destination,
        None,
        WindowDecoration::ServerSide,
    );
    app.update();
    let sessions = app
        .world_mut()
        .query::<(bevy::ecs::entity::Entity, &HoistSession)>()
        .iter(app.world())
        .map(|(entity, session)| (entity, session.family()))
        .collect::<Vec<_>>();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].1, sessions[1].1);

    app.world_mut().write_message(ReclaimHoist {
        session: sessions[0].0,
    });
    app.update();
    let blocked_surface = surface_for_client(LOCAL_SOURCE, 13, 69);
    let blocked_client = map_surface(
        &mut app,
        blocked_surface,
        None,
        WindowDecoration::ServerSide,
    );
    let blocked_window = window_for_client(&mut app, blocked_client);
    app.update();
    assert!(app.world().get::<OccupiesWindow>(blocked_client).is_some());
    assert!(app.world().entities().contains(blocked_window));
    for (entity, _) in &sessions {
        if let Some(mut session) = app.world_mut().get_mut::<HoistSession>(*entity)
            && let SessionState::Reclaiming {
                scope,
                target_size,
                target,
                ..
            } = session.state
        {
            session.state = SessionState::Reclaiming {
                scope,
                target_size,
                target,
                deadline: Instant::now() - Duration::from_millis(1),
            };
        }
    }
    app.update();
    assert!(sessions.iter().all(|(entity, _)| {
        matches!(
            app.world()
                .get::<HoistSession>(*entity)
                .map(|session| session.state),
            Some(SessionState::Unmapping)
        )
    }));

    destroy_surface(&mut app, root_destination);
    destroy_surface(&mut app, peer_destination);
    app.update();
    app.update();
    assert_eq!(
        app.world()
            .get::<OccupiesWindow>(root_client)
            .map(|occupancy| occupancy.0),
        Some(root_window)
    );
    assert_eq!(
        app.world()
            .get::<OccupiesWindow>(peer_client)
            .map(|occupancy| occupancy.0),
        Some(peer_window)
    );

    app.world_mut().write_message(HoistWindow {
        endpoint: None,
        window: root_window,
    });
    app.update();
    assert!(app.world().get::<HoistPlaceholder>(root_window).is_some());
    assert!(app.world().get::<HoistPlaceholder>(peer_window).is_some());
    assert!(
        app.world()
            .get::<HoistPlaceholder>(blocked_window)
            .is_some()
    );
}

#[derive(Clone)]
struct RemoteTestEndpoint {
    source: ClientSourceId,
    unmaps: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl weld_hoist_core::HoistEndpoint for RemoteTestEndpoint {
    fn has_local_receiver(&self) -> bool {
        false
    }

    fn destination(&self, source: weld_client::ClientSurfaceId) -> weld_client::ClientSurfaceId {
        weld_hoist_core::loopback_registration(LOCAL_SOURCE, self.source)
            .1
            .destination(source)
    }

    fn map(
        &self,
        session: weld_hoist_core::HoistSessionId,
        source: weld_client::ClientSurfaceId,
    ) -> weld_client::ClientAdapterCommandEnvelope {
        weld_client::ClientAdapterCommandEnvelope::new(
            self.source,
            weld_hoist_core::HoistEndpointCommand::Map { session, source },
        )
    }

    fn unmap(
        &self,
        source: weld_client::ClientSurfaceId,
    ) -> weld_client::ClientAdapterCommandEnvelope {
        self.unmaps
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        weld_client::ClientAdapterCommandEnvelope::new(
            self.source,
            weld_hoist_core::HoistEndpointCommand::Unmap { source },
        )
    }
}

#[test]
fn remote_reclaim_unmaps_immediately_paces_visible_resize_and_restores_hidden_immediately() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use weld_app::surface::{SurfaceAction, SurfaceCommitRevisions, take_surface_actions};
    use weld_window::WindowVisibility;

    let (mut app, _) = test_app();
    let unmaps = Arc::new(AtomicUsize::new(0));
    let remote = app
        .world_mut()
        .resource_mut::<HoistEndpointRegistry>()
        .register(RemoteTestEndpoint {
            source: ClientSourceId::new(2),
            unmaps: unmaps.clone(),
        })
        .expect("register remote endpoint");

    // 1. Visible host window: unmaps remote immediately, keeps placeholder while waiting for
    //    host resize commit, paces presentation so the client redraws, and restores on commit.
    let visible_surface = surface_for_client(LOCAL_SOURCE, 20, 1);
    let visible_client = map_surface(&mut app, visible_surface, None, WindowDecoration::ServerSide);
    let visible_window = window_for_client(&mut app, visible_client);
    app.world_mut()
        .entity_mut(visible_window)
        .insert(WindowVisibility::Visible);
    app.world_mut().write_message(HoistWindow {
        window: visible_window,
        endpoint: Some(remote),
    });
    app.update();
    let session = app
        .world()
        .get::<crate::HoistedWindow>(visible_window)
        .expect("hoisted")
        .session();
    // Simulate the remote device having resized the window to a phone viewport while hoisted.
    app.world_mut()
        .entity_mut(visible_client)
        .get_mut::<weld_app::surface::MappedSurface>()
        .expect("mapped surface")
        .logical_size = bevy::math::Vec2::new(412.0, 915.0);
    let _ = take_surface_actions(app.world_mut());

    app.world_mut().write_message(ReclaimHoist { session });
    app.update();
    assert_eq!(
        unmaps.load(Ordering::Relaxed),
        1,
        "remote endpoint must unmap immediately on reclaim"
    );
    assert!(
        app.world().get::<HoistPlaceholder>(visible_window).is_some(),
        "visible host window keeps placeholder until resized commit arrives"
    );
    assert!(
        take_surface_actions(app.world_mut())
            .into_iter()
            .any(|action| matches!(
                action,
                SurfaceAction::SetPresentation {
                    surface,
                    rate: Some(_),
                } if surface == visible_surface
            )),
        "visible reclaiming surface must receive presentation pacing to redraw"
    );

    // An in-flight phone-sized commit (e.g. from scale reset or blinking cursor) must NOT
    // remove the placeholder before the client renders at the host tile size.
    app.world_mut()
        .resource_mut::<SurfaceCommitRevisions>()
        .record_commit(visible_surface);
    app.update();
    app.update();
    assert!(
        app.world().get::<HoistPlaceholder>(visible_window).is_some(),
        "stale phone-sized commit must not reveal the window before host resize"
    );

    // Simulate client committing its resized (e.g. terminal cell-snapped) host buffer.
    let target_size = app
        .world()
        .get::<weld_window::WindowGeometry>(visible_window)
        .expect("window geometry")
        .size;
    app.world_mut()
        .entity_mut(visible_client)
        .get_mut::<weld_app::surface::MappedSurface>()
        .expect("mapped surface")
        .logical_size = (target_size - bevy::math::Vec2::new(4.0, 8.0)).max(bevy::math::Vec2::ONE);
    app.world_mut()
        .resource_mut::<SurfaceCommitRevisions>()
        .record_commit(visible_surface);
    app.update();
    app.update();
    assert!(
        app.world().get::<HoistPlaceholder>(visible_window).is_none(),
        "visible host window restores once resized commit arrives"
    );
    assert_eq!(
        unmaps.load(Ordering::Relaxed),
        1,
        "remote endpoint must not be unmapped twice"
    );

    // 2. Hidden host window (e.g. inactive workspace): unmaps remote and restores immediately
    //    without waiting in Reclaiming.
    let hidden_surface = surface_for_client(LOCAL_SOURCE, 21, 1);
    let hidden_client = map_surface(&mut app, hidden_surface, None, WindowDecoration::ServerSide);
    let hidden_window = window_for_client(&mut app, hidden_client);
    app.world_mut()
        .entity_mut(hidden_window)
        .insert(WindowVisibility::Hidden);
    app.world_mut().write_message(HoistWindow {
        window: hidden_window,
        endpoint: Some(remote),
    });
    app.update();
    let hidden_session = app
        .world()
        .get::<crate::HoistedWindow>(hidden_window)
        .expect("hidden hoisted")
        .session();

    app.world_mut().write_message(ReclaimHoist {
        session: hidden_session,
    });
    app.update();
    assert_eq!(unmaps.load(Ordering::Relaxed), 2);
    app.update();
    assert!(
        app.world().get::<HoistPlaceholder>(hidden_window).is_none(),
        "hidden host window restores immediately without waiting for resize commit"
    );
}
