//! Keep system font identities stable across the lifetime of their glyph atlases.

use std::collections::{HashMap, HashSet};

use bevy::{
    app::{App, Last, Plugin},
    prelude::{Changed, DetectChanges, Query, Res},
    text::{ComputedTextBlock, FontAtlasSet, FontCx},
};

pub(super) struct FontAtlasSources;

impl Plugin for FontAtlasSources {
    fn build(&self, app: &mut App) {
        // Bevy 0.20 keys atlases by font blob ID but prunes its source cache
        // after two unused frames. Fontique's shared cache can recover that
        // same ID through a weak reference while we hold the blob below.
        app.world_mut()
            .resource_mut::<FontCx>()
            .source_cache
            .make_shared();

        let mut sources = HashMap::new();
        let mut atlas_ids = HashSet::new();
        app.add_systems(
            Last,
            move |atlases: Res<FontAtlasSet>,
                  layouts: Query<&ComputedTextBlock, Changed<ComputedTextBlock>>| {
                if !atlases.is_changed() {
                    return;
                }
                atlas_ids.clear();
                atlas_ids.extend(atlases.keys().map(|key| key.id));
                sources.retain(|id, _| atlas_ids.contains(id));

                // Use the actual shaped runs so fallback fonts are covered too.
                for block in &layouts {
                    for run in block.buffer().lines().flat_map(|line| line.runs()) {
                        let data = &run.font().data;
                        let id = data.id() as u32;
                        if atlas_ids.contains(&id) {
                            sources.entry(id).or_insert_with(|| data.clone());
                        }
                    }
                }
            },
        );
    }
}
