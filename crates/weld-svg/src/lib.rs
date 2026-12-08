//! SVG assets rendered by resvg into cached, physical-pixel-sized UI images.

use std::collections::{HashMap, HashSet, hash_map::Entry};

use anyhow::{Context, Result, ensure};
use bevy::{
    asset::{AssetEventSystems, AssetId, AssetLoader, LoadContext, RenderAssetUsages, io::Reader},
    ecs::{message::Messages, system::SystemParam},
    image::TRANSPARENT_IMAGE_HANDLE,
    prelude::{
        App, Asset, AssetApp, AssetEvent, Assets, Component, ComputedNode,
        ComputedUiRenderTargetInfo, DetectChanges, Handle, Image, ImageNode, IntoScheduleConfigs,
        Local, MessageReader, Plugin, PostUpdate, Query, Ref, Res, ResMut, Resource, TypePath,
        UVec2, Vec2,
    },
    render::{
        render_resource::{Extent3d, TextureDimension, TextureFormat},
        renderer::RenderDevice,
    },
    ui::{
        ContentSize, NodeMeasure, UiSystems,
        widget::{ImageMeasure, update_image_content_size_system},
    },
    window::RequestRedraw,
};
use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg,
};

const MAX_RASTER_PIXELS: u64 = 16_777_216;

/// Parsed SVG artwork. Explicit fills, strokes and gradients retain their colors.
#[derive(Asset, TypePath)]
pub struct Svg(usvg::Tree);

impl Svg {
    /// Parses standalone SVG artwork using its own colors.
    pub fn parse(source: &str) -> Result<Self> {
        Self::parse_with_options(source, &usvg::Options::default())
    }

    /// Parses an icon with inherited `currentColor` set to white for UI tinting.
    pub fn parse_icon(source: &str) -> Result<Self> {
        Self::parse_with_options(
            source,
            &usvg::Options {
                style_sheet: Some("svg { color: white; }".into()),
                ..Default::default()
            },
        )
    }

    fn parse_with_options(source: &str, options: &usvg::Options<'_>) -> Result<Self> {
        usvg::Tree::from_str(source, options)
            .map(Self)
            .context("parse SVG")
    }

    fn size(&self) -> Vec2 {
        Vec2::new(self.0.size().width(), self.0.size().height())
    }

    fn rasterize(&self, extent: UVec2, max_dimension: u32) -> Result<Image> {
        ensure!(
            extent.max_element() <= max_dimension,
            "SVG raster exceeds the device texture limit"
        );
        // Bound CPU raster memory independently of the graphics adapter's texture limits.
        ensure!(
            u64::from(extent.x) * u64::from(extent.y) <= MAX_RASTER_PIXELS,
            "SVG raster exceeds 16 megapixels"
        );
        let mut pixmap = Pixmap::new(extent.x, extent.y).context("allocate SVG raster")?;
        let scale = extent.as_vec2() / self.size();
        resvg::render(
            &self.0,
            Transform::from_scale(scale.x, scale.y),
            &mut pixmap.as_mut(),
        );
        let mut pixels = pixmap.take();
        // tiny-skia produces premultiplied pixels; Bevy's image shader expects straight alpha.
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let alpha = u16::from(pixel[3]);
            for channel in &mut pixel[..3] {
                *channel = (u16::from(*channel) * 255 + alpha / 2)
                    .checked_div(alpha)
                    .unwrap_or(0) as u8;
            }
        }
        Ok(Image::new(
            Extent3d {
                width: extent.x,
                height: extent.y,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            pixels,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::RENDER_WORLD,
        ))
    }
}

/// Rasterizes an SVG to the node's physical size; [`ImageNode::color`] supplies tint.
#[derive(Component, Clone)]
#[require(ImageNode = ImageNode::new(TRANSPARENT_IMAGE_HANDLE))]
pub struct SvgImage(pub Handle<Svg>);

#[derive(Default, TypePath)]
struct SvgLoader;

impl AssetLoader for SvgLoader {
    type Asset = Svg;
    type Settings = ();
    type Error = anyhow::Error;

    async fn load(&self, reader: &mut dyn Reader, _: &(), _: &mut LoadContext<'_>) -> Result<Svg> {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .await
            .context("read SVG asset")?;
        Svg::parse(std::str::from_utf8(&bytes).context("SVG asset UTF-8")?)
    }

    fn extensions(&self) -> &[&str] {
        &["svg"]
    }
}

type RasterKey = (AssetId<Svg>, UVec2);

