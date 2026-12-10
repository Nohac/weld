use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use qrcode::{QrCode, render::unicode};
use std::{
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use weld_control::access::AccessRequest;
use weld_control::{Request, Response, call, socket_path};
use weld_hoist_protocol::device::DevicePermissions;

#[derive(Parser)]
struct Arguments {
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long)]
    session: Option<String>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Click a window to disconnect its display client, closing all its windows on this connection.
    /// Escape or right-click cancels selection.
    Kill,
    /// Offer local files at the pointer; click to drop, Escape/right-click to cancel.
    Drag {
        #[arg(long, conflicts_with = "paths")]
        cancel: bool,
        #[arg(required_unless_present = "cancel", num_args = 1..)]
        paths: Vec<PathBuf>,
    },
    /// Serve window inspection tools to an MCP client over stdin/stdout.
    Mcp,
    /// Handle one public JSON-RPC request or batch from stdin, forwarding through typed local RPC.
    Rpc,
    /// Query the running host's managed windows.
    #[command(disable_help_flag = true)]
    Window {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        arguments: Vec<String>,
    },
    /// Inspect and revoke external application-control sessions.
    Access {
        #[command(subcommand)]
        command: Access,
    },
    /// Launch an application in the selected Weld session.
    #[command(visible_aliases = ["run", "exec"])]
    Launch {
        /// Working directory; defaults to the calling shell's current directory.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Destination workspace, or "current" captured before spawning.
        #[arg(long)]
        workspace: Option<String>,
        /// Label used to find this launch's windows later.
        #[arg(long)]
        owner: Option<String>,
        /// Give the launched application's windows remote-control permissions.
        #[arg(long)]
        control: bool,
        /// Keep controlled windows off the desktop until explicitly peeked.
        #[arg(long, requires = "control")]
        headless: bool,
        /// Use the session's shared Wayland/X11 endpoints, without launch attribution.
        #[arg(long, conflicts_with_all = ["workspace", "owner", "control", "headless", "private_audio"])]
        shared_display: bool,
        /// Keep application audio off local speakers; implied by --headless.
        #[arg(long)]
        private_audio: bool,
        /// Executable and exact arguments, following --.
        #[arg(required = true, num_args = 1.., last = true)]
        command: Vec<String>,
    },
    #[command(visible_aliases = ["diagnostic", "diag"])]
    Diagnostics {
        #[command(subcommand)]
        command: Diagnostics,
    },
    Pair,
    Devices {
        #[command(subcommand)]
        command: Devices,
    },
}
#[derive(Subcommand)]
enum Devices {
    List,
    Revoke {
        identity: String,
    },
    Diagnostics {
        identity: String,
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: bool,
    },
}

#[derive(Subcommand)]
enum Access {
    Status {
        #[arg(long)]
        json: bool,
    },
    Revoke {
        #[arg(long, conflicts_with = "session", required_unless_present = "session")]
        all: bool,
        #[arg(long)]
        session: Option<u64>,
    },
    /// Permit fresh connections under existing local and paired-device approvals.
    Allow,
}

#[derive(Subcommand)]
enum Diagnostics {
    List,
    Explain {
        /// Session to explain; defaults to the newest recorded session.
        id: Option<weld_diagnostics::SessionId>,
        #[arg(long)]
        verbose: bool,
    },
    Export {
        id: weld_diagnostics::SessionId,
        #[arg(long)]
        output: PathBuf,
    },
    ExplainFile {
        path: PathBuf,
        #[arg(long)]
        verbose: bool,
    },
}

