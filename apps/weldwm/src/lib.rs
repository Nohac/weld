//! Standard Weld compositor distribution and backend selection.

mod arguments;
mod bitrate_budget;
mod config;
mod control;
mod devices;
mod headless;
mod iroh_host;
mod overlay;
mod remote_control;
mod telemetry;

pub mod benchmark;

use anyhow::{Context, Result};
use clap::Parser;
use overlay::OutputTopologyOverlayPlugin;
use std::time::Duration;
use weld_app::{
    WeldApp,
    input::{GlobalShortcutPlugin, VirtualTerminalShortcutPlugin},
};
use weld_core::{runtime::RuntimeOptions, surface::Extent};
use weld_hoist::{HoistEndpointRegistry, HoistPlugin, loopback_registration};
use weld_hoist_encoded::native::registration::{
    SourceRegistrationOptions, destination_registration as iroh_destination_registration,
    source_registration as iroh_source_registration,
};
use weld_hoist_iroh::IrohHost;
use weld_hoist_local::{
    EncodedSourceRegistrationOptions, LocalPacketConnection, LocalPacketListener, LocalPeerRole,
    LocalSurfaceMode, bootstrap_destination, bootstrap_source, encoded_destination_registration,
    encoded_source_registration, local_destination_registration, local_source_registration,
};
use weld_ssd::SsdPlugin;
use weld_tile::TilePlugin;
use weld_window::WindowPlugin;
use weld_window_ui::WindowUiPlugin;

pub use arguments::{AppArguments, BackendKind};

