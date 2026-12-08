//! Native-panel padding for shell chrome. Content pixels and input coordinates
//! keep their own rectangle; padding never changes decoder or application size.
use godot::{
    classes::{ColorRect, Control, ShaderMaterial},
    prelude::*,
};

pub(super) const SHADOW_MARGIN: f32 = 0.06;
const CHROME_MARGIN: f32 = 0.1;

#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub raster: Vector2i,
    pub physical: Vector2,
    pub content: Rect2,
    scale: Vector2,
}
impl Layout {
    pub fn new(content: Vector2, raster: Vector2i, decorated: bool) -> Option<Self> {
        if !content.is_finite()
            || content.x <= 0.0
            || content.y <= 0.0
            || !(1..=2048).contains(&raster.x)
            || !(1..=2048).contains(&raster.y)
        {
            return None;
        }
        let physical = if decorated {
            Vector2::new(
                (content.x + 2.0 * SHADOW_MARGIN).max(0.5),
                content.y + 2.0 * CHROME_MARGIN,
            )
        } else {
            content
        };
        let desired = physical * (raster.to_vector2() / content);
        if !desired.is_finite() {
            return None;
        }
        let shrink = (4096.0 / desired.x.max(desired.y)).min(1.0);
        let padded = (desired * shrink).ceil().to_vector2i();
        let padded = Vector2i::new(padded.x.clamp(1, 4096), padded.y.clamp(1, 4096));
        let scale = padded.to_vector2() / physical;
        let content = Rect2::new((physical - content) * 0.5 * scale, content * scale);
        Some(Self {
            raster: padded,
            physical,
            content,
            scale,
        })
    }
    pub fn rectangle(self, center: Vector2, size: Vector2) -> Rect2 {
        Rect2::new(
            (self.physical * 0.5 + center - size * 0.5) * self.scale,
            size * self.scale,
        )
    }
    /// Geometry may change every input tick during a resize preview. Keep the
    /// existing native canvas allocation until the final application frame.
    pub fn keep_raster(mut self, raster: Vector2i) -> Self {
        let ratio = raster.to_vector2() / self.raster.to_vector2();
        self.content.position *= ratio;
        self.content.size *= ratio;
        self.scale *= ratio;
        self.raster = raster;
        self
    }
}

pub(super) fn add_overlay(
    view: &Gd<Control>,
    material: &Gd<ShaderMaterial>,
    order: i32,
) -> Option<Gd<ColorRect>> {
    let mut parent = view.get_parent()?;
    let mut rect = ColorRect::new_alloc();
    rect.set_mouse_filter(godot::classes::control::MouseFilter::IGNORE);
    rect.set_material(material);
    rect.set_z_index(order);
    parent.add_child(&rect);
    Some(rect)
}

