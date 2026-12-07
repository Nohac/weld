//! Selection history for tree nodes, preserved by structural edits.

use bevy::ecs::{
    entity::Entity,
    observer::On,
    query::Changed,
    resource::Resource,
    system::{Query, Res, ResMut},
};
use weld_window::{FocusedWindow, ManagedBy, WindowFocusChanged};

use crate::{TileParent, TileTreeChanged};

/// Most recently selected leaves and their ancestor branches. Policies can
/// filter this order to a container's direct children and descend recursively.
#[derive(Resource, Default)]
pub struct TileFocusHistory(Vec<Entity>);

impl TileFocusHistory {
    /// Last-selected direct child, falling back to insertion order.
    pub fn active_child(&self, container: &crate::TileContainer) -> Option<Entity> {
        let mut children = container.children();
        let (first, _) = children.next()?;
        if children.next().is_none() {
            return Some(first);
        }
        self.recent()
            .find(|node| container.children().any(|(child, _)| child == *node))
            .or(Some(first))
    }
    pub fn recent(&self) -> impl Iterator<Item = Entity> + '_ {
        self.0.iter().copied()
    }

    fn promote(&mut self, node: Entity) {
        if self.0.first() == Some(&node) {
            return;
        }
        self.0.retain(|entry| *entry != node);
        self.0.insert(0, node);
    }

    pub(crate) fn wrap(&mut self, child: Entity, container: Entity) {
        if let Some(index) = self.0.iter().position(|node| *node == child) {
            self.0.insert(index, container);
        }
    }

    /// A promoted child inherits the collapsed branch's position among its
    /// new siblings, even if its former sibling was focused more recently.
    pub(crate) fn replace(&mut self, old: Entity, replacement: Option<Entity>) {
        let Some(index) = self.0.iter().position(|node| *node == old) else {
            return;
        };
        let insertion = self.0[..index]
            .iter()
            .filter(|node| Some(**node) != replacement)
            .count();
        self.0
            .retain(|node| *node != old && Some(*node) != replacement);
        if let Some(replacement) = replacement {
            self.0.insert(insertion, replacement);
        }
    }

    pub(crate) fn expand(&mut self, old: Entity, children: &[Entity]) {
        let Some(index) = self.0.iter().position(|node| *node == old) else {
            return;
        };
        let insertion = self.0[..index]
            .iter()
            .filter(|node| !children.contains(node))
            .count();
        let mut ordered: Vec<_> = self
            .recent()
            .filter(|node| children.contains(node))
            .collect();
        for child in children {
            if !ordered.contains(child) {
                ordered.push(*child);
            }
        }
        self.0
            .retain(|node| *node != old && !children.contains(node));
        self.0.splice(insertion..insertion, ordered);
    }

    fn remember(&mut self, window: Entity, parents: &Query<&TileParent>, root: Entity) {
        let mut ancestor = window;
        while let Ok(parent) = parents.get(ancestor) {
            ancestor = parent.entity();
        }
        if ancestor != root {
            return;
        }
        self.promote(window);
        let mut child = window;
        while let Ok(parent) = parents.get(child) {
            child = parent.entity();
            self.promote(child);
        }
    }
}

pub(crate) fn remember_focus(
    event: On<WindowFocusChanged>,
    parents: Query<&TileParent>,
    owners: Query<&ManagedBy>,
    mut history: ResMut<TileFocusHistory>,
) {
    if let Some(window) = event.window
        && let Ok(owner) = owners.get(window)
    {
        history.remember(window, &parents, owner.0);
    }
}

pub(crate) fn remember_tree_change(
    _: On<TileTreeChanged>,
    focus: Res<FocusedWindow>,
    parents: Query<&TileParent>,
    owners: Query<&ManagedBy>,
    mut history: ResMut<TileFocusHistory>,
) {
    if let Some(window) = focus.entity()
        && let Ok(owner) = owners.get(window)
    {
        history.remember(window, &parents, owner.0);
    }
}

pub(crate) fn refresh_path(
    focus: Res<FocusedWindow>,
    parents: Query<&TileParent>,
    changed: Query<(), Changed<TileParent>>,
    owners: Query<&ManagedBy>,
    mut history: ResMut<TileFocusHistory>,
) {
    if !changed.is_empty()
        && let Some(window) = focus.entity()
        && let Ok(owner) = owners.get(window)
    {
        history.remember(window, &parents, owner.0);
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;
