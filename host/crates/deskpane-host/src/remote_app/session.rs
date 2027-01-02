//! Independent `AppCatalog` and `RemoteApp` session handlers.
//!
//! Every attached or launched independent main window has its own authenticated
//! connection and session (ADR-0002). Disconnecting stops media and releases
//! held input while keeping the remote application running. Quitting requires
//! explicit confirmed `RemoteAppQuit { confirm: true }` and asks the window to
//! close gracefully (`WM_CLOSE`). Unisolatable capabilities (clipboard, gamepad,
//! virtual display, shared-process audio) are disabled and explicitly reported.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_i18n::session_diagnostic;
use deskpane_protocol::{
    encode_frame, map_normalized_to_window_virtual_desktop, write_message, AudioCaptureMode,
    AudioCodec, AudioStreamState, AudioStreamStatus, Capabilities, CaptureTarget, ErrorCode,
    ErrorMessage, FrameError, Hello, InputEvent, InputTarget, MessageBody, Pong,
    PrioritizedOutboundQueue, RemoteAppAudioIsolation, RemoteAppEntry, RemoteAppLifecycleState,
    RemoteAppQuitResult, RemoteAppStateUpdate, RemoteAppTarget, RemoteAppWelcome, RemoteAppsList,
    RemoteWindowInfo, RemoteWindowRect, StartStream, VideoStreamState, VideoStreamStatus, VirtualPoint,
    Welcome, WireMessage, DEFAULT_HEARTBEAT_INTERVAL_MS, REMOTE_APP_MAX_CATALOG_ENTRIES,
    REMOTE_APP_MAX_TEXT_BYTES, REMOTE_APP_MAX_WINDOWS,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, watch};
use uuid::Uuid;

use super::backend::{LaunchError, RemoteAppBackend};
use super::ownership::HitTestOutcome;
use super::{ControlDispatch, GenerationBoundReader};
use crate::audio_stream::ActiveAudioStream;
use crate::desktop::DesktopBackend;
use crate::input_state::InputStateTracker;
use crate::session::{HostControlCommand, HostRuntime};
use crate::video_stream::ActiveVideoStream;

const FINAL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Consecutive failed inspections required before declaring the bound
/// window closed. A single miss (HWND swap during splash replacement,
/// brief `IsWindow` flicker) must not close the Mac window; input and
/// video are stopped on the first miss, but `Closed` waits for this grace.
pub(crate) const WINDOW_CLOSE_GRACE_POLLS: u32 = 3;

fn window_close_confirmed(consecutive_misses: u32) -> bool {
    consecutive_misses >= WINDOW_CLOSE_GRACE_POLLS
}
const CURSOR_VERIFY_TOLERANCE_PX: i32 = 2;

