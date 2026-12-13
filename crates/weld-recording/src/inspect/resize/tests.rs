use super::{Sampler, Span};

#[test]
fn fractional_crop_weights_both_axes_and_excludes_stride_padding() {
    let sampler = Sampler {
        // A 1.25 logical pixel crop at 2x covers source pixels 0.25..2.75.
        columns: Span::axis(0.125, 1.25, 1.5, 3, 2),
        rows: Span::axis(0.5, 2., 3., 3, 1),
    };
    let mut pixels = Vec::new();
    for green in [0, 200, 0] {
        pixels.extend([
            [200, 0, 0, 255],
            [0, green, 0, 255],
            [0, 0, 200, 255],
            [255; 4],
        ]);
    }
    let mut result = Vec::new();
    sampler.render(pixels.as_flattened(), 16, |_, row| {
        result.extend_from_slice(row)
    });
    assert_eq!(result, [120, 40, 0, 255, 0, 40, 120, 255]);
}

#[test]
fn single_pixel_strokes_survive_a_fourfold_reduction_at_every_offset() {
    let sampler = Sampler {
        columns: Span::axis(0., 4., 4., 4, 1),
        rows: Span::axis(0., 4., 4., 4, 1),
    };
    for offset in 0..4 {
        let mut pixels = [[0, 0, 0, 255]; 16];
        for row in pixels.as_chunks_mut::<4>().0 {
            row[offset] = [255; 4];
        }
        let mut result = Vec::new();
        sampler.render(pixels.as_flattened(), 16, |_, row| {
            result.extend_from_slice(row)
        });
        assert_eq!(result, [64, 64, 64, 255]);
    }
}
