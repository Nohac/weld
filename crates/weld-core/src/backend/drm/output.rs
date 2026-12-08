//! DRM connector discovery and deterministic startup layout.

use std::time::Duration;

use crate::{
    OutputConfiguration, OutputFootprintProvenance, OutputHead, OutputId, OutputPhysicalSize,
    OutputScale,
    server::{OutputDescriptor, OutputMetrics, ServerOutputDefinition},
    surface::{Extent, LogicalPoint},
};
use anyhow::{Context, Result};
use smithay::{
    backend::drm::DrmDeviceFd,
    output::{Mode as SmithayMode, PhysicalProperties},
    reexports::drm::control::{Device as ControlDevice, Mode, ModeTypeFlags, connector, crtc},
};
use smithay_drm_extras::{
    display_info,
    drm_scanner::{DrmScanEvent, DrmScanner},
};
use weld_output::{OutputSelector, OutputSettings};

pub(super) struct SelectedOutput {
    pub(super) connector: connector::Info,
    pub(super) crtc: crtc::Handle,
    pub(super) mode: Mode,
    pub(super) id: OutputId,
    pub(super) head: OutputHead,
    pub(super) configuration: OutputConfiguration,
    pub(super) definition: ServerOutputDefinition,
    pub(super) frame_interval: Duration,
    pub(super) default_scale: OutputScale,
}

