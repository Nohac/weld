use weld_client::Extent;
pub(crate) use weld_client::WindowPreference;

/// Logical presentation coordinates derived from Android's physical content area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Viewport {
    pub video: [f64; 4],
    pub safe: [f64; 4],
    pub preference: WindowPreference,
}

impl Viewport {
    pub fn new(window: [u32; 2], content: [i32; 4], density: f64) -> Option<Self> {
        if window.contains(&0) || !density.is_finite() || !(0.5..=8.0).contains(&density) {
            return None;
        }
        // Empty rectangles precede Android's first inset notification.
        let [left, top, right, bottom] = content.map(f64::from);
        let left = left.clamp(0.0, f64::from(window[0]));
        let top = top.clamp(0.0, f64::from(window[1]));
        let width = right.min(f64::from(window[0])) - left;
        let height = bottom.min(f64::from(window[1])) - top;
        if width < density || height < density {
            return None;
        }
        let safe = [
            left / density,
            top / density,
            width / density,
            height / density,
        ];
        let video = [
            0.0,
            0.0,
            f64::from(window[0]) / density,
            f64::from(window[1]) / density,
        ];
        let scale_120 = (density * 120.0).round() as u32;
        // Provisional phone request-size policy, including legacy integer-scale
        // buffers. Actual decoder support is validated when opening the codec.
        let max_logical = 3840.0 / f64::from(scale_120.div_ceil(120));
        let reduction = (max_logical / video[2].max(video[3])).min(1.0);
        Some(Self {
            video,
            safe,
            preference: WindowPreference {
                size: Extent::new(
                    (video[2] * reduction).floor().max(1.0) as u32,
                    (video[3] * reduction).floor().max(1.0) as u32,
                ),
                scale_120,
            },
        })
    }
}

/// Fit committed content into the available logical rectangle.
pub(crate) fn fit_rect(area: [f64; 4], content: [f64; 2]) -> [f64; 4] {
    if area.into_iter().chain(content).any(|v| !v.is_finite())
        || area[2..].iter().chain(content.iter()).any(|v| *v <= 0.0)
    {
        return [0.0; 4];
    }
    let scale = (area[2] / content[0]).min(area[3] / content[1]);
    let width = content[0] * scale;
    let height = content[1] * scale;
    [
        area[0] + (area[2] - width) / 2.0,
        area[1] + (area[3] - height) / 2.0,
        width,
        height,
    ]
}

