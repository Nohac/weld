//! Cursor-theme and client-image normalization for Smithay render elements.

use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::Arc};

use anyhow::{Context, Result, bail};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportMem, Renderer,
            element::{
                Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            },
        },
    },
    input::pointer::CursorIcon,
    utils::{Buffer, Logical, Physical, Point, Rectangle, Size, Transform},
};
use tracing::warn;
use xcursor::parser::Image;

use crate::{
    cursor::{
        CursorConfiguration, CursorImage,
        raster::{
            CropSource, destination_raster, premultiply_alpha, resample_pixels, scaled_extent,
            swap_red_blue,
        },
        theme::{fallback_image, load_theme_images},
    },
    input::InputPosition,
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ThemeIcon {
    theme: String,
    icon: CursorIcon,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct NormalizedThemeIcon {
    icon: ThemeIcon,
    logical_size: u32,
    scale_bits: u64,
}

const MAX_CACHED_CLIENT_CURSORS: usize = 64;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct NormalizedClientCursor {
    image: weld_client::ClientCursorImage,
    logical_size: u32,
    scale_bits: u64,
}

#[derive(Debug, Default)]
struct CursorResourceCache {
    theme_images: HashMap<ThemeIcon, Arc<[Image]>>,
    normalized_named: HashMap<NormalizedThemeIcon, NormalizedCursor>,
    normalized_client: HashMap<NormalizedClientCursor, NormalizedCursor>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CursorResources(Rc<RefCell<CursorResourceCache>>);

#[derive(Clone, Debug)]
pub(super) struct CursorState {
    configuration: CursorConfiguration,
    image: CursorImage,
    position: InputPosition,
    scale: f64,
    resources: CursorResources,
    normalized: Option<NormalizedCursor>,
}

#[derive(Clone, Debug)]
struct NormalizedCursor {
    buffer: MemoryRenderBuffer,
    source: Rectangle<f64, Logical>,
    logical_size: Size<i32, Logical>,
    hotspot: Point<i32, Physical>,
    plane_eligible: bool,
}

impl CursorState {
    pub(super) fn new(
        configuration: CursorConfiguration,
        scale: f64,
        resources: CursorResources,
    ) -> Result<Self> {
        let mut state = Self {
            configuration,
            image: CursorImage::Named(CursorIcon::Default),
            position: InputPosition::default(),
            scale,
            resources,
            normalized: None,
        };
        state.rebuild()?;
        Ok(state)
    }

    pub(super) fn set_configuration(&mut self, configuration: CursorConfiguration) -> Result<()> {
        if self.configuration != configuration {
            self.configuration = configuration;
            self.rebuild()?;
        }
        Ok(())
    }

    pub(super) fn set_image(&mut self, image: CursorImage) -> Result<()> {
        if self.image == image {
            return Ok(());
        }
        self.image = image;
        self.rebuild()
    }

    pub(super) const fn position(&self) -> InputPosition {
        self.position
    }

    pub(super) fn set_position(&mut self, position: InputPosition) {
        self.position = position;
    }

    pub(super) fn with_scale(&self, scale: f64) -> Result<Self> {
        let mut candidate = self.clone();
        if candidate.scale != scale {
            candidate.scale = scale;
            candidate.rebuild()?;
        }
        Ok(candidate)
    }

    pub(super) fn render_element<R>(
        &self,
        renderer: &mut R,
    ) -> Result<Option<MemoryRenderBufferRenderElement<R>>, R::Error>
    where
        R: Renderer + ImportMem,
        R::TextureId: Clone + Send + 'static,
    {
        let Some(cursor) = &self.normalized else {
            return Ok(None);
        };
        let physical_x = (self.position.x * self.scale).round() as i32 - cursor.hotspot.x;
        let physical_y = (self.position.y * self.scale).round() as i32 - cursor.hotspot.y;
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            Point::<f64, Physical>::from((f64::from(physical_x), f64::from(physical_y))),
            &cursor.buffer,
            Some(1.0),
            Some(cursor.source),
            Some(cursor.logical_size),
            if cursor.plane_eligible {
                Kind::Cursor
            } else {
                Kind::Unspecified
            },
        )
        .map(Some)
    }

    fn rebuild(&mut self) -> Result<()> {
        self.normalized = match &self.image {
            CursorImage::Hidden => None,
            CursorImage::Named(icon) => Some(self.normalize_named(*icon)?),
            CursorImage::Image(image) => Some(self.normalize_cached_client(image)?),
        };
        Ok(())
    }

    fn normalize_cached_client(
        &self,
        image: &weld_client::ClientCursorImage,
    ) -> Result<NormalizedCursor> {
        let key = NormalizedClientCursor {
            image: image.clone(),
            logical_size: self.configuration.size(),
            scale_bits: self.scale.to_bits(),
        };
        if let Some(cached) = self
            .resources
            .0
            .borrow()
            .normalized_client
            .get(&key)
            .cloned()
        {
            return Ok(cached);
        }
        let normalized = normalize_client(image, self.configuration.size(), self.scale)?;
        let mut cache = self.resources.0.borrow_mut();
        if cache.normalized_client.len() >= MAX_CACHED_CLIENT_CURSORS {
            cache.normalized_client.clear();
        }
        cache.normalized_client.insert(key, normalized.clone());
        Ok(normalized)
    }

    fn normalize_named(&mut self, icon: CursorIcon) -> Result<NormalizedCursor> {
        let icon_key = ThemeIcon {
            theme: self.configuration.theme().to_owned(),
            icon,
        };
        let logical_size = self.configuration.size();
        let normalized_key = NormalizedThemeIcon {
            icon: icon_key.clone(),
            logical_size,
            scale_bits: self.scale.to_bits(),
        };
        if let Some(cursor) = self
            .resources
            .0
            .borrow()
            .normalized_named
            .get(&normalized_key)
            .cloned()
        {
            return Ok(cursor);
        }
        let cached_images = self
            .resources
            .0
            .borrow()
            .theme_images
            .get(&icon_key)
            .cloned();
        let images = if let Some(images) = cached_images {
            images
        } else {
            let images = load_theme_images(&icon_key.theme, icon_key.icon).unwrap_or_else(|error| {
                warn!(theme = %icon_key.theme, icon = icon_key.icon.name(), %error, "using the built-in cursor image");
                Arc::from([fallback_image()])
            });
            self.resources
                .0
                .borrow_mut()
                .theme_images
                .insert(icon_key, Arc::clone(&images));
            images
        };
        let physical_size = scaled_extent(logical_size as f64, self.scale)?;
        anyhow::ensure!(
            physical_size <= 512,
            "displayed cursor exceeds the 512-pixel raster bound"
        );
        let image = images
            .iter()
            .min_by_key(|image| image.size.abs_diff(physical_size))
            .context("cursor theme contains no images")?;
        let pixels = resample_pixels(
            &image.pixels_rgba,
            image.width,
            image.height,
            physical_size,
            physical_size,
            CropSource::full(image.width, image.height),
        )?;
        let hotspot = Point::from((
            scale_coordinate(image.xhot, image.width, physical_size),
            scale_coordinate(image.yhot, image.height, physical_size),
        ));
        let normalized = normalized_cursor(
            pixels,
            physical_size,
            physical_size,
            logical_size as f64,
            logical_size as f64,
            hotspot,
            self.scale,
        )?;
        // Reloads and interactive adjustments reuse rasters for previously
        // selected theme, nominal-size, and scale combinations.
        self.resources
            .0
            .borrow_mut()
            .normalized_named
            .insert(normalized_key, normalized.clone());
        Ok(normalized)
    }
}

fn normalize_client(
    image: &weld_client::ClientCursorImage,
    nominal: u32,
    scale: f64,
) -> Result<NormalizedCursor> {
    let raster = destination_raster(image, nominal, scale)?;
    let mut pixels = raster.rgba;
    swap_red_blue(&mut pixels);
    premultiply_alpha(&mut pixels);
    let hotspot = Point::from((raster.hotspot.0 as i32, raster.hotspot.1 as i32));
    normalized_cursor(
        pixels,
        raster.width,
        raster.height,
        f64::from(raster.width) / scale,
        f64::from(raster.height) / scale,
        hotspot,
        scale,
    )
}

fn normalized_cursor(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    logical_width: f64,
    logical_height: f64,
    hotspot: Point<i32, Physical>,
    scale: f64,
) -> Result<NormalizedCursor> {
    let width_i32 = i32::try_from(width).context("cursor width exceeds i32")?;
    let height_i32 = i32::try_from(height).context("cursor height exceeds i32")?;
    let logical_width_i32 = logical_width.round() as i32;
    let logical_height_i32 = logical_height.round() as i32;
    if logical_width_i32 <= 0 || logical_height_i32 <= 0 {
        bail!("cursor logical dimensions must be positive");
    }
    let plane_eligible = smithay_physical_extent(logical_width_i32, scale, 0) == width_i32
        && smithay_physical_extent(logical_height_i32, scale, 0) == height_i32;
    let buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        Size::<i32, Buffer>::from((width_i32, height_i32)),
        1,
        Transform::Normal,
        None,
    );
    Ok(NormalizedCursor {
        buffer,
        source: Rectangle::from_size(Size::from((f64::from(width), f64::from(height)))),
        logical_size: Size::from((logical_width_i32, logical_height_i32)),
        hotspot,
        plane_eligible,
    })
}

fn smithay_physical_extent(logical: i32, scale: f64, physical_location: i32) -> i32 {
    (f64::from(logical) * scale + f64::from(physical_location)).round() as i32 - physical_location
}

fn scale_coordinate(value: u32, source_extent: u32, target_extent: u32) -> i32 {
    (f64::from(value) / f64::from(source_extent) * f64::from(target_extent)).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_preferences_preserve_cursor_when_rescaling_fails() {
        let cursor = CursorState::new(
            CursorConfiguration::default(),
            1.0,
            CursorResources::default(),
        )
        .expect("initial cursor");
        assert!(cursor.with_scale(0.001).is_err());
        assert!(cursor.with_scale(1000.0).is_err());
        assert_eq!(cursor.scale, 1.0);
        assert!(cursor.normalized.is_some());
        let scaled = cursor.with_scale(1.25).expect("fractional cursor");
        assert_eq!(scaled.scale, 1.25);
        assert_eq!(cursor.scale, 1.0);
    }

    #[test]
    fn cursor_raster_extent_matches_supported_fractional_scales() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let extent = scaled_extent(24.0, scale).expect("valid extent");
            for location in [-48, 0, 137] {
                assert_eq!(smithay_physical_extent(24, scale, location), extent as i32);
            }
        }
    }

    #[test]
    fn client_cursor_crop_is_normalized_and_premultiplied() {
        let image = crate::cursor::raster::canonical_cursor(
            &[0, 0, 0, 0, 200, 100, 50, 128, 0, 0, 0, 0, 0, 0, 0, 0],
            2,
            2,
            crate::surface::SurfaceContentView {
                source_x: 1.0,
                source_y: 0.0,
                source_width: 1.0,
                source_height: 1.0,
                logical_width: 1.0,
                logical_height: 1.0,
            },
            (0.0, 0.0),
        )
        .expect("valid canonical cursor");

        let mut normalized = normalize_client(&image, 1, 1.0).expect("valid cursor");
        let mut renderer = normalized.buffer.render();
        renderer
            .draw::<_, std::convert::Infallible>(|pixels| {
                assert_eq!(&pixels[..4], &[100, 50, 25, 128]);
                Ok(Vec::new())
            })
            .expect("infallible cursor inspection");
    }

    #[test]
    fn empty_cursor_source_is_rejected_before_sampling() {
        assert!(
            resample_pixels(&[], 0, 0, 1, 1, CropSource::full(0, 0)).is_err(),
            "an empty client buffer must not reach bilinear coordinate math"
        );
    }

    #[test]
    fn client_cursor_rasters_are_cached_per_output_scale() {
        let resources = CursorResources::default();
        let mut cursor = CursorState::new(CursorConfiguration::default(), 1.0, resources.clone())
            .expect("initial cursor");
        let image = weld_client::ClientCursorImage::new(
            2,
            2,
            (0, 0),
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        )
        .expect("valid client cursor");
        cursor
            .set_image(CursorImage::Image(image.clone()))
            .expect("scale 1.0 client cursor");
        assert_eq!(resources.0.borrow().normalized_client.len(), 1);
        let scaled = cursor.with_scale(2.0).expect("scale 2.0 client cursor");
        assert_eq!(resources.0.borrow().normalized_client.len(), 2);
        // Switching back to 1.0 hits the shared cache without creating a third entry.
        let back = scaled.with_scale(1.0).expect("cached 1.0 client cursor");
        assert_eq!(back.scale, 1.0);
        assert_eq!(resources.0.borrow().normalized_client.len(), 2);
    }
}