pub fn run(mut arguments: AppArguments) -> Result<()> {
    telemetry::initialize()?;
    if arguments.validate_config {
        return config::validate_configuration(&config::discover(arguments.config.as_deref())?);
    }
    validate_session_arguments(&arguments)?;
    let backend = match arguments.backend.selection() {
        arguments::HostSelection::Bevy(backend) => backend.resolve(),
        arguments::HostSelection::Headless => {
            // Validation and construction are one path: no transport can bind
            // and no Bevy renderer can start before the session-only branch.
            return headless::run(arguments);
        }
    };
    validate_hoist_arguments(&arguments)?;
    let configuration_path = config::discover(arguments.config.as_deref())?;
    let configuration = config::ConfigPlugin::load(&configuration_path)?;
    let session_name = arguments::graphical_socket_name(
        arguments.wayland_socket.as_deref(),
        backend,
        std::process::id(),
    );
    // Device state, the native listener and local controls share one resolved identity.
    arguments.wayland_socket = Some(session_name.clone());
    tracing::info!(?backend, session = %session_name, config = %configuration_path.display(), "starting Weld session");
    let hoist_codec = arguments.hoist_codec.unwrap_or_default();
    let bitrate_budget = bitrate_budget::for_source(&arguments)?;
    let iroh_timeout = Duration::from_secs(arguments.hoist_iroh_timeout.unwrap_or(120));

    let device_options = devices::DeviceOptions::from_arguments(&arguments);
    let ipc_service = weld_sway_ipc::PreparedIpcService::bind()?;
    let (launcher, launch_requests) = weld_core::runtime::launch::launch_channel()?;
    let (drag, drag_requests) = weld_core::runtime::drag::drag_channel()?;
    let mut app = WeldApp::builder()
        .launch_requests(launch_requests)
        .drag_requests(drag_requests)
        .client_environment(vec![
            (
                "SWAYSOCK".into(),
                ipc_service.socket_path().into_os_string(),
            ),
            ("I3SOCK".into(), ipc_service.socket_path().into_os_string()),
        ])
        .xwayland(arguments.xwayland)
        .backend(backend.into())
        .launch(std::mem::take(&mut arguments.client))
        .screenshot(arguments.screenshot.take())
        .remote_debug(arguments.remote_debug.take())
        .scale(arguments.scale)
        .output_settings(configuration.output_settings())
        .socket_name(arguments.wayland_socket.clone())
        .keyboard_repeat_mode(arguments.keyboard_repeat_mode.map(Into::into))
        .build()?;

    // Build the native host before starting the Iroh runtime so all network
    // workers inherit calloop's SIGINT/SIGTERM mask.
    enum PendingHoistTransport {
        LocalSource(LocalPacketListener),
        LocalDestination(std::path::PathBuf),
        IrohSource {
            host: IrohHost,
            ticket: std::path::PathBuf,
        },
        IrohDestination {
            host: IrohHost,
            ticket: std::path::PathBuf,
        },
    }
    let pending_transport = if let Some(path) = &arguments.hoist_listen {
        Some(PendingHoistTransport::LocalSource(
            LocalPacketListener::bind(path, LocalPeerRole::Source)?,
        ))
    } else if let Some(path) = &arguments.hoist_connect {
        Some(PendingHoistTransport::LocalDestination(path.clone()))
    } else if let Some(ticket) = &arguments.hoist_iroh_listen {
        Some(PendingHoistTransport::IrohSource {
            host: iroh_host::bind(&arguments)?,
            ticket: ticket.clone(),
        })
    } else if let Some(ticket) = &arguments.hoist_iroh_connect {
        let host = iroh_host::bind(&arguments)?;
        host.publish_identity(
            arguments
                .hoist_iroh_publish_identity
                .as_ref()
                .context("Iroh destination needs an identity publication path")?,
        )?;
        Some(PendingHoistTransport::IrohDestination {
            host,
            ticket: ticket.clone(),
        })
    } else {
        None
    };

    let device_host = match &pending_transport {
        Some(
            PendingHoistTransport::IrohSource { host, .. }
            | PendingHoistTransport::IrohDestination { host, .. },
        ) => Some(host.clone()),
        _ => None,
    };

    let access_wake = app.policy_wake()?;
    let access = weld_access::AccessAuthority::new(move || {
        if let Err(error) = access_wake.notify() {
            tracing::warn!(%error, "could not wake access retirement");
        }
    });
    app.insert_resource(control::SessionAccess(access.clone()));
    let ipc_service = ipc_service.start()?;
    app.insert_resource(config::ModeStatus(ipc_service.publisher()));
    app.add_plugins(weld_sway_ipc::SwayIpcPlugin(
        ipc_service.desktop_publisher(),
    ));
    app.insert_resource(weld_app::input::KeyboardSettings {
        legacy_repeat: arguments
            .legacy_key_repeat
            .map(Into::into)
            .unwrap_or_default(),
        ..Default::default()
    });
    let mut enable_hoist_policy = true;
    match pending_transport {
        Some(PendingHoistTransport::LocalSource(listener)) => {
            let mode = arguments
                .hoist_surface_mode
                .map(|mode| mode.local(hoist_codec))
                .unwrap_or(LocalSurfaceMode::Native);
            if let LocalSurfaceMode::EncodedOpaque(codec) = mode {
                validate_encoded_media(&app, codec)?;
            }
            let transport = bootstrap_source(listener.accept_blocking()?, mode)?;
            let adapter_source = weld_client::ClientSourceId::new(1);
            match (transport.mode, transport.media) {
                (LocalSurfaceMode::Native, None) => {
                    let (adapter, endpoint) = local_source_registration(
                        transport.control.clone(),
                        weld_core::WAYLAND_CLIENT_SOURCE,
                        adapter_source,
                        adapter_source,
                    );
                    let (adapter, endpoint) = weld_hoist_core::access::authorize_source(
                        adapter,
                        endpoint,
                        access.open("local-peer".into())?,
                    );
                    app.add_client_wake_source(transport.control.runtime_wake_source())
                        .add_client_adapter(adapter)
                        .insert_resource(HoistEndpointRegistry::with_default(endpoint));
                }
                (LocalSurfaceMode::EncodedOpaque(codec), Some(media)) => {
                    tracing::info!(?codec, "selected local hoist encoded codec");
                    let capabilities = required_external_capabilities(&app)?;
                    let (adapter, endpoint, wakes) = encoded_source_registration(
                        transport.control,
                        media,
                        EncodedSourceRegistrationOptions {
                            upstream_source: weld_core::WAYLAND_CLIENT_SOURCE,
                            adapter_source,
                            destination_source: adapter_source,
                            capabilities: &capabilities,
                            codec,
                            dump_directory: arguments.hoist_encoded_dump_dir,
                            bitrate_budget,
                        },
                    )?;
                    let (adapter, endpoint) = weld_hoist_core::access::authorize_source(
                        adapter,
                        endpoint,
                        access.open("local-peer".into())?,
                    );
                    for wake in wakes {
                        app.add_client_wake_source(wake);
                    }
                    app.add_client_adapter(adapter)
                        .insert_resource(HoistEndpointRegistry::with_default(endpoint));
                }
                _ => anyhow::bail!("local hoist bootstrap returned an invalid media channel"),
            }
        }
        Some(PendingHoistTransport::LocalDestination(path)) => {
            let control = LocalPacketConnection::connect(path, LocalPeerRole::Destination)?;
            let capabilities = app.external_dmabuf_capabilities()?;
            let transport = bootstrap_destination(control, |mode| {
                if let LocalSurfaceMode::EncodedOpaque(codec) = mode {
                    validate_encoded_capabilities(
                        capabilities.as_ref(),
                        codec,
                        MediaOperation::Decode,
                    )?;
                }
                Ok(())
            })?;
            let destination_source = weld_client::ClientSourceId::new(1);
            match (transport.mode, transport.media) {
                (LocalSurfaceMode::Native, None) => {
                    let adapter = local_destination_registration(
                        transport.control.clone(),
                        weld_core::WAYLAND_CLIENT_SOURCE,
                        destination_source,
                        app.dmabuf_context(),
                    );
                    app.add_client_wake_source(transport.control.runtime_wake_source())
                        .add_client_adapter(adapter);
                }
                (LocalSurfaceMode::EncodedOpaque(codec), Some(media)) => {
                    let capabilities = required_external_capabilities(&app)?;
                    let (adapter, wakes) = encoded_destination_registration(
                        transport.control,
                        media,
                        weld_core::WAYLAND_CLIENT_SOURCE,
                        destination_source,
                        app.dmabuf_context(),
                        &capabilities,
                        codec,
                    )?;
                    for wake in wakes {
                        app.add_client_wake_source(wake);
                    }
                    app.add_client_adapter(adapter);
                }
                _ => anyhow::bail!("local hoist bootstrap returned an invalid media channel"),
            }
            enable_hoist_policy = false;
        }
        Some(PendingHoistTransport::IrohSource { host, ticket }) => {
            let codec: weld_media::VideoCodec = hoist_codec.into();
            validate_encoded_media(&app, codec)?;
            let (network_notifier, network_wake) = weld_core::host::client_runtime_notifier()?;
            let peer = host.accept_source(
                ticket,
                arguments
                    .hoist_iroh_expect_peer
                    .as_ref()
                    .context("Iroh source needs an approved peer identity path")?,
                codec,
                network_notifier.into(),
                iroh_timeout,
            )?;
            tracing::info!(
                peer = peer.identity().as_str(),
                ?codec,
                "connected Iroh hoist destination"
            );
            let capabilities = required_external_capabilities(&app)?;
            let adapter_source = weld_client::ClientSourceId::new(1);
            let source_access = access.open(format!("iroh:{}", peer.identity().as_str()))?;
            let (adapter, endpoint, codec_wake) = iroh_source_registration(
                peer,
                adapter_source,
                SourceRegistrationOptions {
                    upstream_source: weld_core::WAYLAND_CLIENT_SOURCE,
                    adapter_source,
                    capabilities: &capabilities,
                    codec,
                    dump_directory: arguments.hoist_encoded_dump_dir,
                    bitrate_budget,
                    gamepad: arguments
                        .hoist_gamepad
                        .then(|| Box::new(weld_gamepad::UinputGamepadProvider) as _),
                },
            )?;
            let (adapter, endpoint) =
                weld_hoist_core::access::authorize_source(adapter, endpoint, source_access);
            app.add_client_wake_source(network_wake)
                .add_client_wake_source(codec_wake)
                .add_client_adapter(adapter)
                .insert_resource(HoistEndpointRegistry::with_default(endpoint));
        }
        Some(PendingHoistTransport::IrohDestination { host, ticket }) => {
            let capabilities = required_external_capabilities(&app)?;
            let media = weld_media_process::probe(&capabilities.render_node)?;
            let supported_codecs = [weld_media::VideoCodec::Av1, weld_media::VideoCodec::H264]
                .into_iter()
                .filter(|codec| media.decode.contains(codec))
                .collect::<Vec<_>>();
            anyhow::ensure!(
                !supported_codecs.is_empty(),
                "{} exposes no supported hardware decoder and VPP path",
                media.vendor
            );
            let (network_notifier, network_wake) = weld_core::host::client_runtime_notifier()?;
            let peer = host.connect_destination(
                ticket,
                supported_codecs,
                network_notifier.into(),
                iroh_timeout,
            )?;
            let codec = peer.codec();
            tracing::info!(
                peer = peer.identity().as_str(),
                ?codec,
                "connected to Iroh hoist source"
            );
            let destination_source = weld_client::ClientSourceId::new(1);
            let (adapter, codec_wake) = iroh_destination_registration(
                peer,
                weld_core::WAYLAND_CLIENT_SOURCE,
                destination_source,
                app.dmabuf_context(),
                &capabilities,
                codec,
            )?;
            app.add_client_wake_source(network_wake)
                .add_client_wake_source(codec_wake)
                .add_client_adapter(adapter);
            enable_hoist_policy = false;
        }
        None => {
            let (adapter, endpoint) = loopback_registration(
                weld_core::WAYLAND_CLIENT_SOURCE,
                weld_client::ClientSourceId::new(1),
            );
            let (adapter, endpoint) = weld_hoist_core::access::authorize_source(
                adapter,
                endpoint,
                access.open("loopback".into())?,
            );
            app.add_client_adapter(adapter)
                .insert_resource(HoistEndpointRegistry::with_default(endpoint));
        }
    }
    app.add_plugins((
        WindowPlugin,
        weld_window::fullscreen::FullscreenPlugin,
        WindowUiPlugin,
        SsdPlugin,
        TilePlugin,
        weld_tile_ui::TileUiPlugin,
        weld_float::FloatBehaviorPlugin,
        GlobalShortcutPlugin,
        VirtualTerminalShortcutPlugin,
        OutputTopologyOverlayPlugin,
        configuration,
    ));
    if enable_hoist_policy {
        app.add_plugins(HoistPlugin);
    }
    let launcher = control::launch::install(&mut app, launcher)?;
    let _controls = if enable_hoist_policy {
        match device_options.and_then(|options| {
            devices::install(
                &mut app,
                options,
                device_host.clone(),
                launcher.clone(),
                drag.clone(),
                access.clone(),
            )
        }) {
            Ok(controls) => controls,
            Err(error) => {
                tracing::warn!(%error, "device pairing unavailable; serving local controls");
                weld_control::ControlService::start_local(
                    &session_name,
                    device_host,
                    access,
                    control::native_operations(launcher, drag),
                )?
            }
        }
    } else {
        weld_control::ControlService::start_local(
            &session_name,
            device_host,
            access,
            control::native_operations(launcher, drag),
        )?
    };
    app.add_plugins(control::windows::NativeWindowPlugin(_controls.windows()));
    remote_control::install(&mut app, &_controls.windows())?;
    app.run()
}

