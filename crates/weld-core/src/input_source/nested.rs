//! Winit source for the backend-neutral raw input stream.

use std::collections::{VecDeque, vec_deque::Drain};

use tracing::trace;
use winit::{
    dpi::PhysicalPosition,
    event::{DeviceEvent, ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    platform::scancode::PhysicalKeyExtScancode,
};

use crate::input::{
    ButtonState, InputDelta, InputPosition, KeyboardKeyState, LinuxButtonCode, LinuxKeycode,
    RawScrollFrame, RawScrollPhase, RawScrollSource, RawSeatEvent, RawSeatEventKind,
    RelativeMotion,
};

#[derive(Default)]
pub struct NestedAdapter {
    events: VecDeque<RawSeatEvent>,
    pointer_position: Option<InputPosition>,
    active_scroll_axes: ActiveScrollAxes,
    pending_unaccelerated: Option<InputDelta>,
    relative_mode: bool,
}

impl NestedAdapter {
    pub fn has_pending(&self) -> bool {
        !self.events.is_empty()
    }

    pub fn drain(&mut self) -> Drain<'_, RawSeatEvent> {
        // Discard unmatched raw samples when a window-event batch is drained.
        // Raw-only pumps retain their sample for a following pointer frame.
        self.pending_unaccelerated = None;
        self.events.drain(..)
    }

    pub fn handle_device_event(&mut self, event: DeviceEvent, time: u32) {
        if let DeviceEvent::MouseMotion { delta: (x, y) } = event
            && self.pointer_position.is_some()
            && x.is_finite()
            && y.is_finite()
        {
            if self.relative_mode {
                if let Some(position) = self.pointer_position {
                    let delta = InputDelta::new(x, y);
                    self.events.push_back(RawSeatEvent::new(
                        RawSeatEventKind::PointerMotion {
                            position,
                            relative: Some(RelativeMotion {
                                delta,
                                unaccelerated: delta,
                                time_micros: u64::from(time) * 1000,
                            }),
                        },
                        time,
                    ));
                }
                return;
            }
            let pending = self
                .pending_unaccelerated
                .get_or_insert_with(InputDelta::default);
            pending.x += x;
            pending.y += y;
        }
    }

    pub(crate) fn set_relative_mode(&mut self, enabled: bool) {
        self.relative_mode = enabled;
        self.pending_unaccelerated = None;
    }

    pub(crate) fn warp(&mut self, position: InputPosition, time: u32) {
        self.pointer_position = Some(position);
        self.events.push_back(RawSeatEvent::new(
            RawSeatEventKind::PointerMotion {
                position,
                relative: None,
            },
            time,
        ));
    }

    pub fn handle_window_event(&mut self, event: WindowEvent, scale_factor: f64, time: u32) {
        match event {
            WindowEvent::Focused(false) => {
                self.relative_mode = false;
                self.pointer_position = None;
                self.pending_unaccelerated = None;
                self.cancel_active_scroll(time);
                self.events
                    .push_back(RawSeatEvent::new(RawSeatEventKind::HostFocusLost, time));
            }
            // Click-to-focus is deliberate: regaining host focus does not restore
            // the previously focused client automatically.
            WindowEvent::Focused(true) => {}
            WindowEvent::CursorMoved { position, .. } => {
                if self.relative_mode {
                    return;
                }
                let position = logical_input_position(position, scale_factor);
                // Winit retains raw device deltas but only exposes accelerated
                // motion as parent-transformed positions. Pair the raw sample
                // preceding this window event; absolute-only hosts use the
                // logical displacement for both fields.
                let unaccelerated = self.pending_unaccelerated.take();
                let relative = self.pointer_position.map(|previous| {
                    let delta = InputDelta::new(position.x - previous.x, position.y - previous.y);
                    RelativeMotion {
                        delta,
                        unaccelerated: unaccelerated.unwrap_or(delta),
                        time_micros: u64::from(time) * 1000,
                    }
                });
                self.pointer_position = Some(position);
                self.events.push_back(RawSeatEvent::new(
                    RawSeatEventKind::PointerMotion { position, relative },
                    time,
                ));
            }
            WindowEvent::CursorLeft { .. } => {
                self.pending_unaccelerated = None;
                let position = self.pointer_position.take().unwrap_or_default();
                self.cancel_active_scroll(time);
                self.events.push_back(RawSeatEvent::new(
                    RawSeatEventKind::PointerLeft { position },
                    time,
                ));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(button) = linux_button_code(button) {
                    self.events.push_back(RawSeatEvent::new(
                        RawSeatEventKind::PointerButton {
                            position: self.pointer_position,
                            button,
                            state: button_state(state),
                        },
                        time,
                    ));
                }
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                trace!(?delta, ?phase, "received nested host scroll");
                let axis = nested_axis(delta, phase, scale_factor, &mut self.active_scroll_axes);
                self.events.push_back(RawSeatEvent::new(
                    RawSeatEventKind::PointerAxis {
                        position: self.pointer_position,
                        axis,
                    },
                    time,
                ));
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } if !is_synthetic => {
                if let Some(keycode) = event.physical_key.to_scancode() {
                    self.events.push_back(RawSeatEvent::new(
                        RawSeatEventKind::Keyboard {
                            keycode: LinuxKeycode(keycode),
                            logical_key: Some(event.logical_key.clone()),
                            state: keyboard_state(event.state, event.repeat),
                        },
                        time,
                    ));
                }
            }
            _ => {}
        }
    }

    fn cancel_active_scroll(&mut self, time: u32) {
        if !self.active_scroll_axes.horizontal && !self.active_scroll_axes.vertical {
            return;
        }
        self.events.push_back(RawSeatEvent::new(
            RawSeatEventKind::PointerAxis {
                position: self.pointer_position,
                axis: RawScrollFrame::cancelled_finger(
                    self.active_scroll_axes.horizontal,
                    self.active_scroll_axes.vertical,
                ),
            },
            time,
        ));
        self.active_scroll_axes = ActiveScrollAxes::default();
    }
}

