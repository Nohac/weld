//! Validated input sequences and bounded, deadline-paced execution plans.

mod wire;

use crate::{
    Easing, InputReceipt, Operation,
    pointer::{PointerAction, validate_button, validate_scroll},
};
use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    time::Duration,
};
use weld_client::{LinuxKeycode, TextInput};

/// Named key transition within a sequence. Held keys must be released in that sequence.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KeyState {
    #[default]
    Press,
    Down,
    Up,
}

/// An XKB key name or a Linux evdev keycode.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum InputKey {
    Name(String),
    Code(u32),
}

impl From<&str> for InputKey {
    fn from(name: &str) -> Self {
        Self::Name(name.into())
    }
}

impl From<String> for InputKey {
    fn from(name: String) -> Self {
        Self::Name(name)
    }
}

impl InputKey {
    fn validate(&self, names: &mut Vec<String>) -> Result<()> {
        match self {
            Self::Name(name) => {
                ensure!(
                    !name.is_empty() && name.len() <= 64 && !name.contains('\0'),
                    "invalid key name"
                );
                names.push(name.clone());
            }
            Self::Code(code) => ensure!((1..=767).contains(code), "invalid Linux keycode"),
        }
        Ok(())
    }

    fn resolve(self, codes: &mut impl Iterator<Item = LinuxKeycode>) -> Result<u32> {
        match self {
            Self::Name(_) => Ok(codes.next().context("missing resolved key")?.0),
            Self::Code(code) => Ok(code),
        }
    }
}

/// Compact keyboard, pointer and timing actions in window-local logical coordinates.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(from = "wire::Action", into = "wire::Action")]
pub enum InputAction {
    Text(String),
    Keys {
        keys: Vec<InputKey>,
        state: KeyState,
        /// Pause after this action, overriding the global key interval.
        delay_ms: Option<u32>,
        /// Duration between press and release; valid for `press` actions.
        hold_ms: Option<u32>,
    },
    Wait {
        wait_ms: u32,
    },
    /// Wait until this offset from sequence/recording start.
    At {
        at_ms: u32,
    },
    /// Move from the preceding remote pointer position; zero duration jumps directly.
    Move {
        x: f64,
        y: f64,
        duration_ms: u32,
        easing: Easing,
    },
    Click {
        button: u32,
        count: u32,
        interval_ms: u32,
    },
    Scroll {
        horizontal: f64,
        vertical: f64,
        wheel: bool,
        count: u32,
        interval_ms: u32,
    },
    Button {
        button: u32,
        pressed: bool,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct InputSequenceOptions {
    /// Permit newly pressed keys/buttons to remain held until a later input call.
    #[serde(default)]
    pub keep_pressed: bool,
    pub actions: Vec<InputAction>,
    #[serde(default)]
    pub typing_interval_ms: u32,
    #[serde(default)]
    pub key_interval_ms: u32,
    #[serde(default)]
    pub key_hold_ms: u32,
}

impl std::str::FromStr for InputSequenceOptions {
    type Err = serde_json::Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(value)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct RecordedInput {
    pub recording: weld_recording::Info,
    pub input: InputSequenceResult,
}

impl std::fmt::Display for RecordedInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; {}", self.recording, self.input)
    }
}

impl std::str::FromStr for InputAction {
    type Err = serde_json::Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(value)
    }
}

/// Progress counts native effects acknowledged by the relay. Application processing follows.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct InputSequenceResult {
    pub completed_actions: usize,
    pub typed_characters: usize,
    pub complete: bool,
    pub receipt: Option<InputReceipt>,
    pub error: Option<String>,
    /// A dispatched step may have taken effect beyond the reported completed prefix.
    pub in_flight: bool,
    /// Acknowledged completion offset for each completed row, on the recording clock when combined.
    pub action_times_ms: Vec<u64>,
}

impl std::fmt::Display for InputSequenceResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} actions; {} characters; complete={}",
            self.completed_actions, self.typed_characters, self.complete
        )
    }
}

