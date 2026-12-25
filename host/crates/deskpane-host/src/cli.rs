use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::config::HostStore;
use crate::desktop::create_default_backend;
use crate::elevation::{
    build_elevated_serve_args, current_elevation_status, decide_elevation,
    is_elevated_child_env_set, relaunch_self_elevated, ElevationAction, ElevationContext,
    ElevationError, ServeRelaunchParams,
};
use crate::iroh_server::{default_udp_port_for_listen, IrohServer};
use crate::pairing::{PairingInfo, PendingPairingApproval};
use crate::server::start_tls_server;
use crate::session::HostRuntime;

#[derive(Parser, Debug)]
#[command(
    name = "deskpane-host",
    version = env!("DESKPANE_FULL_VERSION"),
    about = "DeskPane Host (Windows desktop features; Linux independent-terminal preview)"
)]
struct Cli {
    /// Custom state directory for TLS certs and paired devices.
    #[arg(long)]
    state_dir: Option<PathBuf>,

    /// Use simulated desktop backend (for macOS/Linux development and smoke testing).
    #[arg(long)]
    mock_desktop: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the DeskPane Host TLS daemon with interactive local control commands.
    Serve {
        /// Request KDE Wayland monitor sharing with this paired iroh ID. Single use by default.
        #[cfg(target_os = "linux")]
        #[arg(long)]
        share_with: Option<String>,
        /// Wait for explicit desktop requests and ask KDE to remember consent.
        #[cfg(target_os = "linux")]
        #[arg(long, requires = "share_with")]
        on_demand: bool,
        /// Never use a relay, whatever iroh.json says.
        #[cfg(target_os = "linux")]
        #[arg(long)]
        no_relay: bool,
        /// Also request portal keyboard and pointer permissions for this share.
        #[cfg(target_os = "linux")]
        #[arg(long, requires = "share_with")]
        share_input: bool,
        /// Authorize plain-text clipboard sync for this device during control.
        #[cfg(target_os = "linux")]
        #[arg(long, requires = "share_input")]
        share_clipboard: bool,
        /// Also authorize sharing the full default output mix with this device.
        #[cfg(target_os = "linux")]
        #[arg(long, requires = "share_with")]
        share_audio: bool,

        /// Listen address (e.g. 0.0.0.0:39450 or 127.0.0.1:0).
        #[arg(long, default_value = "0.0.0.0:39450")]
        listen: String,

        /// Immediately open a pairing window on startup.
        #[arg(long)]
        open_pairing: bool,

        /// Specific one-time pairing code (for automated testing).
        #[arg(long)]
        pairing_code: Option<String>,

        /// Pairing window TTL in seconds.
        #[arg(long, default_value_t = 120)]
        pairing_ttl_secs: u64,

        /// Auto-approve valid pairing codes without interactive confirmation.
        #[arg(long)]
        auto_approve_pairing: bool,

        /// Print machine-readable JSON pairing/ready banner to stdout.
        #[arg(long)]
        print_ready_json: bool,

        /// Do not request Windows UAC Administrator elevation on startup.
        #[arg(long)]
        no_elevate: bool,

        /// Internal guard passed to UAC-relaunched child processes to prevent elevation loops.
        #[arg(long, hide = true)]
        elevated_child: bool,
    },
    /// List detected displays on this Host.
    Displays,
    /// Print the session features this build can actually provide.
    Capabilities,
    /// List currently paired client devices.
    Devices,
    /// Revoke a paired client by client_id.
    Revoke { client_id: String },
    /// Allow or deny a paired device's virtual gamepad. Reconnect after granting.
    Gamepad {
        #[arg(value_enum)]
        access: DeviceAccess,
        client_id: String,
    },
    /// Allow or deny independent terminals for a paired device. Takes effect
    /// when the Host next starts; a running Host has its own `terminal` command.
    Terminal {
        #[arg(value_enum)]
        access: DeviceAccess,
        client_id: String,
    },
    /// Allow or deny bidirectional file transfer and file clipboard for a paired device.
    Files {
        #[arg(value_enum)]
        access: DeviceAccess,
        client_id: String,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum DeviceAccess {
    Allow,
    Deny,
}

async fn set_terminal_access(runtime: &HostRuntime, access: DeviceAccess, client_id: &str) -> String {
    let allow = access == DeviceAccess::Allow;
    match runtime.set_terminal_enabled(client_id, allow).await {
        Ok(true) if allow => format!("Terminal allowed for {client_id}. It runs as the signed-in standard user."),
        Ok(true) => format!("Terminal denied for {client_id}. Its open terminals were closed."),
        Ok(false) => format!("Client {client_id} not found"),
        Err(e) => format!("Error: {e}"),
    }
}

async fn set_file_transfer_access(runtime: &HostRuntime, access: DeviceAccess, client_id: &str) -> String {
    let allow = access == DeviceAccess::Allow;
    match runtime.set_file_transfer_enabled(client_id, allow).await {
        Ok(true) if allow => format!("File transfer allowed for {client_id}."),
        Ok(true) => format!("File transfer denied for {client_id}. Its active file transfers were closed."),
        Ok(false) => format!("Client {client_id} not found"),
        Err(e) => format!("Error: {e}"),
    }
}

#[tokio::main]
pub async fn run(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let (writer, _log_guard) = crate::logging::start(std::io::stderr())?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(move || writer.clone())
        .init();

    let cli = Cli::parse_from(args);
    let command = cli.command.unwrap_or(Commands::Serve {
        #[cfg(target_os = "linux")]
        share_with: None,
        #[cfg(target_os = "linux")]
        on_demand: false,
        #[cfg(target_os = "linux")]
        no_relay: false,
        #[cfg(target_os = "linux")]
        share_input: false,
        #[cfg(target_os = "linux")]
        share_clipboard: false,
        #[cfg(target_os = "linux")]
        share_audio: false,
        listen: "0.0.0.0:39450".to_string(),
        open_pairing: true,
        pairing_code: None,
        pairing_ttl_secs: 120,
        auto_approve_pairing: false,
        print_ready_json: false,
        no_elevate: false,
        elevated_child: false,
    });

    match command {
        Commands::Displays => {
            let desktop = create_default_backend(cli.mock_desktop);
            let displays = desktop.list_displays().map_err(std::io::Error::other)?;
            println!("{}", serde_json::to_string_pretty(&displays)?);
        }
        Commands::Capabilities => {
            let desktop = create_default_backend(cli.mock_desktop);
            let mut status = serde_json::to_value(
                crate::capabilities::HostCapabilities::detect(desktop.as_ref()),
            )?;
            status["displays"] =
                serde_json::to_value(desktop.list_displays().map_err(std::io::Error::other)?)?;
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        Commands::Devices => {
            let state_dir = cli.state_dir.unwrap_or_else(HostStore::default_state_dir);
            let store = HostStore::new(state_dir)?;
            let state = store.load_state()?;
            println!("{}", serde_json::to_string_pretty(&state.paired_clients)?);
        }
        Commands::Revoke { client_id } => {
            let state_dir = cli.state_dir.unwrap_or_else(HostStore::default_state_dir);
            let store = HostStore::new(state_dir)?;
            let state = store.load_state()?;
            let desktop = create_default_backend(cli.mock_desktop);
            let runtime = HostRuntime::new(store, state, desktop, false, None);
            #[cfg(target_os = "linux")]
            let runtime = {
                let mut runtime = runtime;
                runtime.lock_offline().map_err(std::io::Error::other)?;
                runtime
            };
            let removed = runtime
                .revoke_client(&client_id)
                .await
                .map_err(std::io::Error::other)?;
            println!(
                "{}",
                if removed {
                    format!("Revoked client {client_id}")
                } else {
                    format!("Client {client_id} not found")
                }
            );
        }
        Commands::Gamepad { access, client_id } => {
            let state_dir = cli.state_dir.unwrap_or_else(HostStore::default_state_dir);
            let store = HostStore::new(state_dir)?;
            let state = store.load_state()?;
            let desktop = create_default_backend(cli.mock_desktop);
            let runtime = HostRuntime::new(store, state, desktop, false, None);
            if !runtime.set_gamepad_enabled(&client_id, access == DeviceAccess::Allow).await? {
                return Err(format!("Unknown device: {client_id}").into());
            }
            println!("Gamepad permission updated for {client_id}.");
        }
        Commands::Terminal { access, client_id } => {
            let state_dir = cli.state_dir.unwrap_or_else(HostStore::default_state_dir);
            let store = HostStore::new(state_dir)?;
            let state = store.load_state()?;
            let desktop = create_default_backend(cli.mock_desktop);
            let runtime = HostRuntime::new(store, state, desktop, false, None);
            println!("{}", set_terminal_access(&runtime, access, &client_id).await);
        }
        Commands::Files { access, client_id } => {
            let state_dir = cli.state_dir.unwrap_or_else(HostStore::default_state_dir);
            let store = HostStore::new(state_dir)?;
            let state = store.load_state()?;
            let desktop = create_default_backend(cli.mock_desktop);
            let runtime = HostRuntime::new(store, state, desktop, false, None);
            println!(
                "{}",
                set_file_transfer_access(&runtime, access, &client_id).await
            );
        }
        Commands::Serve {
            #[cfg(target_os = "linux")]
            share_with,
            #[cfg(target_os = "linux")]
            on_demand,
            #[cfg(target_os = "linux")]
            no_relay,
            #[cfg(target_os = "linux")]
            share_input,
            #[cfg(target_os = "linux")]
            share_clipboard,
            #[cfg(target_os = "linux")]
            share_audio,
            listen,
            open_pairing,
            pairing_code,
            pairing_ttl_secs,
            auto_approve_pairing,
            print_ready_json,
            no_elevate,
            elevated_child,
        } => {
            let elevation_status = current_elevation_status();
            let elevation_action = decide_elevation(ElevationContext {
                is_windows: cfg!(windows),
                is_serve_command: true,
                no_elevate,
                is_elevated_child: elevated_child || is_elevated_child_env_set(),
                is_already_elevated: elevation_status.is_elevated(),
            });

            match elevation_action {
                ElevationAction::RelaunchElevated => {
                    let relaunch_args = build_elevated_serve_args(&ServeRelaunchParams {
                        state_dir: cli
                            .state_dir
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned()),
                        mock_desktop: cli.mock_desktop,
                        listen: listen.clone(),
                        open_pairing,
                        pairing_code: pairing_code.clone(),
                        pairing_ttl_secs,
                        auto_approve_pairing,
                        print_ready_json,
                    });

                    match relaunch_self_elevated(&relaunch_args) {
                        Ok(()) => {
                            eprintln!(
                                "DeskPane Host requested Administrator privileges via Windows UAC and launched in an elevated window."
                            );
                            return Ok(());
                        }
                        Err(ElevationError::Cancelled) => {
                            eprintln!(
                                "Error: Administrator elevation was cancelled or denied at the Windows UAC prompt."
                            );
                            eprintln!(
                                "DeskPane Host requires Administrator privileges on Windows so input injection works with elevated windows (UIPI)."
                            );
                            eprintln!(
                                "To run without elevation (standard privileges; elevated windows will block input), pass:"
                            );
                            eprintln!("  deskpane-host serve --no-elevate");
                            std::process::exit(1);
                        }
                        Err(ElevationError::Failed(err)) => {
                            eprintln!(
                                "Error: Failed to relaunch DeskPane Host with Administrator privileges: {err}"
                            );
                            eprintln!(
                                "To run without elevation (standard privileges; elevated windows will block input), pass:"
                            );
                            eprintln!("  deskpane-host serve --no-elevate");
                            std::process::exit(1);
                        }
                    }
                }
                ElevationAction::ContinueAfterFailedElevation => {
                    tracing::warn!(
                        "DeskPane Host was relaunched with --elevated-child but is still not elevated; continuing in standard mode to prevent a UAC loop (Windows UIPI will block input to elevated windows)."
                    );
                }
                ElevationAction::ContinueInline => {
                    if cfg!(windows) && elevation_status.is_elevated() {
                        tracing::warn!(
                            "Independent terminals are refused while this Host runs as Administrator; use --no-elevate or the DeskPane service for terminals."
                        );
                    }
                    if cfg!(windows) && !elevation_status.is_elevated() {
                        tracing::warn!(
                            "DeskPane Host is running without Administrator privileges; Windows UIPI will block input injection into elevated windows."
                        );
                    }
                }
            }

            let state_dir = cli.state_dir.unwrap_or_else(HostStore::default_state_dir);
            let store = HostStore::new(state_dir)?;
            let state = store.load_state()?;
            let desktop = create_default_backend(cli.mock_desktop);

            let identity = store.load_or_generate_tls(&state.host_name)?;
            let (approval_tx, mut approval_rx) = mpsc::channel::<PendingPairingApproval>(8);

            let host_id = state.host_id.clone();
            let host_name = state.host_name.clone();

            let runtime = HostRuntime::new(
                store,
                state,
                desktop,
                auto_approve_pairing,
                if auto_approve_pairing {
                    None
                } else {
                    Some(approval_tx)
                },
            );
            #[cfg(target_os = "linux")]
            let sharing = share_with.is_some();
            #[cfg(target_os = "linux")]
            let diagnostics = sharing
                && std::env::var("DESKPANE_PORTAL_DIAGNOSTICS").as_deref() == Ok("1");
            #[cfg(target_os = "linux")]
            let runtime = if let Some(id) = share_with {
                let mut runtime = runtime;
                if on_demand {
                    runtime
                        .enable_on_demand(&id, share_input, share_audio, share_clipboard)
                        .map_err(std::io::Error::other)?;
                } else {
                    if diagnostics {
                        eprintln!("deskpane-portal host requesting");
                    }
                    runtime
                        .share_linux_desktop(&id, share_input, share_audio, share_clipboard)
                        .await
                        .inspect_err(|_| {
                            if diagnostics {
                                eprintln!("deskpane-portal host setup_failed");
                            }
                        })
                        .map_err(std::io::Error::other)?;
                    if diagnostics {
                        eprintln!("deskpane-portal host handshake_ok");
                    }
                }
                runtime
            } else {
                runtime
            };
            let runtime = Arc::new(runtime);

            let server = start_tls_server(&listen, &identity, runtime.clone())
                .await
                .inspect_err(|_| {
                    #[cfg(target_os = "linux")]
                    if diagnostics {
                        eprintln!("deskpane-portal host tls_failed");
                    }
                })
                .map_err(std::io::Error::other)?;

            let default_udp_port = default_udp_port_for_listen(&listen);
            #[cfg(not(target_os = "linux"))]
            let no_relay = false;
            let iroh = IrohServer::start_with_options(runtime.clone(), default_udp_port, no_relay)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("iroh unavailable, keeping TLS active: {e}");
                    None
                });

            #[cfg(target_os = "linux")]
            if sharing && !on_demand && !runtime.status().await.capabilities.video_stream {
                if diagnostics {
                    eprintln!("deskpane-portal host share_closed");
                }
                server.shutdown().await;
                return Err(std::io::Error::other("Linux portal closed before readiness").into());
            }
            #[cfg(target_os = "linux")]
            if sharing && iroh.is_none() {
                if diagnostics {
                    eprintln!("deskpane-portal host iroh_failed");
                }
                server.shutdown().await;
                return Err(std::io::Error::other(
                    "Linux desktop sharing requires an enabled, working iroh listener",
                ).into());
            }

            let active_code = if open_pairing || pairing_code.is_some() {
                Some(
                    runtime
                        .start_pairing_window(pairing_code, Duration::from_secs(pairing_ttl_secs))
                        .await,
                )
            } else {
                None
            };

            #[cfg(target_os = "linux")]
            if diagnostics {
                eprintln!("deskpane-portal host ready");
            }
            if print_ready_json {
                let info = PairingInfo {
                    host_id: host_id.clone(),
                    host_name: host_name.clone(),
                    listen_addr: server.local_addr.to_string(),
                    cert_fingerprint: identity.fingerprint_sha256.clone(),
                    pairing_code: active_code.clone().unwrap_or_default(),
                    expires_in_secs: pairing_ttl_secs,
                };
                let mut ready = serde_json::to_value(info)?;
                ready["iroh"] = serde_json::to_value(iroh.as_ref().map(IrohServer::status))?;
                println!("{ready}");
            } else {
                println!("DeskPane Host listening on {}", server.local_addr);
                println!("Host Name:   {host_name} ({host_id})");
                println!("Fingerprint: {}", identity.formatted_fingerprint());
                println!("Elevation:   {}", elevation_status.banner_label());
                #[cfg(target_os = "linux")]
                println!("Sessions:    {}", serde_json::to_string(&runtime.status().await)?);
                if let Some(code) = &active_code {
                    println!("Pairing Code: {code} (valid for {pairing_ttl_secs}s)");
                }
                if let Some(server) = &iroh {
                    let status = server.status();
                    println!("EndpointId:  {}", status.endpoint_id);
                    println!(
                        "Relay:       {}",
                        status
                            .relay_url
                            .as_deref()
                            .unwrap_or("offline or disabled, use 'ticket' to refresh")
                    );
                    println!(
                        "Ticket:      {}",
                        status.ticket.as_deref().unwrap_or("pending")
                    );
                }
                #[cfg(target_os = "linux")]
                if on_demand {
                    println!("Desktop on demand: stop-share | forget-share");
                }
                println!("Commands: status | ticket | pair | approve | deny | displays | select <id> | control on|off | devices | revoke <id> | terminal allow|deny <id> | files allow|deny <id> | quit");
            }

            let mut pending_approval: Option<PendingPairingApproval> = None;
            let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
            let mut stdin_open = true;
            #[cfg(unix)]
            let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let shutdown = async {
                #[cfg(unix)]
                tokio::select! {
                    _ = terminate.recv() => (),
                    _ = tokio::signal::ctrl_c() => (),
                }
                #[cfg(not(unix))]
                let _ = tokio::signal::ctrl_c().await;
            };
            tokio::pin!(shutdown);

            loop {
                tokio::select! {
                    _ = &mut shutdown => {
                        tracing::info!("stopping DeskPane Host");
                        break;
                    }
                    Some(req) = approval_rx.recv() => {
                        println!(
                            "Pairing request from '{}' ({}). Type 'approve' or 'deny':",
                            req.client_name, req.client_id
                        );
                        pending_approval = Some(req);
                    }
                    line_res = stdin_lines.next_line(), if stdin_open => {
                        match line_res {
                            Ok(Some(line)) => {
                                let parts: Vec<&str> = line.split_whitespace().collect();
                                if parts.is_empty() {
                                    continue;
                                }
                                match parts[0] {
                                    "quit" | "exit" => break,
                                    "status" => {
                                        println!("{}", serde_json::to_string(&runtime.status().await)?);
                                    }
                                    #[cfg(target_os = "linux")]
                                    "stop-share" | "forget-share" => {
                                        match runtime.stop_linux_desktop(parts[0] == "forget-share").await {
                                            Ok(()) => println!("Desktop disabled until Host restart."),
                                            Err(e) => println!("Error: {e}"),
                                        }
                                    }
                                    "ticket" => {
                                        println!("{}", serde_json::to_string(&iroh.as_ref().map(IrohServer::status))?);
                                    }
                                    "pair" => {
                                        let code = runtime
                                            .start_pairing_window(None, Duration::from_secs(pairing_ttl_secs))
                                            .await;
                                        println!(
                                            "New pairing code: {code} | Fingerprint: {} | Valid: {pairing_ttl_secs}s",
                                            identity.formatted_fingerprint()
                                        );
                                    }
                                    "approve" => {
                                        if let Some(req) = pending_approval.take() {
                                            let _ = req.responder.send(crate::pairing::Decision::Allow);
                                            println!("Approved '{}'.", req.client_name);
                                        } else {
                                            println!("No pending pairing request.");
                                        }
                                    }
                                    "deny" => {
                                        if let Some(req) = pending_approval.take() {
                                            let _ = req.responder.send(crate::pairing::Decision::Deny);
                                            println!("Denied '{}'.", req.client_name);
                                        } else {
                                            println!("No pending pairing request.");
                                        }
                                    }
                                    "displays" => {
                                        #[cfg(target_os = "linux")]
                                        let desktop = runtime.current_desktop();
                                        #[cfg(not(target_os = "linux"))]
                                        let desktop = &runtime.desktop;
                                        match desktop.list_displays() {
                                            Ok(list) => println!("{}", serde_json::to_string_pretty(&list)?),
                                            Err(e) => println!("Error listing displays: {e}"),
                                        }
                                    }
                                    "select" if parts.len() >= 2 => {
                                        match runtime.select_display(parts[1]).await {
                                            Ok(d) => println!("Selected display {} ({}x{})", d.id, d.width, d.height),
                                            Err(e) => println!("Error: {e}"),
                                        }
                                    }
                                    "control" if parts.len() >= 2 => {
                                        let enabled = parts[1] == "on";
                                        match runtime.set_control_enabled(enabled).await {
                                            Ok(()) => println!("Remote control {}", if enabled { "ENABLED" } else { "PAUSED" }),
                                            Err(e) => println!("Failed to save control policy: {e}"),
                                        }
                                    }
                                    "devices" => {
                                        let st = runtime.state.lock().await;
                                        println!("{}", serde_json::to_string_pretty(&st.paired_clients)?);
                                    }
                                    "revoke" if parts.len() >= 2 => {
                                        match runtime.revoke_client(parts[1]).await {
                                            Ok(true) => println!("Revoked {}", parts[1]),
                                            Ok(false) => println!("Client {} not found", parts[1]),
                                            Err(e) => println!("Error: {e}"),
                                        }
                                    }
                                    "terminal" if parts.len() >= 3 && matches!(parts[1], "allow" | "deny") => {
                                        let access = if parts[1] == "allow" {
                                            DeviceAccess::Allow
                                        } else {
                                            DeviceAccess::Deny
                                        };
                                        println!("{}", set_terminal_access(&runtime, access, parts[2]).await);
                                    }
                                    "files" if parts.len() >= 3 && matches!(parts[1], "allow" | "deny") => {
                                        let access = if parts[1] == "allow" {
                                            DeviceAccess::Allow
                                        } else {
                                            DeviceAccess::Deny
                                        };
                                        println!("{}", set_file_transfer_access(&runtime, access, parts[2]).await);
                                    }
                                    _ => {
                                        println!("Unknown command. Use: status | ticket | pair | approve | deny | displays | select <id> | control on|off | devices | revoke <id> | terminal allow|deny <id> | files allow|deny <id> | quit");
                                    }
                                }
                            }
                            Ok(None) => {
                                // Background services still need shutdown and policy handling.
                                stdin_open = false;
                            }
                            Err(_) => break,
                        }
                    }
                }
            }

            runtime.terminals.close_all();
            runtime.file_transfers.close_all();
            if let Some(iroh) = iroh {
                iroh.shutdown().await;
            }
            server.shutdown().await;
        }
    }

