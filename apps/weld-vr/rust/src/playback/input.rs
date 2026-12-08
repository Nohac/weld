//! Bounded main-thread input admission; the receiver thread owns ClientRuntime.
//! Reset is out-of-band so a full queue cannot strand a physical hold.
mod keys;

use std::{
    collections::{HashSet, VecDeque},
    sync::OnceLock,
    time::Instant,
};
use weld_client::{
    ButtonState, ClientCursor, ClientFocusRequest, ClientPointerRoute, ClientPointerRouteUpdate,
    ClientRequest, ClientRuntime, ClientSurfaceId, ClientSurfaceRequest, ClientSurfaceRequestKind,
    InputEventKind, InputPosition, KeyboardKeyState, LinuxButtonCode, LinuxKeycode, RawScrollFrame,
    RawScrollPhase, RawScrollSource, RuntimeInputEvent, RuntimeInputEventKind,
    SurfaceInputGeometry,
};

pub(super) use keys::physical_key;
const CAPACITY: usize = 128;
static INPUT_CLOCK: OnceLock<Instant> = OnceLock::new();

#[derive(Clone, Debug)]
pub(super) struct Target {
    pub epoch: u64,
    pub geometry: SurfaceInputGeometry,
}

#[derive(Clone, Debug)]
enum Action {
    Close(ClientSurfaceId),
    Configure(ClientSurfaceId, ClientSurfaceRequestKind),
    Pointer {
        route: Option<ClientPointerRoute>,
        position: InputPosition,
        event: Option<InputEventKind>,
        focus: bool,
    },
    Key {
        keycode: LinuxKeycode,
        state: KeyboardKeyState,
    },
}

#[derive(Clone, Debug)]
struct Message {
    epoch: u64,
    time: u32,
    action: Action,
}

pub(super) struct InputState {
    pub epoch: u64,
    queue: VecDeque<Message>,
    reset: Option<u32>,
    cached_pointer: Option<(ClientPointerRoute, InputPosition)>,
    keys: HashSet<LinuxKeycode>,
    buttons: HashSet<LinuxButtonCode>,
    suppressed_keys: HashSet<LinuxKeycode>,
    suppressed_buttons: HashSet<LinuxButtonCode>,
    keyboard_focus: bool,
    focused_surface: Option<ClientSurfaceId>,
    hidden: HashSet<ClientSurfaceId>,
    capture_route: Option<ClientPointerRoute>,
    cursor: ClientCursor,
    cursor_dirty: bool,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            epoch: 0,
            queue: VecDeque::with_capacity(CAPACITY),
            reset: None,
            cached_pointer: None,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            suppressed_keys: HashSet::new(),
            suppressed_buttons: HashSet::new(),
            keyboard_focus: false,
            focused_surface: None,
            hidden: HashSet::new(),
            capture_route: None,
            cursor: ClientCursor::default(),
            cursor_dirty: true,
        }
    }
}

