//! Initial presentation waits for requested geometry, with a latest-frame fallback
//! for applications that choose another size or stop committing after configure.
use crate::{ClientSurfaceRequestKind, Extent, ToplevelLayout};
use std::time::{Duration, Instant};

const INITIAL_SIZE_WAIT: Duration = Duration::from_secs(1);

/// A presenter's requested logical size and scale for a tiled application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowPreference {
    pub size: Extent,
    pub scale_120: u32,
}
impl WindowPreference {
    pub fn requests(self) -> [ClientSurfaceRequestKind; 2] {
        [
            ClientSurfaceRequestKind::SetPreferredScale {
                scale_120: Some(self.scale_120),
            },
            ClientSurfaceRequestKind::Configure {
                logical_size: self.size,
                layout: ToplevelLayout::Tiled,
                resizing: false,
                fullscreen: false,
            },
        ]
    }
}

pub struct InitialPresentation<T> {
    preference: Option<WindowPreference>,
    deadline: Option<Instant>,
    visible: bool,
    pending: Option<T>,
}

impl<T> Default for InitialPresentation<T> {
    fn default() -> Self {
        Self {
            preference: None,
            deadline: None,
            visible: false,
            pending: None,
        }
    }
}

impl<T> InitialPresentation<T> {
    pub fn configure(&mut self, preference: WindowPreference, now: Instant) {
        if self.preference != Some(preference) {
            self.preference = Some(preference);
            if !self.visible {
                self.deadline = Some(now + INITIAL_SIZE_WAIT);
            }
        }
    }

    pub fn offer(&mut self, frame: T, logical_size: [f32; 2], now: Instant) -> Option<T> {
        let fits = self.preference.is_some_and(|preference| {
            (logical_size[0] - preference.size.width as f32).abs() <= 1.0
                && (logical_size[1] - preference.size.height as f32).abs() <= 1.0
        });
        if self.visible || fits || self.deadline.is_some_and(|deadline| now >= deadline) {
            self.visible = true;
            self.deadline = None;
            self.pending = None;
            Some(frame)
        } else {
            self.pending = Some(frame);
            None
        }
    }

    pub fn poll(&mut self, now: Instant) -> Option<T> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            if let Some(frame) = self.pending.take() {
                self.visible = true;
                return Some(frame);
            }
            // The next frame can also be an application's chosen size.
            self.visible = true;
        }
        None
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub fn is_waiting(&self) -> bool {
        !self.visible
    }
}
