//! Preserve a completed output before its display allocation is reused.
use crate::host::{CompositionFrame, CompositionTargetView};
use anyhow::{Result, ensure};

pub(crate) fn snapshot_composition(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    frame: &CompositionFrame,
    previous: Option<CompositionFrame>,
) -> Result<CompositionFrame> {
    let target = frame.target();
    if let Some(texture) = frame.owned_texture() {
        return Ok(CompositionFrame::owned(target.clone(), texture.clone()));
    }
    let source = target.view().texture();
    ensure!(
        source.usage().contains(wgpu::TextureUsages::COPY_SRC),
        "output cannot be copied for capture"
    );
    let extent = target.extent();
    let snapshot = previous
        .filter(|previous| {
            previous.target().extent() == extent && previous.target().format() == target.format()
        })
        .unwrap_or_else(|| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("retained output capture"),
                size: source.size(),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: target.format(),
                usage: wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            CompositionFrame::owned(
                CompositionTargetView::new(
                    texture.create_view(&Default::default()),
                    extent,
                    target.format(),
                ),
                texture,
            )
        });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("retain completed output"),
    });
    encoder.copy_texture_to_texture(
        source.as_image_copy(),
        snapshot.target().view().texture().as_image_copy(),
        source.size(),
    );
    // The physical renderer's foreign release barrier expects COLOR_TARGET.
    // Restore wgpu's tracked state before its overlay and release submissions.
    encoder.transition_resources(
        std::iter::empty(),
        std::iter::once(wgpu::TextureTransition {
            texture: source,
            selector: None,
            state: wgpu::TextureUses::COLOR_TARGET,
        }),
    );
    queue.submit([encoder.finish()]);
    Ok(snapshot)
}
