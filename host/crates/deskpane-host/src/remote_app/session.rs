//! Independent `AppCatalog` and `RemoteApp` session handlers.
//!
//! Every attached or launched independent main window has its own authenticated
//! connection and session (ADR-0002). Disconnecting stops media and releases
//! held input while keeping the remote application running. Quitting requires
//! explicit confirmed `RemoteAppQuit { confirm: true }` and asks the window to
//! close gracefully (`WM_CLOSE`). Unisolatable capabilities (clipboard, gamepad,
//! virtual display, shared-process audio) are disabled and explicitly reported.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_i18n::session_diagnostic;
use deskpane_protocol::{
    encode_frame, map_normalized_to_window_virtual_desktop, write_message, AudioCaptureMode,
    AudioCodec, AudioStreamState, AudioStreamStatus, Capabilities, CaptureTarget, ErrorCode,
    ErrorMessage, FrameError, Hello, InputEvent, InputTarget, MessageBody, Pong,
    PrioritizedOutboundQueue, RemoteAppAudioIsolation, RemoteAppEntry, RemoteAppLifecycleState,
    RemoteAppQuitResult, RemoteAppStateUpdate, RemoteAppTarget, RemoteAppWelcome, RemoteAppsList,
    RemoteWindowInfo, RemoteWindowRect, VideoStreamState, VideoStreamStatus, Welcome, WireMessage,
    DEFAULT_HEARTBEAT_INTERVAL_MS, REMOTE_APP_MAX_CATALOG_ENTRIES, REMOTE_APP_MAX_TEXT_BYTES,
    REMOTE_APP_MAX_WINDOWS,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, watch};
use uuid::Uuid;

use super::backend::LaunchError;
use super::ownership::HitTestOutcome;
use crate::audio_stream::ActiveAudioStream;
use crate::input_state::InputStateTracker;
use crate::session::{HostControlCommand, HostRuntime};
use crate::video_stream::ActiveVideoStream;

const FINAL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(250);

fn disabled_isolation_features(diagnostic_ids: bool) -> Vec<String> {
    [
        "deskpane:app_disabled_clipboard",
        "deskpane:app_disabled_file_clipboard",
        "deskpane:app_disabled_gamepad",
        "deskpane:app_disabled_virtual_display",
    ]
    .into_iter()
    .map(|id| session_diagnostic(id, diagnostic_ids).to_owned())
    .collect()
}

fn format_audio_isolation(
    iso: RemoteAppAudioIsolation,
    diagnostic_ids: bool,
) -> RemoteAppAudioIsolation {
    match iso {
        RemoteAppAudioIsolation::Available { pid } => RemoteAppAudioIsolation::Available { pid },
        RemoteAppAudioIsolation::Unavailable { reason } => RemoteAppAudioIsolation::Unavailable {
            reason: session_diagnostic(&reason, diagnostic_ids).to_owned(),
        },
    }
}

fn truncate_utf8(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

fn sanitize_catalog_lists(apps: &mut Vec<RemoteAppEntry>, windows: &mut Vec<RemoteWindowInfo>) {
    apps.truncate(REMOTE_APP_MAX_CATALOG_ENTRIES);
    windows.truncate(REMOTE_APP_MAX_WINDOWS);
    for app in apps.iter_mut() {
        truncate_utf8(&mut app.name, REMOTE_APP_MAX_TEXT_BYTES);
        if let Some(p) = app.publisher.as_mut() {
            truncate_utf8(p, REMOTE_APP_MAX_TEXT_BYTES);
        }
        if let Some(c) = app.category.as_mut() {
            truncate_utf8(c, REMOTE_APP_MAX_TEXT_BYTES);
        }
    }
    for win in windows.iter_mut() {
        truncate_utf8(&mut win.app_name, REMOTE_APP_MAX_TEXT_BYTES);
        truncate_utf8(&mut win.title, REMOTE_APP_MAX_TEXT_BYTES);
    }
}

/// Ensures `build_msg(apps, windows)` strictly fits within `MAX_FRAME_BYTES` so large
/// host catalogs never trigger `FrameError::PayloadTooLarge` / unexpected EOF.
/// Trims `apps` first (preserving running `windows`), then `windows` if still oversize.
fn fit_catalog_to_frame(
    mut apps: Vec<RemoteAppEntry>,
    mut windows: Vec<RemoteWindowInfo>,
    build_msg: impl Fn(&[RemoteAppEntry], &[RemoteWindowInfo]) -> WireMessage,
) -> WireMessage {
    sanitize_catalog_lists(&mut apps, &mut windows);
    let initial = build_msg(&apps, &windows);
    if encode_frame(&initial).is_ok() {
        return initial;
    }

    // Binary-search the maximum prefix of `apps` that fits alongside all `windows`.
    let mut lo = 0usize;
    let mut hi = apps.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if encode_frame(&build_msg(&apps[..mid], &windows)).is_ok() {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    apps.truncate(lo);
    let trimmed_apps = build_msg(&apps, &windows);
    if encode_frame(&trimmed_apps).is_ok() {
        return trimmed_apps;
    }

    // If `windows` alone still exceeds `MAX_FRAME_BYTES`, binary-search `windows`.
    let mut w_lo = 0usize;
    let mut w_hi = windows.len();
    while w_lo < w_hi {
        let mid = w_lo + (w_hi - w_lo).div_ceil(2);
        if encode_frame(&build_msg(&[], &windows[..mid])).is_ok() {
            w_lo = mid;
        } else {
            w_hi = mid - 1;
        }
    }
    windows.truncate(w_lo);
    build_msg(&[], &windows)
}

/// Centralizes single-window audio isolation enforcement across polling and
/// `StartAudioStream`: whenever isolation is unavailable or mismatched for
/// `bound_pid`, any active audio stream is stopped immediately (never falling
/// back to `SystemAll`).
///
/// Returns `(isolation_changed, emitted_unsupported, eligibility)`.
#[allow(clippy::too_many_arguments)]
fn reconcile_audio_eligibility(
    live_iso: RemoteAppAudioIsolation,
    bound_pid: u32,
    stream_id: u16,
    diagnostic_ids: bool,
    current_audio_isolation: &mut RemoteAppAudioIsolation,
    active_audio: &mut Option<ActiveAudioStream>,
    active_audio_token: &mut Option<u64>,
    outbound: &mut PrioritizedOutboundQueue,
) -> (bool, bool, Result<u32, String>) {
    let audio_changed = live_iso != *current_audio_isolation;
    *current_audio_isolation = live_iso.clone();

    let eligibility = match live_iso {
        RemoteAppAudioIsolation::Available { pid } if pid == bound_pid => Ok(pid),
        RemoteAppAudioIsolation::Unavailable { reason } => Err(reason),
        _ => Err("deskpane:app_audio_unsupported".into()),
    };

    let mut emitted_unsupported = false;
    if let Err(reason) = &eligibility {
        let stopped_active = if let Some(a) = active_audio.take() {
            a.stop();
            *active_audio_token = None;
            true
        } else {
            *active_audio_token = None;
            false
        };
        if stopped_active || audio_changed {
            emitted_unsupported = true;
            outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                AudioStreamStatus {
                    stream_id,
                    state: AudioStreamState::Unsupported,
                    codec: None,
                    sample_rate: None,
                    channels: None,
                    frame_duration_ms: None,
                    bitrate_bps: None,
                    device_name: None,
                    reason: Some(session_diagnostic(reason, diagnostic_ids).to_owned()),
                },
            )));
        }
    }

    (audio_changed, emitted_unsupported, eligibility)
}

