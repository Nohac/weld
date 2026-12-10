//! Continuous outer frame shared by group headers and the selected content.

use super::{HeaderTree, Invalidations};
use bevy::ecs::change_detection::DetectChanges;
use bevy::{
    ecs::template::template,
    ecs::{
        component::Component,
        entity::Entity,
        message::MessageWriter,
        query::{QueryData, Without},
        system::{Commands, Query, Res, ResMut},
    },
    math::Vec2,
    picking::Pickable,
    prelude::{
        BorderColor, BorderRadius, BoxShadow, GlobalZIndex, Node, Overflow, PositionType, Scene,
        UiRect, UiTargetCamera, px,
    },
    scene::{CommandsSceneExt, bsn},
    window::RequestRedraw,
};
use std::collections::HashMap;
use weld_app::{border::BorderUnderlap, surface::ToplevelResizeEdge};
use weld_ssd::{FrameColors, SsdSettings};
use weld_ssd_config::BorderStyle;
use weld_tile::{TileGeometry, TileHeaders, TilePresentationMetrics};
use weld_window::{WindowGeometry, WindowResizeAnchor, WindowResizeHandle};

pub(super) fn publish_metrics(
    style: Res<SsdSettings>,
    mut settings: ResMut<TilePresentationMetrics>,
) {
    let width = match style.tiled {
        BorderStyle::None => 0,
        BorderStyle::Normal(width) | BorderStyle::Pixel(width) => width.min(64),
    };
    if settings.group_border != width {
        settings.group_border = width;
    }
    if settings.hide_solo_group_border != style.hide_solo_border {
        settings.hide_solo_group_border = style.hide_solo_border;
    }
    let height = style.title_font.header_height();
    if settings.header_height != height {
        settings.header_height = height;
    }
}

#[derive(Component, Clone, PartialEq)]
pub(super) struct GroupFrame {
    pub(super) container: Entity,
    pub(super) geometry: WindowGeometry,
    camera: Entity,
    colors: FrameColors,
    pub(super) width: f32,
    pub(super) radius: f32,
    z: i32,
    edge_to_edge: bool,
}

fn shadow(frame: &GroupFrame) -> BoxShadow {
    if frame.edge_to_edge {
        BoxShadow::default()
    } else {
        weld_ssd::window_shadow()
    }
}

fn frame_node(frame: &GroupFrame) -> Node {
    Node {
        position_type: PositionType::Absolute,
        left: px(frame.geometry.position.x),
        top: px(frame.geometry.position.y),
        width: px(frame.geometry.size.x),
        height: px(frame.geometry.size.y),
        border: UiRect::all(px(frame.width)),
        border_radius: BorderRadius::all(px(frame.radius)),
        overflow: Overflow::clip(),
        ..Default::default()
    }
}

