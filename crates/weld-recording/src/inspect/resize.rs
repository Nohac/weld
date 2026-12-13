//! Area filtering in visible frame coordinates. All selected tiles share
//! the same crop and dimensions, so calculate pixel coverage once per sheet.

#[cfg(test)]
mod tests;

use crate::{Info, Region};

pub(super) struct Sampler {
    columns: Vec<Span>,
    rows: Vec<Span>,
}

/// Source pixels covered by one destination pixel along an axis. Only the
/// two ends can be partially covered, even for a very large reduction.
struct Span {
    first: usize,
    last: usize,
    first_weight: f64,
    last_weight: f64,
    full_weight: f64,
}

impl Span {
    fn axis(origin: f32, length: f32, logical: f32, visible: u32, output: u32) -> Vec<Self> {
        let scale = f64::from(visible) / f64::from(logical);
        let start = f64::from(origin) * scale;
        let step = f64::from(length) / f64::from(logical) * f64::from(visible) / f64::from(output);
        (0..output)
            .map(|i| {
                let left = start + f64::from(i) * step;
                let right = (start + f64::from(i + 1) * step).min(f64::from(visible));
                // Preserve exact pixels at native size and when zooming in.
                if step <= 1.0 || right <= left {
                    let pixel = ((left + step * 0.5) as usize).min(visible as usize - 1);
                    return Self {
                        first: pixel,
                        last: pixel,
                        first_weight: 1.,
                        last_weight: 1.,
                        full_weight: 1.,
                    };
                }
                let first = left.floor() as usize;
                let last = right.ceil() as usize - 1;
                let full_weight = (right - left).recip();
                Self {
                    first,
                    last,
                    first_weight: ((first + 1) as f64 - left) * full_weight,
                    last_weight: (right - last as f64) * full_weight,
                    full_weight,
                }
            })
            .collect()
    }

    fn samples(&self) -> impl Iterator<Item = (usize, f64)> {
        (self.first..=self.last).map(|index| {
            let weight = if index == self.first {
                self.first_weight
            } else if index == self.last {
                self.last_weight
            } else {
                self.full_weight
            };
            (index, weight)
        })
    }
}

impl Sampler {
    pub(super) fn new(info: &Info, crop: Region, width: u32, height: u32) -> Self {
        Self {
            columns: Span::axis(crop.x, crop.width, info.region.width, info.width, width),
            rows: Span::axis(crop.y, crop.height, info.region.height, info.height, height),
        }
    }

    pub(super) fn render(&self, rgba: &[u8], stride: usize, mut emit: impl FnMut(usize, &[u8])) {
        // A native-resolution crop can copy each visible row directly.
        if let Some(first) = self.columns.first()
            && self
                .columns
                .iter()
                .enumerate()
                .all(|(x, span)| span.first == first.first + x && span.first == span.last)
            && self.rows.iter().all(|span| span.first == span.last)
        {
            for (y, span) in self.rows.iter().enumerate() {
                let start = span.first * stride + first.first * 4;
                emit(y, &rgba[start..start + self.columns.len() * 4]);
            }
            return;
        }
        let mut row = vec![[0.; 4]; self.columns.len()];
        let mut pixels = vec![0; self.columns.len() * 4];
        for (y, vertical) in self.rows.iter().enumerate() {
            row.fill([0.; 4]);
            for (sy, wy) in vertical.samples() {
                let source = rgba[sy * stride..][..stride].as_chunks::<4>().0;
                for (sum, horizontal) in row.iter_mut().zip(&self.columns) {
                    for (sx, wx) in horizontal.samples() {
                        let weight = wy * wx;
                        for (channel, value) in sum.iter_mut().zip(source[sx]) {
                            *channel += f64::from(value) * weight;
                        }
                    }
                }
            }
            for (dst, value) in pixels.iter_mut().zip(row.as_flattened()) {
                *dst = value.round() as u8;
            }
            emit(y, &pixels);
        }
    }
}