fn main() -> Result<()> {
    let args = Arguments::parse();
    if let Command::Diagnostics {
        command: Diagnostics::ExplainFile { path, verbose },
    } = &args.command
    {
        let bundle = weld_diagnostics::ReportBundle::read(std::fs::File::open(path)?)?;
        print!("{}", weld_diagnostics::explain(&bundle).render(*verbose));
        return Ok(());
    }
    let path = match args.socket {
        Some(path) => path,
        None => socket_path(
            &args
                .session
                .or_else(|| std::env::var("WELD_SESSION").ok())
                .or_else(|| std::env::var("WAYLAND_DISPLAY").ok())
                .unwrap_or_else(|| "weld-0".into()),
        )?,
    };
    match args.command {
        Command::Kill => match call(&path, &Request::PickClientToKill)? {
            Response::Ok => {
                println!("Click a window to disconnect its client. Escape or right-click cancels.")
            }
            _ => anyhow::bail!("unexpected kill selection response"),
        },
        Command::Drag { cancel, paths } => {
            let request = if cancel {
                weld_control::native::DragRequest::Cancel
            } else {
                let directory = std::env::current_dir()?;
                weld_control::native::DragRequest::Files(
                    paths
                        .into_iter()
                        .map(|path| {
                            if path.is_absolute() {
                                path
                            } else {
                                directory.join(path)
                            }
                        })
                        .collect(),
                )
            };
            match call(&path, &Request::Drag(request))? {
                Response::Ok => println!(
                    "{}",
                    if cancel {
                        "File drag cancelled."
                    } else {
                        "File drag ready. Click to drop; Escape or right-click cancels."
                    }
                ),
                _ => anyhow::bail!("unexpected drag response"),
            }
        }
        Command::Mcp => weld_control::mcp::run(path)?,
        Command::Rpc => {
            let mut input = String::new();
            io::stdin().take(65537).read_to_string(&mut input)?;
            anyhow::ensure!(input.len() <= 65536, "RPC request exceeds 64 KiB");
            let request = serde_json::from_str(&input)?;
            let client = weld_control::windows::WindowClient::new(path);
            let response = futures_lite::future::block_on(client.jsonrpc_handle_async(request));
            println!("{}", serde_json::to_string(&response)?);
        }
        Command::Window { arguments } => {
            weld_control::windows::WindowClient::new(path)
                .cli_run_with(std::iter::once("window".to_owned()).chain(arguments))
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
        Command::Access { command } => {
            let request = match command {
                Access::Status { .. } => AccessRequest::Status,
                Access::Revoke { all: true, .. } => AccessRequest::RevokeAll,
                Access::Revoke {
                    session: Some(id), ..
                } => AccessRequest::Revoke(weld_access::AccessSessionId(id)),
                Access::Revoke { .. } => anyhow::bail!("select --all or --session ID"),
                Access::Allow => AccessRequest::Allow,
            };
            match call(&path, &Request::Access(request))? {
                Response::AccessStatus(status) => {
                    if matches!(command, Access::Status { json: true }) {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&weld_control::json::value(&status)?)?
                        );
                    } else {
                        println!(
                            "New access sessions: {}",
                            if status.accepting {
                                "enabled"
                            } else {
                                "blocked"
                            }
                        );
                        for session in status.sessions {
                            println!(
                                "{}  {}  {}",
                                session.id.0,
                                if session.authorized {
                                    "authorized"
                                } else {
                                    "ended"
                                },
                                session.participant
                            );
                        }
                        for participant in status.blocked_participants {
                            println!("Reconnect blocked: {participant}");
                        }
                    }
                }
                Response::Ok => println!("Access policy updated."),
                _ => anyhow::bail!("unexpected access response"),
            }
        }
        Command::Launch {
            cwd,
            workspace,
            owner,
            control,
            headless,
            shared_display,
            private_audio,
            command,
        } => {
            let (program, arguments) = command
                .split_first()
                .context("launch needs an executable")?;
            let current =
                std::env::current_dir().context("could not determine launch directory")?;
            let directory = cwd.map(|path| current.join(path)).unwrap_or(current);
            let request = weld_control::launch::LaunchRequest {
                program: program.clone(),
                arguments: arguments.to_vec(),
                directory,
                options: weld_control::launch::LaunchOptions {
                    workspace,
                    owner,
                    control,
                    headless,
                    shared_display,
                    private_audio,
                },
            };
            let Response::Launched(receipt) = call(&path, &Request::Run(request))? else {
                anyhow::bail!("unexpected launch response");
            };
            println!(
                "{}",
                serde_json::to_string(&weld_control::json::value(&receipt)?)?
            );
        }
        Command::Diagnostics { command } => match command {
            Diagnostics::List => {
                let Response::DiagnosticSessions(sessions) =
                    call(&path, &Request::DiagnosticSessions)?
                else {
                    anyhow::bail!("unexpected diagnostics response");
                };
                for (id, endpoint, ended, peer) in sessions {
                    println!(
                        "{id}  {endpoint:?}  {}  peer-report={peer}",
                        if ended { "ended" } else { "active" }
                    );
                }
            }
            Diagnostics::Explain { id, verbose } => {
                let id = match id {
                    Some(id) => id,
                    None => {
                        let Response::DiagnosticSessions(sessions) =
                            call(&path, &Request::DiagnosticSessions)?
                        else {
                            anyhow::bail!("unexpected diagnostics response");
                        };
                        sessions
                            .last()
                            .context("no diagnostic sessions recorded yet")?
                            .0
                    }
                };
                let bundle = collect_report(&path, id)?;
                println!("Session {id}");
                print!("{}", weld_diagnostics::explain(&bundle).render(verbose));
                for iface in host_wifi_power_save_interfaces() {
                    println!(
                        "Host check: Wi-Fi power_save is enabled on {iface}. This frequently causes latency spikes, packet bursts, and path dropouts during streaming."
                    );
                    if verbose {
                        println!(
                            "  Temporary fix: sudo iw dev {iface} set power_save off\n  Permanent fix (NetworkManager): set wifi.powersave = 2 under [connection] in /etc/NetworkManager/conf.d/wifi-powersave-off.conf"
                        );
                    }
                }
            }
            Diagnostics::Export { id, output } => {
                let bundle = collect_report(&path, id)?;
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&output)?;
                bundle.write(file)?;
                println!("Saved {}", output.display());
            }
            Diagnostics::ExplainFile { .. } => anyhow::bail!("offline report already handled"),
        },
        Command::Devices {
            command: Devices::Diagnostics { identity, enabled },
        } => {
            call(&path, &Request::DiagnosticsPermission { identity, enabled })?;
            println!("Session-scoped diagnostic exchange enabled={enabled}");
        }
        Command::Pair => {
            let Response::Invitation(link) = call(&path, &Request::Pair)? else {
                anyhow::bail!("unexpected pairing response");
            };
            let code = QrCode::new(link.as_bytes())?;
            println!(
                "Scan with the phone camera/QR reader and open the Weld link.\nInvitation expires in two minutes.\n{}\n{link}",
                code.render::<unicode::Dense1x2>().build()
            );
            let deadline = Instant::now() + Duration::from_secs(120);
            while Instant::now() < deadline {
                if let Response::Pending(Some(candidate)) = call(&path, &Request::Pending)? {
                    println!(
                        "\n{:?} wants to pair\nIdentity: {}",
                        candidate.name, candidate.identity
                    );
                    print!(
                        "Allow browsing, thumbnail previews and hoisting running applications? Type the code shown on the phone (empty cancels): "
                    );
                    io::stdout().flush()?;
                    let mut answer = String::new();
                    io::stdin().read_line(&mut answer)?;
                    if answer.trim() != candidate.verification {
                        call(&path, &Request::Cancel)?;
                        anyhow::bail!("pairing cancelled: verification did not match");
                    }
                    call(
                        &path,
                        &Request::Approve {
                            identity: candidate.identity,
                            verification: answer.trim().into(),
                            permissions: DevicePermissions {
                                browse: true,
                                hoist: true,
                                diagnostics: false,
                            },
                        },
                    )?;
                    println!(
                        "Paired. The phone can browse and request running applications; remote launch is not granted."
                    );
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(250));
            }
            anyhow::bail!("pairing invitation expired");
        }
        Command::Devices {
            command: Devices::List,
        } => {
            let Response::Devices(devices) = call(&path, &Request::Devices)? else {
                anyhow::bail!("unexpected devices response");
            };
            for device in devices {
                println!(
                    "{}  {:?}  browse={} hoist={} diagnostics={}",
                    device.identity,
                    device.name,
                    device.permissions.browse,
                    device.permissions.hoist,
                    device.permissions.diagnostics,
                );
            }
        }
        Command::Devices {
            command: Devices::Revoke { identity },
        } => {
            call(&path, &Request::Revoke(identity)).context("revocation failed")?;
            println!("Device revoked and active connections closed.");
        }
    }
    Ok(())
}

