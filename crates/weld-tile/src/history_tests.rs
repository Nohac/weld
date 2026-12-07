use super::*;
use bevy::ecs::world::World;

#[test]
fn wrapping_preserves_other_siblings_and_the_childs_recency() {
    let mut world = World::new();
    let newer = world.spawn_empty().id();
    let child = world.spawn_empty().id();
    let older = world.spawn_empty().id();
    let wrapper = world.spawn_empty().id();
    let mut history = TileFocusHistory(vec![newer, child, older]);
    history.wrap(child, wrapper);
    assert_eq!(history.0, [newer, wrapper, child, older]);
}

#[test]
fn collapse_inherits_branch_rank_with_no_duplicate_survivor() {
    let mut world = World::new();
    let branch = world.spawn_empty().id();
    let child = world.spawn_empty().id();
    let sibling = world.spawn_empty().id();
    for entries in [vec![branch, sibling, child], vec![child, branch, sibling]] {
        let mut history = TileFocusHistory(entries);
        history.replace(branch, Some(child));
        assert_eq!(history.0, [child, sibling]);
    }
    let mut history = TileFocusHistory(vec![sibling, child, branch]);
    history.replace(branch, Some(child));
    assert_eq!(history.0, [sibling, child]);
}

#[test]
fn removing_or_replacing_an_unrecorded_node_preserves_existing_order() {
    let mut world = World::new();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let missing = world.spawn_empty().id();
    let mut history = TileFocusHistory(vec![first, second]);
    history.replace(missing, Some(first));
    assert_eq!(history.0, [first, second]);
    history.replace(first, None);
    assert_eq!(history.0, [second]);
}

#[test]
fn expanding_a_group_preserves_its_rank_and_child_focus_order() {
    let mut world = World::new();
    let group = world.spawn_empty().id();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let external = world.spawn_empty().id();
    let mut history = TileFocusHistory(vec![group, external, second, first]);
    history.expand(group, &[first, second]);
    assert_eq!(history.0, [second, first, external]);
}
