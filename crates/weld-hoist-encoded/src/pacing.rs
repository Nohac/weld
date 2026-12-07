//! Admission cadence, separate from display refresh, input and codec completion.
//! Deadlines carry no frame credits: idle streams produce nothing and a late
//! worker resumes with the newest pending snapshot, never a catch-up burst.

use std::{collections::HashMap, time::Instant};
use weld_client::{ClientPresentationClaim, ClientSurfaceId, PresentationRate};

#[derive(Clone, Copy, Default)]
struct Cadence {
    /// None means no explicit preference; the configured ceiling still applies.
    claim: Option<ClientPresentationClaim>,
    next: Option<Instant>,
    last_admission: Option<Instant>,
    last_active_rate: Option<PresentationRate>,
}

pub(super) struct SourcePacing {
    ceiling: Option<PresentationRate>,
    fallback: Option<PresentationRate>,
    surfaces: HashMap<ClientSurfaceId, Cadence>,
}

impl SourcePacing {
    pub fn new(ceiling: Option<PresentationRate>, fallback: Option<PresentationRate>) -> Self {
        Self {
            ceiling,
            fallback,
            surfaces: HashMap::new(),
        }
    }

    pub fn set(
        &mut self,
        surface: ClientSurfaceId,
        claim: ClientPresentationClaim,
    ) -> ClientPresentationClaim {
        let accepted = match claim {
            ClientPresentationClaim::Active { rate: Some(rate) } => {
                ClientPresentationClaim::Active {
                    rate: Some(self.ceiling.map_or(rate, |limit| limit.min(rate))),
                }
            }
            // Rate-less upstream claims must continue using the source output's
            // fallback. Our encode bootstrap must not raise that callback rate.
            other => other,
        };
        let effective_rate = self.rate_for_claim(Some(accepted));
        let cadence = self.surfaces.entry(surface).or_default();
        if cadence.claim != Some(accepted) {
            cadence.claim = Some(accepted);
            if matches!(accepted, ClientPresentationClaim::Active { .. }) {
                cadence.last_active_rate = effective_rate;
            }
            cadence.next = cadence
                .last_admission
                .zip(effective_rate)
                .map(|(last, rate)| last + rate.interval());
            let effective_rate = if matches!(accepted, ClientPresentationClaim::Active { .. }) {
                effective_rate
            } else {
                None
            };
            tracing::debug!(target: "weld_media_diag", ?surface, requested = ?claim,
                configured_ceiling = ?self.ceiling, accepted = ?accepted,
                effective_encode_rate = ?effective_rate,
                "encoded presentation cadence selected");
        }
        accepted
    }

    pub fn rate(&self, surface: ClientSurfaceId) -> Option<PresentationRate> {
        // Hidden commits can still contain replacement buffers. Pause must not
        // silently reconfigure those encoders back to the bootstrap cadence.
        if self.paused(surface)
            && let Some(rate) = self
                .surfaces
                .get(&surface)
                .and_then(|cadence| cadence.last_active_rate)
        {
            return Some(rate);
        }
        self.rate_for_claim(
            self.surfaces
                .get(&surface)
                .and_then(|cadence| cadence.claim),
        )
    }

    fn rate_for_claim(&self, claim: Option<ClientPresentationClaim>) -> Option<PresentationRate> {
        match claim {
            Some(ClientPresentationClaim::Active { rate }) => {
                let requested = rate.or(self.fallback).unwrap_or(PresentationRate::HZ_60);
                Some(self.ceiling.map_or(requested, |limit| limit.min(requested)))
            }
            _ => self
                .fallback
                .or(self.ceiling)
                .map(|rate| self.ceiling.map_or(rate, |limit| limit.min(rate))),
        }
    }

    pub fn paused(&self, surface: ClientSurfaceId) -> bool {
        matches!(
            self.surfaces
                .get(&surface)
                .and_then(|cadence| cadence.claim),
            Some(ClientPresentationClaim::Paused | ClientPresentationClaim::Release)
        )
    }

    pub fn deadline(&self, surface: ClientSurfaceId) -> Option<Instant> {
        self.surfaces.get(&surface).and_then(|cadence| cadence.next)
    }

    pub fn ready(&self, surface: ClientSurfaceId, now: Instant) -> bool {
        !self.paused(surface)
            && self
                .deadline(surface)
                .is_none_or(|deadline| now >= deadline)
    }

    pub fn admitted(&mut self, surface: ClientSurfaceId, now: Instant) {
        let Some(rate) = self.rate(surface) else {
            return;
        };
        let cadence = self.surfaces.entry(surface).or_default();
        cadence.last_admission = Some(now);
        let interval = rate.interval();
        // Preserve phase under small scheduling jitter. After a missed complete
        // interval, restart instead of accruing slots that could be replayed.
        cadence.next = Some(match cadence.next {
            Some(previous) if now < previous + interval => previous + interval,
            _ => now + interval,
        });
    }

    pub fn reset(&mut self, surface: ClientSurfaceId) {
        if let Some(cadence) = self.surfaces.get_mut(&surface) {
            cadence.next = None;
            cadence.last_admission = None;
        }
    }

    pub fn forget(&mut self, surface: ClientSurfaceId) {
        self.surfaces.remove(&surface);
    }
}