pub(crate) struct Plan {
    actions: Vec<InputAction>,
    pub names: Vec<String>,
    interval: Duration,
    key_interval_ms: u32,
    key_hold_ms: u32,
    pub has_text: bool,
    initial_keys: HashSet<u32>,
    initial_buttons: HashSet<u32>,
    keep_pressed: bool,
    pub duration: Duration,
}

pub(crate) enum Step {
    Input(InputStep),
    Wait(Duration),
    At(Duration),
    Move {
        x: f64,
        y: f64,
        duration: Duration,
        easing: Easing,
    },
    AtPointer {
        action: PointerAction,
        ends_action: bool,
        delay_after: Duration,
    },
}

pub(crate) struct InputStep {
    pub operation: Operation,
    pub ends_action: bool,
    pub characters: usize,
    pub delay_after: Duration,
}

impl Plan {
    pub fn new(
        actions: Vec<InputAction>,
        typing_interval_ms: u32,
        key_interval_ms: u32,
        key_hold_ms: u32,
    ) -> Result<Self> {
        ensure!(
            !actions.is_empty() && actions.len() <= 64,
            "input needs 1 to 64 actions"
        );
        ensure!(
            typing_interval_ms <= 1000,
            "typing_interval_ms must be between 0 and 1000"
        );
        ensure!(
            key_interval_ms <= 1000,
            "key_interval_ms must be between 0 and 1000"
        );
        ensure!(
            key_hold_ms <= 1000,
            "key_hold_ms must be between 0 and 1000"
        );
        let mut names = Vec::new();
        let mut bytes = 0;
        let mut duration_ms = 0u64;
        let mut has_text = false;
        for action in &actions {
            let keys = match action {
                InputAction::Text(text) => {
                    TextInput::try_from(text.clone()).map_err(anyhow::Error::msg)?;
                    bytes += text.len();
                    duration_ms += text.chars().count().saturating_sub(1) as u64
                        * u64::from(typing_interval_ms);
                    has_text = true;
                    continue;
                }
                InputAction::Keys {
                    keys,
                    state,
                    delay_ms,
                    hold_ms,
                } => {
                    ensure!(
                        !keys.is_empty() && keys.len() <= 16,
                        "key action needs 1 to 16 keys"
                    );
                    duration_ms += u64::from(delay_ms.unwrap_or(key_interval_ms));
                    if matches!(state, KeyState::Press) {
                        duration_ms += u64::from(hold_ms.unwrap_or(key_hold_ms));
                    } else {
                        ensure!(hold_ms.is_none(), "hold_ms requires a complete keypress");
                    }
                    keys.as_slice()
                }
                InputAction::Wait { wait_ms } => {
                    duration_ms += u64::from(*wait_ms);
                    continue;
                }
                InputAction::At { at_ms } => {
                    ensure!(
                        u64::from(*at_ms) >= duration_ms,
                        "absolute offset precedes the planned completion of earlier actions"
                    );
                    duration_ms = u64::from(*at_ms);
                    continue;
                }
                InputAction::Move {
                    x,
                    y,
                    duration_ms: movement,
                    ..
                } => {
                    ensure!(
                        x.is_finite() && y.is_finite() && *x >= 0. && *y >= 0.,
                        "invalid pointer position"
                    );
                    duration_ms += u64::from(*movement);
                    continue;
                }
                InputAction::Click {
                    button,
                    count,
                    interval_ms,
                } => {
                    validate_button(*button)?;
                    duration_ms += repeat_duration(*count, *interval_ms)?;
                    continue;
                }
                InputAction::Scroll {
                    horizontal,
                    vertical,
                    count,
                    interval_ms,
                    ..
                } => {
                    validate_scroll(*horizontal, *vertical)?;
                    duration_ms += repeat_duration(*count, *interval_ms)?;
                    continue;
                }
                InputAction::Button { button, .. } => {
                    validate_button(*button)?;
                    continue;
                }
            };
            for key in keys {
                key.validate(&mut names)?;
            }
        }
        ensure!(
            bytes <= TextInput::MAX_BYTES,
            "combined text exceeds 4096 UTF-8 bytes"
        );
        ensure!(
            duration_ms <= 25_000,
            "planned input duration exceeds 25 seconds; split the sequence or reduce the delays"
        );
        Ok(Self {
            actions,
            names,
            interval: Duration::from_millis(u64::from(typing_interval_ms)),
            key_interval_ms,
            key_hold_ms,
            has_text,
            initial_keys: HashSet::new(),
            initial_buttons: HashSet::new(),
            keep_pressed: false,
            duration: Duration::from_millis(duration_ms),
        })
    }