/// Verifies that the OS pointer actually resides at `expected` (not constrained
/// elsewhere by `ClipCursor`, an elevated boundary, or display clamp) AND that
/// the actual landed coordinate hits `window_id`'s unoccluded window tree.
fn verify_cursor_landed(
    desktop: &dyn DesktopBackend,
    backend: &dyn RemoteAppBackend,
    window_id: &str,
    expected: VirtualPoint,
) -> bool {
    let attempts = if desktop.simulated() { 1 } else { 5 };
    for attempt in 0..attempts {
        match desktop.cursor_position() {
            Err(_) => return false,
            Ok(Some((actual_x, actual_y))) => {
                let within_tol = (actual_x - expected.desktop_x).abs() <= CURSOR_VERIFY_TOLERANCE_PX
                    && (actual_y - expected.desktop_y).abs() <= CURSOR_VERIFY_TOLERANCE_PX;
                if within_tol {
                    return matches!(
                        backend.hit_test(window_id, actual_x, actual_y),
                        HitTestOutcome::Allowed { .. }
                    );
                }
                if attempt + 1 < attempts {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(None) => {
                return matches!(
                    backend.hit_test(window_id, expected.desktop_x, expected.desktop_y),
                    HitTestOutcome::Allowed { .. }
                );
            }
        }
    }
    false
}

fn disabled_isolation_features(diagnostic_ids: bool) -> Vec<String> {
    [
        "deskpane:app_disabled_clipboard",
        "deskpane:app_disabled_file_clipboard",
        "deskpane:app_disabled_gamepad",
        "deskpane:app_disabled_shortcuts",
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
                    generation: 0,
                    first_seq: None,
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
                remote_app_snapshots: true,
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
            physical_interfaces: None,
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
                            MessageBody::CaptureRemoteAppSnapshots(req) => {
                                if let Err((code, msg)) = runtime.authorize_remote_app(&hello).await {
                                    write_error(&mut writer, code, msg).await;
                                    break;
                                }
                                let permit = tokio::time::timeout(
                                    Duration::from_secs(2),
                                    runtime.remote_apps.snapshot_semaphore().acquire_owned(),
                                )
                                .await;
                                let Ok(Ok(_permit)) = permit else {
                                    let _ = write_message(
                                        &mut writer,
                                        &WireMessage::v1(MessageBody::Error(ErrorMessage {
                                            code: ErrorCode::SnapshotUnavailable,
                                            message: diag("deskpane:app_snapshot_busy"),
                                            fatal: false,
                                        })),
                                    )
                                    .await;
                                    continue;
                                };

                                let mut unique_ids = Vec::new();
                                for wid in req.window_ids {
                                    if unique_ids.len() >= deskpane_protocol::REMOTE_APP_MAX_SNAPSHOT_WINDOWS {
                                        break;
                                    }
                                    if !unique_ids.contains(&wid) {
                                        unique_ids.push(wid);
                                    }
                                }

                                let batch_deadline = Instant::now() + Duration::from_secs(6);
                                let mut revoked = false;
                                for wid in unique_ids {
                                    if cancel_rx.try_recv().is_ok() {
                                        revoked = true;
                                        break;
                                    }
                                    if let Err((code, msg)) = runtime.authorize_remote_app(&hello).await {
                                        write_error(&mut writer, code, msg).await;
                                        revoked = true;
                                        break;
                                    }
                                    let remaining = batch_deadline
                                        .saturating_duration_since(Instant::now())
                                        .min(Duration::from_millis(1500));
                                    if remaining.is_zero() {
                                        break;
                                    }
                                    let backend = runtime.remote_app_backend.clone();
                                    let wid_capture = wid.clone();
                                    let image = if runtime.remote_apps.is_snapshot_window_in_flight(&wid) {
                                        None
                                    } else if let Ok(Ok(worker_permit)) = tokio::time::timeout(
                                        remaining.min(Duration::from_millis(250)),
                                        runtime.remote_apps.snapshot_worker_semaphore().acquire_owned(),
                                    )
                                    .await
                                    {
                                        if let Some(worker_guard) = runtime
                                            .remote_apps
                                            .try_begin_snapshot_worker(worker_permit, wid.clone())
                                        {
                                            let handle = tokio::task::spawn_blocking(move || {
                                                let _guard = worker_guard;
                                                backend.capture_window_snapshot(&wid_capture)
                                            });
                                            match tokio::time::timeout(remaining, handle).await {
                                                Ok(Ok(img)) => img,
                                                Ok(Err(_)) | Err(_) => {
                                                    // The blocking thread owns `worker_guard` (both
                                                    // its permit and in-flight registration) and
                                                    // releases both strictly on Drop when it exits.
                                                    None
                                                }
                                            }
                                        } else {
                                            None
                                        }
                                    } else {
                                        // All bounded snapshot worker permits are occupied by stuck
                                        // captures; skip without spawning additional blocking tasks.
                                        None
                                    };

                                    // Re-check authorization right after capture so a revocation
                                    // during capture never leaks a snapshot.
                                    if let Err((code, msg)) = runtime.authorize_remote_app(&hello).await {
                                        write_error(&mut writer, code, msg).await;
                                        revoked = true;
                                        break;
                                    }
                                    let msg = WireMessage::v1(MessageBody::RemoteAppSnapshot(
                                        deskpane_protocol::RemoteAppSnapshot {
                                            window_id: wid,
                                            image,
                                        },
                                    ));
                                    if write_message(&mut writer, &msg).await.is_err() {
                                        revoked = true;
                                        break;
                                    }
                                }
                                if revoked {
                                    break;
                                }
                                if write_message(
                                    &mut writer,
                                    &WireMessage::v1(MessageBody::RemoteAppSnapshotsDone),
                                )
                                .await
                                .is_err()
                                {
                                    break;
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
    let read_started_gen = Arc::new(AtomicU64::new(0));
    let app_revoke_hook: super::ControlRevokeHook = {
        let held = shared_held.clone();
        let desktop = runtime.desktop.clone();
        let backend = runtime.remote_app_backend.clone();
        let wid = window_id.clone();
        let sid_owner = session_id.clone();
        Arc::new(move || {
            // Cancel only pending geometry owned by THIS session so closing an older
            // stream from the same client never cancels a newer stream's work.
            backend.cancel_pending_geometry_for(&wid, &sid_owner);
            InputStateTracker::release_for_handoff(&held, desktop.as_ref())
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
    let mut reply_grant = false;

    let control_supported = runtime.desktop.desktop_control_supported();
    let keyboard = hello.capabilities.keyboard && control_supported;
    let mouse_absolute = hello.capabilities.mouse_absolute && control_supported;
    let can_video = iroh_conn.is_some()
        && hello.capabilities.video_stream
        && runtime.video_stream_provider.is_some();
    let local_synced_cursor = can_video
        && hello.capabilities.local_synced_cursor
        && runtime.video_stream_provider.as_ref()
            .is_some_and(|provider| provider.supports_window_cursor_suppression());
    let can_audio_transport = iroh_conn.is_some()
        && hello.capabilities.audio_stream
        && hello.capabilities.remote_app_audio
        && runtime.audio_stream_provider.is_some();
    let can_audio = can_audio_transport
        && matches!(
            current_audio_isolation,
            RemoteAppAudioIsolation::Available { pid } if pid == bound_pid
        );
    let pcm = can_audio && hello.capabilities.pcm_s16le;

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
            keyboard,
            mouse_absolute,
            mouse_relative: false,
            // Clipboard, file clipboard, image clipboard, gamepad, and virtual display
            // are strictly disabled in single-application sessions for isolation.
            clipboard_text: false,
            video_stream: can_video,
            audio_stream: can_audio,
            pcm_s16le: pcm,
            gpui_bt601_surface: hello.capabilities.gpui_bt601_surface,
            video_policy: can_video && hello.capabilities.video_policy,
            local_synced_cursor,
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
        physical_interfaces: None,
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

        // Foreground checks cannot scope Windows shell shortcuts to an
        // HWND. Do not forward the Windows key or switch/close the active
        // window via a system chord in a single-application session.
        fn system_shortcut(&self, key: deskpane_protocol::KeyCode) -> bool {
            use deskpane_protocol::KeyCode::*;
            let held = self.held.lock().unwrap();
            let keys = held.pressed_keys();
            let alt = keys.contains(&AltLeft) || keys.contains(&AltRight);
            let ctrl = keys.contains(&ControlLeft) || keys.contains(&ControlRight);
            match key {
                MetaLeft | MetaRight => true,
                Tab | F4 => alt,
                Escape => alt || ctrl,
                Delete => alt && ctrl,
                _ => false,
            }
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
        mpsc::unbounded_channel::<(u32, u64, VideoStreamStatus)>();
    let mut min_video_gen: u64 = 0;
    let (audio_status_tx, mut audio_status_rx) =
        mpsc::unbounded_channel::<(u64, AudioStreamStatus)>();
    let mut next_audio_token: u64 = 0;
    let mut active_audio_token: Option<u64> = None;
    let audio_sequence = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let captured_composite_rect: Arc<Mutex<Option<RemoteWindowRect>>> = Arc::new(Mutex::new(None));
    // Only retain an accepted, normalized window request. An explicit stop
    // or replacement cancels any pending recovery of the old producer.
    let mut video_request: Option<StartStream> = None;
    let start_video = iroh_conn.as_ref().zip(runtime.video_stream_provider.as_deref())
        .map(|(conn, provider)| {
            let rect = captured_composite_rect.clone();
            move |req: &StartStream| ActiveVideoStream::start_window(
                provider, req, hello.capabilities.gpui_bt601_surface,
                conn.clone(), video_status_tx.clone(), Some(rect.clone()),
            )
        });

    let mut pcm_address: Option<SocketAddr> = None;
    let mut route_rx = iroh_conn
        .clone()
        .filter(|_| pcm)
        .map(deskpane_iroh::pcm::monitor)
        .unwrap_or_else(|| watch::channel(None).1);

    let (reader, mut writer) = tokio::io::split(stream);
    let reader = GenerationBoundReader::new(
        crate::update::CommandReader(reader, &partial_command),
        runtime.remote_apps.clone(),
        read_started_gen.clone(),
    );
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
    let mut consecutive_inspection_misses: u32 = 0;
    let mut publish_geometry = false;
    let mut last_geometry_control_gen: u64 = 0;

    let size_changed = |prev: &RemoteWindowInfo, next: &RemoteWindowInfo| {
        (prev.width, prev.height, prev.dpi_scale) != (next.width, next.height, next.dpi_scale)
    };

    // A translation needs fresh absolute coordinates, but WGC does not
    // restart for an unchanged extent. Use the inspected size, including
    // any DPI change incurred by moving between monitors.
    let geometry_changed = |prev: &RemoteWindowInfo, next: &RemoteWindowInfo,
                            resources: &AppResources| {
        if size_changed(prev, next) {
            *captured_composite_rect.lock().unwrap() = None;
            if let Some(video) = &resources.active_video {
                resources.release_all();
                return Some(video.window_resized());
            }
        } else if prev.main_rect() != next.main_rect() || prev.effective_rect() != next.effective_rect() {
            *captured_composite_rect.lock().unwrap() = None;
        }
        None
    };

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
            // The sole consumer of ownership updates. A rejected stale frame
            // is not a revocation and must not overwrite a newer grant.
            changed = async {
                if reply_grant { Ok(()) } else { grant_rx.changed().await }
            } => {
                if changed.is_err() {
                    break;
                }
                let grant = *grant_rx.borrow_and_update();
                if grant.generation != control_generation {
                    resources.release_all();
                    control_generation = grant.generation;
                }
                if std::mem::take(&mut reply_grant) || grant.read_only != read_only {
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
            Some((token, win_gen, mut status)) = video_status_rx.recv() => {
                let Some(active) = resources.active_video.as_ref() else {
                    continue;
                };
                // A poll can retire a capture generation after WGC has
                // already exited. Stopped applies to the producer token,
                // even if its final status predates that retirement.
                if active.token != token
                    || (win_gen < min_video_gen && status.state != VideoStreamState::Stopped)
                {
                    continue;
                }
                if let Some(reason) = status.reason.as_deref() {
                    status.reason = Some(diag(reason));
                }
                match status.state {
                    VideoStreamState::Running => {
                        if current_lifecycle != RemoteAppLifecycleState::Active
                            || !active.window_ready(win_gen)
                        {
                            continue;
                        }
                        min_video_gen = win_gen;
                        video_input_allowed = true;
                    }
                    VideoStreamState::SecureDesktopProtected
                    | VideoStreamState::Error
                    | VideoStreamState::Unsupported
                    | VideoStreamState::Stopped
                    | VideoStreamState::Starting => {
                        min_video_gen = win_gen;
                        video_input_allowed = false;
                        resources.release_all();
                        if status.state == VideoStreamState::Starting
                            && current_lifecycle == RemoteAppLifecycleState::Active
                        {
                            active.request_idr();
                        }
                    }
                }
                if status.state == VideoStreamState::Stopped {
                    resources.active_video.take();
                    last_pointer_norm = None;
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
                let Some(insp) = runtime.remote_app_backend.inspect_window(&window_id).filter(|i|
                    i.alive && i.info.window_id == window_id
                        && i.info.hwnd == bound_hwnd && i.info.pid == bound_pid
                ) else {
                    // Disable input and suspend video immediately on the
                    // first miss (the bound window may be gone), but only
                    // declare `Closed` after consecutive misses so a
                    // transient HWND swap does not close the Mac window.
                    // The remote app itself is never killed by this path.
                    //
                    // Keep the video handle and suspend it through
                    // `set_window_available(false)` instead of stopping it:
                    // the normal lifecycle transition on recovery then
                    // re-enables capture with a fresh generation and IDR,
                    // and `video_input_allowed` stays false until a
                    // Running status for that generation arrives. Audio is
                    // suspended while isolation is uncertain: the client
                    // clears its player on the Unavailable report below,
                    // revalidates isolation on the next successful
                    // inspection, and renegotiates playback when isolation
                    // returns to Available.
                    consecutive_inspection_misses += 1;
                    resources.release_all();
                    // Invalidate stale geometry/pointer mapping so a
                    // recovered window is published with fresh bounds.
                    publish_geometry = true;
                    last_pointer_norm = None;
                    // Lifecycle already blocks all input during a miss. Preserve
                    // the existing no-video policy, including refusals and stops.
                    if let Some(video) = &resources.active_video {
                        video_input_allowed = false;
                        min_video_gen = video.set_window_available(false);
                    }
                    if let Some(audio) = resources.active_audio.take() {
                        audio.stop();
                        active_audio_token = None;
                    }
                    if !window_close_confirmed(consecutive_inspection_misses) {
                        current_lifecycle = RemoteAppLifecycleState::Unavailable;
                        current_focused = false;
                        current_audio_isolation = RemoteAppAudioIsolation::Unavailable {
                            reason: "deskpane:app_window_unavailable".into(),
                        };
                        outbound.push(WireMessage::v1(MessageBody::RemoteAppState(
                            RemoteAppStateUpdate {
                                stream_id,
                                state: RemoteAppLifecycleState::Unavailable,
                                window: Some(current_window.clone()),
                                audio_isolation: format_audio_isolation(
                                    current_audio_isolation.clone(),
                                    diagnostic_ids,
                                ),
                                read_only,
                                focused: false,
                                reason: Some(diag("deskpane:app_window_unavailable")),
                            },
                        )));
                        continue;
                    }
                    // Confirmed close: now stop the suspended streams.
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
                consecutive_inspection_misses = 0;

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

                if let Some(video) = &resources.active_video {
                    let active = next_lifecycle == RemoteAppLifecycleState::Active;
                    if !active || current_lifecycle != next_lifecycle {
                        video_input_allowed = false;
                        min_video_gen = video.set_window_available(active);
                    }
                }

                let mut current_insp_window = insp.info;
                if !read_only
                    && client_control_active
                    && next_lifecycle == RemoteAppLifecycleState::Active
                    && last_geometry_control_gen != 0
                    && runtime
                        .remote_app_backend
                        .prepare_pending_geometry_for(&window_id, &session_id)
                {
                    match runtime.remote_apps.with_app_control(
                        &hello.client_id,
                        last_geometry_control_gen,
                        || runtime.remote_app_backend.apply_pending_size_correction(&window_id),
                    ) {
                        ControlDispatch::Executed(Some(corrected)) => {
                            current_insp_window = corrected;
                        }
                        ControlDispatch::Executed(None) => {}
                        ControlDispatch::NotController | ControlDispatch::StaleGeneration => {
                            last_geometry_control_gen = 0;
                        }
                    }
                }
                if next_lifecycle == RemoteAppLifecycleState::Active && next_lifecycle == current_lifecycle {
                    if let Some(generation) = geometry_changed(&current_window, &current_insp_window, &resources) {
                        video_input_allowed = false;
                        min_video_gen = generation;
                        last_pointer_norm = None;
                    }
                }
                // An item-closed callback can end WGC before the first
                // missing poll, or entirely between two successful polls.
                // Recreate only after inspecting the original window ID
                // (including its process creation time on Windows).
                if next_lifecycle == RemoteAppLifecycleState::Active && resources.active_video.is_none() {
                    if let (Some(start), Some(req)) = (&start_video, &video_request) {
                        video_input_allowed = false;
                        *captured_composite_rect.lock().unwrap() = None;
                        match start(req) {
                            Ok(video) => {
                                min_video_gen = video.window_generation();
                                resources.active_video = Some(video);
                            }
                            Err(err) => {
                                tracing::warn!(stream_id, %err, "single-window video restart failed");
                                video_request = None;
                            }
                        }
                    }
                }
                let changed = std::mem::take(&mut publish_geometry)
                    || next_lifecycle != current_lifecycle
                    || insp.foreground_in_tree != current_focused
                    || current_insp_window != current_window
                    || audio_changed;
                current_lifecycle = next_lifecycle;
                current_focused = insp.foreground_in_tree;
                current_window = current_insp_window;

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
                let frame_gen = read_started_gen.swap(0, Ordering::AcqRel);
                partial_command.store(false, Ordering::Release);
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
                                reply_grant = runtime.remote_apps.takeover(&hello.client_id).is_some();
                            }
                            MessageBody::RemoteAppFocus(focus) if focus.stream_id == stream_id => {
                                if !read_only
                                    && client_control_active
                                    && matches!(runtime.remote_apps.with_app_control(
                                        &hello.client_id, frame_gen,
                                        || runtime.remote_app_backend.focus_window(&window_id, focus.restore),
                                    ), ControlDispatch::Executed(Ok(_)))
                                {
                                    if let Some(insp) =
                                        runtime.remote_app_backend.inspect_window(&window_id)
                                    {
                                        if current_lifecycle == RemoteAppLifecycleState::Minimized
                                            && !insp.info.minimized
                                        {
                                            *captured_composite_rect.lock().unwrap() = None;
                                        }
                                        let next_lifecycle = if !insp.info.attachable {
                                            RemoteAppLifecycleState::Unavailable
                                        } else if insp.info.minimized {
                                            RemoteAppLifecycleState::Minimized
                                        } else {
                                            RemoteAppLifecycleState::Active
                                        };
                                        // Let the poll path publish lifecycle transitions and
                                        // restart capture together. Overwriting the snapshot
                                        // here hid a successful restore from the client.
                                        if next_lifecycle != current_lifecycle {
                                            resources.release_all();
                                            poll_tick.reset_immediately();
                                            continue;
                                        }
                                        if current_focused != insp.foreground_in_tree || current_window != insp.info {
                                            poll_tick.reset_immediately();
                                        }
                                    }
                                }
                            }
                            MessageBody::RemoteAppResize(resize) if resize.stream_id == stream_id => {
                                if !read_only && client_control_active {
                                    if let ControlDispatch::Executed(Ok(updated)) = runtime.remote_apps.with_app_control(
                                        &hello.client_id, frame_gen,
                                        || {
                                            runtime.remote_app_backend.set_geometry_submitter(&window_id, &session_id);
                                            runtime.remote_app_backend.resize_window(&window_id, resize.width, resize.height)
                                        },
                                    ) {
                                        last_geometry_control_gen = frame_gen;
                                        if let Some(generation) = geometry_changed(&current_window, &updated, &resources) {
                                            video_input_allowed = false;
                                            min_video_gen = generation;
                                            last_pointer_norm = None;
                                        }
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
                                if !read_only && client_control_active {
                                    if let ControlDispatch::Executed(Ok(updated)) = runtime.remote_apps.with_app_control(
                                        &hello.client_id, frame_gen,
                                        || {
                                            runtime.remote_app_backend.set_geometry_submitter(&window_id, &session_id);
                                            runtime.remote_app_backend.move_window(&window_id, mv.x, mv.y)
                                        },
                                    ) {
                                        last_geometry_control_gen = frame_gen;
                                        if let Some(generation) = geometry_changed(&current_window, &updated, &resources) {
                                            video_input_allowed = false;
                                            min_video_gen = generation;
                                            last_pointer_norm = None;
                                        }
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
                                        .is_controller(&hello.client_id, frame_gen);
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
                                    match runtime.remote_apps.with_app_control(
                                        &hello.client_id, frame_gen,
                                        || runtime.remote_app_backend.request_quit_window(&window_id),
                                    ) {
                                        ControlDispatch::Executed(Ok(closed)) => {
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
                                        result => {
                                            let reason = match result {
                                                ControlDispatch::Executed(Err(reason)) => reason,
                                                _ => "deskpane:vd_controller_only".into(),
                                            };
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
                            MessageBody::SetCursorMode { stream_id: id, cursor_mode }
                                if local_synced_cursor && id == stream_id => {
                                let mode = if read_only {
                                    deskpane_protocol::StreamCursorMode::RemoteOnly
                                } else {
                                    cursor_mode
                                };
                                // A recovered WGC item must use the latest negotiated mode.
                                if let Some(req) = &mut video_request {
                                    req.cursor_mode = mode;
                                }
                                if let Some(video) = resources.active_video.as_ref() {
                                    video.set_cursor_mode(mode);
                                }
                            }
                            MessageBody::StartStream(mut req) => {
                                video_request = None;
                                // Strictly require CaptureTarget::Window matching this session's
                                // bound window & stream_id. Never allow CaptureTarget::Display!
                                let target_matches = req.stream_id == stream_id
                                    && matches!(
                                        req.target,
                                        CaptureTarget::Window { hwnd, pid, .. }
                                            if hwnd == bound_hwnd && pid == bound_pid
                                    );
                                if !target_matches {
                                    if let Some(video) = resources.active_video.take() {
                                        video.stop();
                                    }
                                    video_input_allowed = false;
                                    resources.release_all();
                                    outbound.push(WireMessage::v1(
                                        MessageBody::VideoStreamStatus(VideoStreamStatus {
                                            media_restart: false,
                                            window_epoch: None,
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
                                            cursor_mode: None,
                                        }),
                                    ));
                                    continue;
                                }
                                if let Some(start) = &start_video {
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
                                    if !local_synced_cursor || read_only {
                                        req.cursor_mode = deskpane_protocol::StreamCursorMode::RemoteOnly;
                                    }
                                    match start(&req) {
                                        Ok(active) => {
                                            video_request = Some(req);
                                            min_video_gen = active.set_window_available(
                                                current_lifecycle == RemoteAppLifecycleState::Active,
                                            );
                                            resources.active_video = Some(active);
                                        }
                                        Err(err) => {
                                            tracing::warn!(stream_id, %err, "single-window video start failed");
                                            outbound.push(WireMessage::v1(
                                                MessageBody::VideoStreamStatus(VideoStreamStatus {
                                                    media_restart: false,
                                                    window_epoch: None,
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
                                                    cursor_mode: None,
                                                }),
                                            ));
                                        }
                                    }
                                } else {
                                    video_input_allowed = false;
                                    resources.release_all();
                                    outbound.push(WireMessage::v1(
                                        MessageBody::VideoStreamStatus(VideoStreamStatus {
                                            media_restart: false,
                                            window_epoch: None,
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
                                            cursor_mode: None,
                                        }),
                                    ));
                                }
                            }
                            MessageBody::StopStream(stop) if stop.stream_id == stream_id => {
                                video_request = None;
                                if let Some(v) = resources.active_video.take() {
                                    v.stop();
                                }
                                video_input_allowed = false;
                                resources.release_all();
                                *captured_composite_rect.lock().unwrap() = None;
                                outbound.push(WireMessage::v1(MessageBody::VideoStreamStatus(
                                    VideoStreamStatus {
                                        media_restart: false,
                                        window_epoch: None,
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
                                        cursor_mode: None,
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
                                    if let Some(req) = &mut video_request {
                                        req.policy = Some(policy);
                                    }
                                    if let Some(v) = resources.active_video.as_ref() {
                                        v.set_policy(policy);
                                    }
                                }
                            }
                            MessageBody::StartAudioStream(mut req) => {
                                // Welcome sets the session ceiling. A live check can
                                // suspend negotiated process audio, never grant it
                                // to a session that started without permission.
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
                                        if can_audio && req.stream_id == stream_id =>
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
                                                generation: 0,
                                                first_seq: None,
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
                                        match ActiveAudioStream::start_with_sequence(
                                            provider,
                                            &req,
                                            conn.clone(),
                                            stream_status_tx,
                                            approved_pcm,
                                            route_rx.clone(),
                                            audio_sequence.clone(),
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
                                                            generation: 0,
                                                            first_seq: None,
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
                                                    generation: 0,
                                                    first_seq: None,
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
                                                generation: 0,
                                                first_seq: None,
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
                                        generation: 0,
                                        first_seq: None,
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
                                // pressed and tracked, serialized under `handoff_mu` so explicit
                                // releases never race with concurrent takeovers; drop unheld
                                // releases so suppressed clicks/keys never inject stray Up events.
                                match ev.event {
                                    InputEvent::Key {
                                        key,
                                        pressed: false,
                                        ..
                                    } => {
                                        runtime.remote_apps.with_handoff_lock(|| {
                                            if resources.has_pressed_key(key) {
                                                let _ = resources.apply_event(
                                                    &InputEvent::Key {
                                                        key,
                                                        pressed: false,
                                                        repeat: false,
                                                    },
                                                    &displays,
                                                );
                                            }
                                        });
                                        continue;
                                    }
                                    InputEvent::MouseButton {
                                        button,
                                        pressed: false,
                                    } => {
                                        runtime.remote_apps.with_handoff_lock(|| {
                                            if resources.has_pressed_button(button) {
                                                let _ = resources.apply_event(
                                                    &InputEvent::MouseButton {
                                                        button,
                                                        pressed: false,
                                                    },
                                                    &displays,
                                                );
                                            }
                                        });
                                        continue;
                                    }
                                    _ => {}
                                }

                                // Every input message is bound to `frame_gen`, the exact
                                // ownership generation in effect when reading of this frame
                                // began. Reject pre-handoff frames even across A -> B -> A or
                                // read-only -> takeover transitions.
                                if !runtime
                                    .remote_apps
                                    .is_controller(&hello.client_id, frame_gen)
                                {
                                    if runtime.remote_apps.controller_client_id().as_deref()
                                        != Some(hello.client_id.as_str())
                                    {
                                        resources.release_all();
                                    }
                                    continue;
                                }
                                let input_negotiated = match ev.event {
                                    InputEvent::Key { .. } => keyboard,
                                    InputEvent::MouseMoveAbs { .. }
                                    | InputEvent::MouseButton { .. }
                                    | InputEvent::MouseWheel { .. } => mouse_absolute,
                                };
                                let picture_ready = || video_input_allowed
                                    && resources.active_video.as_ref().is_none_or(|video|
                                        video.accepts_window_input(min_video_gen, ev.video_epoch));
                                if read_only
                                    || !input_negotiated
                                    || !client_control_active
                                    || !picture_ready()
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

                                // A local resize can precede both the next poll and
                                // the encoder restart. Never aim into that gap.
                                if resources.active_video.is_some() && size_changed(&current_window, &insp.info) {
                                    resources.release_all();
                                    poll_tick.reset_immediately();
                                    continue;
                                }
                                if (current_window.x, current_window.y) != (insp.info.x, insp.info.y) {
                                    *captured_composite_rect.lock().unwrap() = None;
                                }
                                let effective_rect = resolve_effective_rect(&insp.info);

                                // Hit testing alone cannot detect a different control underneath
                                // the same absolute point. Keep the original mapping immutable
                                // through activation and synchronous cursor callbacks.
                                let mut changed_window = None;
                                let mut mapping_current = |require_focus: bool| {
                                    let Some(cur) = runtime.remote_app_backend.inspect_window(&window_id) else {
                                        return false;
                                    };
                                    if cur.info.main_rect() != insp.info.main_rect()
                                        || cur.info.dpi_scale != insp.info.dpi_scale
                                        || cur.info.effective_rect() != insp.info.effective_rect()
                                        || resolve_effective_rect(&cur.info) != effective_rect
                                    {
                                        changed_window = Some(cur.info);
                                        return false;
                                    }
                                    cur.info.attachable && !cur.info.minimized
                                        && (!require_focus || cur.foreground_in_tree)
                                };

                                match ev.event {
                                    InputEvent::MouseMoveAbs { x, y } => {
                                        last_pointer_norm = Some((x, y));
                                        if let Some(pt) = map_normalized_to_window_virtual_desktop(
                                            x,
                                            y,
                                            effective_rect,
                                            &displays,
                                        ) {
                                            runtime.remote_apps.with_app_control(
                                                &hello.client_id,
                                                frame_gen,
                                                || {
                                                    if picture_ready() && matches!(
                                                        runtime.remote_app_backend.hit_test(
                                                            &window_id, pt.desktop_x, pt.desktop_y,
                                                        ),
                                                        HitTestOutcome::Allowed { .. }
                                                    ) {
                                                        let _ = runtime.desktop.inject_mouse_move(pt);
                                                    }
                                                },
                                            );
                                        }
                                    }
                                    InputEvent::MouseButton {
                                        button,
                                        pressed: true,
                                    } => {
                                        if let Some((nx, ny)) = last_pointer_norm {
                                            let Some(pt) =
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
                                                runtime.remote_apps.with_app_control(
                                                    &hello.client_id, frame_gen,
                                                    || runtime.remote_app_backend.focus_window(&window_id, false),
                                                );
                                                poll_tick.reset_immediately();
                                                hit = if mapping_current(false) {
                                                    runtime.remote_app_backend.hit_test(
                                                        &window_id, pt.desktop_x, pt.desktop_y,
                                                    )
                                                } else {
                                                    resources.release_all();
                                                    HitTestOutcome::OutsideWindowTree
                                                };
                                            }
                                            match hit {
                                                HitTestOutcome::Allowed { .. } => {
                                                    match runtime.remote_apps.with_app_control(
                                                        &hello.client_id,
                                                        frame_gen,
                                                        || {
                                                            // Serialize cursor placement with every handoff, then
                                                            // recheck after any synchronous platform callback.
                                                            if !matches!(
                                                                runtime.remote_app_backend.hit_test(
                                                                    &window_id, pt.desktop_x, pt.desktop_y,
                                                                ),
                                                                HitTestOutcome::Allowed { .. }
                                                            ) || !mapping_current(false) || !picture_ready()
                                                                || runtime.desktop.inject_mouse_move(pt).is_err()
                                                                || !runtime.remote_apps.is_controller(&hello.client_id, frame_gen)
                                                            {
                                                                return false;
                                                            }
                                                            if !verify_cursor_landed(
                                                                    runtime.desktop.as_ref(),
                                                                    runtime
                                                                        .remote_app_backend
                                                                        .as_ref(),
                                                                    &window_id,
                                                                    pt,
                                                                ) || !mapping_current(false) || !picture_ready()
                                                                || !runtime.remote_apps.is_controller(&hello.client_id, frame_gen)
                                                            {
                                                                return false;
                                                            }
                                                            let _ = resources.apply_event(
                                                                &InputEvent::MouseButton {
                                                                    button,
                                                                    pressed: true,
                                                                },
                                                                &displays,
                                                            );
                                                            true
                                                        },
                                                    ) {
                                                        ControlDispatch::Executed(true) => {}
                                                        ControlDispatch::Executed(false) => {
                                                            resources.release_all();
                                                        }
                                                        ControlDispatch::StaleGeneration => {}
                                                        ControlDispatch::NotController => {
                                                            resources.release_all();
                                                        }
                                                    }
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
                                    InputEvent::MouseButton { pressed: false, .. } => {}
                                    InputEvent::Key {
                                        key,
                                        pressed: true,
                                        repeat,
                                    } => {
                                        if resources.system_shortcut(key) {
                                            resources.release_all();
                                            continue;
                                        }
                                        enum KeyOutcome {
                                            Injected,
                                            Unfocused(RemoteWindowInfo),
                                            Unavailable,
                                        }
                                        match runtime.remote_apps.with_app_control(
                                            &hello.client_id,
                                            frame_gen,
                                            || {
                                                let Some(cur) = runtime
                                                    .remote_app_backend
                                                    .inspect_window(&window_id)
                                                else {
                                                    return KeyOutcome::Unavailable;
                                                };
                                                if !cur.info.attachable || cur.info.minimized || !picture_ready() {
                                                    return KeyOutcome::Unavailable;
                                                }
                                                if cur.foreground_in_tree {
                                                    let _ = resources.apply_event(
                                                        &InputEvent::Key {
                                                            key,
                                                            pressed: true,
                                                            repeat,
                                                        },
                                                        &displays,
                                                    );
                                                    KeyOutcome::Injected
                                                } else {
                                                    KeyOutcome::Unfocused(cur.info)
                                                }
                                            },
                                        ) {
                                            ControlDispatch::Executed(KeyOutcome::Injected) => {}
                                            ControlDispatch::Executed(KeyOutcome::Unavailable) => {
                                                resources.release_all();
                                            }
                                            ControlDispatch::Executed(KeyOutcome::Unfocused(
                                                info,
                                            )) => {
                                                // Never leak keystrokes to an unrelated foreground window!
                                                resources.release_all();
                                                outbound.push(WireMessage::v1(
                                                    MessageBody::RemoteAppState(
                                                        RemoteAppStateUpdate {
                                                            stream_id,
                                                            state: current_lifecycle,
                                                            window: Some(info),
                                                            audio_isolation:
                                                                format_audio_isolation(
                                                                    current_audio_isolation
                                                                        .clone(),
                                                                    diagnostic_ids,
                                                                ),
                                                            read_only,
                                                            focused: false,
                                                            reason: Some(diag(
                                                                "deskpane:app_window_unfocused",
                                                            )),
                                                        },
                                                    ),
                                                ));
                                            }
                                            ControlDispatch::StaleGeneration => {}
                                            ControlDispatch::NotController => {
                                                resources.release_all();
                                            }
                                        }
                                    }
                                    InputEvent::Key { pressed: false, .. } => {}
                                    InputEvent::MouseWheel { delta_x, delta_y } => {
                                        // Scroll wheel targets the window under the host cursor
                                        // (or foreground window when inactive-hover-scroll is off),
                                        // so require focus + verified actual pointer position,
                                        // and atomically re-validate ownership + generation under
                                        // `handoff_mu` before injecting the wheel event.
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
                                            match runtime.remote_apps.with_app_control(
                                                &hello.client_id,
                                                frame_gen,
                                                || {
                                                    // Serialize cursor placement with every handoff, then
                                                    // recheck after any synchronous platform callback.
                                                    if !matches!(
                                                        runtime.remote_app_backend.hit_test(
                                                            &window_id, pt.desktop_x, pt.desktop_y,
                                                        ),
                                                        HitTestOutcome::Allowed { .. }
                                                    ) || !mapping_current(true) || !picture_ready()
                                                        || runtime.desktop.inject_mouse_move(pt).is_err()
                                                        || !runtime.remote_apps.is_controller(&hello.client_id, frame_gen)
                                                    {
                                                        return;
                                                    }
                                                    if !verify_cursor_landed(
                                                            runtime.desktop.as_ref(),
                                                            runtime.remote_app_backend.as_ref(),
                                                            &window_id,
                                                            pt,
                                                        ) || !mapping_current(true) || !picture_ready()
                                                        || !runtime.remote_apps.is_controller(&hello.client_id, frame_gen)
                                                    {
                                                        return;
                                                    }
                                                    let _ = runtime
                                                        .desktop
                                                        .inject_mouse_wheel(delta_x, delta_y);
                                                },
                                            ) {
                                                ControlDispatch::Executed(())
                                                | ControlDispatch::StaleGeneration => {}
                                                ControlDispatch::NotController => {
                                                    resources.release_all();
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(updated) = changed_window {
                                    // Invalidate now, before another queued input can run. Let
                                    // the poll publish focus and lifecycle with the fresh bounds.
                                    resources.release_all();
                                    last_pointer_norm = None;
                                    *captured_composite_rect.lock().unwrap() = None;
                                    if let Some(generation) = geometry_changed(&current_window, &updated, &resources) {
                                        video_input_allowed = false;
                                        min_video_gen = generation;
                                    }
                                    current_window = updated;
                                    publish_geometry = true;
                                    poll_tick.reset_immediately();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_close_requires_consecutive_misses() {
        assert!(!window_close_confirmed(0));
        assert!(!window_close_confirmed(1));
        assert!(!window_close_confirmed(WINDOW_CLOSE_GRACE_POLLS - 1));
        assert!(window_close_confirmed(WINDOW_CLOSE_GRACE_POLLS));
        assert!(window_close_confirmed(WINDOW_CLOSE_GRACE_POLLS + 5));
    }

    fn test_app(idx: usize) -> RemoteAppEntry {
        RemoteAppEntry {
            app_id: format!("app:{idx:04}"),
            name: format!("Application {idx} {}", "x".repeat(400)),
            publisher: Some("Publisher".into()),
            category: Some("Category".into()),
            launchable: true,
        }
    }

    fn test_window(idx: usize) -> RemoteWindowInfo {
        RemoteWindowInfo {
            window_id: format!("win:{idx:04}"),
            hwnd: 0x1000 + idx as u64,
            pid: 4000 + idx as u32,
            app_id: None,
            app_name: format!("magpie{idx}"),
            title: format!("magpie {idx}"),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            dpi_scale: 1.0,
            minimized: false,
            elevated: false,
            protected: false,
            attachable: true,
            unavailable_reason: None,
            composite_rect: None,
        }
    }

    #[test]
    fn fit_catalog_preserves_running_windows_when_catalog_apps_overflow_frame() {
        // 512 long-named catalog entries alone exceed the 128 KiB frame
        // limit; running windows must survive intact while apps are trimmed.
        let apps: Vec<_> = (0..REMOTE_APP_MAX_CATALOG_ENTRIES).map(test_app).collect();
        let windows: Vec<_> = (0..3).map(test_window).collect();
        let msg = fit_catalog_to_frame(apps, windows, |apps, windows| {
            WireMessage::v1(MessageBody::RemoteAppsList(RemoteAppsList {
                apps: apps.to_vec(),
                windows: windows.to_vec(),
            }))
        });
        let MessageBody::RemoteAppsList(ref list) = msg.body else {
            panic!("expected RemoteAppsList");
        };
        assert_eq!(list.windows.len(), 3);
        assert_eq!(list.windows[0].title, "magpie 0");
        assert!(list.apps.len() < REMOTE_APP_MAX_CATALOG_ENTRIES);
        assert!(encode_frame(&msg).is_ok());
    }
}
