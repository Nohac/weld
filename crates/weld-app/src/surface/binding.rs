//! Render-world selection and caching for stable surface-layer materials.

use std::collections::{HashMap, HashSet};

use bevy::{
    app::{App, SubApp},
    asset::{AssetId, Assets},
    ecs::{
        change_detection::Mut,
        resource::Resource,
        schedule::IntoScheduleConfigs,
        system::{Res, ResMut, SystemParam},
    },
    image::Image,
    math::UVec2,
    render::{
        Render, RenderSystems,
        render_asset::RenderAssets,
        render_phase::{PhaseItem, ViewSortedRenderPhases},
        render_resource::{
            BindGroup, BindGroupEntry, BindingResource, PipelineCache, UniformBuffer,
        },
        renderer::{RenderDevice, RenderQueue},
        texture::GpuImage,
    },
    ui_render::{PreparedUiMaterial, TransparentUi, UiMaterialBatch, UiMaterialPipeline},
};
use tracing::warn;

use super::{
    MaterialSelectorRegistry, SurfaceImageEncoding, SurfaceMaterialParameters, SurfaceParameterKey,
    SurfaceRegistry, SurfaceUiMaterial, encoding_flag,
};

#[derive(Clone, Copy)]
struct PublishedSurfaceBinding {
    image: AssetId<Image>,
    generation: u64,
    parameters: SurfaceMaterialParameters,
}

