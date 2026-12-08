use super::*;

fn configuration(
    id: u64,
    width: u32,
    height: u32,
    scale: f64,
    x: f32,
    y: f32,
    primary: bool,
) -> OutputConfiguration {
    OutputConfiguration::new(
        OutputId::new(id),
        Extent::new(width, height),
        OutputScale::new(scale).expect("valid scale"),
        LogicalPoint::new(x, y),
        primary,
        None,
    )
    .expect("valid output")
}

fn unequal_topology() -> OutputTopology {
    let primary = configuration(1, 2240, 1400, 1.25, 0.0, 0.0, true);
    let secondary = configuration(2, 1920, 1080, 1.0, 1792.0, 0.0, false)
        .with_footprint_position(primary.footprint().width_millimeters(), 0.0)
        .expect("physical outputs should be adjacent");
    OutputTopology::new(OutputLayout::new(1, vec![primary, secondary]).expect("valid layout"))
}

#[test]
fn stale_layout_replacement_is_rejected_without_changing_the_layout() {
    let layout = unequal_topology().layout().clone();
    assert!(
        layout
            .test_replacement(0, layout.configurations().to_vec())
            .is_err()
    );
    assert_eq!(layout.revision(), 1);
}

#[test]
fn invalid_layout_replacement_leaves_the_current_layout_unchanged() {
    let layout = unequal_topology().layout().clone();
    let original = layout.configurations().to_vec();
    let invalid = vec![
        configuration(1, 800, 600, 1.0, 0.0, 0.0, true),
        configuration(2, 800, 600, 1.0, 400.0, 0.0, false),
    ];

    assert!(layout.test_replacement(layout.revision(), invalid).is_err());
    assert_eq!(layout.configurations(), original);
    assert_eq!(layout.revision(), 1);
}

#[test]
fn physical_overlap_is_rejected_even_when_logical_rectangles_are_disjoint() {
    let configurations = vec![
        configuration(1, 800, 600, 1.0, 0.0, 0.0, true),
        configuration(2, 800, 600, 1.0, 900.0, 0.0, false),
    ];

    assert!(OutputLayout::new(1, configurations).is_err());
}

#[test]
fn assumed_footprint_is_mode_derived_and_scale_independent() {
    let output = configuration(1, 1_920, 1_080, 1.0, 0.0, 0.0, true);
    let scaled = output
        .with_scale(OutputScale::new(2.0).expect("valid scale"))
        .expect("scale should preserve a valid footprint");

    assert_eq!(output.footprint(), scaled.footprint());
    assert_eq!(
        output.footprint().provenance(),
        OutputFootprintProvenance::Assumed96Dpi
    );
}

#[test]
fn assumed_footprints_support_bidirectional_pointer_crossing() {
    let topology = unequal_topology();
    let secondary = topology.move_pointer(
        InputPosition::new(1_790.0, 500.0),
        InputDelta::new(20.0, 0.0),
    );
    assert_eq!(topology.output_at(secondary), Some(OutputId::new(2)));

    let primary = topology.move_pointer(secondary, InputDelta::new(-40.0, 0.0));
    assert_eq!(topology.output_at(primary), Some(OutputId::new(1)));
}

#[test]
fn remaining_motion_stays_in_global_logical_coordinates_across_mixed_scale_outputs() {
    let physical_size = OutputPhysicalSize::new(100, 100);
    let upper = OutputConfiguration::new(
        OutputId::new(1),
        Extent::new(1_000, 1_000),
        OutputScale::new(1.0).expect("valid scale"),
        LogicalPoint::ZERO,
        true,
        physical_size,
    )
    .expect("valid upper output");
    let lower = OutputConfiguration::new(
        OutputId::new(2),
        Extent::new(1_000, 1_000),
        OutputScale::new(2.0).expect("valid scale"),
        LogicalPoint::new(0.0, 1_000.0),
        false,
        physical_size,
    )
    .expect("valid lower output")
    .with_footprint_position(0.0, 100.0)
    .expect("physical outputs should be adjacent");
    let topology = OutputTopology::new(
        OutputLayout::new(1, vec![upper, lower]).expect("valid mixed-scale layout"),
    );

    let moved = topology.move_pointer(
        InputPosition::new(250.0, 900.0),
        InputDelta::new(0.0, 200.0),
    );

    assert_eq!(topology.output_at(moved), Some(OutputId::new(2)));
    assert!((moved.x - 250.0).abs() < 0.01);
    assert!((moved.y - 1_100.0).abs() < 0.01);
}

#[test]
fn pointer_crosses_only_the_shared_edge_interval() {
    let topology = unequal_topology();
    let crossed = topology.move_pointer(
        InputPosition::new(1790.0, 500.0),
        InputDelta::new(10.0, 0.0),
    );
    assert!(crossed.x > 1792.0);
    assert_eq!(topology.output_at(crossed), Some(OutputId::new(2)));

    let blocked = topology.move_pointer(
        InputPosition::new(1790.0, 1100.0),
        InputDelta::new(10.0, 0.0),
    );
    assert!(blocked.x < 1792.0);
    assert_eq!(topology.output_at(blocked), Some(OutputId::new(1)));
}

#[test]
fn diagonal_motion_slides_along_an_exposed_edge_toward_a_portal() {
    let topology = unequal_topology();
    let moved = topology.move_pointer(
        InputPosition::new(1780.0, 1110.0),
        InputDelta::new(100.0, -400.0),
    );
    assert_eq!(topology.output_at(moved), Some(OutputId::new(2)));
    assert!(moved.y < 1080.0);
}

#[test]
fn a_gap_does_not_create_a_pointer_portal() {
    let primary = configuration(1, 800, 600, 1.0, 0.0, 0.0, true);
    let secondary = configuration(2, 800, 600, 1.0, 900.0, 0.0, false)
        .with_footprint_position(primary.footprint().width_millimeters() + 10.0, 0.0)
        .expect("physical gap should be valid");
    let topology =
        OutputTopology::new(OutputLayout::new(1, vec![primary, secondary]).expect("valid layout"));
    let moved = topology.move_pointer(
        InputPosition::new(790.0, 300.0),
        InputDelta::new(500.0, 0.0),
    );
    assert_eq!(topology.output_at(moved), Some(OutputId::new(1)));
}

#[test]
fn primary_absolute_position_includes_its_layout_origin() {
    let secondary = configuration(2, 800, 600, 1.0, 0.0, 0.0, false);
    let primary = configuration(1, 800, 600, 1.0, 0.0, 600.0, true)
        .with_footprint_position(0.0, secondary.footprint().height_millimeters())
        .expect("physical outputs should stack vertically");
    let topology = OutputTopology::new(
        OutputLayout::new(1, vec![primary, secondary]).expect("valid vertical layout"),
    );

    assert_eq!(
        topology.primary_position(0.5, 0.5),
        InputPosition::new(400.0, 900.0)
    );
}

#[test]
fn constrain_rehomes_a_position_after_scale_shrinks_logical_bounds() {
    let topology = OutputTopology::new(
        OutputLayout::new(2, vec![configuration(1, 1_000, 800, 2.0, 0.0, 0.0, true)])
            .expect("valid scaled layout"),
    );

    let constrained = topology.constrain(InputPosition::new(900.0, 700.0));

    assert_eq!(topology.output_at(constrained), Some(OutputId::new(1)));
    assert!(constrained.x < 500.0);
    assert!(constrained.y < 400.0);
}
