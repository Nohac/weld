//! Hit testing for a displayed surface rectangle, independent of its renderer.
use crate::{
    ClientPointerRoute, ClientSurfaceId, InputPosition, InputTransform, SurfaceInputPlacement,
};

/// Input-only snapshot of displayed content. Contains no buffer leases.
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceInputGeometry {
    pub surface: ClientSurfaceId,
    /// Surface-local origin of the displayed window geometry.
    pub origin: InputPosition,
    pub logical_size: [f64; 2],
    /// Back-to-front input placements for layers actually displayed.
    pub inputs: Vec<SurfaceInputPlacement>,
}

impl SurfaceInputGeometry {
    /// Maps a presenter position through its actual image rectangle, excluding
    /// letterboxing. The returned affine route also works outside the rectangle
    /// during a captured drag. `rectangle` is x, y, width, height.
    pub fn pointer_route(
        &self,
        rectangle: [f64; 4],
        position: InputPosition,
    ) -> Option<ClientPointerRoute> {
        let [x, y, width, height] = rectangle;
        if !rectangle
            .into_iter()
            .chain(self.logical_size)
            .chain([position.x, position.y, self.origin.x, self.origin.y])
            .all(f64::is_finite)
            || width <= 0.0
            || height <= 0.0
            || self.logical_size.iter().any(|size| *size <= 0.0)
            || position.x < x
            || position.y < y
            || position.x >= x + width
            || position.y >= y + height
        {
            return None;
        }
        let xx = self.logical_size[0] / width;
        let yy = self.logical_size[1] / height;
        for input in self.inputs.iter().rev() {
            let transform = InputTransform {
                xx,
                xy: 0.0,
                yx: 0.0,
                yy,
                x: self.origin.x - f64::from(input.position.x) - x * xx,
                y: self.origin.y - f64::from(input.position.y) - y * yy,
            };
            let local = transform.transform(position);
            if input.regions.iter().any(|region| {
                let left = f64::from(region.position.x);
                let top = f64::from(region.position.y);
                local.x >= left
                    && local.y >= top
                    && local.x < left + f64::from(region.size.width)
                    && local.y < top + f64::from(region.size.height)
            }) {
                return Some(ClientPointerRoute {
                    surface: self.surface,
                    layer: input.layer,
                    transform,
                });
            }
        }
        None
    }
}