    pub fn continuing(
        mut self,
        keys: HashSet<u32>,
        buttons: HashSet<u32>,
        keep_pressed: bool,
    ) -> Self {
        self.initial_keys = keys;
        self.initial_buttons = buttons;
        self.keep_pressed = keep_pressed;
        self
    }

    pub fn resolve(self, codes: Vec<LinuxKeycode>) -> Result<VecDeque<Step>> {
        ensure!(
            codes.len() == self.names.len(),
            "incomplete keyboard resolution"
        );
        ensure!(
            codes.iter().all(|key| (1..=767).contains(&key.0)),
            "keyboard resolution returned an invalid keycode"
        );
        let mut codes = codes.into_iter();
        let mut steps = VecDeque::new();
        let mut held = self.initial_keys.clone();
        let mut buttons = self.initial_buttons.clone();
        for action in self.actions {
            if matches!(action, InputAction::Text(_)) {
                ensure!(held.is_empty(), "release sequence keys before typing text");
            }
            match action {
                InputAction::Text(text) if self.interval.is_zero() => {
                    steps.push_back(Step::Input(InputStep {
                        characters: text.chars().count(),
                        operation: Operation::TypeText { text },
                        ends_action: true,
                        delay_after: Duration::ZERO,
                    }))
                }
                InputAction::Text(text) => {
                    let mut chars = text.chars().peekable();
                    while let Some(character) = chars.next() {
                        let ends_action = chars.peek().is_none();
                        steps.push_back(Step::Input(InputStep {
                            operation: Operation::TypeText {
                                text: character.to_string(),
                            },
                            characters: 1,
                            ends_action,
                            delay_after: if ends_action {
                                Duration::ZERO
                            } else {
                                self.interval
                            },
                        }));
                    }
                }
                InputAction::Keys {
                    keys,
                    state,
                    delay_ms,
                    hold_ms,
                } => {
                    let keycodes = keys
                        .into_iter()
                        .map(|key| key.resolve(&mut codes))
                        .collect::<Result<Vec<_>>>()?;
                    ensure!(
                        keycodes.iter().copied().collect::<HashSet<_>>().len() == keycodes.len(),
                        "key action resolves to duplicate keys"
                    );
                    let delay_ms = delay_ms.unwrap_or(self.key_interval_ms);
                    let operation = match state {
                        KeyState::Press => {
                            ensure!(
                                keycodes.iter().all(|key| !held.contains(key)),
                                "keypress key is already held"
                            );
                            push_press(
                                &mut steps,
                                keycodes,
                                hold_ms.unwrap_or(self.key_hold_ms),
                                delay_ms,
                            );
                            continue;
                        }
                        KeyState::Down => {
                            for key in &keycodes {
                                ensure!(held.insert(*key), "key is already held");
                            }
                            Operation::Keys {
                                keycodes,
                                pressed: true,
                            }
                        }
                        KeyState::Up => {
                            for key in &keycodes {
                                ensure!(held.remove(key), "key up has no matching key down");
                            }
                            Operation::Keys {
                                keycodes,
                                pressed: false,
                            }
                        }
                    };
                    steps.push_back(Step::Input(InputStep {
                        operation,
                        ends_action: true,
                        characters: 0,
                        delay_after: Duration::from_millis(u64::from(delay_ms)),
                    }));
                }
                InputAction::Wait { wait_ms } => {
                    steps.push_back(Step::Wait(Duration::from_millis(u64::from(wait_ms))))
                }
                InputAction::At { at_ms } => {
                    steps.push_back(Step::At(Duration::from_millis(u64::from(at_ms))))
                }
                InputAction::Move {
                    x,
                    y,
                    duration_ms,
                    easing,
                } => steps.push_back(Step::Move {
                    x,
                    y,
                    duration: Duration::from_millis(u64::from(duration_ms)),
                    easing,
                }),
                InputAction::Click {
                    button,
                    count,
                    interval_ms,
                } => {
                    ensure!(!buttons.contains(&button), "click button is already held");
                    for index in 0..count {
                        push_pointer(
                            &mut steps,
                            PointerAction::Click(button),
                            index + 1 == count,
                            interval_ms,
                        );
                    }
                }
                InputAction::Scroll {
                    horizontal,
                    vertical,
                    wheel,
                    count,
                    interval_ms,
                } => {
                    for index in 0..count {
                        push_pointer(
                            &mut steps,
                            PointerAction::Scroll {
                                horizontal,
                                vertical,
                                wheel,
                            },
                            index + 1 == count,
                            interval_ms,
                        );
                    }
                }
                InputAction::Button { button, pressed } => {
                    ensure!(
                        if pressed {
                            buttons.insert(button)
                        } else {
                            buttons.remove(&button)
                        },
                        "pointer buttons must have balanced, distinct down/up transitions"
                    );
                    steps.push_back(Step::Input(InputStep {
                        operation: Operation::Button { button, pressed },
                        ends_action: true,
                        characters: 0,
                        delay_after: Duration::ZERO,
                    }));
                }
            }
        }
        ensure!(
            steps.len() <= 4096,
            "input expands beyond 4096 steps; split the sequence"
        );
        ensure!(
            self.keep_pressed || held.is_subset(&self.initial_keys),
            "sequence ends with newly held keys; release them or set keep_pressed=true"
        );
        ensure!(
            self.keep_pressed || buttons.is_subset(&self.initial_buttons),
            "sequence ends with newly held pointer buttons; release them or set keep_pressed=true"
        );
        Ok(steps)
    }
}