#[derive(Resource, Default)]
struct SvgRasters(HashMap<RasterKey, Option<Handle<Image>>>);

/// Installs SVG asset loading, intrinsic sizing and shared raster caching.
pub struct SvgPlugin;

impl Plugin for SvgPlugin {
    fn build(&self, app: &mut App) {
        app.init_asset::<Svg>()
            .init_asset_loader::<SvgLoader>()
            .init_resource::<SvgRasters>()
            .add_systems(
                PostUpdate,
                (
                    measure_svgs
                        .in_set(UiSystems::Content)
                        .after(update_image_content_size_system),
                    rasterize_svgs
                        .after(UiSystems::Layout)
                        .before(AssetEventSystems),
                ),
            );
    }
}

type SvgMeasurements<'w, 's> = Query<
    'w,
    's,
    (
        Ref<'static, SvgImage>,
        Ref<'static, ImageNode>,
        Ref<'static, ComputedUiRenderTargetInfo>,
        &'static mut ContentSize,
    ),
>;

fn measure_svgs(assets: Res<Assets<Svg>>, mut nodes: SvgMeasurements) {
    for (handle, image, target, mut measure) in &mut nodes {
        if let Some(svg) = assets.get(&handle.0)
            && (assets.is_changed()
                || handle.is_changed()
                || image.is_changed()
                || target.is_changed()
                || measure.is_added())
        {
            measure.set(NodeMeasure::Image(ImageMeasure {
                size: svg.size() * target.scale_factor(),
                visual_box: image.visual_box,
            }));
        }
    }
}

#[derive(Default)]
struct RasterSweep {
    active: HashSet<RasterKey>,
    retained_images: HashSet<AssetId<Image>>,
}

#[derive(SystemParam)]
struct RasterResources<'w, 's> {
    assets: Res<'w, Assets<Svg>>,
    events: MessageReader<'w, 's, AssetEvent<Svg>>,
    images: ResMut<'w, Assets<Image>>,
    cache: ResMut<'w, SvgRasters>,
    device: Option<Res<'w, RenderDevice>>,
    redraw: Option<ResMut<'w, Messages<RequestRedraw>>>,
}

fn rasterize_svgs(
    mut resources: RasterResources,
    mut nodes: Query<(&SvgImage, &ComputedNode, &mut ImageNode)>,
    mut sweep: Local<RasterSweep>,
) {
    let max_dimension = resources
        .device
        .as_ref()
        .map_or(u32::MAX, |device| device.limits().max_texture_dimension_2d);
    for event in resources.events.read() {
        if let AssetEvent::Modified { id } | AssetEvent::Removed { id } = event {
            resources.cache.0.retain(|(asset, _), _| asset != id);
        }
    }
    sweep.active.clear();
    sweep.retained_images.clear();
    let mut changed = false;
    for (handle, node, mut image) in &mut nodes {
        let Some(svg) = resources.assets.get(&handle.0) else {
            if image.image != TRANSPARENT_IMAGE_HANDLE {
                image.image = TRANSPARENT_IMAGE_HANDLE;
                changed = true;
            }
            continue;
        };
        let size = node.size();
        if !size.is_finite() || size.min_element() <= 0.0 {
            // Preserve the cached raster while a node is hidden (e.g. Display::None
            // on an inactive workspace) so switching back avoids re-rasterizing and
            // re-uploading GPU textures.
            if image.image.id() != TRANSPARENT_IMAGE_HANDLE.id() {
                sweep.retained_images.insert(image.image.id());
            }
            continue;
        }
        let extent = size.round().as_uvec2().max(UVec2::ONE);
        let key = (handle.0.id(), extent);
        sweep.active.insert(key);
        let raster = match resources.cache.0.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                changed = true;
                entry.insert(match svg.rasterize(extent, max_dimension) {
                    Ok(raster) => Some(resources.images.add(raster)),
                    Err(error) => {
                        tracing::warn!(asset = ?key.0, ?extent, %error, "SVG rasterization failed");
                        None
                    }
                })
            }
        };
        let expected = raster.clone().unwrap_or(TRANSPARENT_IMAGE_HANDLE);
        if image.image != expected {
            image.image = expected;
            changed = true;
        }
    }
    resources.cache.0.retain(|key, raster| {
        sweep.active.contains(key)
            || raster
                .as_ref()
                .is_some_and(|handle| sweep.retained_images.contains(&handle.id()))
    });
    if changed && let Some(redraw) = resources.redraw.as_mut() {
        redraw.write(RequestRedraw);
    }
}