#[derive(Resource, Clone, Default)]
struct PublishedSurfaceBindings {
    desired: HashMap<AssetId<SurfaceUiMaterial>, PublishedSurfaceBinding>,
    image_generations: HashMap<AssetId<Image>, u64>,
    material_parameters: HashMap<AssetId<SurfaceUiMaterial>, SurfaceParameterKey>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct SurfaceBindingCacheKey {
    material: AssetId<SurfaceUiMaterial>,
    image: AssetId<Image>,
    generation: u64,
    parameters: SurfaceParameterKey,
}

#[derive(Resource, Default)]
struct SurfaceBindingCache {
    bindings: HashMap<SurfaceBindingCacheKey, BindGroup>,
    parameters: HashMap<AssetId<SurfaceUiMaterial>, UniformBuffer<SurfaceMaterialParameters>>,
}

/// Collects materials whose clipped draw batches and current image bindings were ready.
pub(super) fn collect_sampled_materials(
    app: &App,
    sampled: &mut HashSet<AssetId<SurfaceUiMaterial>>,
) {
    sampled.clear();
    let Some(render) = app.get_sub_app(bevy::render::RenderApp) else {
        return;
    };
    let world = render.world();
    let (Some(phases), Some(pipelines), Some(published), Some(bindings)) = (
        world.get_resource::<ViewSortedRenderPhases<TransparentUi>>(),
        world.get_resource::<PipelineCache>(),
        world.get_resource::<PublishedSurfaceBindings>(),
        world.get_resource::<SurfaceBindingCache>(),
    ) else {
        return;
    };
    for phase in phases.values() {
        for item in phase.items.values() {
            if pipelines.get_render_pipeline(item.pipeline).is_none() {
                continue;
            }
            let Some(batch) = world.get::<UiMaterialBatch<SurfaceUiMaterial>>(item.entity()) else {
                continue;
            };
            if batch.range.is_empty() {
                continue;
            }
            let Some(desired) = published.desired.get(&batch.material) else {
                continue;
            };
            if bindings.bindings.contains_key(&SurfaceBindingCacheKey {
                material: batch.material,
                image: desired.image,
                generation: desired.generation,
                parameters: desired.parameters.into(),
            }) {
                sampled.insert(batch.material);
            }
        }
    }
}

pub(super) fn configure_render_app(render_app: &mut SubApp) {
    render_app
        .init_resource::<PublishedSurfaceBindings>()
        .init_resource::<SurfaceBindingCache>()
        .add_systems(
            Render,
            prepare_surface_bindings
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        );
}

/// Reusable host-side publisher for [`PublishedSurfaceBindings`], avoiding
/// per-frame map allocations and material clones on steady-state frames.
#[derive(Default)]
pub(crate) struct SurfaceBindingPublisher {
    published: PublishedSurfaceBindings,
    material_updates: Vec<(AssetId<SurfaceUiMaterial>, SurfaceMaterialParameters)>,
    selector_updates: Vec<(AssetId<SurfaceUiMaterial>, SurfaceParameterKey)>,
}

impl SurfaceBindingPublisher {
    pub(crate) fn publish(
        &mut self,
        app: &mut App,
        valid_images: &HashSet<AssetId<Image>>,
    ) -> bool {
        let mut assets_changed = false;
        self.published.desired.clear();
        self.published.image_generations.clear();
        self.published.material_parameters.clear();
        self.material_updates.clear();
        self.selector_updates.clear();

        // Native imports and uploaded SHM textures retain their GPU identity. Image
        // assets supplied as CPU pixels can replace that identity during extraction,
        // so only their latest generation can remain cached.
        for &image in valid_images {
            self.published.image_generations.insert(image, 0);
        }

        let world = app.world();
        if let (Some(selectors), Some(registry), Some(materials)) = (
            world.get_resource::<MaterialSelectorRegistry>(),
            world.get_resource::<SurfaceRegistry>(),
            world.get_resource::<Assets<SurfaceUiMaterial>>(),
        ) {
            for (&material_id, selector) in &selectors.0 {
                let Some(buffer) = registry
                    .entries
                    .get(&selector.surface)
                    .and_then(|entry| entry.buffers.get(&selector.layer))
                else {
                    continue;
                };
                let Some(material) = materials.get(material_id) else {
                    continue;
                };
                let (image, generation, encoding, y_inverted) = if let Some(displayed) =
                    &buffer.displayed_dmabuf
                    && self
                        .published
                        .image_generations
                        .contains_key(&displayed.image.id())
                {
                    (
                        displayed.image.id(),
                        0,
                        displayed.encoding,
                        displayed.y_inverted,
                    )
                } else if buffer.encoding != SurfaceImageEncoding::Unbound {
                    (buffer.image.id(), buffer.generation, buffer.encoding, false)
                } else {
                    (
                        buffer.image.id(),
                        buffer.generation,
                        SurfaceImageEncoding::Unbound,
                        false,
                    )
                };
                self.published
                    .image_generations
                    .insert(buffer.image.id(), buffer.generation);

                let mut parameters = material.parameters;
                parameters.flags = UVec2::new(encoding_flag(encoding), u32::from(y_inverted));
                if material.parameters != parameters {
                    self.material_updates.push((material_id, parameters));
                }
                let parameter_key: SurfaceParameterKey = parameters.into();
                if selector.parameters != parameter_key {
                    self.selector_updates.push((material_id, parameter_key));
                }
                self.published.desired.insert(
                    material_id,
                    PublishedSurfaceBinding {
                        image,
                        generation,
                        parameters,
                    },
                );
                self.published
                    .material_parameters
                    .insert(material_id, parameter_key);
            }
        }

        if !self.material_updates.is_empty()
            && let Some(mut materials) = app
                .world_mut()
                .get_resource_mut::<Assets<SurfaceUiMaterial>>()
        {
            for (material_id, parameters) in self.material_updates.drain(..) {
                if let Some(mut material) = materials.get_mut(material_id) {
                    material.parameters = parameters;
                    assets_changed = true;
                }
            }
        }
        if !self.selector_updates.is_empty()
            && let Some(mut selectors) = app
                .world_mut()
                .get_resource_mut::<MaterialSelectorRegistry>()
        {
            for (material_id, parameter_key) in self.selector_updates.drain(..) {
                if let Some(current) = selectors.0.get_mut(&material_id) {
                    current.parameters = parameter_key;
                }
            }
        }
        if let Some(render_app) = app.get_sub_app_mut(bevy::render::RenderApp) {
            if let Some(mut target) = render_app
                .world_mut()
                .get_resource_mut::<PublishedSurfaceBindings>()
            {
                std::mem::swap(&mut *target, &mut self.published);
            } else {
                render_app
                    .world_mut()
                    .insert_resource(std::mem::take(&mut self.published));
            }
        }
        assets_changed
    }
}

#[derive(SystemParam)]
struct SurfaceBindingResources<'w> {
    device: Res<'w, RenderDevice>,
    queue: Res<'w, RenderQueue>,
    pipeline_cache: Res<'w, PipelineCache>,
    pipeline: Res<'w, UiMaterialPipeline<SurfaceUiMaterial>>,
    images: Res<'w, RenderAssets<GpuImage>>,
}

fn prepare_surface_bindings(
    published: Res<PublishedSurfaceBindings>,
    gpu: SurfaceBindingResources,
    mut materials: ResMut<RenderAssets<PreparedUiMaterial<SurfaceUiMaterial>>>,
    mut cache: ResMut<SurfaceBindingCache>,
) {
    let _ = apply_surface_bindings(
        &published,
        &gpu.device,
        &gpu.queue,
        &gpu.pipeline_cache,
        &gpu.pipeline,
        &gpu.images,
        &mut materials,
        &mut cache,
    );
}