fn repeat_duration(count: u32, interval_ms: u32) -> Result<u64> {
    ensure!((1..=1000).contains(&count), "count must be 1..1000");
    ensure!(interval_ms <= 25_000, "interval_ms must be 0..25000");
    Ok(u64::from(count - 1) * u64::from(interval_ms))
}

fn push_pointer(
    steps: &mut VecDeque<Step>,
    action: PointerAction,
    ends_action: bool,
    interval_ms: u32,
) {
    steps.push_back(Step::AtPointer {
        action,
        ends_action,
        delay_after: if ends_action {
            Duration::ZERO
        } else {
            Duration::from_millis(u64::from(interval_ms))
        },
    });
}

fn push_press(steps: &mut VecDeque<Step>, keys: Vec<u32>, hold_ms: u32, delay_ms: u32) {
    let delay = Duration::from_millis(u64::from(delay_ms));
    if hold_ms == 0 {
        steps.push_back(Step::Input(InputStep {
            operation: Operation::Chord { keycodes: keys },
            ends_action: true,
            characters: 0,
            delay_after: delay,
        }));
        return;
    }
    steps.push_back(Step::Input(InputStep {
        operation: Operation::Keys {
            keycodes: keys.clone(),
            pressed: true,
        },
        ends_action: false,
        characters: 0,
        delay_after: Duration::from_millis(u64::from(hold_ms)),
    }));
    steps.push_back(Step::Input(InputStep {
        operation: Operation::Keys {
            keycodes: keys.into_iter().rev().collect(),
            pressed: false,
        },
        ends_action: true,
        characters: 0,
        delay_after: delay,
    }));
}

#[cfg(test)]
#[path = "sequence_tests.rs"]
mod tests;
