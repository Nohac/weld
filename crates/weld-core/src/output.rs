//! Native output identity, validated logical layouts, and pointer topology.

use anyhow::{Result, bail};
pub use weld_output::OutputScale;

use crate::{
    geometry::LogicalRect,
    input::{InputDelta, InputPosition},
    surface::{Extent, LogicalPoint},
};

const LOGICAL_EDGE_EPSILON: f64 = 1.0 / 256.0;
const ASSUMED_PIXELS_PER_INCH: f64 = 96.0;

/// Stable identity for one output during a Weld process lifetime.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OutputId(u64);

impl OutputId {
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Physical dimensions reported by an output connector.
///
/// These values come from display metadata and are advisory: hardware may
/// omit them or report inaccurate measurements.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputPhysicalSize {
    width_millimeters: u32,
    height_millimeters: u32,
}

/// Origin of the physical dimensions used for output placement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputFootprintProvenance {
    /// Connector metadata supplied nonzero dimensions in millimeters.
    Measured,
    /// Missing connector metadata was replaced with a 96-DPI mode-derived size.
    Assumed96Dpi,
}

/// Scale-independent output placement in physical millimeters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputFootprint {
    x_millimeters: f64,
    y_millimeters: f64,
    width_millimeters: f64,
    height_millimeters: f64,
    provenance: OutputFootprintProvenance,
}

impl OutputFootprint {
    fn from_mode(extent: Extent, physical_size: Option<OutputPhysicalSize>) -> Self {
        let (width_millimeters, height_millimeters, provenance) = match physical_size {
            Some(size) => (
                f64::from(size.width_millimeters()),
                f64::from(size.height_millimeters()),
                OutputFootprintProvenance::Measured,
            ),
            None => (
                f64::from(extent.width) * 25.4 / ASSUMED_PIXELS_PER_INCH,
                f64::from(extent.height) * 25.4 / ASSUMED_PIXELS_PER_INCH,
                OutputFootprintProvenance::Assumed96Dpi,
            ),
        };
        Self {
            x_millimeters: 0.0,
            y_millimeters: 0.0,
            width_millimeters,
            height_millimeters,
            provenance,
        }
    }

    pub const fn x_millimeters(self) -> f64 {
        self.x_millimeters
    }

    pub const fn y_millimeters(self) -> f64 {
        self.y_millimeters
    }

    pub const fn width_millimeters(self) -> f64 {
        self.width_millimeters
    }

    pub const fn height_millimeters(self) -> f64 {
        self.height_millimeters
    }

    pub const fn provenance(self) -> OutputFootprintProvenance {
        self.provenance
    }

    fn max_x(self) -> f64 {
        self.x_millimeters + self.width_millimeters
    }

    fn max_y(self) -> f64 {
        self.y_millimeters + self.height_millimeters
    }

    fn overlaps(self, other: Self) -> bool {
        self.x_millimeters < other.max_x()
            && self.max_x() > other.x_millimeters
            && self.y_millimeters < other.max_y()
            && self.max_y() > other.y_millimeters
    }

    fn with_position(self, x_millimeters: f64, y_millimeters: f64) -> Result<Self> {
        if !x_millimeters.is_finite() || !y_millimeters.is_finite() {
            bail!("output footprint position must be finite");
        }
        Ok(Self {
            x_millimeters,
            y_millimeters,
            ..self
        })
    }
}

impl OutputPhysicalSize {
    /// Returns `None` when either reported dimension is zero.
    pub const fn new(width_millimeters: u32, height_millimeters: u32) -> Option<Self> {
        if width_millimeters == 0 || height_millimeters == 0 {
            None
        } else {
            Some(Self {
                width_millimeters,
                height_millimeters,
            })
        }
    }

    pub const fn width_millimeters(self) -> u32 {
        self.width_millimeters
    }

    pub const fn height_millimeters(self) -> u32 {
        self.height_millimeters
    }
}

/// Stable facts about one discovered output, separate from mutable layout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputHead {
    id: OutputId,
    name: String,
    physical_size: Option<OutputPhysicalSize>,
    monitor_identifier: Option<String>,
}