fn validate_session_arguments(arguments: &AppArguments) -> Result<()> {
    if arguments.backend != BackendKind::Headless {
        anyhow::ensure!(
            !arguments.hoist_all,
            "--hoist-all requires --backend headless"
        );
        anyhow::ensure!(
            arguments.headless_output.is_none()
                && arguments.headless_window_size.is_none()
                && arguments.headless_refresh.is_none(),
            "headless output/window/refresh options require --backend headless"
        );
        return Ok(());
    }
    anyhow::ensure!(
        arguments.config.is_none(),
        "--config configures weldwm; the session-only headless host has no window manager"
    );
    anyhow::ensure!(
        arguments.screenshot.is_none() && arguments.remote_debug.is_none(),
        "headless sessions do not provide screenshots or Bevy remote debugging"
    );
    anyhow::ensure!(
        arguments.hoist_listen.is_none()
            && arguments.hoist_connect.is_none()
            && arguments.hoist_iroh_connect.is_none(),
        "headless sessions support only an Iroh source transport"
    );
    anyhow::ensure!(
        arguments.hoist_iroh_listen.is_some() == arguments.hoist_all,
        "headless Iroh hosting requires explicit --hoist-all consent"
    );
    validate_hoist_arguments(arguments)?;
    Ok(())
}