/// Applies published client surface bindings directly on the render world without
/// running Bevy's [`Render`](bevy::render::Render) schedule.
///
/// Returns `false` if any required pipeline, material, or GPU image is not yet
/// ready so the caller can fall back to the full render schedule.
pub(crate) fn prepare_surface_bindings_direct(world: &mut bevy::ecs::world::World) -> bool {
    if !world.contains_resource::<PublishedSurfaceBindings>()
        || !world.contains_resource::<SurfaceBindingCache>()
        || !world.contains_resource::<RenderAssets<PreparedUiMaterial<SurfaceUiMaterial>>>()
        || !world.contains_resource::<UiMaterialPipeline<SurfaceUiMaterial>>()
        || !world.contains_resource::<RenderAssets<GpuImage>>()
        || !world.contains_resource::<PipelineCache>()
        || !world.contains_resource::<RenderDevice>()
        || !world.contains_resource::<RenderQueue>()
    {
        return false;
    }
    world.resource_scope(
        |world, mut materials: Mut<RenderAssets<PreparedUiMaterial<SurfaceUiMaterial>>>| {
            world.resource_scope(|world, mut cache: Mut<SurfaceBindingCache>| {
                let published = world.resource::<PublishedSurfaceBindings>();
                let device = world.resource::<RenderDevice>();
                let queue = world.resource::<RenderQueue>();
                let pipeline_cache = world.resource::<PipelineCache>();
                let pipeline = world.resource::<UiMaterialPipeline<SurfaceUiMaterial>>();
                let images = world.resource::<RenderAssets<GpuImage>>();
                apply_surface_bindings(
                    published,
                    device,
                    queue,
                    pipeline_cache,
                    pipeline,
                    images,
                    &mut materials,
                    &mut cache,
                )
            })
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared binding update helper invoked from both ECS system and direct render replay"
)]
fn apply_surface_bindings(
    published: &PublishedSurfaceBindings,
    device: &RenderDevice,
    queue: &RenderQueue,
    pipeline_cache: &PipelineCache,
    pipeline: &UiMaterialPipeline<SurfaceUiMaterial>,
    images: &RenderAssets<GpuImage>,
    materials: &mut RenderAssets<PreparedUiMaterial<SurfaceUiMaterial>>,
    cache: &mut SurfaceBindingCache,
) -> bool {
    cache.bindings.retain(|key, _| {
        published.material_parameters.get(&key.material) == Some(&key.parameters)
            && published.image_generations.get(&key.image) == Some(&key.generation)
    });
    cache.parameters.retain(|material, buffer| {
        published.material_parameters.get(material) == Some(&(*buffer.get()).into())
    });
    let mut all_ready = true;
    for (&material_id, desired) in &published.desired {
        let Some(material) = materials.get_mut(material_id) else {
            tracing::trace!(?material_id, "surface material is not prepared yet");
            all_ready = false;
            continue;
        };
        let Some(image) = images.get(desired.image) else {
            tracing::trace!(?material_id, ?desired.image, "surface image is not prepared yet");
            all_ready = false;
            continue;
        };
        let key = SurfaceBindingCacheKey {
            material: material_id,
            image: desired.image,
            generation: desired.generation,
            parameters: desired.parameters.into(),
        };
        let bind_group = if let Some(bind_group) = cache.bindings.get(&key) {
            bind_group.clone()
        } else {
            // Late image promotion can precede Bevy's material-asset extraction.
            // Build immutable uniforms from the same snapshot used for the cache key.
            // Rotating images share these uniforms until the parameters change.
            let parameters = cache.parameters.entry(material_id).or_insert_with(|| {
                let mut buffer = UniformBuffer::from(desired.parameters);
                buffer.set_label(Some("weld surface parameters"));
                buffer.write_buffer(device, queue);
                buffer
            });
            let Some(uniform) = parameters.binding() else {
                warn!(?material_id, "surface parameter buffer is unavailable");
                all_ready = false;
                continue;
            };
            let entries = [
                BindGroupEntry {
                    binding: 0,
                    resource: BindingResource::TextureView(&image.texture_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: uniform,
                },
            ];
            let layout = pipeline_cache.get_bind_group_layout(&pipeline.ui_layout);
            let bind_group =
                device.create_bind_group("weld stable surface material", &layout, &entries);
            cache.bindings.insert(key, bind_group.clone());
            bind_group
        };
        material.bind_group = bind_group;
    }
    all_ready
}

#[cfg(all(test, feature = "test-support"))]
pub(super) mod tests {
    use super::*;
    use bevy::render::{
        RenderApp,
        render_resource::{BindGroupId, BufferId},
    };

    pub(crate) fn cache_allocations(app: &App) -> (HashSet<BindGroupId>, HashSet<BufferId>) {
        let cache = app
            .sub_app(RenderApp)
            .world()
            .resource::<SurfaceBindingCache>();
        (
            cache.bindings.values().map(BindGroup::id).collect(),
            cache
                .parameters
                .values()
                .filter_map(|uniform| uniform.buffer().map(|buffer| buffer.id()))
                .collect(),
        )
    }
}