impl OutputHead {
    pub fn new(
        id: OutputId,
        name: impl Into<String>,
        physical_size: Option<OutputPhysicalSize>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            physical_size,
            monitor_identifier: None,
        }
    }

    /// Attach an EDID manufacturer/model/serial identifier for configuration matching.
    pub fn with_monitor_identifier(mut self, identifier: Option<String>) -> Self {
        self.monitor_identifier = identifier;
        self
    }

    pub fn monitor_identifier(&self) -> Option<&str> {
        self.monitor_identifier.as_deref()
    }

    pub const fn id(&self) -> OutputId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub const fn physical_size(&self) -> Option<OutputPhysicalSize> {
        self.physical_size
    }
}

/// Enabled output state shared with application policy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputConfiguration {
    id: OutputId,
    extent: Extent,
    scale: OutputScale,
    position: LogicalPoint,
    footprint: OutputFootprint,
    primary: bool,
    presentation_rate: weld_client::PresentationRate,
}

impl OutputConfiguration {
    pub fn new(
        id: OutputId,
        extent: Extent,
        scale: OutputScale,
        position: LogicalPoint,
        primary: bool,
        physical_size: Option<OutputPhysicalSize>,
    ) -> Result<Self> {
        if extent.width == 0 || extent.height == 0 {
            bail!("output dimensions must be nonzero");
        }
        let configuration = Self {
            id,
            extent,
            scale,
            position,
            footprint: OutputFootprint::from_mode(extent, physical_size),
            primary,
            presentation_rate: weld_client::PresentationRate::HZ_60,
        };
        configuration.validate()?;
        Ok(configuration)
    }

    fn validate(self) -> Result<()> {
        if self.logical_width() < 1.0 || self.logical_height() < 1.0 {
            bail!("output scale leaves less than one logical pixel on an axis");
        }
        if !f64::from(self.position.x).is_finite() || !f64::from(self.position.y).is_finite() {
            bail!("output position must be finite");
        }
        if !self.footprint.width_millimeters.is_finite()
            || !self.footprint.height_millimeters.is_finite()
            || self.footprint.width_millimeters <= 0.0
            || self.footprint.height_millimeters <= 0.0
        {
            bail!("output footprint dimensions must be finite and positive");
        }
        if !self.footprint.x_millimeters.is_finite() || !self.footprint.y_millimeters.is_finite() {
            bail!("output footprint position must be finite");
        }
        Ok(())
    }

    pub const fn id(self) -> OutputId {
        self.id
    }

    pub const fn with_presentation_rate(mut self, rate: weld_client::PresentationRate) -> Self {
        self.presentation_rate = rate;
        self
    }

    pub const fn presentation_rate(self) -> weld_client::PresentationRate {
        self.presentation_rate
    }

    pub const fn extent(self) -> Extent {
        self.extent
    }

    pub const fn scale(self) -> OutputScale {
        self.scale
    }

    pub const fn position(self) -> LogicalPoint {
        self.position
    }

    pub const fn footprint(self) -> OutputFootprint {
        self.footprint
    }

    pub const fn is_primary(self) -> bool {
        self.primary
    }

    pub fn logical_width(self) -> f64 {
        f64::from(self.extent.width) / self.scale.value()
    }

    pub fn logical_height(self) -> f64 {
        f64::from(self.extent.height) / self.scale.value()
    }

    pub fn logical_rect(self) -> LogicalRect {
        LogicalRect::from_min_size(
            f64::from(self.position.x),
            f64::from(self.position.y),
            self.logical_width(),
            self.logical_height(),
        )
    }

    pub fn with_scale(self, scale: OutputScale) -> Result<Self> {
        let next = Self { scale, ..self };
        next.validate()?;
        Ok(next)
    }

    pub fn with_position(self, position: LogicalPoint) -> Result<Self> {
        let next = Self { position, ..self };
        next.validate()?;
        Ok(next)
    }

    pub fn with_footprint_position(self, x_millimeters: f64, y_millimeters: f64) -> Result<Self> {
        let next = Self {
            footprint: self.footprint.with_position(x_millimeters, y_millimeters)?,
            ..self
        };
        next.validate()?;
        Ok(next)
    }
}

/// Complete enabled layout at one host-loop revision.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputLayout {
    revision: u64,
    configurations: Vec<OutputConfiguration>,
}

impl OutputLayout {
    pub fn new(revision: u64, configurations: Vec<OutputConfiguration>) -> Result<Self> {
        validate_configurations(&configurations)?;
        Ok(Self {
            revision,
            configurations,
        })
    }

    pub const fn revision(&self) -> u64 {
        self.revision
    }

    pub fn configurations(&self) -> &[OutputConfiguration] {
        &self.configurations
    }