    Ok(())
}

/// Dispatch before tracing and GUI initialization. Keep the old executable
/// name as a symlink so existing scripts retain their complete argument list.
#[cfg(target_os = "linux")]
pub fn run_linux_host_if_requested() {
    let mut args = std::env::args_os();
    let program = args.next().unwrap_or_default();
    let legacy = std::path::Path::new(&program).file_name() == Some("deskpane-host".as_ref());
    if !legacy {
        match args.next().as_deref().and_then(|arg| arg.to_str()) {
            Some("--host") => {}
            Some("--version") => {
                println!("deskpane {}", env!("DESKPANE_FULL_VERSION"));
                std::process::exit(0);
            }
            _ => return,
        }
    }
    let cli = std::iter::once(std::ffi::OsString::from("deskpane-host")).chain(args);
    if let Err(error) = run(cli) {
        eprintln!("deskpane-host: {error}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn clipboard_requires_local_input_consent() {
        let args = ["deskpane-host", "serve", "--share-with", "fixture", "--share-clipboard"];
        assert!(Cli::try_parse_from(args).is_err());
        assert!(Cli::try_parse_from(args.into_iter().chain(["--share-input"])).is_ok());
    }

    #[test]
    fn cli_parses_terminal_access() {
        let cli = Cli::try_parse_from(["deskpane-host", "terminal", "allow", "mac"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Terminal { access: DeviceAccess::Allow, client_id }) if client_id == "mac"
        ));
        assert!(Cli::try_parse_from(["deskpane-host", "terminal", "on", "mac"]).is_err());
    }

    #[test]
    fn cli_parses_no_elevate_and_hidden_elevated_child() {
        let cli = Cli::try_parse_from(["deskpane-host", "serve", "--no-elevate"]).unwrap();
        match cli.command.unwrap() {
            Commands::Serve {
                no_elevate,
                elevated_child,
                ..
            } => {
                assert!(no_elevate);
                assert!(!elevated_child);
            }
            other => panic!("expected Serve, got {other:?}"),
        }

        let relaunched = build_elevated_serve_args(&ServeRelaunchParams {
            state_dir: Some("/tmp/desk pane".to_string()),
            mock_desktop: true,
            listen: "127.0.0.1:39450".to_string(),
            open_pairing: true,
            pairing_code: Some("123456".to_string()),
            pairing_ttl_secs: 60,
            auto_approve_pairing: true,
            print_ready_json: false,
        });
        let mut argv = vec!["deskpane-host".to_string()];
        argv.extend(relaunched);

        let parsed = Cli::try_parse_from(argv).unwrap();
        assert_eq!(parsed.state_dir, Some(PathBuf::from("/tmp/desk pane")));
        assert!(parsed.mock_desktop);
        match parsed.command.unwrap() {
            Commands::Serve {
                listen,
                open_pairing,
                pairing_code,
                pairing_ttl_secs,
                auto_approve_pairing,
                print_ready_json,
                no_elevate,
                elevated_child,
                ..
            } => {
                assert_eq!(listen, "127.0.0.1:39450");
                assert!(open_pairing);
                assert_eq!(pairing_code.as_deref(), Some("123456"));
                assert_eq!(pairing_ttl_secs, 60);
                assert!(auto_approve_pairing);
                assert!(!print_ready_json);
                assert!(!no_elevate);
                assert!(elevated_child);
            }
            other => panic!("expected Serve, got {other:?}"),
        }
    }
}
