use bevy::{
    app::App,
    ecs::entity::Entity,
    input::mouse::MouseButton,
    math::{UVec2, Vec2},
    ui::{Node, Val},
    window::RequestRedraw,
};
use weld_app::{
    output::{OutputGeometry, OutputId, PrimaryOutput, RendersOutput, WeldOutput},
    surface::ToplevelResizeEdge,
};
use weld_ssd::SsdSettings;
use weld_ssd_config::BorderStyle;
use weld_tile::{
    TileGeometry, TileParent, TilePlugin, TileRequest, TileSetLayout, TileSide, TileTreeEdit,
};
use weld_tile_config::{SplitAxis, TileLayout, TileOperation, TileSettings};
use weld_tile_ui::TileUiPlugin;
use weld_window::{
    ManagedWindow, WindowGeometry, WindowId, WindowIntent, WindowIntentKind, WindowInteractionKind,
    WindowPlugin, WindowResizeAnchor, WindowResizeEdges, WindowResizeHandle, WindowVacancy,
    pointer::{PointerInteractionControl, PointerInteractionRequest},
};

fn test_app() -> App {
    let mut app = App::new();
    app.add_message::<RequestRedraw>();
    app.init_resource::<weld_app::surface::SurfaceActionQueue>();
    app.insert_resource(SsdSettings {
        tiled: BorderStyle::Pixel(2),
        ..Default::default()
    });
    app.insert_resource(TileSettings {
        inner_gap: 8,
        ..Default::default()
    });
    app.add_plugins((
        bevy::app::TaskPoolPlugin::default(),
        bevy::asset::AssetPlugin::default(),
        bevy::scene::ScenePlugin,
        WindowPlugin,
        TilePlugin,
        weld_i3_quirks::I3QuirksPlugin,
        TileUiPlugin,
    ));
    let output = app
        .world_mut()
        .spawn((
            WeldOutput {
                id: OutputId::new(1),
            },
            PrimaryOutput,
            OutputGeometry::from_physical(UVec2::new(1000, 800), 1.0),
        ))
        .id();
    app.world_mut().spawn(RendersOutput(output));
    app.update();
    app
}

fn spawn_window(app: &mut App, id: u64) -> Entity {
    let entity = app
        .world_mut()
        .spawn((
            ManagedWindow {
                id: WindowId::new(id),
            },
            WindowVacancy::Retain,
        ))
        .id();
    app.update();
    app.update();
    entity
}

fn group_handles(app: &mut App) -> Vec<(ToplevelResizeEdge, WindowResizeAnchor, Node)> {
    let mut query = app
        .world_mut()
        .query::<(&WindowResizeHandle, &WindowResizeAnchor, &Node)>();
    query
        .iter(app.world())
        .map(|(handle, anchor, node)| (handle.0, *anchor, node.clone()))
        .collect()
}

