//! Pinned spherical workspace placement. Head tracking only establishes a new
//! anchor on recenter; moving a window changes its own radius and direction.
use godot::{classes::IRefCounted, prelude::*};

const MIN_RADIUS: f32 = 0.6;
const MAX_RADIUS: f32 = 5.0;
const BACKWARD_SLANT_DEGREES: f32 = 6.0;
const BACKWARD_SLANT_FADE_DEGREES: f32 = 15.0;
const ORIENTATION_PIVOT_BEHIND: f32 = 0.5;

/// User placement relative to the layout parent. Unmoved dialogs/popups retain
/// application placement; moved windows face the pinned center. Child layers
/// inherit the resulting transform without independently facing the center.
#[derive(Default)]
pub(super) struct Placement {
    base: Transform3D,
    offset: Transform3D,
    center: Vector3,
    orientation_pivot: Vector3,
    moved: bool,
}
impl Placement {
    pub fn anchor(&self) -> (Vector3, Vector3) {
        (self.center, self.orientation_pivot)
    }
    pub fn apply(
        &mut self,
        base: Transform3D,
        center: Vector3,
        orientation_pivot: Vector3,
    ) -> Transform3D {
        self.base = base;
        self.center = center;
        self.orientation_pivot = orientation_pivot;
        let placed = base * self.offset;
        if self.moved {
            facing_center(center, orientation_pivot, placed.origin).unwrap_or(placed)
        } else {
            placed
        }
    }
    pub fn move_to(&mut self, world: Transform3D) {
        if !self.base.is_finite() || self.base.basis.determinant().abs() < 1e-6 {
            return;
        }
        if let Some(world) = facing_center(self.center, self.orientation_pivot, world.origin) {
            self.offset = self.base.affine_inverse() * world;
            self.moved = true;
        }
    }
}

/// Face the rear pivot horizontally but use head-centered elevation vertically.
/// The eye-level backslant fades above the horizon; it must not keep raised
/// windows leaning away from the user. Never inherit wrist roll.
/// Reach and placement bounds remain relative to the actual workspace center.
pub(super) fn facing_center(
    center: Vector3,
    pivot: Vector3,
    position: Vector3,
) -> Option<Transform3D> {
    if !center.is_finite() || !pivot.is_finite() || !position.is_finite() {
        return None;
    }
    let offset = position - center;
    let radius = offset.length();
    if !radius.is_finite() || radius < 1e-6 {
        return None;
    }
    let elevation = (offset.y / radius)
        .clamp(-1.0, 1.0)
        .asin()
        .clamp(-85.0_f32.to_radians(), 85.0_f32.to_radians());
    let horizontal = Vector3::new(offset.x, 0.0, offset.z);
    let horizontal = if horizontal.length_squared() > 1e-8 {
        horizontal.normalized()
    } else {
        Vector3::FORWARD
    };
    let outward = horizontal * elevation.cos() + Vector3::UP * elevation.sin();
    let position = center + outward * radius.clamp(MIN_RADIUS, MAX_RADIUS);
    let facing = position - pivot;
    let facing_radius = facing.length();
    if !facing_radius.is_finite() || facing_radius < 1e-6 {
        return None;
    }
    let facing_horizontal = Vector3::new(facing.x, 0.0, facing.z);
    let facing_horizontal = if facing_horizontal.length_squared() > 1e-8 {
        facing_horizontal.normalized()
    } else {
        horizontal
    };
    // Separate the axes: the rear pivot softens yaw, not vertical curvature.
    let progress = (elevation / BACKWARD_SLANT_FADE_DEGREES.to_radians()).clamp(0.0, 1.0);
    let fade = progress * progress * (3.0 - 2.0 * progress);
    let pitch = (elevation - BACKWARD_SLANT_DEGREES.to_radians() * (1.0 - fade))
        .clamp(-85.0_f32.to_radians(), 85.0_f32.to_radians());
    let z = -facing_horizontal * pitch.cos() - Vector3::UP * pitch.sin();
    let x = Vector3::UP.cross(z).normalized();
    let y = z.cross(x);
    Some(Transform3D::new(Basis::from_cols(x, y, z), position))
}

#[derive(Clone, Copy)]
struct Anchor {
    world: Transform3D,
    radius: f32,
}
impl Anchor {
    fn orientation_pivot(self) -> Vector3 {
        self.world.origin + self.world.basis.col_c() * ORIENTATION_PIVOT_BEHIND
    }
    fn new(head: Transform3D, radius: f32) -> Option<Self> {
        if !head.is_finite() || !radius.is_finite() {
            return None;
        }
        let forward = -head.basis.col_c();
        let forward = Vector3::new(forward.x, 0.0, forward.z);
        if forward.length_squared() < 1e-6 {
            return None;
        }
        let z = -forward.normalized();
        Some(Self {
            world: Transform3D::new(
                Basis::from_cols(Vector3::UP.cross(z), Vector3::UP, z),
                head.origin,
            ),
            radius: radius.clamp(MIN_RADIUS, MAX_RADIUS),
        })
    }
    fn spawn(self, slot: i32, companion: bool) -> Transform3D {
        let slot = slot.clamp(0, 7);
        let angle = if companion {
            0.0
        } else {
            (65.0 * ((slot + 1) / 2) as f32 * if slot % 2 == 1 { 1.0 } else { -1.0 }).to_radians()
        };
        let elevation = if companion { -35.0_f32 } else { -6.0_f32 }.to_radians();
        let direction = Vector3::new(
            angle.sin() * elevation.cos(),
            elevation.sin(),
            -angle.cos() * elevation.cos(),
        );
        // The validated anchor and bounded angles cannot produce a zero offset.
        facing_center(
            self.world.origin,
            self.orientation_pivot(),
            self.world * (direction * self.radius),
        )
        .unwrap_or(self.world)
    }
}

/// Shared root-window placement policy for mono and stereo content.
#[derive(GodotClass)]
#[class(base=RefCounted)]
pub(super) struct WeldXrLayout {
    anchor: Option<Anchor>,
    base: Base<RefCounted>,
}
#[godot_api]
impl IRefCounted for WeldXrLayout {
    fn init(base: Base<RefCounted>) -> Self {
        Self { anchor: None, base }
    }
}
#[godot_api]
impl WeldXrLayout {
    #[func]
    fn recenter(&mut self, head: Transform3D, radius: f32) -> bool {
        let Some(anchor) = Anchor::new(head, radius) else {
            return false;
        };
        self.anchor = Some(anchor);
        true
    }
    #[func]
    fn center(&self) -> Vector3 {
        self.anchor
            .map_or(Vector3::ZERO, |anchor| anchor.world.origin)
    }
    #[func]
    fn orientation_pivot(&self) -> Vector3 {
        self.anchor.map_or(Vector3::ZERO, Anchor::orientation_pivot)
    }
    #[func]
    fn spawn_transform(&self, slot: i32, companion: bool) -> Transform3D {
        self.anchor.map_or(Transform3D::IDENTITY, |anchor| {
            anchor.spawn(slot, companion)
        })
    }
}