async fn write_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    code: ErrorCode,
    message: String,
) {
    let _ = tokio::time::timeout(
        FINAL_WRITE_TIMEOUT,
        write_message(
            writer,
            &WireMessage::v1(MessageBody::Error(ErrorMessage {
                code,
                message,
                fatal: true,
            })),
        ),
    )
    .await;
}

/// Lightweight authenticated catalog session that lists authorized launchable
/// applications and attachable running windows without taking desktop control.
pub async fn handle_app_catalog_session<S>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    hello: Hello,
    mut control_rx: broadcast::Receiver<HostControlCommand>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let diagnostic_ids = hello.capabilities.diagnostic_ids;
    let diag = |id: &str| session_diagnostic(id, diagnostic_ids).to_owned();

    if !hello.capabilities.remote_apps || !runtime.remote_app_backend.supported() {
        write_error(
            stream,
            ErrorCode::RemoteAppUnavailable,
            diag("deskpane:app_unsupported_host"),
        )
        .await;
        return;
    }

    if let Err((code, message)) = runtime.authorize_remote_app(&hello).await {
        write_error(stream, code, message).await;
        return;
    }

    let backend = runtime.remote_app_backend.clone();
    let initial = tokio::task::spawn_blocking(move || {
        let apps = backend.list_catalog()?;
        let windows = backend.list_windows()?;
        Ok::<_, String>((apps, windows))
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);

    let (apps, windows) = match initial {
        Ok(pair) => pair,
        Err(reason) => {
            write_error(stream, ErrorCode::RemoteAppUnavailable, diag(&reason)).await;
            return;
        }
    };

    let session_id = format!("appcat_{}", Uuid::new_v4());
    let (_guard, mut cancel_rx) = runtime
        .remote_apps
        .register_catalog(session_id.clone(), hello.client_id.clone());

    let (host_id, host_name) = {
        let st = runtime.state.lock().await;
        (st.host_id.clone(), st.host_name.clone())
    };
    let process_audio_supported = runtime.remote_app_backend.process_audio_supported();
    let heartbeat_timeout_ms = runtime.heartbeat_timeout.as_millis() as u32;
    let welcome = fit_catalog_to_frame(apps, windows, |apps_slice, windows_slice| {
        WireMessage::v1(MessageBody::Welcome(Welcome {
            route_ticket: None,
            session_id: session_id.clone(),
            host_id: host_id.clone(),
            host_name: host_name.clone(),
            capabilities: Capabilities {
                keyboard: false,
                mouse_absolute: false,
                mouse_relative: false,
                clipboard_text: false,
                diagnostic_ids,
                remote_apps: true,
                remote_app_audio: process_audio_supported,
                ..Default::default()
            },
            heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            heartbeat_timeout_ms,
            control_enabled: true,
            clipboard_enabled: false,
            selected_display: None,
            displays: Vec::new(),
            terminal: None,
            file_transfer: None,
            app_catalog: Some(Box::new(deskpane_protocol::AppCatalogWelcome {
                session_id: session_id.clone(),
                apps: apps_slice.to_vec(),
                windows: windows_slice.to_vec(),
            })),
            remote_app: None,
        }))
    });

    if write_message(stream, &welcome).await.is_err() {
        return;
    }

    let (reader, mut writer) = tokio::io::split(stream);
    let next = deskpane_protocol::framing::read_next(reader);
    tokio::pin!(next);

    let mut last_activity = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(500));

    loop {
        tokio::select! {
            biased;
            _ = &mut cancel_rx => break,
            cmd = control_rx.recv() => {
                match cmd {
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => {
                        if let Err((code, msg)) = runtime.authorize_remote_app(&hello).await {
                            write_error(&mut writer, code, msg).await;
                            break;
                        }
                    }
                }
            }
            _ = tick.tick() => {
                if last_activity.elapsed() > runtime.heartbeat_timeout {
                    break;
                }
            }
            (reader, msg) = &mut next => {
                next.set(deskpane_protocol::framing::read_next(reader));
                match msg {
                    Ok(Some(wire)) => {
                        last_activity = Instant::now();
                        match wire.body {
                            MessageBody::Ping(p) => {
                                if write_message(
                                    &mut writer,
                                    &WireMessage::v1(MessageBody::Pong(Pong {
                                        seq: p.seq,
                                        sent_at_ms: p.sent_at_ms,
                                    })),
                                )
                                .await
                                .is_err()
                                {
                                    break;
                                }
                            }
                            MessageBody::ListRemoteApps => {
                                if let Err((code, msg)) = runtime.authorize_remote_app(&hello).await {
                                    write_error(&mut writer, code, msg).await;
                                    break;
                                }
                                let backend = runtime.remote_app_backend.clone();
                                let res = tokio::task::spawn_blocking(move || {
                                    let apps = backend.list_catalog()?;
                                    let windows = backend.list_windows()?;
                                    Ok::<_, String>((apps, windows))
                                })
                                .await
                                .map_err(|e| e.to_string())
                                .and_then(|r| r);
                                match res {
                                    Ok((apps, windows)) => {
                                        let reply = fit_catalog_to_frame(
                                            apps,
                                            windows,
                                            |apps_slice, windows_slice| {
                                                WireMessage::v1(MessageBody::RemoteAppsList(
                                                    RemoteAppsList {
                                                        apps: apps_slice.to_vec(),
                                                        windows: windows_slice.to_vec(),
                                                    },
                                                ))
                                            },
                                        );
                                        if write_message(&mut writer, &reply).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(reason) => {
                                        let _ = write_message(
                                            &mut writer,
                                            &WireMessage::v1(MessageBody::Error(ErrorMessage {
                                                code: ErrorCode::RemoteAppUnavailable,
                                                message: diag(&reason),
                                                fatal: false,
                                            })),
                                        )
                                        .await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(None) | Err(FrameError::Io(_)) => break,
                    Err(e) => {
                        write_error(&mut writer, ErrorCode::InvalidMessage, e.to_string()).await;
                        break;
                    }
                }
            }
        }
    }
}

/// Isolated single-application session bound strictly to one independent top-level main window.
#[allow(clippy::too_many_arguments)]
pub async fn handle_remote_app_session<S>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    hello: Hello,
    target: RemoteAppTarget,
    requested_stream_id: Option<u16>,
    iroh_conn: Option<deskpane_iroh::Connection>,
    route_ticket: Option<String>,
    mut control_rx: broadcast::Receiver<HostControlCommand>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let diagnostic_ids = hello.capabilities.diagnostic_ids;
    let diag = |id: &str| session_diagnostic(id, diagnostic_ids).to_owned();

    if !hello.capabilities.remote_apps || !runtime.remote_app_backend.supported() {
        write_error(
            stream,
            ErrorCode::RemoteAppUnavailable,
            diag("deskpane:app_unsupported_host"),
        )
        .await;
        return;
    }

    if let Err((code, message)) = runtime.authorize_remote_app(&hello).await {
        write_error(stream, code, message).await;
        return;
    }

    // Resolve target window (either safe launch by opaque app_id, or attach by live window_id).
    let backend = runtime.remote_app_backend.clone();
    let resolved = tokio::task::spawn_blocking(move || match target {
        RemoteAppTarget::Launch { app_id } => backend.launch_app(&app_id),
        RemoteAppTarget::Attach { window_id } => match backend.inspect_window(&window_id) {
            Some(insp) if insp.info.attachable => Ok(insp.info),
            Some(insp) => Err(LaunchError::Restricted(
                insp.info
                    .unavailable_reason
                    .unwrap_or_else(|| "deskpane:app_window_protected".into()),
            )),
            None => Err(LaunchError::NotFound("deskpane:app_not_found".into())),
        },
    })
    .await
    .map_err(|e| LaunchError::Failed(e.to_string()))
    .and_then(|r| r);

    let bound_window = match resolved {
        Ok(win) => win,
        Err(err) => {
            let (code, reason) = match err {
                LaunchError::NotFound(r) => (ErrorCode::RemoteAppNotFound, r),
                LaunchError::Restricted(r) => (ErrorCode::RemoteAppWindowRestricted, r),
                LaunchError::Timeout(r) | LaunchError::Failed(r) => {
                    (ErrorCode::RemoteAppLaunchFailed, r)
                }
            };
            write_error(stream, code, diag(&reason)).await;
            return;
        }
    };

    // Re-check authorization after potentially waiting on launch.
    if let Err((code, message)) = runtime.authorize_remote_app(&hello).await {
        write_error(stream, code, message).await;
        return;
    }

    let window_id = bound_window.window_id.clone();
    let bound_hwnd = bound_window.hwnd;
    let bound_pid = bound_window.pid;

    let initial_inspection = runtime.remote_app_backend.inspect_window(&window_id);
    let mut current_audio_isolation = initial_inspection
        .as_ref()
        .map(|i| i.audio_isolation.clone())
        .unwrap_or_else(|| RemoteAppAudioIsolation::Unavailable {
            reason: "deskpane:app_audio_unsupported".into(),
        });

    let session_id = format!("rapp_{}", Uuid::new_v4());
    let shared_held = Arc::new(Mutex::new(InputStateTracker::default()));
    let partial_command = Arc::new(AtomicBool::new(false));
    let stale_in_flight_input = Arc::new(AtomicBool::new(false));
    let app_revoke_hook: super::ControlRevokeHook = {
        let held = shared_held.clone();
        let desktop = runtime.desktop.clone();
        let partial = partial_command.clone();
        let stale = stale_in_flight_input.clone();
        Arc::new(move || {
            held.lock().unwrap().release_all(desktop.as_ref());
            if partial.load(Ordering::Acquire) {
                stale.store(true, Ordering::Release);
            }
        })
    };
    let (session_guard, mut grant_rx, mut cancel_rx) = match runtime
        .remote_apps
        .register_app_with_hook(
            session_id.clone(),
            hello.client_id.clone(),
            window_id.clone(),
            requested_stream_id,
            app_revoke_hook,
        ) {
        Ok(reg) => reg,
        Err(reason) => {
            write_error(stream, ErrorCode::RemoteAppUnavailable, reason).await;
            return;
        }
    };
    let stream_id = session_guard.stream_id;
    let initial_grant = *grant_rx.borrow();
    let mut read_only = initial_grant.read_only;
    let mut control_generation = initial_grant.generation;

    let can_video = iroh_conn.is_some()
        && hello.capabilities.video_stream
        && runtime.video_stream_provider.is_some();
    let can_audio_transport = iroh_conn.is_some()
        && hello.capabilities.audio_stream
        && hello.capabilities.remote_app_audio
        && runtime.audio_stream_provider.is_some();
    let can_audio = can_audio_transport
        && matches!(
            current_audio_isolation,
            RemoteAppAudioIsolation::Available { pid } if pid == bound_pid
        );
    let pcm = can_audio_transport && hello.capabilities.pcm_s16le;

    let (host_id, host_name) = {
        let st = runtime.state.lock().await;
        (st.host_id.clone(), st.host_name.clone())
    };
    let displays = runtime.desktop.list_displays().unwrap_or_default();

    let welcome = WireMessage::v1(MessageBody::Welcome(Welcome {
        route_ticket,
        session_id: session_id.clone(),
        host_id,
        host_name,
        capabilities: Capabilities {
            keyboard: hello.capabilities.keyboard && runtime.desktop.desktop_control_supported(),
            mouse_absolute: hello.capabilities.mouse_absolute
                && runtime.desktop.desktop_control_supported(),
            mouse_relative: false,
            // Clipboard, file clipboard, image clipboard, gamepad, and virtual display
            // are strictly disabled in single-application sessions for isolation.
            clipboard_text: false,
            video_stream: can_video,
            audio_stream: can_audio,
            pcm_s16le: can_audio && hello.capabilities.pcm_s16le,
            gpui_bt601_surface: hello.capabilities.gpui_bt601_surface,
            video_policy: can_video && hello.capabilities.video_policy,
            diagnostic_ids,
            control_state: hello.capabilities.control_state,
            remote_apps: true,
            remote_app_audio: can_audio,
            ..Default::default()
        },
        heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
        heartbeat_timeout_ms: runtime.heartbeat_timeout.as_millis() as u32,
        control_enabled: !read_only,
        clipboard_enabled: false,
        selected_display: None,
        displays: displays.clone(),
        terminal: None,
        file_transfer: None,
        app_catalog: None,
        remote_app: Some(Box::new(RemoteAppWelcome {
            session_id: session_id.clone(),
            stream_id,
            window: bound_window.clone(),
            audio_isolation: format_audio_isolation(
                current_audio_isolation.clone(),
                diagnostic_ids,
            ),
            disabled_features: disabled_isolation_features(diagnostic_ids),
            read_only,
        })),
    }));

    if write_message(stream, &welcome).await.is_err() {
        return;
    }

    // RAII cleanup guard: stops media and releases held keys/buttons on disconnect
    // while keeping the remote application alive!
    struct AppResources {
        desktop: Arc<dyn crate::desktop::DesktopBackend>,
        held: Arc<Mutex<InputStateTracker>>,
        active_video: Option<ActiveVideoStream>,
        active_audio: Option<ActiveAudioStream>,
    }

    impl AppResources {
        fn release_all(&self) {
            self.held.lock().unwrap().release_all(self.desktop.as_ref());
        }

        fn has_pressed_key(&self, key: deskpane_protocol::KeyCode) -> bool {
            self.held.lock().unwrap().pressed_keys().contains(&key)
        }

        fn has_pressed_button(&self, button: deskpane_protocol::MouseButton) -> bool {
            self.held.lock().unwrap().pressed_buttons().contains(&button)
        }

        fn apply_event(
            &self,
            event: &InputEvent,
            displays: &[deskpane_protocol::DisplayInfo],
        ) -> Result<(), String> {
            self.held
                .lock()
                .unwrap()
                .apply_event(event, None, displays, self.desktop.as_ref())
        }
    }

    impl Drop for AppResources {
        fn drop(&mut self) {
            if let Some(v) = self.active_video.take() {
                v.stop();
            }
            if let Some(a) = self.active_audio.take() {
                a.stop();
            }
            self.release_all();
        }
    }

    let mut resources = AppResources {
        desktop: runtime.desktop.clone(),
        held: shared_held,
        active_video: None,
        active_audio: None,
    };

    let (video_status_tx, mut video_status_rx) =
        mpsc::unbounded_channel::<(u32, VideoStreamStatus)>();
    let (audio_status_tx, mut audio_status_rx) =
        mpsc::unbounded_channel::<(u64, AudioStreamStatus)>();
    let mut next_audio_token: u64 = 0;
    let mut active_audio_token: Option<u64> = None;
    let captured_composite_rect: Arc<Mutex<Option<RemoteWindowRect>>> = Arc::new(Mutex::new(None));

    let mut pcm_address: Option<SocketAddr> = None;
    let mut route_rx = iroh_conn
        .clone()
        .filter(|_| pcm)
        .map(deskpane_iroh::pcm::monitor)
        .unwrap_or_else(|| watch::channel(None).1);

    let (reader, mut writer) = tokio::io::split(stream);
    let reader = crate::update::CommandReader(reader, &partial_command);
    let next = deskpane_protocol::framing::read_next(reader);
    tokio::pin!(next);

    let mut outbound = PrioritizedOutboundQueue::default();
    let mut last_activity = Instant::now();
    let mut last_input_seq: Option<u64> = None;
    let mut last_pointer_norm: Option<(f64, f64)> = None;
    let mut client_control_active = true;
    // Whenever video transport is negotiated, require active Streaming video before
    // injecting input. On non-video control tests, allow input unless a StartStream
    // request is explicitly refused/errored/stopped.
    let mut video_input_allowed = !can_video;
    let mut current_window = bound_window;
    let mut current_lifecycle = if current_window.minimized {
        RemoteAppLifecycleState::Minimized
    } else {
        RemoteAppLifecycleState::Active
    };
    let mut current_focused = initial_inspection
        .as_ref()
        .is_some_and(|i| i.foreground_in_tree);
    let mut poll_tick = tokio::time::interval(POLL_INTERVAL);

    let resolve_effective_rect = |info: &RemoteWindowInfo| -> RemoteWindowRect {
        if let Some(captured) = *captured_composite_rect.lock().unwrap() {
            if captured.width > 0 && captured.height > 0 {
                return captured;
            }
        }
        info.effective_rect()
    };

    loop {
        while let Some(msg) = outbound.pop() {
            if write_message(&mut writer, &msg).await.is_err() {
                return;
            }
        }

        tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                write_error(&mut writer, ErrorCode::Unauthorized, diag("deskpane:revoked")).await;
                break;
            }
            changed = grant_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let grant = *grant_rx.borrow_and_update();
                if grant.generation != control_generation {
                    resources.release_all();
                    control_generation = grant.generation;
                }
                if grant.read_only != read_only {
                    read_only = grant.read_only;
                    if read_only {
                        resources.release_all();
                    }
                    outbound.push(WireMessage::v1(MessageBody::RemoteAppState(
                        RemoteAppStateUpdate {
                            stream_id,
                            state: current_lifecycle,
                            window: Some(current_window.clone()),
                            audio_isolation: format_audio_isolation(
                                current_audio_isolation.clone(),
                                diagnostic_ids,
                            ),
                            read_only,
                            focused: current_focused,
                            reason: None,
                        },
                    )));
                }
            }
            Ok(()) = route_rx.changed(), if pcm => {
                let next_addr = *route_rx.borrow_and_update();
                if pcm_address != next_addr {
                    if pcm_address.is_some() {
                        outbound.push(WireMessage::v1(MessageBody::PcmAvailable(false)));
                    }
                    pcm_address = next_addr;
                    if next_addr.is_some() {
                        outbound.push(WireMessage::v1(MessageBody::PcmAvailable(true)));
                    }
                }
            }
            cmd = control_rx.recv() => {
                match cmd {
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => {
                        if let Err((code, msg)) = runtime.authorize_remote_app(&hello).await {
                            resources.release_all();
                            write_error(&mut writer, code, msg).await;
                            break;
                        }
                    }
                }
            }
            Some((token, mut status)) = video_status_rx.recv() => {
                if resources.active_video.as_ref().is_none_or(|v| v.token != token) {
                    continue;
                }
                if let Some(reason) = status.reason.as_deref() {
                    status.reason = Some(diag(reason));
                }
                match status.state {
                    VideoStreamState::Running => {
                        video_input_allowed = true;
                    }
                    VideoStreamState::SecureDesktopProtected
                    | VideoStreamState::Error
                    | VideoStreamState::Unsupported
                    | VideoStreamState::Stopped => {
                        video_input_allowed = false;
                        resources.release_all();
                    }
                    VideoStreamState::Starting => {}
                }
                outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(status)));
            }
            Some((token, mut status)) = audio_status_rx.recv() => {
                if active_audio_token != Some(token) {
                    continue;
                }
                if let Some(reason) = status.reason.as_deref() {
                    status.reason = Some(diag(reason));
                }
                outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(status)));
            }
            _ = poll_tick.tick() => {
                if last_activity.elapsed() > runtime.heartbeat_timeout {
                    break;
                }
                let Some(insp) = runtime.remote_app_backend.inspect_window(&window_id) else {
                    resources.release_all();
                    if let Some(v) = resources.active_video.take() {
                        v.stop();
                    }
                    if let Some(a) = resources.active_audio.take() {
                        a.stop();
                    }
                    outbound.push(WireMessage::v1(MessageBody::RemoteAppState(
                        RemoteAppStateUpdate {
                            stream_id,
                            state: RemoteAppLifecycleState::Closed,
                            window: None,
                            audio_isolation: RemoteAppAudioIsolation::Unavailable {
                                reason: diag("deskpane:app_window_closed"),
                            },
                            read_only,
                            focused: false,
                            reason: Some(diag("deskpane:app_window_closed")),
                        },
                    )));
                    while let Some(msg) = outbound.pop() {
                        let _ = write_message(&mut writer, &msg).await;
                    }
                    break;
                };

                let next_lifecycle = if !insp.info.attachable {
                    RemoteAppLifecycleState::Unavailable
                } else if insp.info.minimized {
                    RemoteAppLifecycleState::Minimized
                } else {
                    RemoteAppLifecycleState::Active
                };
                let reason = if !insp.info.attachable {
                    insp.info.unavailable_reason.as_deref().map(diag)
                } else if insp.info.minimized {
                    Some(diag("deskpane:app_window_minimized"))
                } else {
                    None
                };

                // Centralised audio isolation check: unconditionally stop ProcessLoopback
                // whenever isolation degrades (e.g. second main window of same PID opens).
                let (audio_changed, _, _) = reconcile_audio_eligibility(
                    insp.audio_isolation,
                    bound_pid,
                    stream_id,
                    diagnostic_ids,
                    &mut current_audio_isolation,
                    &mut resources.active_audio,
                    &mut active_audio_token,
                    &mut outbound,
                );

                if next_lifecycle != RemoteAppLifecycleState::Active || !insp.foreground_in_tree {
                    resources.release_all();
                }

                let changed = next_lifecycle != current_lifecycle
                    || insp.foreground_in_tree != current_focused
                    || insp.info != current_window
                    || audio_changed;
                current_lifecycle = next_lifecycle;
                current_focused = insp.foreground_in_tree;
                current_window = insp.info;

                if changed {
                    outbound.push(WireMessage::v1(MessageBody::RemoteAppState(
                        RemoteAppStateUpdate {
                            stream_id,
                            state: current_lifecycle,
                            window: Some(current_window.clone()),
                            audio_isolation: format_audio_isolation(
                                current_audio_isolation.clone(),
                                diagnostic_ids,
                            ),
                            read_only,
                            focused: current_focused,
                            reason,
                        },
                    )));
                }
            }
            (reader, msg) = &mut next => {
                partial_command.store(false, Ordering::Release);
                let in_flight_stale = stale_in_flight_input.swap(false, Ordering::AcqRel);
                next.set(deskpane_protocol::framing::read_next(reader));
                match msg {
                    Ok(Some(wire)) => {
                        last_activity = Instant::now();
                        match wire.body {
                            MessageBody::Ping(p) => {
                                outbound.push(WireMessage::v1(MessageBody::Pong(Pong {
                                    seq: p.seq,
                                    sent_at_ms: p.sent_at_ms,
                                })));
                            }
                            MessageBody::ControlState(state) => {
                                client_control_active = state.active;
                                if !client_control_active {
                                    resources.release_all();
                                }
                            }
                            MessageBody::ReleaseAllInput(_) => {
                                resources.release_all();
                            }
                            MessageBody::RemoteAppTakeover => {
                                if let Some(gen) = runtime.remote_apps.takeover(&hello.client_id) {
                                    control_generation = gen;
                                    read_only = false;
                                    let _ = grant_rx.borrow_and_update();
                                    outbound.push(WireMessage::v1(MessageBody::RemoteAppState(
                                        RemoteAppStateUpdate {
                                            stream_id,
                                            state: current_lifecycle,
                                            window: Some(current_window.clone()),
                                            audio_isolation: format_audio_isolation(
                                                current_audio_isolation.clone(),
                                                diagnostic_ids,
                                            ),
                                            read_only: false,
                                            focused: current_focused,
                                            reason: None,
                                        },
                                    )));
                                }
                            }
                            MessageBody::RemoteAppFocus(focus) if focus.stream_id == stream_id => {
                                if grant_rx.has_changed().unwrap_or(false) {
                                    let grant = *grant_rx.borrow_and_update();
                                    if grant.generation != control_generation {
                                        resources.release_all();
                                        control_generation = grant.generation;
                                    }
                                    read_only = grant.read_only;
                                }
                                if !read_only
                                    && client_control_active
                                    && runtime
                                        .remote_apps
                                        .is_controller(&hello.client_id, control_generation)
                                    && runtime
                                        .remote_app_backend
                                        .focus_window(&window_id, focus.restore)
                                        .is_ok()
                                {
                                    if let Some(insp) =
                                        runtime.remote_app_backend.inspect_window(&window_id)
                                    {
                                        if current_lifecycle == RemoteAppLifecycleState::Minimized
                                            && !insp.info.minimized
                                        {
                                            *captured_composite_rect.lock().unwrap() = None;
                                        }
                                        current_lifecycle = if !insp.info.attachable {
                                            RemoteAppLifecycleState::Unavailable
                                        } else if insp.info.minimized {
                                            RemoteAppLifecycleState::Minimized
                                        } else {
                                            RemoteAppLifecycleState::Active
                                        };
                                        current_focused = insp.foreground_in_tree;
                                        current_window = insp.info;
                                    }
                                }
                            }
                            MessageBody::RemoteAppResize(resize) if resize.stream_id == stream_id => {
                                if !read_only
                                    && client_control_active
                                    && runtime
                                        .remote_apps
                                        .is_controller(&hello.client_id, control_generation)
                                {
                                    if let Ok(updated) = runtime
                                        .remote_app_backend
                                        .resize_window(&window_id, resize.width, resize.height)
                                    {
                                        *captured_composite_rect.lock().unwrap() = None;
                                        current_window = updated.clone();
                                        outbound.push(WireMessage::v1(
                                            MessageBody::RemoteAppState(RemoteAppStateUpdate {
                                                stream_id,
                                                state: current_lifecycle,
                                                window: Some(updated),
                                                audio_isolation: format_audio_isolation(
                                                    current_audio_isolation.clone(),
                                                    diagnostic_ids,
                                                ),
                                                read_only,
                                                focused: current_focused,
                                                reason: None,
                                            }),
                                        ));
                                    }
                                }
                            }
                            MessageBody::RemoteAppMove(mv) if mv.stream_id == stream_id => {
                                if !read_only
                                    && client_control_active
                                    && runtime
                                        .remote_apps
                                        .is_controller(&hello.client_id, control_generation)
                                {
                                    if let Ok(updated) = runtime
                                        .remote_app_backend
                                        .move_window(&window_id, mv.x, mv.y)
                                    {
                                        *captured_composite_rect.lock().unwrap() = None;
                                        current_window = updated.clone();
                                        outbound.push(WireMessage::v1(
                                            MessageBody::RemoteAppState(RemoteAppStateUpdate {
                                                stream_id,
                                                state: current_lifecycle,
                                                window: Some(updated),
                                                audio_isolation: format_audio_isolation(
                                                    current_audio_isolation.clone(),
                                                    diagnostic_ids,
                                                ),
                                                read_only,
                                                focused: current_focused,
                                                reason: None,
                                            }),
                                        ));
                                    }
                                }
                            }
                            MessageBody::RemoteAppQuit(quit) if quit.stream_id == stream_id => {
                                let has_control = !read_only
                                    && runtime
                                        .remote_apps
                                        .is_controller(&hello.client_id, control_generation);
                                if !quit.confirm {
                                    outbound.push(WireMessage::v1(
                                        MessageBody::RemoteAppQuitResult(RemoteAppQuitResult {
                                            stream_id,
                                            accepted: false,
                                            closed: false,
                                            reason: Some(diag("deskpane:app_quit_unconfirmed")),
                                        }),
                                    ));
                                } else if !has_control {
                                    read_only = true;
                                    resources.release_all();
                                    outbound.push(WireMessage::v1(
                                        MessageBody::RemoteAppQuitResult(RemoteAppQuitResult {
                                            stream_id,
                                            accepted: false,
                                            closed: false,
                                            reason: Some(diag("deskpane:vd_controller_only")),
                                        }),
                                    ));
                                } else {
                                    resources.release_all();
                                    match runtime.remote_app_backend.request_quit_window(&window_id)
                                    {
                                        Ok(closed) => {
                                            outbound.push(WireMessage::v1(
                                                MessageBody::RemoteAppQuitResult(
                                                    RemoteAppQuitResult {
                                                        stream_id,
                                                        accepted: true,
                                                        closed,
                                                        reason: None,
                                                    },
                                                ),
                                            ));
                                        }
                                        Err(reason) => {
                                            outbound.push(WireMessage::v1(
                                                MessageBody::RemoteAppQuitResult(
                                                    RemoteAppQuitResult {
                                                        stream_id,
                                                        accepted: false,
                                                        closed: false,
                                                        reason: Some(diag(&reason)),
                                                    },
                                                ),
                                            ));
                                        }
                                    }
                                }
                            }
                            MessageBody::StartStream(mut req) => {
                                // Strictly require CaptureTarget::Window matching this session's
                                // bound window & stream_id. Never allow CaptureTarget::Display!
                                let target_matches = req.stream_id == stream_id
                                    && matches!(
                                        req.target,
                                        CaptureTarget::Window { hwnd, pid, .. }
                                            if hwnd == bound_hwnd && pid == bound_pid
                                    );
                                if !target_matches {
                                    video_input_allowed = false;
                                    resources.release_all();
                                    outbound.push(WireMessage::v1(
                                        MessageBody::VideoStreamStatus(VideoStreamStatus {
                                            stream_id: req.stream_id,
                                            state: VideoStreamState::Unsupported,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: Some(diag("deskpane:app_capture_failed")),
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                        }),
                                    ));
                                    continue;
                                }
                                if let (Some(conn), Some(provider)) =
                                    (iroh_conn.as_ref(), runtime.video_stream_provider.as_deref())
                                {
                                    if let Some(prev) = resources.active_video.take() {
                                        prev.stop();
                                    }
                                    video_input_allowed = false;
                                    resources.release_all();
                                    *captured_composite_rect.lock().unwrap() = None;
                                    req.target = CaptureTarget::Window {
                                        hwnd: bound_hwnd,
                                        pid: bound_pid,
                                        include_popups: true,
                                    };
                                    match ActiveVideoStream::start_window(
                                        provider,
                                        &req,
                                        hello.capabilities.gpui_bt601_surface,
                                        conn.clone(),
                                        video_status_tx.clone(),
                                        Some(captured_composite_rect.clone()),
                                    ) {
                                        Ok(active) => {
                                            resources.active_video = Some(active);
                                        }
                                        Err(err) => {
                                            tracing::warn!(stream_id, %err, "single-window video start failed");
                                            outbound.push(WireMessage::v1(
                                                MessageBody::VideoStreamStatus(VideoStreamStatus {
                                                    stream_id,
                                                    state: VideoStreamState::Error,
                                                    codec: None,
                                                    encoder_name: None,
                                                    width: None,
                                                    height: None,
                                                    fps: None,
                                                    reason: Some(diag(
                                                        "deskpane:app_capture_failed",
                                                    )),
                                                    chroma: None,
                                                    chroma_reason: None,
                                                    encoder_diagnostics: None,
                                                }),
                                            ));
                                        }
                                    }
                                } else {
                                    video_input_allowed = false;
                                    resources.release_all();
                                    outbound.push(WireMessage::v1(
                                        MessageBody::VideoStreamStatus(VideoStreamStatus {
                                            stream_id,
                                            state: VideoStreamState::Unsupported,
                                            codec: None,
                                            encoder_name: None,
                                            width: None,
                                            height: None,
                                            fps: None,
                                            reason: Some(diag("deskpane:network_video_required")),
                                            chroma: None,
                                            chroma_reason: None,
                                            encoder_diagnostics: None,
                                        }),
                                    ));
                                }
                            }
                            MessageBody::StopStream(stop) if stop.stream_id == stream_id => {
                                if let Some(v) = resources.active_video.take() {
                                    v.stop();
                                }
                                video_input_allowed = false;
                                resources.release_all();
                                *captured_composite_rect.lock().unwrap() = None;
                                outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                    VideoStreamStatus {
                                        stream_id,
                                        state: VideoStreamState::Stopped,
                                        codec: None,
                                        encoder_name: None,
                                        width: None,
                                        height: None,
                                        fps: None,
                                        reason: None,
                                        chroma: None,
                                        chroma_reason: None,
                                        encoder_diagnostics: None,
                                    },
                                )));
                            }
                            MessageBody::RequestIdr(idr) if idr.stream_id == stream_id => {
                                if let Some(v) = resources.active_video.as_ref() {
                                    v.request_idr();
                                }
                            }
                            MessageBody::SetVideoPolicy(policy) => {
                                if policy.valid() {
                                    if let Some(v) = resources.active_video.as_ref() {
                                        v.set_policy(policy);
                                    }
                                }
                            }
                            MessageBody::StartAudioStream(mut req) => {
                                // Strictly enforce ProcessLoopback for bound_pid only when
                                // live isolation check confirms single-window process isolation.
                                // NEVER fall back to SystemAll!
                                let live_iso = runtime
                                    .remote_app_backend
                                    .inspect_window(&window_id)
                                    .map(|i| i.audio_isolation)
                                    .unwrap_or_else(|| RemoteAppAudioIsolation::Unavailable {
                                        reason: "deskpane:app_window_closed".into(),
                                    });
                                let (audio_changed, emitted_unsupported, allowed_pid) =
                                    reconcile_audio_eligibility(
                                        live_iso,
                                        bound_pid,
                                        stream_id,
                                        diagnostic_ids,
                                        &mut current_audio_isolation,
                                        &mut resources.active_audio,
                                        &mut active_audio_token,
                                        &mut outbound,
                                    );
                                if audio_changed {
                                    outbound.push(WireMessage::v1(MessageBody::RemoteAppState(
                                        RemoteAppStateUpdate {
                                            stream_id,
                                            state: current_lifecycle,
                                            window: Some(current_window.clone()),
                                            audio_isolation: format_audio_isolation(
                                                current_audio_isolation.clone(),
                                                diagnostic_ids,
                                            ),
                                            read_only,
                                            focused: current_focused,
                                            reason: None,
                                        },
                                    )));
                                }

                                let mode_ok = matches!(
                                    req.capture_mode,
                                    AudioCaptureMode::ProcessLoopback { pid } if pid == bound_pid
                                );
                                match (
                                    allowed_pid,
                                    mode_ok,
                                    iroh_conn.as_ref(),
                                    runtime.audio_stream_provider.as_deref(),
                                ) {
                                    (Ok(_pid), true, Some(conn), Some(provider))
                                        if req.stream_id == stream_id =>
                                    {
                                        // Verify PCM route before allowing PCM_S16LE; fall back to
                                        // Opus when the direct low-latency route is not verified.
                                        let approved_pcm = if req.codec == AudioCodec::PcmS16le {
                                            let verified = pcm_address.filter(|&addr| {
                                                *route_rx.borrow() == Some(addr)
                                                    && deskpane_iroh::pcm::candidate(conn)
                                                        == Some(addr)
                                            });
                                            if verified.is_none() {
                                                req.codec = AudioCodec::Opus;
                                                if pcm {
                                                    outbound.push(WireMessage::v1(
                                                        MessageBody::PcmAvailable(false),
                                                    ));
                                                }
                                                pcm_address = None;
                                            }
                                            req.sample_rate = 48_000;
                                            req.channels = 2;
                                            req.frame_duration_ms = 5;
                                            req.bitrate_bps = if req.codec == AudioCodec::Opus {
                                                128_000
                                            } else {
                                                1_536_000
                                            };
                                            verified
                                        } else {
                                            None
                                        };

                                        if let Some(prev) = resources.active_audio.take() {
                                            prev.stop();
                                        }
                                        next_audio_token = next_audio_token.wrapping_add(1);
                                        let audio_token = next_audio_token;
                                        active_audio_token = Some(audio_token);
                                        let (stream_status_tx, mut stream_status_rx) =
                                            mpsc::unbounded_channel::<AudioStreamStatus>();
                                        let outer_status_tx = audio_status_tx.clone();
                                        tokio::spawn(async move {
                                            while let Some(st) = stream_status_rx.recv().await {
                                                if outer_status_tx.send((audio_token, st)).is_err()
                                                {
                                                    break;
                                                }
                                            }
                                        });
                                        outbound.push(WireMessage::v1(
                                            MessageBody::AudioStreamStatus(AudioStreamStatus {
                                                stream_id,
                                                state: AudioStreamState::Starting,
                                                codec: Some(req.codec),
                                                sample_rate: Some(req.sample_rate),
                                                channels: Some(req.channels),
                                                frame_duration_ms: Some(req.frame_duration_ms),
                                                bitrate_bps: Some(req.bitrate_bps),
                                                device_name: None,
                                                reason: None,
                                            }),
                                        ));
                                        match ActiveAudioStream::start(
                                            provider,
                                            &req,
                                            conn.clone(),
                                            stream_status_tx,
                                            approved_pcm,
                                            route_rx.clone(),
                                        ) {
                                            Ok(active) => {
                                                resources.active_audio = Some(active);
                                            }
                                            Err(err) => {
                                                active_audio_token = None;
                                                tracing::warn!(stream_id, %err, "isolated process audio start failed");
                                                outbound.push(WireMessage::v1(
                                                    MessageBody::AudioStreamStatus(
                                                        AudioStreamStatus {
                                                            stream_id,
                                                            state: AudioStreamState::Unsupported,
                                                            codec: None,
                                                            sample_rate: None,
                                                            channels: None,
                                                            frame_duration_ms: None,
                                                            bitrate_bps: None,
                                                            device_name: None,
                                                            reason: Some(diag(
                                                                "deskpane:app_audio_unsupported",
                                                            )),
                                                        },
                                                    ),
                                                ));
                                            }
                                        }
                                    }
                                    (Err(reason), _, _, _) => {
                                        if !emitted_unsupported || req.stream_id != stream_id {
                                            outbound.push(WireMessage::v1(
                                                MessageBody::AudioStreamStatus(AudioStreamStatus {
                                                    stream_id: req.stream_id,
                                                    state: AudioStreamState::Unsupported,
                                                    codec: None,
                                                    sample_rate: None,
                                                    channels: None,
                                                    frame_duration_ms: None,
                                                    bitrate_bps: None,
                                                    device_name: None,
                                                    reason: Some(diag(&reason)),
                                                }),
                                            ));
                                        }
                                    }
                                    _ => {
                                        if req.stream_id == stream_id && !mode_ok {
                                            if let Some(prev) = resources.active_audio.take() {
                                                prev.stop();
                                            }
                                            active_audio_token = None;
                                        }
                                        outbound.push(WireMessage::v1(
                                            MessageBody::AudioStreamStatus(AudioStreamStatus {
                                                stream_id: req.stream_id,
                                                state: AudioStreamState::Unsupported,
                                                codec: None,
                                                sample_rate: None,
                                                channels: None,
                                                frame_duration_ms: None,
                                                bitrate_bps: None,
                                                device_name: None,
                                                reason: Some(diag(
                                                    "deskpane:app_audio_unsupported",
                                                )),
                                            }),
                                        ));
                                    }
                                }
                            }
                            MessageBody::StopAudioStream(stop) if stop.stream_id == stream_id => {
                                if let Some(a) = resources.active_audio.take() {
                                    a.stop();
                                }
                                active_audio_token = None;
                                outbound.push(WireMessage::v1(MessageBody::AudioStreamStatus(
                                    AudioStreamStatus {
                                        stream_id,
                                        state: AudioStreamState::Stopped,
                                        codec: None,
                                        sample_rate: None,
                                        channels: None,
                                        frame_duration_ms: None,
                                        bitrate_bps: None,
                                        device_name: None,
                                        reason: None,
                                    },
                                )));
                            }
                            MessageBody::InputEvent(ev) => {
                                if ev.target != (InputTarget::Window { stream_id }) {
                                    continue;
                                }
                                if last_input_seq.is_some_and(|last| ev.seq <= last) {
                                    continue;
                                }
                                last_input_seq = Some(ev.seq);

                                // Always allow releasing a key or button that THIS session already
                                // pressed and tracked, so held inputs are never left stuck across
                                // focus loss, occlusion, video stop, or control handoff.
                                match ev.event {
                                    InputEvent::Key {
                                        key,
                                        pressed: false,
                                        ..
                                    } if resources.has_pressed_key(key) => {
                                        let _ = resources.apply_event(
                                            &InputEvent::Key {
                                                key,
                                                pressed: false,
                                                repeat: false,
                                            },
                                            &displays,
                                        );
                                        continue;
                                    }
                                    InputEvent::MouseButton {
                                        button,
                                        pressed: false,
                                    } if resources.has_pressed_button(button) => {
                                        let _ = resources.apply_event(
                                            &InputEvent::MouseButton {
                                                button,
                                                pressed: false,
                                            },
                                            &displays,
                                        );
                                        continue;
                                    }
                                    _ => {}
                                }

                                // Any input frame that was already partially received before a
                                // control handoff belongs to the prior ownership epoch and is void.
                                if in_flight_stale {
                                    continue;
                                }

                                if grant_rx.has_changed().unwrap_or(false) {
                                    let grant = *grant_rx.borrow_and_update();
                                    if grant.generation != control_generation {
                                        resources.release_all();
                                        control_generation = grant.generation;
                                    }
                                    if grant.read_only != read_only {
                                        read_only = grant.read_only;
                                        outbound.push(WireMessage::v1(
                                            MessageBody::RemoteAppState(RemoteAppStateUpdate {
                                                stream_id,
                                                state: current_lifecycle,
                                                window: Some(current_window.clone()),
                                                audio_isolation: format_audio_isolation(
                                                    current_audio_isolation.clone(),
                                                    diagnostic_ids,
                                                ),
                                                read_only,
                                                focused: current_focused,
                                                reason: None,
                                            }),
                                        ));
                                    }
                                }

                                let has_control = !read_only
                                    && runtime
                                        .remote_apps
                                        .is_controller(&hello.client_id, control_generation);
                                if !has_control {
                                    if !read_only {
                                        read_only = true;
                                    }
                                    resources.release_all();
                                    continue;
                                }
                                if !client_control_active
                                    || !video_input_allowed
                                    || current_lifecycle != RemoteAppLifecycleState::Active
                                {
                                    resources.release_all();
                                    continue;
                                }

                                let Some(insp) = runtime.remote_app_backend.inspect_window(&window_id)
                                else {
                                    resources.release_all();
                                    continue;
                                };
                                if !insp.info.attachable || insp.info.minimized {
                                    resources.release_all();
                                    continue;
                                }

                                let effective_rect = resolve_effective_rect(&insp.info);

                                match ev.event {
                                    InputEvent::MouseMoveAbs { x, y } => {
                                        last_pointer_norm = Some((x, y));
                                        if let Some(pt) = map_normalized_to_window_virtual_desktop(
                                            x,
                                            y,
                                            effective_rect,
                                            &displays,
                                        ) {
                                            if matches!(
                                                runtime.remote_app_backend.hit_test(
                                                    &window_id,
                                                    pt.desktop_x,
                                                    pt.desktop_y
                                                ),
                                                HitTestOutcome::Allowed { .. }
                                            ) {
                                                let _ = runtime.desktop.inject_mouse_move(pt);
                                            }
                                        }
                                    }
                                    InputEvent::MouseButton { button, pressed } => {
                                        if !pressed {
                                            // Unheld button release: only inject when our window
                                            // tree holds focus and the live pointer is inside it.
                                            let pointer_ok = insp.foreground_in_tree
                                                && last_pointer_norm
                                                    .and_then(|(nx, ny)| {
                                                        map_normalized_to_window_virtual_desktop(
                                                            nx,
                                                            ny,
                                                            effective_rect,
                                                            &displays,
                                                        )
                                                    })
                                                    .is_some_and(|pt| {
                                                        matches!(
                                                            runtime.remote_app_backend.hit_test(
                                                                &window_id,
                                                                pt.desktop_x,
                                                                pt.desktop_y,
                                                            ),
                                                            HitTestOutcome::Allowed { .. }
                                                        )
                                                    });
                                            if pointer_ok {
                                                let _ = resources.apply_event(
                                                    &InputEvent::MouseButton {
                                                        button,
                                                        pressed: false,
                                                    },
                                                    &displays,
                                                );
                                            }
                                        } else if let Some((nx, ny)) = last_pointer_norm {
                                            let Some(mut pt) =
                                                map_normalized_to_window_virtual_desktop(
                                                    nx,
                                                    ny,
                                                    effective_rect,
                                                    &displays,
                                                )
                                            else {
                                                continue;
                                            };
                                            let mut hit = runtime.remote_app_backend.hit_test(
                                                &window_id,
                                                pt.desktop_x,
                                                pt.desktop_y,
                                            );
                                            if matches!(hit, HitTestOutcome::Occluded { .. }) {
                                                // Bring the bound window to front once on explicit
                                                // click, then re-inspect geometry and re-verify
                                                // before moving the cursor and injecting mouse down.
                                                let _ = runtime
                                                    .remote_app_backend
                                                    .focus_window(&window_id, false);
                                                let Some(refreshed) = runtime
                                                    .remote_app_backend
                                                    .inspect_window(&window_id)
                                                else {
                                                    resources.release_all();
                                                    continue;
                                                };
                                                if !refreshed.info.attachable
                                                    || refreshed.info.minimized
                                                {
                                                    resources.release_all();
                                                    continue;
                                                }
                                                current_window = refreshed.info.clone();
                                                current_focused = refreshed.foreground_in_tree;
                                                let fresh_rect =
                                                    resolve_effective_rect(&refreshed.info);
                                                let Some(fresh_pt) =
                                                    map_normalized_to_window_virtual_desktop(
                                                        nx,
                                                        ny,
                                                        fresh_rect,
                                                        &displays,
                                                    )
                                                else {
                                                    continue;
                                                };
                                                pt = fresh_pt;
                                                hit = runtime.remote_app_backend.hit_test(
                                                    &window_id,
                                                    pt.desktop_x,
                                                    pt.desktop_y,
                                                );
                                            }
                                            match hit {
                                                HitTestOutcome::Allowed { .. } => {
                                                    // Always reposition the shared host cursor and
                                                    // stop immediately if positioning fails or the
                                                    // verified destination is no longer allowed.
                                                    if runtime.desktop.inject_mouse_move(pt).is_err()
                                                    {
                                                        resources.release_all();
                                                        continue;
                                                    }
                                                    if !matches!(
                                                        runtime.remote_app_backend.hit_test(
                                                            &window_id,
                                                            pt.desktop_x,
                                                            pt.desktop_y,
                                                        ),
                                                        HitTestOutcome::Allowed { .. }
                                                    ) {
                                                        resources.release_all();
                                                        continue;
                                                    }
                                                    let _ = resources.apply_event(
                                                        &InputEvent::MouseButton {
                                                            button,
                                                            pressed: true,
                                                        },
                                                        &displays,
                                                    );
                                                }
                                                HitTestOutcome::Occluded { .. } => {
                                                    resources.release_all();
                                                    outbound.push(WireMessage::v1(
                                                        MessageBody::RemoteAppState(
                                                            RemoteAppStateUpdate {
                                                                stream_id,
                                                                state: current_lifecycle,
                                                                window: Some(insp.info),
                                                                audio_isolation:
                                                                    format_audio_isolation(
                                                                        current_audio_isolation
                                                                            .clone(),
                                                                        diagnostic_ids,
                                                                    ),
                                                                read_only,
                                                                focused: false,
                                                                reason: Some(diag(
                                                                    "deskpane:app_window_occluded",
                                                                )),
                                                            },
                                                        ),
                                                    ));
                                                }
                                                HitTestOutcome::OutsideWindowTree => {}
                                            }
                                        }
                                    }
                                    InputEvent::Key {
                                        key,
                                        pressed,
                                        repeat,
                                    } => {
                                        if !pressed {
                                            // Unheld key-up: never inject into an unrelated
                                            // foreground window when our window tree is unfocused.
                                            if insp.foreground_in_tree {
                                                let _ = resources.apply_event(
                                                    &InputEvent::Key {
                                                        key,
                                                        pressed: false,
                                                        repeat: false,
                                                    },
                                                    &displays,
                                                );
                                            }
                                        } else if insp.foreground_in_tree {
                                            let _ = resources.apply_event(
                                                &InputEvent::Key {
                                                    key,
                                                    pressed: true,
                                                    repeat,
                                                },
                                                &displays,
                                            );
                                        } else {
                                            // Never leak keystrokes to an unrelated foreground window!
                                            resources.release_all();
                                            outbound.push(WireMessage::v1(
                                                MessageBody::RemoteAppState(RemoteAppStateUpdate {
                                                    stream_id,
                                                    state: current_lifecycle,
                                                    window: Some(insp.info),
                                                    audio_isolation: format_audio_isolation(
                                                        current_audio_isolation.clone(),
                                                        diagnostic_ids,
                                                    ),
                                                    read_only,
                                                    focused: false,
                                                    reason: Some(diag(
                                                        "deskpane:app_window_unfocused",
                                                    )),
                                                }),
                                            ));
                                        }
                                    }
                                    InputEvent::MouseWheel { delta_x, delta_y } => {
                                        // Scroll wheel targets the window under the host cursor
                                        // (or foreground window when inactive-hover-scroll is off),
                                        // so require focus + verified live pointer, stop on move
                                        // failure, and re-verify destination before scrolling.
                                        if !insp.foreground_in_tree {
                                            continue;
                                        }
                                        if let Some(pt) = last_pointer_norm.and_then(|(nx, ny)| {
                                            map_normalized_to_window_virtual_desktop(
                                                nx,
                                                ny,
                                                effective_rect,
                                                &displays,
                                            )
                                        }) {
                                            if !matches!(
                                                runtime.remote_app_backend.hit_test(
                                                    &window_id,
                                                    pt.desktop_x,
                                                    pt.desktop_y,
                                                ),
                                                HitTestOutcome::Allowed { .. }
                                            ) {
                                                continue;
                                            }
                                            if runtime.desktop.inject_mouse_move(pt).is_err() {
                                                continue;
                                            }
                                            if !matches!(
                                                runtime.remote_app_backend.hit_test(
                                                    &window_id,
                                                    pt.desktop_x,
                                                    pt.desktop_y,
                                                ),
                                                HitTestOutcome::Allowed { .. }
                                            ) {
                                                continue;
                                            }
                                            let _ = runtime
                                                .desktop
                                                .inject_mouse_wheel(delta_x, delta_y);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(None) | Err(FrameError::Io(_)) => break,
                    Err(e) => {
                        write_error(&mut writer, ErrorCode::InvalidMessage, e.to_string()).await;
                        break;
                    }
                }
            }
        }
    }

    drop(resources);
    drop(session_guard);
}
