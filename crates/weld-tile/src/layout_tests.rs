use super::*;
#[test]
fn odd_extents_and_large_gaps_stay_inside_the_parent() {
    for extent in [0.0, 0.5, 0.75, 1.0, 1.5, 2.5, 3.0, 801.0] {
        let parent = WindowGeometry {
            position: Vec2::ZERO,
            size: Vec2::new(extent, 50.0),
        };
        let parts = partition(
            parent,
            SplitAxis::Horizontal,
            [1.0, 2.0, 1.0].into_iter(),
            100.0,
        )
        .collect::<Vec<_>>();
        for part in &parts {
            assert!(part.position.x >= 0.0);
            assert!(part.size.x >= 0.0);
            assert!(part.position.x + part.size.x <= extent + 0.001);
        }
        let last = parts.last().expect("three partitions");
        assert!((last.position.x + last.size.x - extent).abs() < 0.001);
    }
}