pub(super) fn select_outputs(
    drm: &DrmDeviceFd,
    primary_scale: OutputScale,
    settings: &OutputSettings,
) -> Result<Vec<SelectedOutput>> {
    let mut scanner: DrmScanner = DrmScanner::new();
    let mut connected = scanner
        .scan_connectors(drm)?
        .into_iter()
        .filter_map(|event| match event {
            DrmScanEvent::Connected {
                connector,
                crtc: Some(crtc),
            } if !connector.modes().is_empty() && !is_non_desktop(drm, connector.handle()) => {
                Some((connector, crtc))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    connected.sort_by_key(|(connector, _)| {
        let name = connector_name(connector);
        let (external, _) = connector_order(&name);
        (external, name)
    });
    if connected.is_empty() {
        anyhow::bail!("no connected desktop connector with a usable CRTC and mode");
    }
    let mut discovered = connected
        .into_iter()
        .enumerate()
        .map(|(index, (connector, crtc))| {
            let mode_index = preferred_mode_index(
                connector
                    .modes()
                    .iter()
                    .map(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED)),
            )
            .context("selected DRM connector has no mode")?;
            let mode = connector.modes()[mode_index];
            let id = OutputId::new(index as u64 + 1);
            let (head, properties) = read_output_identity(drm, &connector, id)?;
            let mode_size = mode.size();
            let extent = Extent::new(u32::from(mode_size.0), u32::from(mode_size.1));
            let scale = if index == 0 {
                primary_scale
            } else {
                OutputScale::default()
            };
            let scale = settings.scale_for(head.name(), head.monitor_identifier()).unwrap_or(scale);
            tracing::info!(connector = %head.name(), identifier = ?head.monitor_identifier(), scale = scale.value(), "configured DRM output");
            let configuration = OutputConfiguration::new(
                id,
                extent,
                scale,
                LogicalPoint::ZERO,
                index == 0,
                head.physical_size(),
            )?;
            let rate = weld_client::PresentationRate::try_from(u32::try_from(
                SmithayMode::from(mode).refresh,
            )?)
            .map_err(anyhow::Error::msg)?;
            let configuration = configuration.with_presentation_rate(rate);
            Ok::<_, anyhow::Error>((connector, crtc, mode, head, properties, configuration))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut configurations = discovered.iter().map(|entry| entry.5).collect::<Vec<_>>();
    center_primary_below_others(&mut configurations)?;
    warn_unmatched_outputs(settings, discovered.iter().map(|entry| &entry.3));

    discovered
        .drain(..)
        .zip(configurations)
        .map(
            |((connector, crtc, mode, head, properties, _), configuration)| {
                let id = configuration.id();
                let smithay_mode = SmithayMode::from(mode);
                let metrics = metrics_for_configuration(configuration, mode)?;
                let definition = ServerOutputDefinition {
                    id,
                    descriptor: OutputDescriptor {
                        name: head.name().to_owned(),
                        physical_properties: properties,
                    },
                    metrics,
                    logical_position: (
                        logical_coordinate(configuration.position().x)?,
                        logical_coordinate(configuration.position().y)?,
                    ),
                    primary: configuration.is_primary(),
                };
                Ok(SelectedOutput {
                    connector,
                    crtc,
                    mode,
                    id,
                    head,
                    configuration,
                    definition,
                    frame_interval: refresh_interval(smithay_mode.refresh)?,
                    default_scale: if configuration.is_primary() {
                        primary_scale
                    } else {
                        OutputScale::default()
                    },
                })
            },
        )
        .collect()
}

fn read_output_identity(
    drm: &DrmDeviceFd,
    connector: &connector::Info,
    id: OutputId,
) -> Result<(OutputHead, PhysicalProperties)> {
    let physical_size = connector
        .size()
        .and_then(|(width, height)| OutputPhysicalSize::new(width, height));
    let monitor = display_info::for_connector(drm, connector.handle());
    let make = monitor
        .as_ref()
        .and_then(|info| info.make())
        .unwrap_or_else(|| "Unknown".into());
    let model = monitor
        .as_ref()
        .and_then(|info| info.model())
        .unwrap_or_else(|| "Unknown".into());
    let serial_number = monitor
        .as_ref()
        .and_then(|info| info.serial())
        .unwrap_or_else(|| "Unknown".into());
    let identifier = monitor
        .as_ref()
        .map(|_| format!("{make} {model} {serial_number}"));
    let head = OutputHead::new(id, connector_name(connector), physical_size)
        .with_monitor_identifier(identifier);
    let size = physical_size
        .map(|size| {
            Ok::<_, anyhow::Error>((
                i32::try_from(size.width_millimeters())
                    .context("connector physical width exceeds i32")?,
                i32::try_from(size.height_millimeters())
                    .context("connector physical height exceeds i32")?,
            ))
        })
        .transpose()?
        .unwrap_or_default();
    Ok((
        head,
        PhysicalProperties {
            size: size.into(),
            subpixel: connector.subpixel().into(),
            make,
            model,
            serial_number,
        },
    ))
}

pub(super) fn warn_unmatched_outputs<'a>(
    settings: &OutputSettings,
    outputs: impl Iterator<Item = &'a OutputHead> + Clone,
) {
    for rule in &settings.scales {
        if let OutputSelector::Named(name) = &rule.selector
            && !outputs.clone().any(|output| {
                rule.selector
                    .matches(output.name(), output.monitor_identifier())
            })
        {
            tracing::warn!(selector = %name, "output scale rule has no matching connector or monitor identifier");
        }
    }
}

/// Validate the complete candidate before changing protocol or presentation state.
pub(super) fn rescale_outputs(
    current: &[OutputConfiguration],
    scales: impl IntoIterator<Item = (OutputId, OutputScale)>,
) -> Result<Vec<OutputConfiguration>> {
    let mut candidate = current.to_vec();
    for (id, scale) in scales {
        let output = candidate
            .iter_mut()
            .find(|output| output.id() == id)
            .context("scaled output is not configured")?;
        *output = output.with_scale(scale)?;
        OutputMetrics::new(output.extent().width, output.extent().height, scale)?;
    }
    center_primary_below_others(&mut candidate)?;
    crate::OutputLayout::new(0, candidate.clone())?;
    Ok(candidate)
}

pub(super) fn center_primary_below_others(
    configurations: &mut [OutputConfiguration],
) -> Result<()> {
    if configurations.is_empty() {
        return Ok(());
    }
    let primary_index = configurations
        .iter()
        .position(|output| output.is_primary())
        .context("startup output layout has no primary output")?;
    if configurations.len() == 1 {
        configurations[primary_index] = configurations[primary_index]
            .with_position(LogicalPoint::ZERO)?
            .with_footprint_position(0.0, 0.0)?;
        return Ok(());
    }

    let primary = configurations[primary_index];
    let logical_row_width = configurations
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != primary_index)
        .map(|(_, output)| output.logical_width())
        .sum::<f64>();
    let logical_row_height = configurations
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != primary_index)
        .map(|(_, output)| output)
        .map(|output| output.logical_height())
        .fold(0.0, f64::max);
    let logical_width = logical_row_width.max(primary.logical_width());
    let mut logical_x = (logical_width - logical_row_width) / 2.0;
    for (index, output) in configurations.iter_mut().enumerate() {
        if index == primary_index {
            continue;
        }
        let position_x = topology_coordinate(logical_x)?;
        *output = output.with_position(LogicalPoint::new(position_x, 0.0))?;
        logical_x = f64::from(position_x) + output.logical_width();
    }
    configurations[primary_index] = primary.with_position(LogicalPoint::new(
        topology_coordinate((logical_width - primary.logical_width()) / 2.0)?,
        topology_coordinate(logical_row_height)?,
    ))?;

    let physical_row_width = configurations
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != primary_index)
        .map(|(_, output)| output)
        .map(|output| output.footprint().width_millimeters())
        .sum::<f64>();
    let physical_row_height = configurations
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != primary_index)
        .map(|(_, output)| output)
        .map(|output| output.footprint().height_millimeters())
        .fold(0.0, f64::max);
    let physical_width = physical_row_width.max(primary.footprint().width_millimeters());
    let mut physical_x = (physical_width - physical_row_width) / 2.0;
    for (index, output) in configurations.iter_mut().enumerate() {
        if index == primary_index {
            continue;
        }
        *output = output.with_footprint_position(physical_x, 0.0)?;
        physical_x += output.footprint().width_millimeters();
    }
    configurations[primary_index] = configurations[primary_index].with_footprint_position(
        (physical_width - primary.footprint().width_millimeters()) / 2.0,
        physical_row_height,
    )?;
    Ok(())
}

