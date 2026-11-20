//! Wayland output metrics and surface scale advertisement.

use anyhow::{Context, Result, bail};
use smithay::{
    output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Rectangle, Transform},
    wayland::{
        compositor::{send_surface_state, with_states},
        fractional_scale::with_fractional_scale,
    },
};

use crate::{OutputId, OutputScale};

#[derive(Clone)]
pub(crate) struct OutputDescriptor {
    pub(crate) name: String,
    pub(crate) physical_properties: PhysicalProperties,
}

/// One Wayland output global installed when the compositor server starts.
#[derive(Clone)]
pub(crate) struct ServerOutputDefinition {
    pub(crate) id: OutputId,
    pub(crate) descriptor: OutputDescriptor,
    pub(crate) metrics: OutputMetrics,
    pub(crate) logical_position: (i32, i32),
    pub(crate) primary: bool,
}

impl super::ServerOutput {
    pub(super) fn logical_bounds(&self) -> Rectangle<i32, Logical> {
        let size = self
            .metrics
            .mode()
            .size
            .to_f64()
            .to_logical(self.metrics.scale_factor())
            .to_i32_round();
        Rectangle::new(
            self.logical_position.into(),
            self.native.current_transform().transform_size(size),
        )
    }
}

impl OutputDescriptor {
    pub(crate) fn nested() -> Self {
        Self {
            name: "weld-nested".to_owned(),
            physical_properties: PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Weld".to_owned(),
                model: "Nested".to_owned(),
                serial_number: "development".to_owned(),
            },
        }
    }
}

/// Physical host extent plus the effective logical scale advertised to
/// clients.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OutputMetrics {
    physical_width: i32,
    physical_height: i32,
    refresh_millihertz: i32,
    scale_factor: f64,
}

impl OutputMetrics {
    pub(crate) fn new(
        physical_width: u32,
        physical_height: u32,
        scale: OutputScale,
    ) -> Result<Self> {
        if physical_width == 0 || physical_height == 0 {
            bail!("output dimensions must be nonzero");
        }
        let metrics = Self {
            physical_width: i32::try_from(physical_width).context("output width exceeds i32")?,
            physical_height: i32::try_from(physical_height).context("output height exceeds i32")?,
            refresh_millihertz: 60_000,
            scale_factor: scale.value(),
        };
        metrics.validate_logical_size()?;
        Ok(metrics)
    }

    pub(crate) fn with_refresh_millihertz(mut self, refresh_millihertz: i32) -> Result<Self> {
        if refresh_millihertz <= 0 {
            bail!("output refresh must be positive");
        }
        self.refresh_millihertz = refresh_millihertz;
        Ok(self)
    }

    fn validate_logical_size(self) -> Result<()> {
        for physical in [self.physical_width, self.physical_height] {
            let logical = f64::from(physical) / self.scale_factor;
            if !logical.is_finite() || !(1.0..=f64::from(i32::MAX)).contains(&logical) {
                bail!("logical output dimensions exceed the Wayland integer range");
            }
        }
        Ok(())
    }

    pub(super) fn mode(self) -> OutputMode {
        OutputMode {
            size: (self.physical_width, self.physical_height).into(),
            refresh: self.refresh_millihertz,
        }
    }

    pub(super) fn scale(self) -> Scale {
        Scale::Fractional(self.scale_factor)
    }

    pub(crate) const fn scale_factor(self) -> f64 {
        self.scale_factor
    }

    pub(crate) const fn physical_width(self) -> u32 {
        self.physical_width as u32
    }

    pub(crate) const fn physical_height(self) -> u32 {
        self.physical_height as u32
    }
}

pub(super) fn install_output_metrics(
    output: &Output,
    previous: OutputMetrics,
    next: OutputMetrics,
) {
    let previous_mode = previous.mode();
    let next_mode = next.mode();
    output.change_current_state(Some(next_mode), None, Some(next.scale()), None);
    output.set_preferred(next_mode);
    if previous_mode != next_mode {
        output.delete_mode(previous_mode);
    }
}

pub(super) fn send_preferred_surface_scale(output: &Output, surface: &WlSurface) {
    send_surface_scale(output.current_scale().fractional_scale(), surface);
}

pub(super) fn send_surface_scale(scale: f64, surface: &WlSurface) {
    let integer_scale = scale.ceil().min(f64::from(i32::MAX)) as i32;
    with_states(surface, |states| {
        send_surface_state(surface, states, integer_scale, Transform::Normal);
        with_fractional_scale(states, |fractional_scale| {
            fractional_scale.set_preferred_scale(scale);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_metrics_reject_invalid_logical_extents() {
        assert!(OutputMetrics::new(0, 800, OutputScale::default()).is_err());
        let excessive_scale = OutputScale::new(1_000.0).expect("valid positive scale");
        assert!(OutputMetrics::new(800, 600, excessive_scale).is_err());
        assert!(
            OutputMetrics::new(
                800,
                600,
                OutputScale::new(f64::MIN_POSITIVE).expect("positive scale")
            )
            .is_err()
        );
    }

    #[test]
    fn explicit_refresh_preserves_physical_mode() {
        let metrics = OutputMetrics::new(2560, 1600, OutputScale::default())
            .expect("valid metrics")
            .with_refresh_millihertz(120_000)
            .expect("valid refresh");

        assert_eq!(metrics.physical_width(), 2560);
        assert_eq!(metrics.physical_height(), 1600);
        assert_eq!(metrics.mode().refresh, 120_000);
        assert_eq!(metrics.scale_factor(), 1.0);
    }
}
