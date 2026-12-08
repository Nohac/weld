//! Whole-window painter order shared by native composition and ray picking.
//! Related toplevels move independently; popups and client layers stay grouped.
use std::collections::BTreeMap;

const DEPTH_HYSTERESIS: f32 = 0.015;

/// A blend between adjacent whole-family stackings, never between a window's
/// own layers. Keep one crossing pair to avoid recursive texture dependencies.
pub(super) struct Blend {
    pub front: Vec<u64>,
    pub back: Vec<u64>,
    pub amount: f32,
}

pub(super) fn pick_in_front(
    order: i32,
    distance: f32,
    previous_order: i32,
    previous_distance: f32,
) -> bool {
    order > previous_order || (order == previous_order && distance < previous_distance)
}

pub(super) struct Layer {
    pub id: u64,
    pub window: u64,
    pub popup_parent: Option<u64>,
    pub root: bool,
    pub stack: i32,
    pub distance: f32,
}

#[derive(Default)]
pub(super) struct Stack {
    families: Vec<u64>,
    pub blend: Option<Blend>,
}
impl Stack {
    /// Higher rank is in front. Near-equal distances keep the previous order,
    /// avoiding changes on tiny head/hand movements or a comparator with cycles.
    pub fn update(&mut self, layers: &[Layer]) -> BTreeMap<u64, i32> {
        let roots: BTreeMap<_, _> = layers
            .iter()
            .filter(|layer| layer.root && layer.distance.is_finite())
            .map(|layer| (layer.window, layer))
            .collect();
        let mut family_for = BTreeMap::new();
        for root in roots.values() {
            let mut ancestor = *root;
            let mut depth = 0;
            while let Some(parent) = ancestor.popup_parent.and_then(|id| roots.get(&id)) {
                if depth >= layers.len() {
                    break;
                }
                depth += 1;
                ancestor = parent;
            }
            if depth < layers.len() {
                family_for.insert(root.window, (ancestor.window, depth));
            }
        }
        let distances: BTreeMap<_, _> = family_for
            .values()
            .filter_map(|(family, _)| roots.get(family).map(|root| (*family, root.distance)))
            .collect();
        self.families.retain(|id| distances.contains_key(id));
        for id in distances.keys() {
            if !self.families.contains(id) {
                self.families.push(*id);
            }
        }
        // Bounded insertion sort, far to near. Ties retain stable admission order.
        for next in 1..self.families.len() {
            let mut index = next;
            while index > 0
                && distances[&self.families[index]]
                    > distances[&self.families[index - 1]] + DEPTH_HYSTERESIS
            {
                self.families.swap(index, index - 1);
                index -= 1;
            }
        }
        let mut ordered: Vec<_> = layers
            .iter()
            .filter_map(|layer| {
                let (family, depth) = family_for.get(&layer.window)?;
                let rank = self.families.iter().position(|id| id == family)?;
                Some((
                    (rank, *depth, layer.window, layer.stack, layer.id),
                    layer.id,
                ))
            })
            .collect();
        ordered.sort_by_key(|(key, _)| *key);
        self.blend = None;
        let candidates: Vec<_> = self
            .families
            .windows(2)
            .enumerate()
            .filter_map(|(rank, pair)| {
                let difference = distances[&pair[1]] - distances[&pair[0]];
                (difference > -DEPTH_HYSTERESIS).then_some((rank, difference))
            })
            .collect();
        // Multiple simultaneous crossings keep ordinary stable stacking. This
        // bounded experiment must not read another already-blended canvas.
        if let [(rank, difference)] = candidates.as_slice() {
            let family_layers = |family_rank| {
                ordered
                    .iter()
                    .filter(|(key, _)| key.0 == family_rank)
                    .map(|(_, id)| *id)
                    .collect()
            };
            self.blend = Some(Blend {
                back: family_layers(*rank),
                front: family_layers(*rank + 1),
                amount: (0.5 + difference / (2.0 * DEPTH_HYSTERESIS)).clamp(0.0, 1.0),
            });
        }
        ordered
            .into_iter()
            .enumerate()
            .map(|(rank, (_, id))| (id, rank as i32))
            .collect()
    }
}