fn runtime_options(arguments: &AppArguments) -> Result<RuntimeOptions> {
    Ok(RuntimeOptions::new(
        arguments.headless_output.unwrap_or(Extent::new(1920, 1080)),
        arguments.scale.unwrap_or_default(),
        arguments.headless_refresh.unwrap_or(60),
        arguments
            .headless_window_size
            .unwrap_or(Extent::new(960, 640)),
    )?
    .socket_name(arguments.wayland_socket.clone())
    .xwayland(arguments.xwayland)
    .launch(arguments.client.clone())
    .keyboard_repeat(
        headless_repeat_mode(arguments),
        arguments
            .legacy_key_repeat
            .map(Into::into)
            .unwrap_or_default(),
    ))
}

fn headless_repeat_mode(arguments: &AppArguments) -> weld_core::input::KeyboardRepeatMode {
    arguments.keyboard_repeat_mode.map(Into::into).unwrap_or(
        if arguments.hoist_iroh_listen.is_some() {
            weld_core::input::KeyboardRepeatMode::Compositor
        } else {
            weld_core::input::KeyboardRepeatMode::Client
        },
    )
}

fn validate_hoist_arguments(arguments: &AppArguments) -> Result<()> {
    let encoded_source = arguments.hoist_iroh_listen.is_some()
        || (arguments.hoist_listen.is_some()
            && arguments.hoist_surface_mode == Some(arguments::HoistSurfaceMode::EncodedOpaque));
    if (arguments.hoist_codec.is_some()
        || arguments.hoist_encoded_dump_dir.is_some()
        || arguments.hoist_bitrate_target_mbps.is_some())
        && !encoded_source
    {
        anyhow::bail!(
            "codec, bitrate target and encoded diagnostics require an encoded hoist source"
        );
    }
    Ok(())
}