fn collect_report(
    path: &Path,
    id: weld_diagnostics::SessionId,
) -> Result<weld_diagnostics::ReportBundle> {
    let Response::DiagnosticCollection(collection) = call(path, &Request::CollectDiagnostics(id))?
    else {
        anyhow::bail!("unexpected diagnostics response");
    };
    eprintln!("Peer: {}", collection.status);
    if collection.status != weld_diagnostics::collection::CollectionStatus::Collected
        && collection.bundle.peer.is_some()
    {
        eprintln!("Using previously collected peer evidence.");
    }
    Ok(collection.bundle)
}

#[cfg(target_os = "linux")]
fn host_wifi_power_save_interfaces() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut interfaces = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.join("wireless").exists() {
            continue;
        }
        let operstate = std::fs::read_to_string(dir.join("operstate")).unwrap_or_default();
        if operstate.trim() != "up" {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(output) = std::process::Command::new("iw")
            .args(["dev", &name, "get", "power_save"])
            .output()
        else {
            continue;
        };
        if output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("Power save: on")
        {
            interfaces.push(name);
        }
    }
    interfaces.sort();
    interfaces
}

#[cfg(not(target_os = "linux"))]
fn host_wifi_power_save_interfaces() -> Vec<String> {
    Vec::new()
}
