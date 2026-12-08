//! Interactive-resize request coalescing at the client-adapter boundary.

use std::collections::HashMap;

use crate::surface::{Extent, SurfaceId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PendingResize {
    pub(super) layout: weld_client::ToplevelLayout,
    pub(super) logical_size: Extent,
    pub(super) resizing: bool,
    pub(super) fullscreen: bool,
}

#[derive(Default)]
pub(super) struct PendingResizeRequests(HashMap<SurfaceId, PendingResize>);

impl PendingResizeRequests {
    pub(super) fn queue(&mut self, surface: SurfaceId, request: PendingResize) {
        self.0.insert(surface, request);
    }

    pub(super) fn take(&mut self, surface: SurfaceId) -> Option<PendingResize> {
        self.0.remove(&surface)
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = (SurfaceId, PendingResize)> + '_ {
        self.0.drain()
    }

    pub(super) fn discard(&mut self, surface: SurfaceId) {
        self.0.remove(&surface);
    }
}
