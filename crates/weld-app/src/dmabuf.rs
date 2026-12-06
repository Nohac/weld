//! Bevy image registration for core-owned DMA-BUF leases.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use bevy::{
    app::App,
    asset::{AssetId, Assets, Handle, RenderAssetUsages},
    ecs::change_detection::{DetectChanges, Mut},
    image::Image,
    render::{
        RenderApp,
        render_asset::RenderAssets,
        render_resource::{DefaultImageSampler, Texture, TextureView},
        texture::GpuImage,
    },
    ui_render::ImageNodeBindGroups,
};
use tracing::warn;
use weld_core::{
    dmabuf::{DmabufContext, DmabufManager, ImportId, ImportedImageRegistry, PromotionImage},
    surface::{SurfaceId, SurfaceLayerId},
};

use crate::surface::{
    SurfaceImageEncoding, SurfaceRenderImage, collect_referenced_dmabuf_ids,
    promote_dmabuf_sources, reject_dmabuf_sources,
};

pub(crate) struct DmabufImporter {
    manager: DmabufManager,
    handles: HashMap<ImportId, Handle<Image>>,
    installed: HashSet<ImportId>,
    installed_images: HashSet<AssetId<Image>>,
    referenced_scratch: HashSet<ImportId>,
}

impl DmabufImporter {
    pub(crate) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        context: &DmabufContext,
    ) -> Result<Option<Self>> {
        Ok(context.create_manager(device, queue)?.map(|manager| Self {
            manager,
            handles: HashMap::new(),
            installed: HashSet::new(),
            installed_images: HashSet::new(),
            referenced_scratch: HashSet::new(),
        }))
    }

    pub(crate) fn import(
        &mut self,
        app: &mut App,
        surface: SurfaceId,
        layer: SurfaceLayerId,
        lease: weld_client::ClientBufferLease,
        opaque: bool,
    ) -> Result<SurfaceRenderImage> {
        let staged = self.manager.stage(surface, layer, lease)?;
        let handle = if let Some(handle) = self.handles.get(&staged.id) {
            handle.clone()
        } else {
            let image = Image::new_uninit(
                staged.extent,
                wgpu::TextureDimension::D2,
                staged.format,
                RenderAssetUsages::MAIN_WORLD,
            );
            let handle = app
                .world_mut()
                .get_resource_mut::<Assets<Image>>()
                .context("Bevy image assets are unavailable")?
                .add(image);
            crate::retained_ui::ignore_external_image_asset(app.world_mut(), handle.id());
            self.handles.insert(staged.id, handle.clone());
            handle
        };
        Ok(SurfaceRenderImage {
            import: staged.id,
            image: handle,
            encoding: if opaque {
                SurfaceImageEncoding::EncodedOpaque
            } else {
                SurfaceImageEncoding::EncodedPremultiplied
            },
            y_inverted: staged.y_inverted,
            promoted: false,
        })
    }

    pub(crate) fn prepare_render(&mut self, app: &mut App) -> Result<()> {
        collect_referenced_dmabuf_ids(app.world(), &mut self.referenced_scratch);
        let Self {
            manager,
            handles,
            installed,
            installed_images,
            referenced_scratch,
        } = self;
        let mut registry = BevyImageRegistry {
            app,
            handles,
            installed,
            installed_images,
        };
        match manager.prepare_render(referenced_scratch, &mut registry) {
            Ok(promoted) => promote_dmabuf_sources(registry.app.world_mut(), &promoted),
            Err(error) => {
                reject_dmabuf_sources(registry.app.world_mut(), referenced_scratch);
                warn!(%error, "kept previous client buffers after DMA-BUF promotion failed");
            }
        }
        Ok(())
    }

    pub(crate) fn finish_render(&mut self, app: &mut App) -> Result<()> {
        let Self {
            manager,
            handles,
            installed,
            installed_images,
            ..
        } = self;
        let mut registry = BevyImageRegistry {
            app,
            handles,
            installed,
            installed_images,
        };
        manager.finish_render(&mut registry)
    }

    pub(crate) fn installed_image_ids(&self) -> &HashSet<AssetId<Image>> {
        &self.installed_images
    }

    pub(crate) fn retain_surface_layers(
        &mut self,
        surface: SurfaceId,
        retained: &HashSet<SurfaceLayerId>,
    ) {
        self.manager.retain_surface_layers(surface, retained);
    }

    pub(crate) fn remove_surface(&mut self, surface: SurfaceId) {
        self.manager.remove_surface(surface);
    }

    pub(crate) fn remove_layer(&mut self, surface: SurfaceId, layer: SurfaceLayerId) {
        self.manager.remove_layer(surface, layer);
    }

    pub(crate) fn complete_gpu_uses(&mut self, uses: &[weld_client::ClientBufferUseId]) {
        self.manager.complete_gpu_uses(uses);
    }
}