fn required_external_capabilities(
    app: &WeldApp,
) -> Result<weld_core::dmabuf::ExternalDmabufCapabilities> {
    app.external_dmabuf_capabilities()?
        .ok_or_else(|| anyhow::anyhow!("selected Weld GPU cannot import DMA-BUFs"))
}

fn validate_encoded_media(app: &WeldApp, codec: weld_media::VideoCodec) -> Result<()> {
    let capabilities = required_external_capabilities(app)?;
    validate_encoded_capabilities(Some(&capabilities), codec, MediaOperation::Encode)
}

#[derive(Clone, Copy, Debug)]
enum MediaOperation {
    Encode,
    Decode,
}

fn media_supported(
    media: &weld_media_process::Capabilities,
    codec: weld_media::VideoCodec,
    operation: MediaOperation,
) -> bool {
    match operation {
        MediaOperation::Encode => media.encode.contains(&codec),
        MediaOperation::Decode => media.decode.contains(&codec),
    }
}

fn validate_encoded_capabilities(
    capabilities: Option<&weld_core::dmabuf::ExternalDmabufCapabilities>,
    codec: weld_media::VideoCodec,
    operation: MediaOperation,
) -> Result<()> {
    let capabilities =
        capabilities.context("selected Weld GPU cannot import DMA-BUFs for encoded hoisting")?;
    let media = weld_media_process::probe(&capabilities.render_node)?;
    anyhow::ensure!(
        media_supported(&media, codec, operation),
        "{} exposes no hardware {:?} {:?} and VPP path",
        media.vendor,
        operation,
        codec,
    );
    Ok(())
}

pub fn run_from_env() -> Result<()> {
    if weld_media_process::dispatch(weld_remote_control::weld_recording::inspect)? {
        return Ok(());
    }
    let mut arguments = AppArguments::parse();
    if arguments.legacy_key_repeat.is_none() {
        let environment = match std::env::var("WELD_LEGACY_KEY_REPEAT") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(error).context("invalid WELD_LEGACY_KEY_REPEAT"),
        };
        arguments.legacy_key_repeat = Some(
            arguments::resolve_legacy_repeat(None, environment.as_deref())
                .map_err(anyhow::Error::msg)
                .context("invalid WELD_LEGACY_KEY_REPEAT")?,
        );
    }
    run(arguments)
}
