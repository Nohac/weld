use bevy::{
    camera::{ManualTextureViewHandle, NormalizedRenderTarget},
    input::{mouse::MouseScrollUnit, touch::TouchPhase},
    math::Vec2,
    picking::pointer::{PointerAction, PointerButton},
};
use weld_core::{
    OutputConfiguration, OutputId, OutputScale,
    surface::{Extent, LogicalPoint},
};

use super::{
    CapturedPointerTarget, InputTargets, bevy_scroll, pointer_location, project_pointer_button,
};
use crate::input::{
    InputOutputTarget,
    raw::{ButtonState, InputPosition, LinuxButtonCode, RawScrollFrame, RawScrollPhase},
};

fn stacked_targets() -> (InputTargets, NormalizedRenderTarget, NormalizedRenderTarget) {
    let external = NormalizedRenderTarget::TextureView(ManualTextureViewHandle(1));
    let laptop = NormalizedRenderTarget::TextureView(ManualTextureViewHandle(2));
    let targets = InputTargets(vec![
        InputOutputTarget {
            configuration: OutputConfiguration::new(
                OutputId::new(1),
                Extent::new(1920, 1080),
                OutputScale::new(1.0).expect("test scale should be valid"),
                LogicalPoint::new(0.0, 0.0),
                false,
                None,
            )
            .expect("external output should be valid"),
            target: external.clone(),
        },
        InputOutputTarget {
            configuration: OutputConfiguration::new(
                OutputId::new(2),
                Extent::new(1920, 1200),
                OutputScale::new(1.25).expect("test scale should be valid"),
                LogicalPoint::new(0.0, 1080.0),
                true,
                None,
            )
            .expect("laptop output should be valid"),
            target: laptop.clone(),
        },
    ]);
    (targets, external, laptop)
}

#[test]
fn bevy_picking_locations_remain_output_logical() {
    let target = NormalizedRenderTarget::TextureView(ManualTextureViewHandle(1));
    let location = pointer_location(&target, Vec2::new(80.0, 40.0));

    assert_eq!(location.position, Vec2::new(80.0, 40.0));
}

#[test]
fn held_pointer_target_keeps_cross_output_drag_coordinates_continuous() {
    let (targets, _, laptop_target) = stacked_targets();
    let mut capture = CapturedPointerTarget::default();
    let press = InputPosition::new(100.0, 1085.0);
    capture.press(&targets, press, LinuxButtonCode(0x110));

    let (press_target, press_local) = capture
        .project(&targets, press)
        .expect("pressed pointer should project");
    let (moved_target, moved_local) = capture
        .project(&targets, InputPosition::new(100.0, 1075.0))
        .expect("captured pointer should project beyond its output");

    assert_eq!(press_target, &laptop_target);
    assert_eq!(moved_target, &laptop_target);
    assert_eq!(moved_local - press_local, Vec2::new(0.0, -10.0));
}

#[test]
fn final_release_hands_the_stationary_pointer_to_its_current_output() {
    let (targets, external_target, laptop_target) = stacked_targets();
    let mut capture = CapturedPointerTarget::default();
    let primary = LinuxButtonCode(0x110);
    let press = InputPosition::new(100.0, 1085.0);
    let release = InputPosition::new(100.0, 1075.0);
    project_pointer_button(&mut capture, &targets, press, primary, ButtonState::Pressed);

    let [release_input, handoff_input] = project_pointer_button(
        &mut capture,
        &targets,
        release,
        primary,
        ButtonState::Released,
    );
    let release_input = release_input.expect("release should use the captured target");
    let handoff_input = handoff_input.expect("final release should republish the pointer");

    assert_eq!(release_input.location.target, laptop_target);
    assert!(matches!(
        release_input.action,
        PointerAction::Release(PointerButton::Primary)
    ));
    assert_eq!(handoff_input.location.target, external_target);
    assert_eq!(handoff_input.location.position, Vec2::new(100.0, 1075.0));
    assert!(matches!(
        handoff_input.action,
        PointerAction::Move { delta } if delta == Vec2::ZERO
    ));
}