struct BevyImageRegistry<'a> {
    app: &'a mut App,
    handles: &'a mut HashMap<ImportId, Handle<Image>>,
    installed: &'a mut HashSet<ImportId>,
    installed_images: &'a mut HashSet<AssetId<Image>>,
}

impl ImportedImageRegistry for BevyImageRegistry<'_> {
    fn install(&mut self, images: &[PromotionImage]) -> Result<()> {
        // Resource scopes reinsert their resource with a fresh change tick.
        // Preserve the image registry's version when every import is installed.
        if images
            .iter()
            .all(|image| self.installed.contains(&image.id))
        {
            return Ok(());
        }
        let before = self
            .app
            .get_sub_app(RenderApp)
            .and_then(|render| render.world().get_resource_ref::<RenderAssets<GpuImage>>())
            .map(|images| images.last_changed());
        let render_app = self
            .app
            .get_sub_app_mut(RenderApp)
            .context("Bevy RenderApp is unavailable")?;
        let sampler = render_app
            .world()
            .get_resource::<DefaultImageSampler>()
            .context("Bevy default image sampler is unavailable")?
            .clone();
        render_app
            .world_mut()
            .try_resource_scope(
                |world, mut gpu_images: Mut<RenderAssets<GpuImage>>| -> Result<()> {
                    let mut bindings = world.get_resource_mut::<ImageNodeBindGroups>();
                    for image in images {
                        if self.installed.contains(&image.id) {
                            continue;
                        }
                        let handle = self
                            .handles
                            .get(&image.id)
                            .context("DMA-BUF promotion has no Bevy placeholder")?;
                        weld_presenter::publish_image(
                            &mut gpu_images,
                            bindings.as_deref_mut(),
                            handle.id(),
                            GpuImage {
                                texture: Texture::from(image.texture.clone()),
                                texture_view: TextureView::from(image.view.clone()),
                                sampler: (*sampler).clone(),
                                texture_descriptor: wgpu::TextureDescriptor {
                                    label: Some("weld direct client DMA-BUF"),
                                    size: image.texture.size(),
                                    mip_level_count: 1,
                                    sample_count: 1,
                                    dimension: wgpu::TextureDimension::D2,
                                    format: image.format,
                                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                                    view_formats: &[],
                                },
                                texture_view_descriptor: None,
                                had_data: false,
                            },
                        );
                        self.installed.insert(image.id);
                        self.installed_images.insert(handle.id());
                    }
                    Ok(())
                },
            )
            .context("Bevy GPU image assets are unavailable")??;
        crate::retained_ui::acknowledge_external_gpu_images(self.app, before);
        Ok(())
    }

    fn prune(&mut self, images: &[ImportId]) {
        if images.is_empty() {
            return;
        }
        for id in images {
            self.installed.remove(id);
        }
        let handles = images
            .iter()
            .filter_map(|id| self.handles.remove(id))
            .collect::<Vec<_>>();
        for handle in &handles {
            self.installed_images.remove(&handle.id());
        }
        let before = self
            .app
            .get_sub_app(RenderApp)
            .and_then(|render| render.world().get_resource_ref::<RenderAssets<GpuImage>>())
            .map(|images| images.last_changed());
        if let Some(render_app) = self.app.get_sub_app_mut(RenderApp) {
            let _ = render_app.world_mut().try_resource_scope(
                |world, mut images: Mut<RenderAssets<GpuImage>>| {
                    let mut bindings = world.get_resource_mut::<ImageNodeBindGroups>();
                    for handle in &handles {
                        weld_presenter::retire_image(
                            &mut images,
                            bindings.as_deref_mut(),
                            handle.id(),
                        );
                    }
                },
            );
        }
        crate::retained_ui::acknowledge_external_gpu_images(self.app, before);
        if let Some(mut assets) = self.app.world_mut().get_resource_mut::<Assets<Image>>() {
            for handle in handles {
                assets.remove(handle.id());
            }
        }
    }
}