impl InputState {
    fn time(&self) -> u32 {
        // Wayland timestamps wrap modulo 2^32 milliseconds. Queue order is
        // monotonic elapsed time; coalescing and reset always take the newest.
        INPUT_CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u32
    }
    pub fn reset(&mut self) {
        // Completed shell actions are not held input gestures. Focus
        // reconciliation must not erase an admitted close/resize/scale request.
        self.queue
            .retain(|message| matches!(message.action, Action::Close(_) | Action::Configure(..)));
        self.reset = Some(self.time());
        self.suppressed_keys.extend(self.keys.iter().copied());
        self.suppressed_buttons.extend(self.buttons.iter().copied());
        self.keyboard_focus = false;
        self.focused_surface = None;
        self.capture_route = None;
        self.cached_pointer = None;
        self.set_cursor(ClientCursor::default());
    }
    pub fn invalidate(&mut self) {
        self.hidden.clear();
        self.epoch = self.epoch.wrapping_add(1);
        self.reset();
    }
    pub fn remove_surface(&mut self, surface: ClientSurfaceId) {
        self.hidden.remove(&surface);
        if self.focused_surface == Some(surface)
            || self
                .capture_route
                .is_some_and(|route| route.surface == surface)
            || self
                .cached_pointer
                .is_some_and(|(route, _)| route.surface == surface)
        {
            self.reset();
        }
        self.queue.retain(|message| !matches!(&message.action, Action::Pointer { route: Some(route), .. } if route.surface == surface));
        self.queue.retain(
            |message| !matches!(&message.action, Action::Close(target) | Action::Configure(target, _) if *target == surface),
        );
    }
    pub fn captures(&self, geometry: &SurfaceInputGeometry) -> bool {
        self.capture_route.is_some_and(|route| {
            route.surface == geometry.surface
                && geometry
                    .inputs
                    .iter()
                    .any(|input| input.layer == route.layer)
        }) && self.has_admitted_buttons()
    }
    pub fn set_surface_visible(&mut self, surface: ClientSurfaceId, visible: bool) {
        if visible {
            self.hidden.remove(&surface);
        } else if !self.hidden.contains(&surface) {
            self.remove_surface(surface);
            self.hidden.insert(surface);
        }
    }
    pub fn surface_visible(&self, surface: ClientSurfaceId) -> bool {
        !self.hidden.contains(&surface)
    }
    pub fn is_focused(&self, target: &Target) -> bool {
        target.epoch == self.epoch
            && self.keyboard_focus
            && self.focused_surface == Some(target.geometry.surface)
            && self.surface_visible(target.geometry.surface)
    }
    fn enqueue(&mut self, action: Action) -> bool {
        let pointer = match &action {
            Action::Close(_) | Action::Configure(..) => self.cached_pointer,
            Action::Pointer {
                route, position, ..
            } => route.map(|route| (route, *position)),
            Action::Key { .. } => self.cached_pointer,
        };
        let message = Message {
            epoch: self.epoch,
            time: self.time(),
            action,
        };
        if let Action::Pointer {
            route,
            event: None,
            focus: false,
            ..
        } = &message.action
            && let Some(last) = self.queue.back_mut()
            && last.epoch == message.epoch
            && matches!(&last.action, Action::Pointer { route: old, event: None, focus: false, .. } if old == route)
        {
            *last = message;
            self.cached_pointer = pointer;
            return true;
        }
        if self.queue.len() == CAPACITY {
            self.reset();
            return false;
        }
        self.queue.push_back(message);
        self.cached_pointer = pointer;
        true
    }
    pub fn key(&mut self, keycode: LinuxKeycode, state: KeyboardKeyState) -> bool {
        match state {
            KeyboardKeyState::Pressed => {
                if !self.keys.insert(keycode) {
                    return false;
                }
                if !self.keyboard_focus {
                    self.suppressed_keys.insert(keycode);
                    return false;
                }
            }
            KeyboardKeyState::Released => {
                let held = self.keys.remove(&keycode);
                if self.suppressed_keys.remove(&keycode) || !held {
                    return false;
                }
            }
            KeyboardKeyState::Repeated => {
                if !self.keys.contains(&keycode)
                    || self.suppressed_keys.contains(&keycode)
                    || !self.keyboard_focus
                {
                    return false;
                }
            }
        }
        self.enqueue(Action::Key { keycode, state })
    }
    /// Button indices and wheel directions are Godot's scalar input contract.
    pub fn pointer(
        &mut self,
        target: Option<&Target>,
        rectangle: [f64; 4],
        position: InputPosition,
        button_index: i64,
        pressed: bool,
    ) -> bool {
        if !position.x.is_finite() || !position.y.is_finite() {
            return false;
        }
        let hit = target
            .filter(|target| {
                target.epoch == self.epoch && self.surface_visible(target.geometry.surface)
            })
            .and_then(|target| target.geometry.pointer_route(rectangle, position));
        let route = self.capture_route.or(hit);
        if button_index == 0 {
            self.enqueue(Action::Pointer {
                route,
                position,
                event: None,
                focus: false,
            });
            return route.is_some() || self.has_admitted_buttons();
        }
        if (4..=7).contains(&button_index) {
            return self.wheel(route, position, button_index, pressed);
        }
        let button = LinuxButtonCode(match button_index {
            1 => 0x110,
            2 => 0x111,
            3 => 0x112,
            8 => 0x113,
            9 => 0x114,
            _ => return false,
        });
        if pressed {
            if !self.buttons.insert(button) {
                return false;
            }
            if route.is_none() {
                self.reset();
                return false;
            }
            self.keyboard_focus = true;
            self.focused_surface = route.map(|route| route.surface);
            if self.capture_route.is_none() {
                self.capture_route = route;
            }
        } else {
            let held = self.buttons.remove(&button);
            let suppressed = self.suppressed_buttons.remove(&button);
            if !self.has_admitted_buttons() {
                self.capture_route = None;
            }
            if suppressed || !held {
                return false;
            }
        }
        let route = if !pressed && !self.has_admitted_buttons() {
            hit
        } else {
            route
        };
        self.enqueue(Action::Pointer {
            route,
            position,
            focus: pressed,
            event: Some(InputEventKind::PointerButton {
                position: Some(position),
                button,
                state: if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
            }),
        })
    }
    fn has_admitted_buttons(&self) -> bool {
        self.buttons
            .iter()
            .any(|button| !self.suppressed_buttons.contains(button))
    }
    /// Discrete wheel ticks keep their last admitted hover/capture route while
    /// rendering binds a new frame. Never consult that pending frame's geometry.
    pub fn during_bind(&mut self, button: i64, pressed: bool) -> bool {
        if !(4..=7).contains(&button) {
            return false;
        }
        let Some((route, position)) = self.cached_pointer else {
            return false;
        };
        self.wheel(Some(route), position, button, pressed)
    }
    fn wheel(
        &mut self,
        route: Option<ClientPointerRoute>,
        position: InputPosition,
        button: i64,
        pressed: bool,
    ) -> bool {
        if !pressed || route.is_none() {
            return false;
        }
        let vertical = match button {
            4 => -1,
            5 => 1,
            _ => 0,
        };
        let horizontal = match button {
            6 => -1,
            7 => 1,
            _ => 0,
        };
        self.enqueue(Action::Pointer {
            route,
            position,
            focus: false,
            event: Some(InputEventKind::PointerAxis {
                position: Some(position),
                axis: RawScrollFrame {
                    source: RawScrollSource::Wheel,
                    phase: RawScrollPhase::Moved,
                    horizontal: f64::from(horizontal) * 15.0,
                    vertical: f64::from(vertical) * 15.0,
                    horizontal_v120: (horizontal != 0).then_some(horizontal * 120),
                    vertical_v120: (vertical != 0).then_some(vertical * 120),
                    horizontal_stop: false,
                    vertical_stop: false,
                },
            }),
        })
    }
    pub fn close(&mut self, target: &Target) -> bool {
        target.epoch == self.epoch
            && self.surface_visible(target.geometry.surface)
            && self.enqueue(Action::Close(target.geometry.surface))
    }
    pub fn configure(&mut self, target: &Target, kind: ClientSurfaceRequestKind) -> bool {
        target.epoch == self.epoch
            && self.surface_visible(target.geometry.surface)
            && self.enqueue(Action::Configure(target.geometry.surface, kind))
    }
    pub fn scroll(&mut self, amount: f64) -> bool {
        let Some((route, position)) = self.cached_pointer else {
            return false;
        };
        if !amount.is_finite() || amount.abs() > 40.0 || !self.surface_visible(route.surface) {
            return false;
        }
        self.enqueue(Action::Pointer {
            route: Some(route),
            position,
            focus: false,
            event: Some(InputEventKind::PointerAxis {
                position: Some(position),
                axis: RawScrollFrame {
                    source: RawScrollSource::Continuous,
                    phase: if amount == 0.0 {
                        RawScrollPhase::Ended
                    } else {
                        RawScrollPhase::Moved
                    },
                    horizontal: 0.0,
                    vertical: amount,
                    horizontal_v120: None,
                    vertical_v120: None,
                    horizontal_stop: false,
                    vertical_stop: amount == 0.0,
                },
            }),
        })
    }
    pub fn set_cursor(&mut self, cursor: ClientCursor) {
        if self.cursor != cursor {
            self.cursor = cursor;
            self.cursor_dirty = true;
        }
    }
    pub fn take_cursor(&mut self) -> Option<ClientCursor> {
        if !std::mem::take(&mut self.cursor_dirty) {
            return None;
        }
        Some(self.cursor.clone())
    }
}

