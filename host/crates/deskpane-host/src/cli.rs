use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::config::HostStore;
use crate::desktop::create_default_backend;
use crate::elevation::{
    build_elevated_serve_args, current_elevation_status, decide_elevation,
    is_elevated_child_env_set, relaunch_self_elevated, ElevationAction, ElevationContext,
    ElevationError, ServeRelaunchParams,
};
use crate::iroh_server::{default_udp_port_for_listen, IrohServer};
use crate::pairing::PairingInfo;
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

        /// Pairing window in seconds (at most five minutes).
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=300))]
        pairing_ttl_secs: u64,

        /// Compatibility flag. A valid one-time code already completes pairing.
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
    // Scripts of earlier versions still use the following three.
    /// Not needed any more: pairing includes the gamepad.
    #[command(hide = true)]
    Gamepad {
        #[arg(value_enum)]
        access: DeviceAccess,
        client_id: String,
    },
    /// Not needed any more: pairing includes terminals.
    #[command(hide = true)]
    Terminal {
        #[arg(value_enum)]
        access: DeviceAccess,
        client_id: String,
    },
    /// Not needed any more: pairing includes files.
    #[command(hide = true)]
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

fn default_command() -> Commands {
    // Keep both CLI entry points in sync with explicit "serve", even without stdin.
    Cli::parse_from(["deskpane-host", "serve"]).command.unwrap()
}

#[derive(Debug, PartialEq, Eq)]
enum CodeCommand {
    Create(deskpane_code::Purpose, bool),
    Cancel,
}

pub(crate) async fn next_command<R: tokio::io::AsyncBufRead + Unpin>(
    lines: &mut tokio::io::Lines<R>,
    open: bool,
    pending: &mut Option<crate::directory::ChangeReply>,
) -> std::io::Result<Option<String>> {
    loop {
        tokio::select! {
            answer = async { pending.as_mut().unwrap().await }, if pending.is_some() => {
                *pending = None;
                println!("{answer}");
            }
            line = lines.next_line(), if open => return line,
            else => return std::future::pending().await,
        }
    }
}

async fn console_access(runtime: &HostRuntime, server: Option<&IrohServer>) -> (crate::local::AccessPanel, u64) {
    let active = runtime.active_session_client_id.lock().await.clone();
    let elapsed = runtime.desktop_session.lock().unwrap().as_ref()
        .map_or(0, |s| s.started.elapsed().as_secs());
    let offline = crate::local::lan_route(1).is_none()
        && server.is_none_or(|s| s.status().relay_url.is_none());
    let state = runtime.state.lock().await;
    let (panel, _, seconds) = crate::local::AccessPanel::read(
        &mut runtime.codes(), &state, active.as_deref(), elapsed,
        server.is_some_and(|s| s.relay_off), offline, false,
    );
    (panel, seconds)
}

const COMMANDS: &str = "status | ticket | pair (legacy) | code [--long-term] | code-status | code temporary audio | code-cancel | number | change-number | guests | guest-end <id> | session-key | session-end | displays | select <id> | control on|off | devices | revoke <id> | quit";
const PAUSE_EFFECT: &str = "Paired devices can still view the desktop, except on Linux where screen sharing also stops.";
const PAUSED: &str = "Remote control PAUSED.";

fn confirm_number_change(parts: &[&str]) -> bool {
    parts == ["change-number", "confirm"]
}

fn code_command(parts: &[&str]) -> Option<CodeCommand> {
    use deskpane_code::Purpose;
    match parts {
        ["code"] | ["code", "temporary"] => Some(CodeCommand::Create(Purpose::Temporary, false)),
        ["code", "temporary", "audio"] => Some(CodeCommand::Create(Purpose::Temporary, true)),
        ["code", "--long-term" | "long-term"] => Some(CodeCommand::Create(Purpose::LongTerm, false)),
        ["code-cancel" | "code-revoke"] => Some(CodeCommand::Cancel),
        _ => None,
    }
}

pub(crate) fn revoke_id(line: &str) -> Option<String> {
    let line = line.trim();
    let id = line.strip_prefix("revoke").or_else(|| line.strip_prefix("guest-end"))?.trim_start();
    if id.starts_with('"') {
        // Accept the exact JSON string from "devices", including escaped whitespace.
        serde_json::from_str(id).ok()
    } else {
        (!id.is_empty()).then(|| id.to_owned())
    }
}

