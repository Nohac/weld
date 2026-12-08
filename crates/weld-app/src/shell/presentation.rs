//! Local composition admission for surfaces whose policy and content have separate consumers.

use std::collections::{HashMap, HashSet};

use weld_client::{
    ClientBufferMetadata, ClientSurfaceCommit, ClientSurfaceEvent, ClientSurfaceEventKind,
    ClientSurfaceId, SurfaceAlphaMode, SurfaceInputPlacement, SurfaceLayerId,
    SurfaceLayerPlacement, SurfaceWindowGeometry,
};

use crate::surface::SurfaceAction;

/// Retains latest hidden content until visibility or policy-relevant state changes.
/// Unknown surfaces remain active until policy explicitly publishes local inactivity.
/// The admitted layout contains no buffer leases, so classification cannot delay release.
#[derive(Default)]
pub(super) struct LocalPresentationState {
    hidden: HashSet<ClientSurfaceId>,
    admitted: HashMap<ClientSurfaceId, SurfaceLayout>,
    deferred: HashMap<ClientSurfaceId, ClientSurfaceCommit>,
}

impl LocalPresentationState {
    pub(super) fn defer(&mut self, surface: ClientSurfaceId, mut commit: ClientSurfaceCommit) {
        if let Some(previous) = self.deferred.get(&surface) {
            commit.carry_unobserved_content_from(previous);
        }
        self.deferred.insert(surface, commit);
    }

    pub(super) fn take_deferred(&mut self, surface: ClientSurfaceId) -> Option<ClientSurfaceEvent> {
        self.deferred
            .remove(&surface)
            .map(|commit| ClientSurfaceEvent {
                surface,
                kind: ClientSurfaceEventKind::Commit(commit),
            })
    }

    pub(super) fn defer_content(&self, event: &ClientSurfaceEvent) -> bool {
        let ClientSurfaceEventKind::Commit(commit) = &event.kind else {
            return false;
        };
        self.hidden.contains(&event.surface)
            && self
                .admitted
                .get(&event.surface)
                .is_some_and(|layout| layout.matches(commit))
    }

    pub(super) fn admit(&mut self, event: &ClientSurfaceEvent) {
        match &event.kind {
            ClientSurfaceEventKind::Commit(commit) => {
                if self
                    .admitted
                    .get(&event.surface)
                    .is_none_or(|layout| !layout.matches(commit))
                {
                    self.admitted
                        .insert(event.surface, SurfaceLayout::from(commit));
                }
            }
            ClientSurfaceEventKind::Destroyed => {
                self.hidden.remove(&event.surface);
                self.admitted.remove(&event.surface);
                self.deferred.remove(&event.surface);
            }
            _ => {}
        }
    }

    pub(super) fn apply(&mut self, action: &SurfaceAction) -> Option<ClientSurfaceEvent> {
        if let SurfaceAction::SetPresentation { surface, rate } = action {
            if rate.is_some() {
                self.hidden.remove(surface);
                return self.take_deferred(*surface);
            } else {
                self.hidden.insert(*surface);
            }
        }
        None
    }
}

struct SurfaceLayout {
    mapped: bool,
    alpha_mode: SurfaceAlphaMode,
    root: Option<SurfaceLayerPlacement>,
    window_geometry: Option<SurfaceWindowGeometry>,
    overlays: Vec<SurfaceLayerPlacement>,
    inputs: Vec<SurfaceInputPlacement>,
    buffers: Vec<(SurfaceLayerId, Option<ClientBufferMetadata>)>,
}

impl SurfaceLayout {
    fn matches(&self, commit: &ClientSurfaceCommit) -> bool {
        self.mapped == commit.mapped
            && self.alpha_mode == commit.alpha_mode
            && self.root == commit.root
            && self.window_geometry == commit.window_geometry
            && self.overlays == commit.overlays
            && self.inputs == commit.inputs
            && self.buffers.len() == commit.buffers.len()
            && self
                .buffers
                .iter()
                .zip(&commit.buffers)
                .all(|(old, new)| old.0 == new.layer && old.1 == new.change.metadata())
    }
}

impl From<&ClientSurfaceCommit> for SurfaceLayout {
    fn from(commit: &ClientSurfaceCommit) -> Self {
        Self {
            mapped: commit.mapped,
            alpha_mode: commit.alpha_mode,
            root: commit.root,
            window_geometry: commit.window_geometry,
            overlays: commit.overlays.clone(),
            inputs: commit.inputs.clone(),
            buffers: commit
                .buffers
                .iter()
                .map(|buffer| (buffer.layer, buffer.change.metadata()))
                .collect(),
        }
    }
}
