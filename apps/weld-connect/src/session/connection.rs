//! Per-host retry ownership. Dropping a pending attempt cancels its operation.
use anyhow::Result;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const STABLE_CONNECTION: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Connected,
    Retrying,
}

enum State<P, C> {
    Waiting(Instant),
    Connecting { pending: P, since: Instant },
    Connected { connection: C, since: Instant },
}

pub struct Connection<P, C> {
    state: State<P, C>,
    failures: u32,
    pub error: Option<String>,
}
impl<P, C> Connection<P, C> {
    pub fn new(now: Instant) -> Self {
        Self {
            state: State::Waiting(now),
            failures: 0,
            error: None,
        }
    }
    pub fn phase(&self) -> Phase {
        match self.state {
            State::Connected { .. } => Phase::Connected,
            State::Waiting(_) | State::Connecting { .. } if self.failures > 0 => Phase::Retrying,
            _ => Phase::Connecting,
        }
    }
    pub fn connected(&self) -> Option<&C> {
        match &self.state {
            State::Connected { connection, .. } => Some(connection),
            _ => None,
        }
    }
    pub fn retry(&mut self, now: Instant) {
        if let State::Waiting(at) = &mut self.state {
            *at = now;
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        match &self.state {
            State::Waiting(at) => Some(*at),
            State::Connecting { since, .. } => Some(*since + CONNECT_TIMEOUT),
            State::Connected { .. } => None,
        }
    }
    pub(super) fn failed(&mut self, now: Instant, error: String) {
        self.failures = self.failures.saturating_add(1);
        let seconds = (1u64 << self.failures.saturating_sub(1).min(5)).min(30);
        self.state = State::Waiting(now + Duration::from_secs(seconds));
        self.error = Some(error);
    }
    pub fn poll(
        &mut self,
        now: Instant,
        start: impl FnOnce() -> Result<P>,
        poll: impl FnOnce(&mut P) -> Result<Option<C>>,
        health: impl FnOnce(&C) -> Result<()>,
    ) {
        let result = match &mut self.state {
            State::Waiting(at) if now >= *at => start().map(|pending| {
                self.state = State::Connecting {
                    pending,
                    since: now,
                };
            }),
            State::Waiting(_) => Ok(()),
            State::Connecting { pending, since } => {
                if now.saturating_duration_since(*since) >= CONNECT_TIMEOUT {
                    Err(anyhow::anyhow!("connection attempt timed out"))
                } else {
                    poll(pending).map(|ready| {
                        if let Some(connection) = ready {
                            self.state = State::Connected {
                                connection,
                                since: now,
                            };
                            self.error = None;
                        }
                    })
                }
            }
            State::Connected { connection, since } => {
                if now.saturating_duration_since(*since) >= STABLE_CONNECTION {
                    self.failures = 0;
                }
                health(connection)
            }
        };
        if let Err(error) = result {
            self.failed(now, format!("{error:#}"));
        }
    }
}