/// `revoke` is for pairings. The visitor of a session key has none, but its ID
/// shows up in the status and the log, so say how to end that access.
async fn revoke(runtime: &HostRuntime, id: &str) -> Result<String, String> {
    let shown = id.escape_default();
    if runtime.revoke_client(id).await? {
        return Ok(format!("Revoked {shown}"));
    }
    let visiting = runtime.state.lock().await.temporary.iter().any(|c| c.client_id == id);
    Ok(if visiting {
        format!("{shown} is not paired and still has access through a session key. Enter 'session-end' to end it.")
    } else {
        format!("Client {shown} not found")
    })
}

/// The answer to a command that once granted one feature to one device. To
/// allow it has nothing left to do. To deny it is an error, so that no script
/// takes it for done.
fn retired_grant(access: DeviceAccess, client_id: &str) -> Result<String, String> {
    match access {
        DeviceAccess::Allow => Ok(format!(
            "No permission change for {client_id}. Paired apps may use the gamepad, terminals and files. Paired browsers can only use the desktop."
        )),
        DeviceAccess::Deny => Err(format!(
            "Only paired apps may use the gamepad, terminals and files. Use 'revoke {client_id}' to end all access."
        )),
    }
}

pub fn run(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(run_host(args));
    // Signal shutdown may leave a blocking console read outstanding.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn run_host(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<(), Box<dyn std::error::Error>> {
    let (writer, _log_guard) = crate::logging::start(std::io::stderr())?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(move || writer.clone())
        .init();

    let cli = Cli::parse_from(args);
    let command = cli.command.unwrap_or_else(default_command);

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
            let devices: Vec<_> = state.paired_clients.iter().map(|c|serde_json::json!({
                "client_id":c.client_id,"client_name":c.client_name,"kind":c.kind
            })).collect();
            println!("{}", serde_json::to_string_pretty(&devices)?);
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
                    format!("Client {client_id} not found among the paired devices. To end a browser session, enter 'session-end' in the running Host.")
                }
            );
        }
        Commands::Gamepad { access, client_id }
        | Commands::Terminal { access, client_id }
        | Commands::Files { access, client_id } => {
            println!("{}", retired_grant(access, &client_id)?);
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

            let host_id = state.host_id.clone();
            let host_name = state.host_name.clone();

            let runtime = HostRuntime::new(
                store,
                state,
                desktop,
                auto_approve_pairing,
                None,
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

            let mut paired = runtime.last_pair.subscribe();
            let active_code = if open_pairing || pairing_code.is_some() {
                Some(
                    runtime
                        .start_pairing_window(pairing_code, Duration::from_secs(pairing_ttl_secs))
                        .await,
                )
            } else {
                None
            };

            let active_code = active_code.filter(|code| !code.is_empty());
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
                println!("Commands: {COMMANDS}\ncontrol off pauses remote input. {PAUSE_EFFECT}");
            }

            let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
            let mut stdin_open = true;
            let mut change_reply = None;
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
                    Ok(()) = paired.changed() => {
                        if let Some((_, name)) = paired.borrow_and_update().as_ref() {
                            eprintln!("{}", deskpane_i18n::paired_with(name));
                        }
                    }
                    line_res = next_command(&mut stdin_lines, stdin_open, &mut change_reply) => {
                        match line_res {
                            Ok(Some(line)) => {
                                let parts: Vec<&str> = line.split_whitespace().collect();
                                if parts.is_empty() {
                                    continue;
                                }
                                if let Some(command) = code_command(&parts) {
                                    match command {
                                        CodeCommand::Create(purpose, audio) => match runtime.try_create_code(purpose, audio).await {
                                            Ok(code) => println!("Code {} (10 minutes)", code.as_str()),
                                            Err(_) if !runtime.state.lock().await.control_enabled => {
                                                println!("{PAUSED} {PAUSE_EFFECT} Run control on before creating a code.");
                                            }
                                            Err(reason) => println!("{reason}"),
                                        },
                                        CodeCommand::Cancel => match runtime.revoke_code().await {
                                            deskpane_host_core::Revocation::Done => println!("Code revoked. Use revoke to remove an already paired device."),
                                            _ => println!("Withdrawal pending. Check devices after the save."),
                                        },
                                    }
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
                                    "guest-end" => {
                                        if let Some(id) = revoke_id(&line) {
                                            runtime.end_session(Some(&id)).await;
                                        } else {
                                            println!("Use the client_id JSON string from guests.");
                                        }
                                    }
                                    "code-status" => {
                                        let (panel, seconds) = console_access(&runtime, iroh.as_ref()).await;
                                        println!("{} · {}s", panel.purpose.title(), seconds);
                                        for line in [panel.receipt(), panel.blocker().map(str::to_owned),
                                            panel.availability().map(str::to_owned)].into_iter().flatten() {
                                            println!("{line}");
                                        }
                                    }
                                    "number" => {
                                        let (panel, _) = console_access(&runtime, iroh.as_ref()).await;
                                        if let Some(number) = &panel.number { println!("{number}"); }
                                        if let Some(hint) = panel.availability() { println!("{hint}"); }
                                        if let Some(result) = panel.result() { println!("{result}"); }
                                    }
                                    "change-number" => {
                                        if !confirm_number_change(&parts) {
                                            println!("The old number stops working immediately. Enter change-number confirm to continue.");
                                        } else if change_reply.is_some() {
                                            println!("A number change is already pending.");
                                        } else if let Some(server) = &iroh {
                                            change_reply = Some(server.change_number());
                                        } else { println!("Directory unavailable."); }
                                    }
                                    "ticket" => {
                                        println!("{}", serde_json::to_string(&iroh.as_ref().map(IrohServer::status))?);
                                    }
                                    "pair" => {
                                        let code = runtime
                                            .start_pairing_window(None, Duration::from_secs(pairing_ttl_secs))
                                            .await;
                                        if code.is_empty() {
                                            let retry = runtime.codes().retry_seconds();
                                            let blocker = runtime.codes().pairing_blocker();
                                            if !runtime.state.lock().await.control_enabled {
                                                println!("{PAUSED} {PAUSE_EFFECT} Run control on before pairing.");
                                            } else if let Some(reason) = blocker {
                                                println!("{}", deskpane_i18n::peer_message(reason));
                                            } else if retry > 0 {
                                                println!("{}", deskpane_i18n::code_retry(retry));
                                            } else {
                                                println!("Could not create a pairing code. Try again.");
                                            }
                                            continue;
                                        }
                                        println!(
                                            "Legacy six-digit code: {code} | Fingerprint: {} | Valid: {pairing_ttl_secs}s",
                                            identity.formatted_fingerprint()
                                        );
                                    }
                                    "session-key" => {
                                        let Some(secret) = runtime.offer_session().await else {
                                            println!("{PAUSED} {PAUSE_EFFECT} Run control on before creating a session key.");
                                            continue;
                                        };
                                        match iroh.as_ref().and_then(|iroh| iroh.session_key(secret)) {
                                            Some(key) => println!(
                                                "Session key, works once, valid {}s: {key}",
                                                crate::pairing::CODE_TTL.as_secs()
                                            ),
                                            None => {
                                                runtime.withdraw_session_key();
                                                println!("{}", deskpane_i18n::session_needs_relay());
                                            }
                                        }
                                    }
                                    "session-end" => {
                                        runtime.withdraw_session_key();
                                        runtime.end_session(None).await;
                                        println!("Temporary visits ended. Paired browsers are unaffected.");
                                    }
                                    "approve" | "deny" => println!("No pending pairing request."),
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
                                        let result = tokio::select! {
                                            _ = &mut shutdown => break,
                                            result = runtime.select_display(parts[1]) => result,
                                        };
                                        match result {
                                            Ok(d) => println!("Selected display {} ({}x{})", d.id, d.width, d.height),
                                            Err(e) => println!("Error: {e}"),
                                        }
                                    }
                                    "control" if parts.len() >= 2 => {
                                        let enabled = parts[1] == "on";
                                        let result = tokio::select! {
                                            _ = &mut shutdown => break,
                                            result = runtime.set_control_enabled(enabled) => result,
                                        };
                                        match result {
                                            Ok(()) if enabled => println!("Remote control ENABLED"),
                                            Ok(()) => println!("{PAUSED} {PAUSE_EFFECT}"),
                                            Err(e) => println!("Failed to save control policy: {e}"),
                                        }
                                    }
                                    "guests" => {
                                        let (panel, _) = console_access(&runtime, iroh.as_ref()).await;
                                        let public: Vec<_> = panel.visitors.iter().map(|v| serde_json::json!({
                                            "client_id":v.id, "client_name":v.name, "connected":v.connected,
                                            "connected_seconds":v.connected.then_some(v.seconds),
                                            "reconnect_seconds":(!v.connected).then_some(v.seconds),
                                        })).collect();
                                        println!("{}", serde_json::to_string_pretty(&public)?);
                                    }
                                    "devices" => {
                                        let st = runtime.state.lock().await;
                                        let list = &st.paired_clients;
                                        let public: Vec<_> = list.iter().map(|c|serde_json::json!({
                                            "client_id":c.client_id,"client_name":c.client_name,"kind":c.kind
                                        })).collect();
                                        println!("{}", serde_json::to_string_pretty(&public)?);
                                    }
                                    "revoke" if parts.len() >= 2 => {
                                        let Some(id) = revoke_id(&line) else {
                                            println!("Use the client_id JSON string from devices.");
                                            continue;
                                        };
                                        let result = tokio::select! {
                                            _ = &mut shutdown => break,
                                            result = revoke(&runtime, &id) => result,
                                        };
                                        println!("{}", result.unwrap_or_else(|e| format!("Error: {e}")));
                                    }
                                    "terminal" | "files" if parts.len() >= 3 && matches!(parts[1], "allow" | "deny") => {
                                        let access = if parts[1] == "allow" {
                                            DeviceAccess::Allow
                                        } else {
                                            DeviceAccess::Deny
                                        };
                                        println!("{}", retired_grant(access, parts[2]).unwrap_or_else(|e| format!("Error: {e}")));
                                    }
                                    _ => {
                                        println!("Unknown command. Use: {COMMANDS}\ncontrol off pauses remote input. {PAUSE_EFFECT}");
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
            runtime.remote_apps.close_all();
            if let Some(iroh) = iroh {
                iroh.shutdown().await;
            }
            server.shutdown().await;
        }
    }

    Ok(())
}

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn dispatch_portal_encoder() {
    #[cfg(all(target_pointer_width = "64", target_endian = "little"))]
    crate::linux::vaapi::dispatch();
}

/// Dispatch before tracing and GUI initialization. Keep the old executable
/// name as a symlink so existing scripts retain their complete argument list.
#[cfg(target_os = "linux")]
pub fn run_linux_host_if_requested() {
    dispatch_portal_encoder();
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

    #[test]
    fn changing_a_number_needs_an_explicit_confirmation() {
        assert!(!confirm_number_change(&["change-number"]));
        assert!(!confirm_number_change(&["change-number", "no"]));
        assert!(!confirm_number_change(&["change-number", "confirm", "again"]));
        assert!(confirm_number_change(&["change-number", "confirm"]));
    }

    #[tokio::test]
    async fn documented_stdin_code_commands_and_aliases() {
        use deskpane_code::Purpose::*;
        use CodeCommand::*;
        let mut input = BufReader::new(&b"code\ncode --long-term\ncode-cancel\ncode temporary audio\ncode long-term\ncode-revoke\ncode wrong\n"[..]).lines();
        for expected in [Some(Create(Temporary, false)), Some(Create(LongTerm, false)), Some(Cancel),
            Some(Create(Temporary, true)), Some(Create(LongTerm, false)), Some(Cancel), None] {
            let line = input.next_line().await.unwrap().unwrap();
            assert_eq!(code_command(&line.split_whitespace().collect::<Vec<_>>()), expected);
        }
    }

    #[test]
    fn pairing_requires_an_explicit_action_even_without_a_subcommand() {
        for args in [vec!["deskpane-host"], vec!["deskpane-host", "serve"]] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(cli.command.unwrap_or_else(default_command),
                Commands::Serve { open_pairing: false, pairing_code: None, .. }));
        }
    }

    #[test]
    fn elevated_launcher_and_logon_task_require_explicit_pairing() {
        // Inspect the argument builder without launching a Host or installing a task.
        let script = include_str!("../../../../scripts/start-host-elevated.ps1");
        let body = script.split_once("#>").unwrap().1;
        assert!(body.lines().any(|line| line.trim() == "[switch]$OpenPairing"));
        assert_eq!(body.matches("--open-pairing").count(), 1);
        let (guard, _) = body.split_once(r#"$serveArgs.Add("--open-pairing")"#).unwrap();
        assert!(guard.trim_end().ends_with("if ($OpenPairing -and -not $NoOpenPairing) {"));
        assert!(body.contains("New-ScheduledTaskAction -Execute $exePath -Argument $argLine"));
    }

    #[test]
    fn pairing_revocation_never_uses_just_a_prefix_of_a_legacy_id() {
        assert_eq!(revoke_id("revoke abc def").as_deref(), Some("abc def"));
        for id in ["abc", "abc def", " abc ", "a\nb", "", "\"quoted\""] {
            let line = format!("revoke {}", serde_json::to_string(id).unwrap());
            assert_eq!(revoke_id(&line).as_deref(), Some(id));
            let line = format!("guest-end {}", serde_json::to_string(id).unwrap());
            assert_eq!(revoke_id(&line).as_deref(), Some(id));
        }
    }

    #[tokio::test]
    async fn revoking_a_browser_session_points_to_the_command_that_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(serde_json::from_value(serde_json::json!({
            "client_id": "iroh:paired",
            "client_name": "Paired",
            "auth_token": "paired-token",
            "clipboard_enabled": false,
            "paired_at_unix": 0,
        })).unwrap());
        store.save_state(&state).unwrap();
        let runtime = Arc::new(HostRuntime::new(store, state, create_default_backend(true), false, None));
        let access = || async {
            let state = runtime.state.lock().await;
            [&state.paired_clients, &state.temporary].map(|list| list.iter().map(|c| c.client_id.clone()).collect::<Vec<_>>())
        };
        let key = runtime.offer_session().await.unwrap();
        runtime.redeem_session("iroh:visitor", "Browser", &key).await.unwrap();
        let mut events = runtime.control_tx.subscribe();

        let answer = revoke(&runtime, "iroh:visitor").await.unwrap();
        assert!(answer.contains("not paired") && answer.contains("'session-end'"), "{answer}");
        assert_eq!(access().await, [["iroh:paired"], ["iroh:visitor"]]);
        assert_eq!(revoke(&runtime, "iroh:other").await.unwrap(), "Client iroh:other not found");
        assert!(events.try_recv().is_err(), "no connection was told to end");

        runtime.end_session(None).await;
        assert!(matches!(events.try_recv(), Ok(crate::session::HostControlCommand::RevokeClient(id)) if id == "iroh:visitor"));
        assert!(events.try_recv().is_err(), "only the browser is told to end");
        assert!(runtime.redeem_session("iroh:visitor", "Browser", &key).await.is_err());
        assert_eq!(access().await, [vec!["iroh:paired".to_owned()], vec![]]);
        assert_eq!(revoke(&runtime, "iroh:visitor").await.unwrap(), "Client iroh:visitor not found");
        assert_eq!(revoke(&runtime, "iroh:paired").await.unwrap(), "Revoked iroh:paired");
    }

    #[test]
    fn pairing_smoke_example_is_isolated() {
        let readme = include_str!("../../../../README.md");
        let script = readme.split("End-to-End Local TLS Smoke Test").nth(1).unwrap()
            .split("```bash").nth(1).unwrap().split("```").next().unwrap();
        for required in [r#"STATE="$(mktemp -d)""#, r#"--state-dir "$STATE""#,
                         r#"{"enabled":false}"#, r#""$STATE/iroh.json""#, "--listen 127.0.0.1:"] {
            assert!(script.contains(required), "missing {required}");
        }
    }

    #[test]
    fn cli_pairing_defaults_to_five_minutes_with_or_without_the_old_flag() {
        for flag in [None, Some("--auto-approve-pairing")] {
            let args = ["deskpane-host", "serve"].into_iter().chain(flag);
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Some(Commands::Serve {
                    pairing_ttl_secs: 300,
                    ..
                })
            ));
        }
    }

    #[test]
    fn commands_of_earlier_versions_parse_and_say_that_pairing_is_enough() {
        for feature in ["gamepad", "terminal", "files"] {
            for (word, done) in [("allow", true), ("deny", false)] {
                let cli = Cli::try_parse_from(["deskpane-host", feature, word, "phone"]).unwrap();
                let Some(
                    Commands::Gamepad { access, client_id }
                    | Commands::Terminal { access, client_id }
                    | Commands::Files { access, client_id },
                ) = cli.command
                else {
                    panic!("{feature}")
                };
                let answer = retired_grant(access, &client_id);
                assert_eq!(answer.is_ok(), done, "{feature} {word}");
                let text = answer.unwrap_or_else(|e| e);
                assert!(text.contains("phone") && text.to_lowercase().contains("paired apps"));
            }
        }
    }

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