fn keyboard_state(state: ElementState, repeat: bool) -> KeyboardKeyState {
    match (state, repeat) {
        (ElementState::Pressed, true) => KeyboardKeyState::Repeated,
        (ElementState::Pressed, false) => KeyboardKeyState::Pressed,
        (ElementState::Released, _) => KeyboardKeyState::Released,
    }
}

const fn button_state(state: ElementState) -> ButtonState {
    match state {
        ElementState::Pressed => ButtonState::Pressed,
        ElementState::Released => ButtonState::Released,
    }
}

#[derive(Default)]
struct ActiveScrollAxes {
    horizontal: bool,
    vertical: bool,
}

const fn linux_button_code(button: MouseButton) -> Option<LinuxButtonCode> {
    match button {
        MouseButton::Left => Some(LinuxButtonCode(0x110)),
        MouseButton::Right => Some(LinuxButtonCode(0x111)),
        MouseButton::Middle => Some(LinuxButtonCode(0x112)),
        MouseButton::Forward => Some(LinuxButtonCode(0x114)),
        MouseButton::Back => Some(LinuxButtonCode(0x113)),
        MouseButton::Other(_) => None,
    }
}

fn nested_axis(
    delta: MouseScrollDelta,
    phase: TouchPhase,
    scale_factor: f64,
    active: &mut ActiveScrollAxes,
) -> RawScrollFrame {
    match delta {
        MouseScrollDelta::LineDelta(horizontal, vertical) => RawScrollFrame {
            source: RawScrollSource::Wheel,
            phase: RawScrollPhase::Moved,
            horizontal: -f64::from(horizontal) * 15.0,
            vertical: -f64::from(vertical) * 15.0,
            horizontal_v120: Some((-horizontal * 120.0) as i32),
            vertical_v120: Some((-vertical * 120.0) as i32),
            horizontal_stop: false,
            vertical_stop: false,
        },
        MouseScrollDelta::PixelDelta(delta) => {
            let horizontal = -delta.x / scale_factor;
            let vertical = -delta.y / scale_factor;
            let phase = raw_scroll_phase(phase);
            let ending = matches!(phase, RawScrollPhase::Ended | RawScrollPhase::Cancelled);
            let horizontal_stop = ending && active.horizontal;
            let vertical_stop = ending && active.vertical;
            if ending {
                *active = ActiveScrollAxes::default();
            } else {
                active.horizontal |= horizontal != 0.0;
                active.vertical |= vertical != 0.0;
            }
            RawScrollFrame {
                source: RawScrollSource::Finger,
                phase,
                horizontal,
                vertical,
                horizontal_v120: None,
                vertical_v120: None,
                horizontal_stop,
                vertical_stop,
            }
        }
    }
}

const fn raw_scroll_phase(phase: TouchPhase) -> RawScrollPhase {
    match phase {
        TouchPhase::Started => RawScrollPhase::Started,
        TouchPhase::Moved => RawScrollPhase::Moved,
        TouchPhase::Ended => RawScrollPhase::Ended,
        TouchPhase::Cancelled => RawScrollPhase::Cancelled,
    }
}

fn logical_input_position(position: PhysicalPosition<f64>, scale_factor: f64) -> InputPosition {
    InputPosition::new(position.x / scale_factor, position.y / scale_factor)
}