    pub fn configuration(&self, id: OutputId) -> Option<OutputConfiguration> {
        self.configurations
            .iter()
            .copied()
            .find(|configuration| configuration.id == id)
    }

    pub fn primary(&self) -> Option<OutputConfiguration> {
        self.configurations
            .iter()
            .copied()
            .find(|configuration| configuration.primary)
    }

    pub fn test_replacement(
        &self,
        base_revision: u64,
        configurations: Vec<OutputConfiguration>,
    ) -> Result<Self> {
        if base_revision != self.revision {
            bail!(
                "stale output layout revision {base_revision}; current revision is {}",
                self.revision
            );
        }
        Self::new(self.revision.saturating_add(1), configurations)
    }
}

fn validate_configurations(configurations: &[OutputConfiguration]) -> Result<()> {
    if configurations.is_empty() {
        bail!("an enabled output layout must contain at least one output");
    }
    if configurations
        .iter()
        .filter(|configuration| configuration.primary)
        .count()
        != 1
    {
        bail!("an output layout must contain exactly one primary output");
    }
    for (index, configuration) in configurations.iter().enumerate() {
        if configurations[..index]
            .iter()
            .any(|previous| previous.id == configuration.id)
        {
            bail!(
                "output layout contains duplicate output ID {:?}",
                configuration.id
            );
        }
        let rectangle = OutputRegion::from(*configuration).logical;
        if configurations[..index]
            .iter()
            .map(|previous| OutputRegion::from(*previous).logical)
            .any(|previous| previous.overlaps(rectangle))
        {
            bail!("enabled output rectangles must not overlap");
        }
        let footprint = configuration.footprint;
        if configurations[..index]
            .iter()
            .map(|previous| previous.footprint)
            .any(|previous| previous.overlaps(footprint))
        {
            bail!("enabled output footprints must not overlap");
        }
    }
    Ok(())
}

/// Output topology that resolves pointer motion against global logical rectangles.
///
/// Physical footprints remain output metadata for diagnostics and future
/// calibrated layouts, but do not affect ordinary pointer collision.
#[derive(Clone, Debug)]
pub struct OutputTopology {
    layout: OutputLayout,
    regions: Vec<OutputRegion>,
}

impl OutputTopology {
    pub fn new(layout: OutputLayout) -> Self {
        let regions = layout
            .configurations()
            .iter()
            .copied()
            .map(OutputRegion::from)
            .collect();
        Self { layout, regions }
    }

    pub const fn layout(&self) -> &OutputLayout {
        &self.layout
    }

    pub fn configuration(&self, id: OutputId) -> Option<OutputConfiguration> {
        self.layout.configuration(id)
    }

    pub fn primary_configuration(&self) -> Option<OutputConfiguration> {
        self.layout.primary()
    }

    pub fn output_at(&self, position: InputPosition) -> Option<OutputId> {
        self.region_at(position).map(|region| region.output)
    }

    pub fn primary_position(&self, normalized_x: f64, normalized_y: f64) -> InputPosition {
        let Some(primary) = self.layout.primary().map(OutputRegion::from) else {
            return InputPosition::new(0.0, 0.0);
        };
        let position = InputPosition::new(
            primary.logical.min_x() + normalized_x.clamp(0.0, 1.0) * primary.logical.width(),
            primary.logical.min_y() + normalized_y.clamp(0.0, 1.0) * primary.logical.height(),
        );
        primary.clamp(position)
    }

    pub fn constrain(&self, position: InputPosition) -> InputPosition {
        if self.region_at(position).is_some() {
            return position;
        }
        self.regions
            .iter()
            .map(|rectangle| rectangle.clamp(position))
            .min_by(|left, right| {
                squared_distance(*left, position).total_cmp(&squared_distance(*right, position))
            })
            .unwrap_or(position)
    }