fn scene(frame: GroupFrame) -> impl Scene {
    let node = frame_node(&frame);
    let colors = frame.colors;
    let camera = frame.camera;
    let z = frame.z;
    let shadow = shadow(&frame);
    bsn! {
        #Frame
        BorderUnderlap(#Frame)
        template(move |_| Ok(node.clone()))
        template(move |_| Ok(frame.clone()))
        template(move |_| Ok(UiTargetCamera(camera)))
        GlobalZIndex(z)
        BorderColor::all(colors.border)
        template(move |_| Ok(shadow.clone()))
        Pickable::IGNORE
    }
}

#[derive(Component, Clone, PartialEq)]
pub(super) struct GroupResizeHandle {
    container: Entity,
    edge: ToplevelResizeEdge,
    window: Entity,
    geometry: WindowGeometry,
    camera: Entity,
}

fn handle_key(container: Entity, edge: ToplevelResizeEdge) -> (Entity, u8) {
    let slot = match edge {
        ToplevelResizeEdge::Top => 0,
        ToplevelResizeEdge::Bottom => 1,
        ToplevelResizeEdge::Left => 2,
        ToplevelResizeEdge::Right => 3,
        ToplevelResizeEdge::TopLeft => 4,
        ToplevelResizeEdge::TopRight => 5,
        ToplevelResizeEdge::BottomLeft => 6,
        ToplevelResizeEdge::BottomRight => 7,
    };
    (container, slot)
}

fn handle_node(geometry: WindowGeometry) -> Node {
    Node {
        position_type: PositionType::Absolute,
        left: px(geometry.position.x),
        top: px(geometry.position.y),
        width: px(geometry.size.x),
        height: px(geometry.size.y),
        ..Default::default()
    }
}

fn handle_scene(handle: GroupResizeHandle) -> impl Scene {
    let node = handle_node(handle.geometry);
    let edge = handle.edge;
    let anchor = WindowResizeAnchor {
        window: handle.window,
        anchor: handle.container,
    };
    let camera = handle.camera;
    bsn! {
        template(move |_| Ok(node.clone()))
        template(move |_| Ok(handle.clone()))
        template(move |_| Ok(WindowResizeHandle(edge)))
        template(move |_| Ok(anchor))
        template(move |_| Ok(UiTargetCamera(camera)))
        GlobalZIndex(weld_app::layer::WINDOW_Z_INDEX_MIN)
    }
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(super) struct ResizeHandleView {
    entity: Entity,
    handle: &'static mut GroupResizeHandle,
    node: &'static mut Node,
    anchor: &'static mut WindowResizeAnchor,
    camera: &'static mut UiTargetCamera,
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(super) struct FrameView {
    entity: Entity,
    frame: &'static mut GroupFrame,
    node: &'static mut Node,
    border: &'static mut BorderColor,
    camera: &'static mut UiTargetCamera,
    z: &'static mut GlobalZIndex,
    shadow: &'static mut BoxShadow,
}

pub(super) fn reconcile(
    mut commands: Commands,
    tree: HeaderTree,
    containers: Query<(Entity, &TileHeaders, &TileGeometry)>,
    mut views: Query<FrameView, Without<GroupResizeHandle>>,
    mut handle_views: Query<ResizeHandleView, Without<GroupFrame>>,
    mut invalidations: Invalidations,
    mut redraw: MessageWriter<RequestRedraw>,
) {
    if !invalidations.changed()
        && !tree.focus.is_changed()
        && !tree.style.is_changed()
        && !tree.history.is_changed()
    {
        return;
    }
    let mut desired = HashMap::new();
    let mut desired_handles = HashMap::new();
    for (container, headers, geometry) in &containers {
        if headers.0.is_empty() || tree.in_group(container) {
            continue;
        }
        let Some(camera) = tree.camera(container) else {
            continue;
        };
        let edge_to_edge = tree.edge_to_edge(container);
        let width = if edge_to_edge {
            0.0
        } else {
            tree.style
                .tiled
                .width()
                .min(geometry.0.size.min_element() * 0.5)
        };
        desired.insert(
            container,
            GroupFrame {
                container,
                geometry: geometry.0,
                camera,
                colors: tree.colors(container, tree.contains_focus(container), false),
                width,
                radius: if edge_to_edge {
                    0.0
                } else {
                    f32::from(tree.style.corner_radius.min(64))
                },
                z: tree.frame_z(container),
                edge_to_edge,
            },
        );
        if let Some(window) = tree.leaf(container) {
            let edges = weld_tile::container_resize_edges(container, &tree.parents, &tree.containers);
            let extent = weld_ssd::RESIZE_GRAB_EXTENT.max(width);
            let left_x = geometry.0.position.x;
            let top_y = geometry.0.position.y;
            let frame_w = geometry.0.size.x;
            let header_top = top_y + width;
            let header_bottom = headers
                .0
                .iter()
                .map(|header| header.geometry.position.y + header.geometry.size.y)
                .fold(header_top, f32::max);
            let header_height = (header_bottom - header_top).max(0.0);
            let mut push_handle = |edge, rect: WindowGeometry| {
                if rect.size.x > 0.0 && rect.size.y > 0.0 {
                    desired_handles.insert(
                        handle_key(container, edge),
                        GroupResizeHandle {
                            container,
                            edge,
                            window,
                            geometry: rect,
                            camera,
                        },
                    );
                }
            };
            if edges.top {
                push_handle(
                    ToplevelResizeEdge::Top,
                    WindowGeometry {
                        position: Vec2::new(left_x + width, header_top - extent),
                        size: Vec2::new((frame_w - 2.0 * width).max(0.0), extent),
                    },
                );
                if edges.left {
                    push_handle(
                        ToplevelResizeEdge::TopLeft,
                        WindowGeometry {
                            position: Vec2::new(left_x + width - extent, header_top - extent),
                            size: Vec2::splat(extent),
                        },
                    );
                }
                if edges.right {
                    push_handle(
                        ToplevelResizeEdge::TopRight,
                        WindowGeometry {
                            position: Vec2::new(left_x + frame_w - width, header_top - extent),
                            size: Vec2::splat(extent),
                        },
                    );
                }
            }
            if edges.left && header_height > 0.0 {
                push_handle(
                    ToplevelResizeEdge::Left,
                    WindowGeometry {
                        position: Vec2::new(left_x + width - extent, header_top),
                        size: Vec2::new(extent, header_height),
                    },
                );
            }
            if edges.right && header_height > 0.0 {
                push_handle(
                    ToplevelResizeEdge::Right,
                    WindowGeometry {
                        position: Vec2::new(left_x + frame_w - width, header_top),
                        size: Vec2::new(extent, header_height),
                    },
                );
            }
        }
    }
    for mut view in &mut views {
        let Some(next) = desired.remove(&view.frame.container) else {
            commands.entity(view.entity).despawn();
            redraw.write(RequestRedraw);
            continue;
        };
        if *view.frame == next {
            continue;
        }
        let next_node = frame_node(&next);
        if *view.node != next_node {
            *view.node = next_node;
        }
        let next_border = BorderColor::all(next.colors.border);
        if *view.border != next_border {
            *view.border = next_border;
        }
        let next_camera = UiTargetCamera(next.camera);
        if *view.camera != next_camera {
            *view.camera = next_camera;
        }
        let next_z = GlobalZIndex(next.z);
        if *view.z != next_z {
            *view.z = next_z;
        }
        let next_shadow = shadow(&next);
        if *view.shadow != next_shadow {
            *view.shadow = next_shadow;
        }
        *view.frame = next;
        redraw.write(RequestRedraw);
    }
    for frame in desired.into_values() {
        commands.spawn_scene(scene(frame));
        redraw.write(RequestRedraw);
    }
    for mut view in &mut handle_views {
        let Some(next) =
            desired_handles.remove(&handle_key(view.handle.container, view.handle.edge))
        else {
            commands.entity(view.entity).despawn();
            redraw.write(RequestRedraw);
            continue;
        };
        if *view.handle == next {
            continue;
        }
        let next_node = handle_node(next.geometry);
        if *view.node != next_node {
            *view.node = next_node;
        }
        let next_anchor = WindowResizeAnchor {
            window: next.window,
            anchor: next.container,
        };
        if *view.anchor != next_anchor {
            *view.anchor = next_anchor;
        }
        let next_camera = UiTargetCamera(next.camera);
        if *view.camera != next_camera {
            *view.camera = next_camera;
        }
        *view.handle = next;
        redraw.write(RequestRedraw);
    }
    for handle in desired_handles.into_values() {
        commands.spawn_scene(handle_scene(handle));
        redraw.write(RequestRedraw);
    }
}