#[test]
fn tabbed_group_exposes_top_resize_handle_above_tabs_only_when_neighbor_is_above() {
    let mut app = test_app();

    // 1. Solo tabbed container at the top of the workspace: no top handle on window or group.
    let tab1 = spawn_window(&mut app, 1);
    let tab2 = spawn_window(&mut app, 2);
    let root = app
        .world()
        .get::<TileParent>(tab1)
        .expect("tab1 parent")
        .entity();
    app.world_mut().trigger(TileSetLayout {
        container: root,
        layout: TileLayout::Tabbed,
    });
    app.update();
    app.update();

    assert_eq!(
        app.world().get::<WindowResizeEdges>(tab1).copied(),
        Some(WindowResizeEdges {
            top: false,
            bottom: false,
            left: false,
            right: false,
        }),
        "solo tabbed window must not expose any resize edge"
    );
    assert!(
        group_handles(&mut app).is_empty(),
        "solo tabbed group with nothing above it must not mount any group resize handle"
    );

    // 2. Wrap the tabbed container under a vertical split and place `top_app` above it:
    //    VSplit [ top_app, Tabbed [ tab1, tab2 ] ].
    app.world_mut().trigger(TileTreeEdit::WrapChildren {
        container: root,
        axis: SplitAxis::Vertical,
    });
    app.update();
    let tabbed = app
        .world()
        .get::<TileParent>(tab1)
        .expect("tabbed container")
        .entity();
    let top_app = spawn_window(&mut app, 3);
    app.world_mut().trigger(TileTreeEdit::Place {
        node: top_app,
        anchor: tabbed,
        side: TileSide::Before,
    });
    app.update();
    app.update();

    assert_eq!(
        app.world().get::<WindowResizeEdges>(top_app).copied(),
        Some(WindowResizeEdges {
            top: false,
            bottom: true,
            left: false,
            right: false,
        })
    );
    assert_eq!(
        app.world().get::<WindowResizeEdges>(tab1).copied(),
        Some(WindowResizeEdges {
            top: false,
            bottom: false,
            left: false,
            right: false,
        }),
        "window inside tabbed group must not expose a top resize edge beneath its tabs"
    );

    let handles = group_handles(&mut app);
    assert_eq!(
        handles.len(),
        1,
        "tabbed group below a split neighbor should expose only the top resize handle"
    );
    let (edge, anchor, node) = &handles[0];
    assert_eq!(*edge, ToplevelResizeEdge::Top);
    assert_eq!(anchor.anchor, tabbed);

    let group_rect = app.world().get::<TileGeometry>(tabbed).expect("group rect").0;
    let border = 2.0_f32;
    let expected_top = group_rect.position.y + border - weld_ssd::RESIZE_GRAB_EXTENT;
    assert_eq!(node.top, Val::Px(expected_top));
    assert_eq!(node.height, Val::Px(weld_ssd::RESIZE_GRAB_EXTENT));

    // 3. Add a nested vertical split inside the tabbed container:
    //    VSplit [ top_app, Tabbed [ VSplit [ tab1, lower ], tab2 ] ].
    //    `lower` gets an interior top edge; `tab1` still has no top edge beneath the tabs;
    //    and dragging the GroupFrame top handle while `lower` is active resizes the outer split.
    app.world_mut().trigger(WindowIntent {
        window: tab1,
        kind: WindowIntentKind::Activate,
    });
    app.update();
    app.world_mut()
        .trigger(TileRequest::Focused(TileOperation::Split(SplitAxis::Vertical)));
    app.update();
    let lower = spawn_window(&mut app, 4);
    app.update();

    assert_eq!(
        app.world().get::<WindowResizeEdges>(tab1).copied(),
        Some(WindowResizeEdges {
            top: false,
            bottom: true,
            left: false,
            right: false,
        }),
        "upper child of inner vertical split must not expose a top edge beneath tabs"
    );
    assert_eq!(
        app.world().get::<WindowResizeEdges>(lower).copied(),
        Some(WindowResizeEdges {
            top: true,
            bottom: false,
            left: false,
            right: false,
        }),
        "lower child of inner vertical split must expose its interior top divider"
    );

    let top_height_before = app
        .world()
        .get::<WindowGeometry>(top_app)
        .expect("top geometry")
        .size
        .y;
    let handles = group_handles(&mut app);
    let (_, anchor, _) = handles
        .into_iter()
        .find(|(edge, _, _)| *edge == ToplevelResizeEdge::Top)
        .expect("outer group top handle");
    assert_eq!(anchor.anchor, tabbed);
    assert_eq!(anchor.window, lower);

    app.world_mut().trigger(PointerInteractionRequest {
        window: anchor.window,
        anchor: Some(anchor.anchor),
        kind: WindowInteractionKind::Resize(ToplevelResizeEdge::Top),
        control: PointerInteractionControl::Pointer(MouseButton::Left),
    });
    app.update();
    app.world_mut().trigger(WindowIntent {
        window: anchor.window,
        kind: WindowIntentKind::ResizeBy(Vec2::new(0.0, 40.0)),
    });
    app.update();

    let top_height_after = app
        .world()
        .get::<WindowGeometry>(top_app)
        .expect("top geometry after")
        .size
        .y;
    assert!(
        top_height_after > top_height_before + 20.0,
        "dragging outer group top handle must resize outer split above tabs (before={top_height_before}, after={top_height_after})"
    );
    let _ = tab2;
}
