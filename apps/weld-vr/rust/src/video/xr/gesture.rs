//! A shell gesture owns its press through release, independent of ray hover.
use super::geometry;
use super::{Sample, alive, controls::Part};
use crate::video::sizing::{Corner, centered_resize};
use crate::video::workspace::WeldSurface;
use godot::classes::QuadMesh;
use godot::prelude::*;

struct Hold {
    surface: Gd<WeldSurface>,
    token: (u64, u64),
    workspace_anchor: (Vector3, Vector3),
    kind: Kind,
}
enum Kind {
    Drag { anchor: DragAnchor, grip: bool },
    Close,
    Gamepad,
    Resize(ResizeAnchor),
    Scale(bool),
}

struct ResizeAnchor {
    plane: geometry::Panel,
    start: Vector2,
    size: Vector2,
    corner: Corner,
    stereo: bool,
}
impl ResizeAnchor {
    fn new(sample: &Sample, aim: Transform3D, corner: Corner, stereo: bool) -> Option<Self> {
        let size = sample
            .panel
            .get_mesh()?
            .try_cast::<QuadMesh>()
            .ok()?
            .get_size();
        let plane = geometry::Panel::new(
            sample.panel.get_global_transform(),
            Vector3::ZERO,
            size,
            size,
        )?;
        let start = plane.project(aim)?.pixels;
        Some(Self {
            plane,
            start,
            size,
            corner,
            stereo,
        })
    }
    fn size(&self, aim: Transform3D) -> Option<Vector2> {
        Some(centered_resize(
            self.size,
            self.plane.project(aim)?.pixels - self.start,
            self.corner,
            self.stereo,
        ))
    }
}

#[derive(Clone, Copy)]
struct DragAnchor {
    position: Vector3,
}
impl DragAnchor {
    fn new(aim: Transform3D, panel: Transform3D) -> Self {
        Self {
            position: aim.affine_inverse() * panel.origin,
        }
    }
    fn pose(self, aim: Transform3D) -> Transform3D {
        // Translation includes manual pushing/pulling. The window placement
        // policy owns orientation, so controller roll cannot tilt the window.
        Transform3D::new(Basis::IDENTITY, aim * self.position)
    }
}
#[derive(Default)]
pub(super) struct Gesture {
    hold: Option<Hold>,
    buttons: Buttons,
    gamepad_clicked: bool,
}
#[derive(Default)]
struct Buttons {
    armed: bool,
    a_down: bool,
    grip_down: bool,
}
impl Buttons {
    fn step(&mut self, a: bool, grip: f32) -> (bool, bool) {
        if !self.armed {
            self.a_down = a;
            self.grip_down = grip > 0.35;
            self.armed = true;
            return (false, false);
        }
        let grip = grip >= if self.grip_down { 0.35 } else { 0.75 };
        let edges = (a && !self.a_down, grip && !self.grip_down);
        self.a_down = a;
        self.grip_down = grip;
        edges
    }
}
impl Gesture {
    pub fn discard_deleted_target(&mut self) {
        if self
            .hold
            .as_ref()
            .is_some_and(|hold| !alive(&hold.surface.bind().player))
        {
            self.reset();
        }
    }
    pub fn take_gamepad_click(&mut self) -> bool {
        std::mem::take(&mut self.gamepad_clicked)
    }
    pub fn reset(&mut self) {
        if let Some(hold) = &mut self.hold {
            hold.surface.bind_mut().cancel_resize();
        }
        *self = Self::default();
    }
    pub fn owns(&self, sample: &Sample) -> bool {
        self.hold.as_ref().is_some_and(|hold| {
            sample.surface.as_ref() == Some(&hold.surface) && hold.token == sample.token
        })
    }
    pub fn active(&self) -> bool {
        self.hold.is_some()
    }
    pub fn step(&mut self, sample: &Sample, aim: Transform3D) -> bool {
        let a = sample.analog[0] > 0.5;
        let (new_a, new_grip) = self.buttons.step(a, sample.grip);
        let grip = self.buttons.grip_down;
        if let Some(mut hold) = self.hold.take() {
            if hold.token != sample.token
                || sample.surface.as_ref() != Some(&hold.surface)
                || hold.workspace_anchor != hold.surface.bind().workspace_anchor()
            {
                hold.surface.bind_mut().cancel_resize();
                self.buttons = Buttons::default();
                return true;
            }
            let held = match &hold.kind {
                Kind::Drag {
                    anchor,
                    grip: by_grip,
                } => {
                    let held = if *by_grip { grip } else { a };
                    if held && aim.is_finite() {
                        hold.surface.bind_mut().move_to(anchor.pose(aim));
                    }
                    held
                }
                Kind::Close => {
                    if !a
                        && sample.chrome == Some(Part::Close)
                        && let Some(controller) = hold.surface.bind().player.bind().xr_controller()
                    {
                        controller.close_window();
                    }
                    a
                }
                Kind::Gamepad => {
                    self.gamepad_clicked = !a && sample.chrome == Some(Part::Gamepad);
                    a
                }
                Kind::Resize(anchor) => {
                    if let Some(size) = anchor.size(aim) {
                        hold.surface.bind_mut().preview_resize(size);
                    }
                    if !a {
                        hold.surface.bind_mut().finish_resize();
                    }
                    a
                }
                Kind::Scale(increase) => {
                    let part = if *increase {
                        Part::LargerUi
                    } else {
                        Part::SmallerUi
                    };
                    if !a && sample.chrome == Some(part) {
                        hold.surface.bind_mut().change_application_scale(*increase);
                    }
                    a
                }
            };
            if held {
                self.hold = Some(hold);
            }
            return true;
        }
        let Some(surface) = sample
            .surface
            .as_ref()
            .filter(|surface| surface.bind().movable())
        else {
            return false;
        };
        let kind = if new_grip && (sample.hit || sample.chrome.is_some()) {
            Some(Kind::Drag {
                anchor: DragAnchor::new(aim, sample.panel.get_global_transform()),
                grip: true,
            })
        } else if new_a {
            match sample.chrome {
                Some(Part::Drag) => Some(Kind::Drag {
                    anchor: DragAnchor::new(aim, sample.panel.get_global_transform()),
                    grip: false,
                }),
                Some(Part::Close) => Some(Kind::Close),
                Some(Part::Gamepad) => Some(Kind::Gamepad),
                Some(Part::SmallerUi) => Some(Kind::Scale(false)),
                Some(Part::LargerUi) => Some(Kind::Scale(true)),
                Some(Part::Resize(corner)) => {
                    let stereo = surface.bind().is_stereo();
                    ResizeAnchor::new(sample, aim, corner, stereo)
                        .filter(|_| surface.clone().bind_mut().begin_resize())
                        .map(Kind::Resize)
                }
                None => None,
            }
        } else {
            None
        };
        if let Some(kind) = kind {
            self.hold = Some(Hold {
                surface: surface.clone(),
                token: sample.token,
                workspace_anchor: surface.bind().workspace_anchor(),
                kind,
            });
            return true;
        }
        sample.chrome.is_some()
    }
}