#[test]
fn pointer_target_handoff_waits_for_the_final_held_button() {
    let (targets, external_target, laptop_target) = stacked_targets();
    let mut capture = CapturedPointerTarget::default();
    let primary = LinuxButtonCode(0x110);
    let secondary = LinuxButtonCode(0x111);
    let press = InputPosition::new(100.0, 1085.0);
    let release = InputPosition::new(100.0, 1075.0);
    project_pointer_button(&mut capture, &targets, press, primary, ButtonState::Pressed);
    project_pointer_button(
        &mut capture,
        &targets,
        press,
        secondary,
        ButtonState::Pressed,
    );

    let [primary_release, early_handoff] = project_pointer_button(
        &mut capture,
        &targets,
        release,
        primary,
        ButtonState::Released,
    );
    assert_eq!(
        primary_release
            .expect("primary release should retain capture")
            .location
            .target,
        laptop_target
    );
    assert!(early_handoff.is_none());

    let [secondary_release, final_handoff] = project_pointer_button(
        &mut capture,
        &targets,
        release,
        secondary,
        ButtonState::Released,
    );
    assert!(matches!(
        secondary_release
            .expect("secondary release should use the captured target")
            .action,
        PointerAction::Release(PointerButton::Secondary)
    ));
    assert_eq!(
        final_handoff
            .expect("final release should hand off the pointer")
            .location
            .target,
        external_target
    );
}

#[test]
fn live_output_reflow_updates_projected_local_coordinates_in_place() {
    let external_target = NormalizedRenderTarget::TextureView(ManualTextureViewHandle(1));
    let laptop_target = NormalizedRenderTarget::TextureView(ManualTextureViewHandle(2));
    let external = OutputConfiguration::new(
        OutputId::new(1),
        Extent::new(1_920, 1_080),
        OutputScale::new(1.0).expect("test scale should be valid"),
        LogicalPoint::ZERO,
        false,
        None,
    )
    .expect("external output should be valid");
    let laptop = OutputConfiguration::new(
        OutputId::new(2),
        Extent::new(2_240, 1_400),
        OutputScale::new(1.25).expect("test scale should be valid"),
        LogicalPoint::new(64.0, 1_080.0),
        true,
        None,
    )
    .expect("laptop output should be valid");
    let mut targets = InputTargets(vec![
        InputOutputTarget {
            configuration: external,
            target: external_target,
        },
        InputOutputTarget {
            configuration: laptop,
            target: laptop_target.clone(),
        },
    ]);
    let mut capture = CapturedPointerTarget::default();
    capture.press(
        &targets,
        InputPosition::new(164.0, 1_180.0),
        LinuxButtonCode(0x110),
    );
    let reflowed_laptop = laptop
        .with_scale(OutputScale::new(1.5).expect("test scale should be valid"))
        .and_then(|output| output.with_position(LogicalPoint::new(213.333_34, 1_080.0)))
        .expect("reflowed laptop should remain valid");

    targets.update_configurations(&[external, reflowed_laptop]);
    let (target, local) = capture
        .project(&targets, InputPosition::new(313.333_34, 1_180.0))
        .expect("captured pointer should use the reflowed laptop geometry");

    assert_eq!(target, &laptop_target);
    assert!((local.x - 100.0).abs() < 0.001);
    assert_eq!(local.y, 100.0);
}

#[test]
fn bevy_scroll_reverses_wayland_axes_and_scales_v120() {
    let wheel = RawScrollFrame {
        source: crate::input::raw::RawScrollSource::Wheel,
        phase: RawScrollPhase::Moved,
        horizontal: -30.0,
        vertical: 45.0,
        horizontal_v120: Some(-240),
        vertical_v120: Some(360),
        horizontal_stop: false,
        vertical_stop: false,
    };
    let continuous = RawScrollFrame {
        source: crate::input::raw::RawScrollSource::Continuous,
        phase: RawScrollPhase::Started,
        horizontal: -4.5,
        vertical: 2.5,
        horizontal_v120: None,
        vertical_v120: None,
        horizontal_stop: false,
        vertical_stop: false,
    };

    assert_eq!(
        bevy_scroll(wheel),
        (MouseScrollUnit::Line, 2.0, -3.0, TouchPhase::Moved)
    );
    assert_eq!(
        bevy_scroll(continuous),
        (MouseScrollUnit::Pixel, 4.5, -2.5, TouchPhase::Started,)
    );
}