    pub fn move_pointer(&self, start: InputPosition, delta: InputDelta) -> InputPosition {
        let logical_position = self.constrain(start);
        let Some(mut active) = self
            .region_at(logical_position)
            .or_else(|| self.layout.primary().map(OutputRegion::from))
        else {
            return logical_position;
        };
        let mut position = logical_position;
        let mut remaining = delta;
        let maximum_transitions = self.regions.len().saturating_mul(4).saturating_add(4);

        for _ in 0..maximum_transitions {
            if input_delta_is_negligible(remaining) {
                break;
            }
            let candidate = InputPosition::new(position.x + remaining.x, position.y + remaining.y);
            if active.contains(candidate) {
                return candidate;
            }

            let vertical_time = boundary_time(
                position.x,
                remaining.x,
                active.logical.min_x(),
                active.logical.max_x(),
            );
            let horizontal_time = boundary_time(
                position.y,
                remaining.y,
                active.logical.min_y(),
                active.logical.max_y(),
            );
            let time = vertical_time.min(horizontal_time).clamp(0.0, 1.0);
            position = InputPosition::new(
                position.x + remaining.x * time,
                position.y + remaining.y * time,
            );
            remaining = InputDelta::new(remaining.x * (1.0 - time), remaining.y * (1.0 - time));
            if input_delta_is_negligible(remaining) {
                break;
            }

            let hit_vertical = (vertical_time - time).abs() <= f64::EPSILON;
            let hit_horizontal = (horizontal_time - time).abs() <= f64::EPSILON;

            if hit_vertical {
                if let Some(next) = self.vertical_neighbor(active, position, remaining.x) {
                    position = next.enter_vertical(position, remaining.x);
                    active = next;
                } else if let Some((next, slide)) =
                    self.vertical_portal_in_path(active, position, remaining)
                {
                    position.y += remaining.y * slide;
                    remaining =
                        InputDelta::new(remaining.x * (1.0 - slide), remaining.y * (1.0 - slide));
                    position = next.enter_vertical(position, remaining.x);
                    active = next;
                } else {
                    position.x = if remaining.x >= 0.0 {
                        active.logical.max_x() - LOGICAL_EDGE_EPSILON
                    } else {
                        active.logical.min_x()
                    };
                    remaining.x = 0.0;
                }
                continue;
            }
            if hit_horizontal {
                if let Some(next) = self.horizontal_neighbor(active, position, remaining.y) {
                    position = next.enter_horizontal(position, remaining.y);
                    active = next;
                } else if let Some((next, slide)) =
                    self.horizontal_portal_in_path(active, position, remaining)
                {
                    position.x += remaining.x * slide;
                    remaining =
                        InputDelta::new(remaining.x * (1.0 - slide), remaining.y * (1.0 - slide));
                    position = next.enter_horizontal(position, remaining.y);
                    active = next;
                } else {
                    position.y = if remaining.y >= 0.0 {
                        active.logical.max_y() - LOGICAL_EDGE_EPSILON
                    } else {
                        active.logical.min_y()
                    };
                    remaining.y = 0.0;
                }
            }
        }
        active.clamp(position)
    }

    fn region_at(&self, position: InputPosition) -> Option<OutputRegion> {
        self.regions
            .iter()
            .copied()
            .find(|rectangle| rectangle.contains(position))
    }

    fn vertical_neighbor(
        &self,
        current: OutputRegion,
        position: InputPosition,
        direction: f64,
    ) -> Option<OutputRegion> {
        self.regions.iter().copied().find(|candidate| {
            let touches = if direction >= 0.0 {
                logically_equal(current.logical.max_x(), candidate.logical.min_x())
            } else {
                logically_equal(current.logical.min_x(), candidate.logical.max_x())
            };
            touches
                && position.y >= candidate.logical.min_y()
                && position.y < candidate.logical.max_y()
        })
    }

    fn horizontal_neighbor(
        &self,
        current: OutputRegion,
        position: InputPosition,
        direction: f64,
    ) -> Option<OutputRegion> {
        self.regions.iter().copied().find(|candidate| {
            let touches = if direction >= 0.0 {
                logically_equal(current.logical.max_y(), candidate.logical.min_y())
            } else {
                logically_equal(current.logical.min_y(), candidate.logical.max_y())
            };
            touches
                && position.x >= candidate.logical.min_x()
                && position.x < candidate.logical.max_x()
        })
    }

    fn vertical_portal_in_path(
        &self,
        current: OutputRegion,
        position: InputPosition,
        remaining: InputDelta,
    ) -> Option<(OutputRegion, f64)> {
        self.regions
            .iter()
            .copied()
            .filter(|candidate| {
                if remaining.x >= 0.0 {
                    logically_equal(current.logical.max_x(), candidate.logical.min_x())
                } else {
                    logically_equal(current.logical.min_x(), candidate.logical.max_x())
                }
            })
            .filter_map(|candidate| {
                let (minimum, maximum) = current.vertical_portal(candidate)?;
                interval_entry_fraction(
                    position.y,
                    remaining.y,
                    minimum,
                    maximum,
                    LOGICAL_EDGE_EPSILON,
                )
                .map(|fraction| (candidate, fraction))
            })
            .min_by(|(_, left), (_, right)| left.total_cmp(right))
    }

