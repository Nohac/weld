//! XR controller-mode policy. One pointer owns both hands; no window focus or
//! per-pane flag can redirect an active host gamepad.
use std::time::{Duration, Instant};
use weld_hoist_core::gamepad::{GamepadButtons, GamepadController, GamepadMode, GamepadState};

#[derive(Clone, Copy, Default)]
pub(super) struct Hand {
    pub stick: [f32; 2],
    pub trigger: f32,
    pub grip: f32,
    pub a: bool,
    pub b: bool,
    pub click: bool,
}
impl Hand {
    fn valid(self) -> bool {
        self.stick
            .into_iter()
            .chain([self.trigger, self.grip])
            .all(f32::is_finite)
    }
    fn neutral(self) -> bool {
        !self.a
            && !self.b
            && !self.click
            && self.trigger < 0.15
            && self.grip < 0.35
            && self.stick.into_iter().all(|axis| axis.abs() < 0.15)
    }
}
#[derive(Clone, Copy, Default)]
pub(super) struct Hands {
    pub left: Hand,
    pub right: Hand,
}
impl Hands {
    pub fn valid(self) -> bool {
        self.left.valid() && self.right.valid()
    }
    fn neutral(self) -> bool {
        self.left.neutral() && self.right.neutral()
    }
    fn state(self) -> GamepadState {
        GamepadState {
            buttons: GamepadButtons {
                south: self.right.a,
                east: self.right.b,
                west: self.left.a,
                north: self.left.b,
                left_shoulder: self.left.trigger >= 0.5,
                right_shoulder: self.right.trigger >= 0.5,
                select: self.left.click,
                start: self.right.click,
                ..Default::default()
            },
            left: stick(self.left.stick),
            right: stick(self.right.stick),
            triggers: [trigger(self.left.trigger), trigger(self.right.trigger)],
            ..Default::default()
        }
    }
}
fn trigger(value: f32) -> u16 {
    (value.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
}
fn stick(value: [f32; 2]) -> [i16; 2] {
    // Radial deadzone retains diagonal direction and the full outer range.
    let length = value[0].hypot(value[1]);
    if length <= 0.15 {
        return [0; 2];
    }
    let scale = ((length - 0.15) / 0.85).min(1.0) / length;
    [
        (value[0] * scale * 32767.0).round() as i16,
        (-value[1] * scale * 32767.0).round() as i16,
    ]
}

struct Capture {
    controller: GamepadController,
    generation: u64,
    armed: bool,
    exit_started: Option<Instant>,
}
#[derive(Default)]
pub(super) struct Mode {
    capture: Option<Capture>,
    rearm: bool,
}
impl Mode {
    pub fn enter(&mut self, controller: GamepadController) -> bool {
        if self.capture.is_some() || self.rearm {
            return false;
        }
        let Some(generation) = controller.begin() else {
            return false;
        };
        self.capture = Some(Capture {
            controller,
            generation,
            armed: false,
            exit_started: None,
        });
        true
    }
    pub fn stop(&mut self) {
        if let Some(capture) = self.capture.take() {
            capture.controller.stop();
            self.rearm = true;
        }
    }
    pub fn active(&self) -> bool {
        self.capture.is_some()
    }
    /// True suppresses shell gestures/bindings, including the right-hand neutral
    /// frame that re-arms them after gameplay. While active, the caller may
    /// independently route the right-hand ray and grip to application mouse input.
    pub fn step(&mut self, hands: Option<Hands>, now: Instant) -> bool {
        let hands = hands.filter(|hands| hands.valid());
        let Some(capture) = self.capture.as_mut() else {
            let consumed = self.rearm;
            // Keeping the exit grip held must not postpone the right-hand ray.
            // The environment action separately requires left-grip release.
            if hands.is_some_and(|hands| hands.right.neutral()) {
                self.rearm = false;
            }
            return consumed;
        };
        let Some(hands) = hands else {
            self.stop();
            return true;
        };
        if hands.left.grip >= 0.75 {
            capture.exit_started.get_or_insert(now);
        } else if hands.left.grip < 0.35 {
            capture.exit_started = None;
        }
        if capture.exit_started.is_some_and(|started| {
            now.saturating_duration_since(started) >= Duration::from_millis(800)
        }) {
            self.stop();
            return true;
        }
        match capture.controller.mode() {
            GamepadMode::Pending(id) if id == capture.generation => {}
            GamepadMode::Active(id) if id == capture.generation => {
                capture.armed |= hands.neutral();
                let state = if capture.armed {
                    hands.state()
                } else {
                    GamepadState::default()
                };
                if !capture.controller.sample(id, state, now) {
                    self.stop();
                }
            }
            _ => self.stop(),
        }
        true
    }
}
impl Drop for Mode {
    fn drop(&mut self) {
        self.stop();
    }
}