fn topology_coordinate(value: f64) -> Result<f32> {
    if !value.is_finite() || value < f64::from(f32::MIN) || value > f64::from(f32::MAX) {
        anyhow::bail!("output topology coordinate exceeds f32");
    }
    let coordinate = value as f32;
    Ok(if f64::from(coordinate) < value {
        coordinate.next_up()
    } else {
        coordinate
    })
}

pub(super) fn logical_coordinate(value: f32) -> Result<i32> {
    if !value.is_finite() || value < i32::MIN as f32 || value > i32::MAX as f32 {
        anyhow::bail!("output topology coordinate exceeds i32");
    }
    Ok(value.round() as i32)
}

pub(super) fn metrics_for_configuration(
    configuration: OutputConfiguration,
    mode: Mode,
) -> Result<OutputMetrics> {
    OutputMetrics::new(
        configuration.extent().width,
        configuration.extent().height,
        configuration.scale(),
    )?
    .with_refresh_millihertz(SmithayMode::from(mode).refresh)
}

pub(super) fn scale_matching_physical_density(
    target: OutputConfiguration,
    reference: OutputConfiguration,
) -> Option<OutputScale> {
    let target_footprint = target.footprint();
    let reference_footprint = reference.footprint();
    if target_footprint.provenance() != OutputFootprintProvenance::Measured
        || reference_footprint.provenance() != OutputFootprintProvenance::Measured
    {
        return None;
    }
    let target_pixels = f64::from(target.extent().width).hypot(f64::from(target.extent().height));
    let target_millimeters = target_footprint
        .width_millimeters()
        .hypot(target_footprint.height_millimeters());
    let reference_pixels =
        f64::from(reference.extent().width).hypot(f64::from(reference.extent().height));
    let reference_millimeters = reference_footprint
        .width_millimeters()
        .hypot(reference_footprint.height_millimeters());
    let target_density = target_pixels / target_millimeters;
    let reference_logical_density =
        reference_pixels / reference_millimeters / reference.scale().value();
    OutputScale::new(target_density / reference_logical_density).ok()
}

fn connector_name(connector: &connector::Info) -> String {
    format!(
        "{}-{}",
        connector.interface().as_str(),
        connector.interface_id()
    )
}

fn is_internal_connector(name: &str) -> bool {
    ["eDP-", "LVDS-", "DSI-"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn connector_order(name: &str) -> (bool, &str) {
    (!is_internal_connector(name), name)
}

fn preferred_mode_index(preferred: impl IntoIterator<Item = bool>) -> Option<usize> {
    let mut first = None;
    for (index, preferred) in preferred.into_iter().enumerate() {
        first.get_or_insert(index);
        if preferred {
            return Some(index);
        }
    }
    first
}

fn is_non_desktop(drm: &DrmDeviceFd, connector: connector::Handle) -> bool {
    drm.get_properties(connector)
        .ok()
        .and_then(|properties| {
            properties.into_iter().find_map(|(handle, value)| {
                let info = drm.get_property(handle).ok()?;
                (info.name().to_str() == Ok("non-desktop"))
                    .then(|| info.value_type().convert_value(value).as_boolean())
                    .flatten()
            })
        })
        .unwrap_or(false)
}

fn refresh_interval(refresh_millihertz: i32) -> Result<Duration> {
    let refresh = u64::try_from(refresh_millihertz)
        .ok()
        .filter(|refresh| *refresh > 0)
        .context("output refresh must be positive")?;
    Ok(Duration::from_nanos(1_000_000_000_000_u64 / refresh))
}