    fn horizontal_portal_in_path(
        &self,
        current: OutputRegion,
        position: InputPosition,
        remaining: InputDelta,
    ) -> Option<(OutputRegion, f64)> {
        self.regions
            .iter()
            .copied()
            .filter(|candidate| {
                if remaining.y >= 0.0 {
                    logically_equal(current.logical.max_y(), candidate.logical.min_y())
                } else {
                    logically_equal(current.logical.min_y(), candidate.logical.max_y())
                }
            })
            .filter_map(|candidate| {
                let (minimum, maximum) = current.horizontal_portal(candidate)?;
                interval_entry_fraction(
                    position.x,
                    remaining.x,
                    minimum,
                    maximum,
                    LOGICAL_EDGE_EPSILON,
                )
                .map(|fraction| (candidate, fraction))
            })
            .min_by(|(_, left), (_, right)| left.total_cmp(right))
    }
}

#[derive(Clone, Copy, Debug)]
struct OutputRegion {
    output: OutputId,
    logical: LogicalRect,
}

impl OutputRegion {
    fn contains(self, position: InputPosition) -> bool {
        self.logical.contains(position.x, position.y)
    }

    fn clamp(self, position: InputPosition) -> InputPosition {
        let (x, y) = self
            .logical
            .clamp(position.x, position.y, LOGICAL_EDGE_EPSILON);
        InputPosition::new(x, y)
    }

    fn enter_vertical(self, position: InputPosition, direction: f64) -> InputPosition {
        let mut position = self.clamp(position);
        position.x = if direction >= 0.0 {
            self.logical.min_x()
        } else {
            self.logical.max_x() - LOGICAL_EDGE_EPSILON
        };
        position
    }

    fn enter_horizontal(self, position: InputPosition, direction: f64) -> InputPosition {
        let mut position = self.clamp(position);
        position.y = if direction >= 0.0 {
            self.logical.min_y()
        } else {
            self.logical.max_y() - LOGICAL_EDGE_EPSILON
        };
        position
    }

    fn vertical_portal(self, other: Self) -> Option<(f64, f64)> {
        let minimum = self.logical.min_y().max(other.logical.min_y());
        let maximum = self.logical.max_y().min(other.logical.max_y());
        (minimum < maximum).then_some((minimum, maximum))
    }

    fn horizontal_portal(self, other: Self) -> Option<(f64, f64)> {
        let minimum = self.logical.min_x().max(other.logical.min_x());
        let maximum = self.logical.max_x().min(other.logical.max_x());
        (minimum < maximum).then_some((minimum, maximum))
    }
}

impl From<OutputConfiguration> for OutputRegion {
    fn from(configuration: OutputConfiguration) -> Self {
        let left = f64::from(configuration.position.x);
        let top = f64::from(configuration.position.y);
        Self {
            output: configuration.id,
            logical: LogicalRect::from_min_size(
                left,
                top,
                configuration.logical_width(),
                configuration.logical_height(),
            ),
        }
    }
}

fn input_delta_is_negligible(delta: InputDelta) -> bool {
    delta.x.abs() <= f64::EPSILON && delta.y.abs() <= f64::EPSILON
}

fn interval_entry_fraction(
    position: f64,
    delta: f64,
    minimum: f64,
    maximum: f64,
    epsilon: f64,
) -> Option<f64> {
    if position >= minimum && position < maximum {
        return Some(0.0);
    }
    if delta > 0.0 && position < minimum {
        let fraction = (minimum - position) / delta;
        (0.0..=1.0).contains(&fraction).then_some(fraction)
    } else if delta < 0.0 && position >= maximum {
        let fraction = (maximum - epsilon - position) / delta;
        (0.0..=1.0).contains(&fraction).then_some(fraction)
    } else {
        None
    }
}

fn boundary_time(position: f64, delta: f64, minimum: f64, maximum: f64) -> f64 {
    if delta > 0.0 {
        (maximum - position) / delta
    } else if delta < 0.0 {
        (minimum - position) / delta
    } else {
        f64::INFINITY
    }
}

fn logically_equal(left: f64, right: f64) -> bool {
    (left - right).abs() <= LOGICAL_EDGE_EPSILON
}

fn squared_distance(left: InputPosition, right: InputPosition) -> f64 {
    let x = left.x - right.x;
    let y = left.y - right.y;
    x * x + y * y
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
