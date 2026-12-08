//! Physical XR observations are separate from mailbox admission. A rejected
//! press can retry while held/on-target, but never after withdrawal or release.
pub(super) const BUTTONS: [i64; 3] = [1, 3, 2]; // Left, middle, right mouse buttons.
const PRESS: f32 = 0.75;
const RELEASE: f32 = 0.35;
const DEADZONE: f64 = 0.2;

#[derive(Default)]
pub(super) struct Policy {
    token: Option<(u64, u64)>,
    physical: [bool; 3],
    pending: [bool; 3],
    wheel_armed: bool,
    last_sample: f64,
    scrolling: bool,
}

#[derive(Default, Debug)]
pub(super) struct Actions {
    pub reset: bool,
    pub edges: [Option<bool>; 3],
    /// Continuous vertical distance; zero ends the gesture.
    pub wheel: Option<f64>,
}

impl Policy {
    /// Gameplay reserves A/B, trigger and stick for the gamepad. Right grip
    /// alone drives the mouse, with the same admission, drag and regain rules.
    pub fn step_gamepad(&mut self, token: (u64, u64), hit: bool, grip: f32, now: f64) -> Actions {
        self.step(token, hit, [grip, 0.0], false, 0.0, now)
    }
    pub fn deactivate(&mut self) -> bool {
        let active = self.token.take().is_some();
        self.physical = [false; 3];
        self.pending = [false; 3];
        self.wheel_armed = false;
        self.scrolling = false;
        active
    }
    pub fn step(
        &mut self,
        token: (u64, u64),
        hit: bool,
        analog: [f32; 2],
        click: bool,
        axis: f64,
        now: f64,
    ) -> Actions {
        if !analog.into_iter().all(f32::is_finite) || !axis.is_finite() || !now.is_finite() {
            return Actions {
                reset: self.deactivate(),
                ..Actions::default()
            };
        }
        if self.token != Some(token) {
            self.token = Some(token);
            // Treat anything above the release threshold as already held on
            // startup/regain; it must be released before becoming a new press.
            self.physical = [analog[0] > RELEASE, analog[1] > RELEASE, click];
            self.pending = [false; 3];
            self.wheel_armed = axis.abs() <= DEADZONE;
            self.last_sample = now;
            self.scrolling = false;
            return Actions {
                reset: true,
                ..Actions::default()
            };
        }
        let mut actions = Actions::default();
        let current = [
            analog[0] >= if self.physical[0] { RELEASE } else { PRESS },
            analog[1] >= if self.physical[1] { RELEASE } else { PRESS },
            click,
        ];
        for (index, down) in current.into_iter().enumerate() {
            if down != self.physical[index] {
                self.physical[index] = down;
                self.pending[index] = down && hit;
                if !down {
                    actions.edges[index] = Some(false);
                }
            }
            if !hit {
                self.pending[index] = false;
            }
            if self.pending[index] {
                actions.edges[index] = Some(true);
            }
        }
        if axis.abs() <= DEADZONE {
            self.wheel_armed = true;
        }
        let elapsed = (now - self.last_sample).clamp(0.0, 1.0 / 30.0);
        self.last_sample = now;
        let speed = ((axis.abs().min(1.0) - DEADZONE) / (1.0 - DEADZONE)).max(0.0);
        if hit && self.wheel_armed && speed > 0.0 {
            actions.wheel = Some(-axis.signum() * speed * speed * 1200.0 * elapsed);
            self.scrolling = true;
        } else if self.scrolling {
            actions.wheel = Some(0.0);
            self.scrolling = false;
        }
        actions
    }
    pub fn admitted(&mut self, index: usize, accepted: bool) {
        if accepted {
            self.pending[index] = false;
        }
    }
}