/// No mailbox lock is held while adapter callbacks run.
pub(super) fn service(shared: &super::Shared, runtime: &mut ClientRuntime) {
    let (reset, messages, epoch) = {
        let mut input = super::lock(&shared.session.input);
        (
            input.reset.take(),
            input.queue.drain(..).collect::<Vec<_>>(),
            input.epoch,
        )
    };
    if let Some(time) = reset {
        runtime.host_focus_lost(time);
    }
    for message in messages {
        if message.epoch != epoch {
            continue;
        }
        match message.action {
            Action::Configure(surface, kind) => {
                runtime.apply_request(ClientRequest::Surface(ClientSurfaceRequest {
                    surface,
                    kind,
                }));
            }
            Action::Close(surface) => {
                runtime.apply_request(ClientRequest::Surface(ClientSurfaceRequest {
                    surface,
                    kind: ClientSurfaceRequestKind::Close,
                }));
            }
            Action::Pointer {
                route,
                position,
                event,
                focus,
            } => {
                runtime.publish_pointer_route(ClientPointerRouteUpdate {
                    route,
                    position,
                    time: message.time,
                });
                if focus && let Some(route) = route {
                    runtime.apply_request(ClientRequest::Focus(ClientFocusRequest {
                        source: route.surface.source(),
                        surface: Some(route.surface),
                    }));
                }
                if let Some(event) = event {
                    runtime.dispatch_unconsumed_input(RuntimeInputEvent::new(
                        RuntimeInputEventKind::Input(event),
                        message.time,
                    ));
                }
            }
            Action::Key { keycode, state } => {
                runtime.dispatch_unconsumed_input(RuntimeInputEvent::new(
                    RuntimeInputEventKind::Input(InputEventKind::Keyboard { keycode, state }),
                    message.time,
                ));
            }
        }
    }
    super::lock(&shared.session.input).set_cursor(
        runtime
            .pointer_cursor()
            .map_or_else(ClientCursor::default, |(_, cursor)| cursor),
    );
}

