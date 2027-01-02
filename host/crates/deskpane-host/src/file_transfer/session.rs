//! Independent bidirectional file transfer sessions.
//!
//! Each file transfer workspace uses its own authenticated connection, never occupies
//! the desktop control slot, and stays strictly isolated from desktop input, video,
//! audio, and terminal sessions. Bulk chunks are bounded and paced dynamically by
//! `HostRuntime::video_pressure`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskpane_protocol::{
    write_message, ConflictResolution, ErrorCode, ErrorMessage, FileTransferAccept,
    FileTransferAck, FileTransferComplete, FileTransferDirListing, FileTransferDirection,
    FileTransferEntryPlan, FileTransferManifest, FileTransferManifestEntry,
    FileTransferMkdirResult, FileTransferStart, FileTransferWelcome, Hello, MessageBody, Pong,
    PrioritizedOutboundQueue, WireMessage, DEFAULT_HEARTBEAT_INTERVAL_MS,
    FILE_TRANSFER_MAX_CHUNK_BYTES, FILE_TRANSFER_MAX_CONCURRENT, FILE_TRANSFER_MAX_ENTRIES,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use uuid::Uuid;

use super::pacer::{FileTrafficPacer, VideoQueuePressure};
use super::path_safety::{
    collect_multiple_sources_manifest, collect_source_manifest, default_transfer_dir,
    ensure_safe_dir_entry, list_directory_safe, resolve_host_browse_path,
};
use super::transfer::{StreamingEntryReader, TransferReceiver};
use crate::session::{HostControlCommand, HostRuntime};

const FINAL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_INFLIGHT_CHUNKS_PER_TRANSFER: usize = 4;

pub type Rejection = (ErrorCode, String);

/// Tracks live file transfer sessions on the Host for status reporting and instant
/// revocation when pairing, file transfer permission, or remote control changes.
#[derive(Clone, Default)]
pub struct FileTransferRegistry {
    inner: Arc<Mutex<HashMap<String, RegisteredSession>>>,
}

struct RegisteredSession {
    client_id: String,
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl FileTransferRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_count(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    fn register(
        &self,
        session_id: String,
        client_id: String,
    ) -> (SessionGuard, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        self.inner.lock().unwrap().insert(
            session_id.clone(),
            RegisteredSession {
                client_id,
                cancel_tx: Some(tx),
            },
        );
        (
            SessionGuard {
                registry: self.clone(),
                session_id,
            },
            rx,
        )
    }

    pub fn close_client(&self, client_id: &str) -> usize {
        let mut map = self.inner.lock().unwrap();
        let mut closed = 0;
        map.retain(|_, s| {
            if s.client_id == client_id {
                if let Some(tx) = s.cancel_tx.take() {
                    let _ = tx.send(());
                }
                closed += 1;
                false
            } else {
                true
            }
        });
        closed
    }

    pub fn close_all(&self) -> usize {
        let mut map = self.inner.lock().unwrap();
        let count = map.len();
        for (_, mut s) in map.drain() {
            if let Some(tx) = s.cancel_tx.take() {
                let _ = tx.send(());
            }
        }
        count
    }
}

struct SessionGuard {
    registry: FileTransferRegistry,
    session_id: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.registry.inner.lock().unwrap().remove(&self.session_id);
    }
}

struct ClipboardDownload {
    grant: std::sync::Weak<()>,
    generation: u64,
}

impl ClipboardDownload {
    fn revoked(&mut self, runtime: &HostRuntime) -> bool {
        if runtime.service_clipboard.as_ref().is_some_and(|b| b.generation() != self.generation) {
            self.grant = std::sync::Weak::new();
        }
        self.grant.strong_count() == 0
    }
}

struct DownloadTaskHandle {
    sender: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    plan_tx: mpsc::UnboundedSender<Vec<FileTransferEntryPlan>>,
    ack_tx: mpsc::UnboundedSender<FileTransferAck>,
    cancel_tx: Option<oneshot::Sender<String>>,
}

pub async fn handle_file_transfer_session<S>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    hello: Hello,
    root_hint: Option<String>,
    control_rx: broadcast::Receiver<HostControlCommand>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !hello.capabilities.file_transfer {
        let _ = write_error(
            stream,
            ErrorCode::FileTransferUnavailable,
            "client did not advertise file_transfer capability".into(),
        )
        .await;
        return;
    }

    if let Err((code, message)) = runtime.authorize_file_transfer(&hello).await {
        tracing::info!(client_id = %hello.client_id, ?code, %message, "file transfer refused");
        let _ = write_error(stream, code, message).await;
        return;
    }

    #[cfg(windows)]
    if runtime.system_service {
        let Ok(user) = crate::terminal::FileUser::console() else {
            let _ = write_error(
                stream,
                ErrorCode::FileTransferPermissionDenied,
                "An ordinary user must be signed in to transfer files".into(),
            )
            .await;
            return;
        };
        let Some(home) = user.home() else {
            let _ = write_error(
                stream,
                ErrorCode::FileTransferUnavailable,
                "Console user profile unavailable".into(),
            )
            .await;
            return;
        };
        user.run(serve(
            stream,
            runtime,
            hello,
            root_hint,
            control_rx,
            Some(home),
        ))
        .await;
        return;
    }
    serve(stream, runtime, hello, root_hint, control_rx, None).await;
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    runtime: Arc<HostRuntime>,
    hello: Hello,
    root_hint: Option<String>,
    mut control_rx: broadcast::Receiver<HostControlCommand>,
    home: Option<PathBuf>,
) {
    let session_id = format!("ft_{}", Uuid::new_v4());
    let (_guard, mut registry_cancel_rx) = runtime
        .file_transfers
        .register(session_id.clone(), hello.client_id.clone());

    let (host_id, host_name) = {
        let st = runtime.state.lock().await;
        (st.host_id.clone(), st.host_name.clone())
    };
    let sandbox_root = runtime.file_transfer_root.clone();
    let fallback = sandbox_root
        .clone()
        .or_else(|| {
            home.map(super::path_safety::downloads_or)
        })
        .unwrap_or_else(default_transfer_dir);
    let default_dir = resolve_host_browse_path(
        root_hint.as_deref().or(fallback.to_str()),
        sandbox_root.as_deref(),
    )
    .ok()
    .filter(|path| path.is_dir())
    .unwrap_or(fallback);

    let welcome = WireMessage::v1(MessageBody::Welcome(deskpane_protocol::Welcome {
        route_ticket: None,
        session_id: session_id.clone(),
        host_id,
        host_name,
        capabilities: deskpane_protocol::Capabilities {
            keyboard: false,
            mouse_absolute: false,
            mouse_relative: false,
            clipboard_text: false,
            file_transfer: true,
            file_clipboard: hello.capabilities.file_clipboard,
            diagnostic_ids: hello.capabilities.diagnostic_ids,
            ..Default::default()
        },
        heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
        heartbeat_timeout_ms: runtime.heartbeat_timeout.as_millis() as u32,
        control_enabled: false,
        clipboard_enabled: false,
        selected_display: None,
        displays: Vec::new(),
        terminal: None,
        file_transfer: Some(FileTransferWelcome {
            session_id: session_id.clone(),
            default_dir: default_dir.to_string_lossy().into_owned(),
            max_chunk_bytes: FILE_TRANSFER_MAX_CHUNK_BYTES as u32,
            max_concurrent_transfers: FILE_TRANSFER_MAX_CONCURRENT,
            supports_resume: true,
            platform_separator: std::path::MAIN_SEPARATOR.to_string(),
        }),
        app_catalog: None,
        remote_app: None,
        physical_interfaces: None,
    }));

    if write_message(stream, &welcome).await.is_err() {
        return;
    }

    tracing::info!(%session_id, client_id = %hello.client_id, "file transfer session attached");

    let (mut reader, mut writer) = tokio::io::split(stream);
    let outbound = Arc::new(Mutex::new(PrioritizedOutboundQueue::new(512)));
    let outbound_notify = Arc::new(Notify::new());
    let (writer_stop_tx, mut writer_stop_rx) = oneshot::channel::<Option<WireMessage>>();

    // A file session can multiplex ordinary and clipboard downloads.
    // Keep the grant until the writer passes the last queued frame, even
    // when the sender has finished or been cancelled under backpressure.
    let clipboard = Mutex::new(HashMap::<String, ClipboardDownload>::new());
    let pending = &clipboard;
    let host = &runtime;
    let out_q = outbound.clone();
    let out_n = outbound_notify.clone();
    let writer_fut = async move {
        loop {
            let next = out_q.lock().unwrap().pop();
            if let Some(msg) = next {
                let id = match &msg.body {
                    MessageBody::FileTransferManifest(m) => Some(&m.transfer_id),
                    MessageBody::FileTransferChunk(c) => Some(&c.transfer_id),
                    _ => None,
                };
                if id.is_some_and(|id| pending.lock().unwrap().get_mut(id).is_some_and(|d| d.revoked(host))) {
                    continue;
                }
                if write_message(&mut writer, &msg).await.is_err() {
                    return;
                }
                continue;
            }
            tokio::select! {
                biased;
                final_msg = &mut writer_stop_rx => {
                    if let Ok(Some(msg)) = final_msg {
                        let _ = tokio::time::timeout(
                            FINAL_WRITE_TIMEOUT,
                            write_message(&mut writer, &msg),
                        )
                        .await;
                    }
                    return;
                }
                () = out_n.notified() => {}
            }
        }
    };
    tokio::pin!(writer_fut);

    let enqueue = |msg: WireMessage| {
        let mut q = outbound.lock().unwrap();
        let _ = q.push(msg);
        drop(q);
        outbound_notify.notify_one();
    };

    let mut uploads: HashMap<String, TransferReceiver> = HashMap::new();
    let mut downloads: HashMap<String, DownloadTaskHandle> = HashMap::new();
    let mut last_activity = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut final_error: Option<WireMessage> = None;

    let mut next_read = Box::pin(deskpane_protocol::framing::read_next(reader));
    let mut writer_alive = true;

    loop {
        // Drop the sender and its queued frames together. Only a frame
        // already being written may finish, preserving stream framing.
        clipboard.lock().unwrap().retain(|id, grant| {
            if downloads.contains_key(id) && !grant.revoked(&runtime) {
                return true;
            }
            outbound.lock().unwrap().discard_download(id);
            if downloads.remove(id).is_some() {
                enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                    FileTransferComplete {
                        transfer_id: id.clone(),
                        success: false,
                        transferred_files: 0,
                        skipped_files: 0,
                        total_bytes: 0,
                        error_message: Some("file clipboard access withdrawn".into()),
                    },
                )));
            }
            false
        });
        tokio::select! {
            biased;
            _ = &mut registry_cancel_rx => {
                // The registry may close before the control notification.
                // Distinguish a lost pairing from a file-only withdrawal.
                let (code, message) = runtime.authorize_file_transfer(&hello).await.err().unwrap_or((
                    ErrorCode::FileTransferPermissionDenied,
                    "file transfer access was withdrawn on this Host".into(),
                ));
                final_error = Some(error_msg(code, message));
                break;
            }
            cmd = control_rx.recv() => match cmd {
                Err(broadcast::error::RecvError::Closed) => break,
                _ => {
                    if let Err((code, message)) = runtime.authorize_file_transfer(&hello).await {
                        final_error = Some(error_msg(code, message));
                        break;
                    }
                }
            },
            () = &mut writer_fut, if writer_alive => {
                writer_alive = false;
                break;
            }
            _ = tick.tick() => {
                if last_activity.elapsed() > runtime.heartbeat_timeout * 2 {
                    break;
                }
            }
            // Poll senders in the session, including under its Windows identity.
            // Completion releases a concurrency slot even on a long-lived connection.
            id = std::future::poll_fn(|cx| {
                for (id, task) in &mut downloads {
                    if task.sender.as_mut().poll(cx).is_ready() {
                        return std::task::Poll::Ready(id.clone());
                    }
                }
                std::task::Poll::Pending
            }) => { downloads.remove(&id); }
            (r, read_res) = &mut next_read => {
                reader = r;
                next_read = Box::pin(deskpane_protocol::framing::read_next(reader));
                let msg = match read_res {
                    Ok(Some(m)) => m,
                    Ok(None) => break,
                    Err(e) => {
                        final_error = Some(error_msg(ErrorCode::InvalidMessage, e.to_string()));
                        break;
                    }
                };
                last_activity = Instant::now();

                match msg.body {
                    MessageBody::Ping(ping) => {
                        enqueue(WireMessage::v1(MessageBody::Pong(Pong {
                            seq: ping.seq,
                            sent_at_ms: ping.sent_at_ms,
                        })));
                    }
                    MessageBody::FileTransferListDir(req) => {
                        let reply = match resolve_host_browse_path(
                            req.path.as_deref().filter(|s| !s.is_empty()).or(default_dir.to_str()),
                            sandbox_root.as_deref(),
                        )
                        .and_then(|dir| list_directory_safe(&dir, sandbox_root.as_deref()))
                        {
                            Ok((canonical, parent, entries)) => FileTransferDirListing {
                                request_id: req.request_id,
                                path: canonical.to_string_lossy().into_owned(),
                                parent_path: parent.map(|p| p.to_string_lossy().into_owned()),
                                entries,
                                error: None,
                            },
                            Err(e) => FileTransferDirListing {
                                request_id: req.request_id,
                                path: req.path.unwrap_or_default(),
                                parent_path: None,
                                entries: Vec::new(),
                                error: Some(e),
                            },
                        };
                        let mut message = WireMessage::v1(MessageBody::FileTransferDirListing(reply));
                        if let Err(error) = deskpane_protocol::framing::encode_frame(&message) {
                            if let MessageBody::FileTransferDirListing(reply) = &mut message.body {
                                reply.entries.clear();
                                reply.path.clear();
                                reply.parent_path = None;
                                reply.error = Some(format!("cannot send directory listing: {error}"));
                            }
                        }
                        enqueue(message);
                    }
                    MessageBody::FileTransferMkdir(req) => {
                        let reply = match resolve_host_browse_path(
                            Some(&req.parent_dir),
                            sandbox_root.as_deref(),
                        )
                        .and_then(|parent| ensure_safe_dir_entry(&parent, &req.name))
                        {
                            Ok(created) => FileTransferMkdirResult {
                                request_id: req.request_id,
                                created_path: Some(created.to_string_lossy().into_owned()),
                                error: None,
                            },
                            Err(e) => FileTransferMkdirResult {
                                request_id: req.request_id,
                                created_path: None,
                                error: Some(e),
                            },
                        };
                        enqueue(WireMessage::v1(MessageBody::FileTransferMkdirResult(reply)));
                    }
                    MessageBody::FileClipboardFetch(fetch) => {
                        if downloads.contains_key(&fetch.transfer_id) || uploads.contains_key(&fetch.transfer_id) {
                            continue;
                        }
                        let generation = runtime.file_clipboard_generation(&hello).await;
                        let paths = if hello.capabilities.file_clipboard && generation != 0 {
                            runtime
                                .file_clipboard_offers
                                .resolve(&hello.client_id, &fetch.update_id, generation)
                                .filter(|(paths, _)| paths.iter().all(|p| p.to_str().is_some_and(|s|
                                    resolve_host_browse_path(Some(s), sandbox_root.as_deref()).is_ok())))
                        } else {
                            None
                        };
                        match paths {
                            Some((paths, grant)) => {
                                let id = fetch.transfer_id;
                                start_download_from_paths(
                                    id.clone(),
                                    &paths,
                                    uploads.len() + downloads.len(),
                                    &mut downloads,
                                    outbound.clone(),
                                    outbound_notify.clone(),
                                    runtime.video_pressure.clone(),
                                );
                                if downloads.contains_key(&id) {
                                    clipboard.lock().unwrap().insert(id, ClipboardDownload { grant, generation });
                                }
                            }
                            None => {
                                enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                                    FileTransferComplete {
                                        transfer_id: fetch.transfer_id,
                                        success: false,
                                        transferred_files: 0,
                                        skipped_files: 0,
                                        total_bytes: 0,
                                        error_message: Some(
                                            "file clipboard offer expired or unauthorized".into(),
                                        ),
                                    },
                                )));
                            }
                        }
                    }
                    MessageBody::FileTransferStart(start) => {
                        if clipboard.lock().unwrap().contains_key(&start.transfer_id) {
                            continue;
                        }
                        handle_transfer_start(
                            start,
                            sandbox_root.as_deref(),
                            &default_dir,
                            &mut uploads,
                            &mut downloads,
                            outbound.clone(),
                            outbound_notify.clone(),
                            runtime.video_pressure.clone(),
                        );
                    }
                    MessageBody::FileTransferAccept(accept) => {
                        if let Some(dl) = downloads.get_mut(&accept.transfer_id) {
                            if !accept.accepted {
                                if let Some(tx) = dl.cancel_tx.take() {
                                    let _ = tx.send(
                                        accept
                                            .error_message
                                            .unwrap_or_else(|| "rejected by receiver".into()),
                                    );
                                }
                                downloads.remove(&accept.transfer_id);
                            } else {
                                let _ = dl.plan_tx.send(accept.resolved_entries);
                            }
                        }
                    }
                    MessageBody::FileTransferConflictResolve(resolve) => {
                        if let Some(rx) = uploads.get_mut(&resolve.transfer_id) {
                            match rx.resolve_conflict(
                                resolve.entry_id,
                                resolve.decision,
                                resolve.apply_to_all,
                            ) {
                                Ok(updated_plans) => {
                                    enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                                        FileTransferAccept {
                                            transfer_id: resolve.transfer_id.clone(),
                                            accepted: true,
                                            resolved_entries: updated_plans,
                                            error_code: None,
                                            error_message: None,
                                        },
                                    )));
                                    if rx.is_finished() {
                                        let (transferred_files, skipped_files, total_bytes) =
                                            rx.summary();
                                        uploads.remove(&resolve.transfer_id);
                                        enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                                            FileTransferComplete {
                                                transfer_id: resolve.transfer_id,
                                                success: true,
                                                transferred_files,
                                                skipped_files,
                                                total_bytes,
                                                error_message: None,
                                            },
                                        )));
                                    }
                                }
                                Err((code, msg)) => {
                                    uploads.remove(&resolve.transfer_id);
                                    enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                                        FileTransferAccept {
                                            transfer_id: resolve.transfer_id,
                                            accepted: false,
                                            resolved_entries: Vec::new(),
                                            error_code: Some(code),
                                            error_message: Some(msg),
                                        },
                                    )));
                                }
                            }
                        }
                    }
                    MessageBody::FileTransferChunk(chunk) => {
                        if let Some(rx) = uploads.get_mut(&chunk.transfer_id) {
                            let ack = rx.apply_chunk(&chunk);
                            let failed = ack.error_code.is_some();
                            let finished = !failed && rx.is_finished();
                            let transfer_id = chunk.transfer_id.clone();
                            enqueue(WireMessage::v1(MessageBody::FileTransferAck(ack)));
                            if finished {
                                let (transferred_files, skipped_files, total_bytes) = rx.summary();
                                uploads.remove(&transfer_id);
                                enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                                    FileTransferComplete {
                                        transfer_id,
                                        success: true,
                                        transferred_files,
                                        skipped_files,
                                        total_bytes,
                                        error_message: None,
                                    },
                                )));
                            }
                        } else {
                            enqueue(WireMessage::v1(MessageBody::FileTransferAck(
                                FileTransferAck {
                                    transfer_id: chunk.transfer_id,
                                    entry_id: chunk.entry_id,
                                    acked_offset: 0,
                                    completed: false,
                                    verified_sha256: None,
                                    error_code: Some(ErrorCode::FileTransferNotFound),
                                    error_message: Some("transfer not active".into()),
                                },
                            )));
                        }
                    }
                    MessageBody::FileTransferAck(ack) => {
                        if let Some(dl) = downloads.get(&ack.transfer_id) {
                            let _ = dl.ack_tx.send(ack);
                        }
                    }
                    MessageBody::FileTransferCancel(cancel) => {
                        let mut cancelled_any = false;
                        if let Some(rx) = uploads.remove(&cancel.transfer_id) {
                            rx.cleanup_partials();
                            cancelled_any = true;
                        }
                        if let Some(mut dl) = downloads.remove(&cancel.transfer_id) {
                            if let Some(tx) = dl.cancel_tx.take() {
                                let _ = tx.send(cancel.reason.clone());
                            }
                            cancelled_any = true;
                        }
                        if cancelled_any {
                            enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                                FileTransferComplete {
                                    transfer_id: cancel.transfer_id,
                                    success: false,
                                    transferred_files: 0,
                                    skipped_files: 0,
                                    total_bytes: 0,
                                    error_message: Some(if cancel.reason.is_empty() {
                                        "cancelled".into()
                                    } else {
                                        cancel.reason
                                    }),
                                },
                            )));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    for (_, mut dl) in downloads.drain() {
        if let Some(tx) = dl.cancel_tx.take() {
            let _ = tx.send("session_closed".into());
        }
    }
    if writer_alive {
        if final_error.is_some() {
            // Finish only a frame already in progress. Pending file data
            // must not delay a revocation or leave after the grant ends.
            *outbound.lock().unwrap() = PrioritizedOutboundQueue::default();
        }
        let _ = writer_stop_tx.send(final_error);
        let _ = tokio::time::timeout(FINAL_WRITE_TIMEOUT, &mut writer_fut).await;
    }
    tracing::info!(%session_id, client_id = %hello.client_id, "file transfer session ended");
}

#[allow(clippy::too_many_arguments)]
fn handle_transfer_start(
    start: FileTransferStart,
    sandbox_root: Option<&Path>,
    default_dir: &Path,
    uploads: &mut HashMap<String, TransferReceiver>,
    downloads: &mut HashMap<String, DownloadTaskHandle>,
    outbound: Arc<Mutex<PrioritizedOutboundQueue>>,
    outbound_notify: Arc<Notify>,
    video_pressure: VideoQueuePressure,
) {
    let enqueue = |msg: WireMessage| {
        let mut q = outbound.lock().unwrap();
        let _ = q.push(msg);
        drop(q);
        outbound_notify.notify_one();
    };

    let active_total = uploads.len() + downloads.len();
    if active_total >= FILE_TRANSFER_MAX_CONCURRENT as usize {
        enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
            FileTransferAccept {
                transfer_id: start.transfer_id,
                accepted: false,
                resolved_entries: Vec::new(),
                error_code: Some(ErrorCode::FileTransferUnavailable),
                error_message: Some("too many concurrent file transfers".into()),
            },
        )));
        return;
    }

    match start.direction {
        FileTransferDirection::Upload => {
            let target_dir = if start.dest_dir.trim().is_empty() {
                Ok(default_dir.to_path_buf())
            } else {
                resolve_host_browse_path(Some(&start.dest_dir), sandbox_root)
            };
            let dest_dir = match target_dir {
                Ok(d) => d,
                Err(e) => {
                    enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                        FileTransferAccept {
                            transfer_id: start.transfer_id,
                            accepted: false,
                            resolved_entries: Vec::new(),
                            error_code: Some(ErrorCode::FileTransferPathDenied),
                            error_message: Some(e),
                        },
                    )));
                    return;
                }
            };
            match TransferReceiver::prepare(
                start.transfer_id.clone(),
                &dest_dir,
                start.conflict_policy,
                start.resume_token,
                start.entries,
            ) {
                Ok((rx, plans)) => {
                    let finished = rx.is_finished();
                    let summary = rx.summary();
                    if !finished {
                        uploads.insert(start.transfer_id.clone(), rx);
                    }
                    enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                        FileTransferAccept {
                            transfer_id: start.transfer_id.clone(),
                            accepted: true,
                            resolved_entries: plans,
                            error_code: None,
                            error_message: None,
                        },
                    )));
                    if finished {
                        enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                            FileTransferComplete {
                                transfer_id: start.transfer_id,
                                success: true,
                                transferred_files: summary.0,
                                skipped_files: summary.1,
                                total_bytes: summary.2,
                                error_message: None,
                            },
                        )));
                    }
                }
                Err((code, msg)) => {
                    enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                        FileTransferAccept {
                            transfer_id: start.transfer_id,
                            accepted: false,
                            resolved_entries: Vec::new(),
                            error_code: Some(code),
                            error_message: Some(msg),
                        },
                    )));
                }
            }
        }
        FileTransferDirection::Download => {
            if let Ok(raw_meta) = fs::symlink_metadata(&start.source_path) {
                if raw_meta.file_type().is_symlink() {
                    enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                        FileTransferComplete {
                            transfer_id: start.transfer_id,
                            success: false,
                            transferred_files: 0,
                            skipped_files: 0,
                            total_bytes: 0,
                            error_message: Some("refusing to download symbolic link".into()),
                        },
                    )));
                    return;
                }
            }
            let source_path = match resolve_host_browse_path(Some(&start.source_path), sandbox_root)
            {
                Ok(p) => p,
                Err(e) => {
                    enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                        FileTransferComplete {
                            transfer_id: start.transfer_id,
                            success: false,
                            transferred_files: 0,
                            skipped_files: 0,
                            total_bytes: 0,
                            error_message: Some(e),
                        },
                    )));
                    return;
                }
            };
            start_download_from_paths(
                start.transfer_id,
                &[source_path],
                active_total,
                downloads,
                outbound,
                outbound_notify,
                video_pressure,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_download_from_paths(
    transfer_id: String,
    sources: &[PathBuf],
    active_total: usize,
    downloads: &mut HashMap<String, DownloadTaskHandle>,
    outbound: Arc<Mutex<PrioritizedOutboundQueue>>,
    outbound_notify: Arc<Notify>,
    video_pressure: VideoQueuePressure,
) {
    let enqueue = |msg: WireMessage| {
        let mut q = outbound.lock().unwrap();
        let _ = q.push(msg);
        drop(q);
        outbound_notify.notify_one();
    };
    if active_total >= FILE_TRANSFER_MAX_CONCURRENT as usize {
        enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
            FileTransferComplete {
                transfer_id,
                success: false,
                transferred_files: 0,
                skipped_files: 0,
                total_bytes: 0,
                error_message: Some("too many concurrent file transfers".into()),
            },
        )));
        return;
    }

    let collected = if sources.len() == 1 {
        collect_source_manifest(&sources[0], FILE_TRANSFER_MAX_ENTRIES)
    } else {
        collect_multiple_sources_manifest(sources, FILE_TRANSFER_MAX_ENTRIES)
    };
    let collected = match collected {
        Ok(items) => items,
        Err(e) => {
            enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                FileTransferComplete {
                    transfer_id,
                    success: false,
                    transferred_files: 0,
                    skipped_files: 0,
                    total_bytes: 0,
                    error_message: Some(e),
                },
            )));
            return;
        }
    };

    let manifest_entries: Vec<FileTransferManifestEntry> =
        collected.iter().map(|(e, _)| e.clone()).collect();
    let total_bytes: u64 = manifest_entries.iter().map(|e| e.size_bytes).sum();
    let path_map: HashMap<u32, (FileTransferManifestEntry, PathBuf)> = collected
        .into_iter()
        .map(|(e, p)| (e.entry_id, (e, p)))
        .collect();

    let manifest = WireMessage::v1(MessageBody::FileTransferManifest(
        FileTransferManifest {
            transfer_id: transfer_id.clone(),
            entries: manifest_entries,
            total_bytes,
        },
    ));
    if let Err(error) = deskpane_protocol::framing::encode_frame(&manifest) {
        enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
            FileTransferComplete {
                transfer_id,
                success: false,
                transferred_files: 0,
                skipped_files: 0,
                total_bytes: 0,
                error_message: Some(format!("cannot send transfer manifest: {error}")),
            },
        )));
        return;
    }
    enqueue(manifest);

    let (plan_tx, plan_rx) = mpsc::unbounded_channel();
    let (ack_tx, ack_rx) = mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = oneshot::channel();

    downloads.insert(
        transfer_id.clone(),
        DownloadTaskHandle {
            sender: Box::pin(run_paced_download_sender(
                transfer_id,
                path_map,
                plan_rx,
                ack_rx,
                cancel_rx,
                outbound,
                outbound_notify,
                video_pressure,
            )),
            plan_tx,
            ack_tx,
            cancel_tx: Some(cancel_tx),
        },
    );
}

#[allow(clippy::too_many_arguments)]
async fn run_paced_download_sender(
    transfer_id: String,
    entries: HashMap<u32, (FileTransferManifestEntry, PathBuf)>,
    mut plan_rx: mpsc::UnboundedReceiver<Vec<FileTransferEntryPlan>>,
    mut ack_rx: mpsc::UnboundedReceiver<FileTransferAck>,
    mut cancel_rx: oneshot::Receiver<String>,
    outbound: Arc<Mutex<PrioritizedOutboundQueue>>,
    outbound_notify: Arc<Notify>,
    video_pressure: VideoQueuePressure,
) {
    let enqueue = |msg: WireMessage| {
        let mut q = outbound.lock().unwrap();
        let _ = q.push(msg);
        drop(q);
        outbound_notify.notify_one();
    };

    let mut pacer = FileTrafficPacer::new();
    let mut pending_plans: HashMap<u32, FileTransferEntryPlan> = HashMap::new();
    let mut transferred_files = 0u32;
    let mut skipped_files = 0u32;
    let mut total_bytes_sent = 0u64;

    let initial = tokio::select! {
        _ = &mut cancel_rx => return,
        res = plan_rx.recv() => match res {
            Some(p) => p,
            None => return,
        }
    };
    for plan in initial {
        pending_plans.insert(plan.entry_id, plan);
    }

    let mut ordered_ids: Vec<u32> = entries.keys().copied().collect();
    ordered_ids.sort_unstable();

    for entry_id in ordered_ids {
        let Some((manifest, path)) = entries.get(&entry_id) else {
            continue;
        };
        if manifest.is_dir {
            continue;
        }

        let plan = loop {
            if let Some(p) = pending_plans.get(&entry_id) {
                if p.action != ConflictResolution::ConflictPending {
                    break p.clone();
                }
            }
            tokio::select! {
                _ = &mut cancel_rx => return,
                more = plan_rx.recv() => match more {
                    Some(list) => {
                        for p in list {
                            pending_plans.insert(p.entry_id, p);
                        }
                    }
                    None => return,
                }
            }
        };

        if plan.action == ConflictResolution::Skip {
            skipped_files += 1;
            continue;
        }

        let mut reader = match StreamingEntryReader::open(
            path,
            plan.resume_offset,
            plan.resume_prefix_sha256.as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => {
                enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                    FileTransferComplete {
                        transfer_id,
                        success: false,
                        transferred_files,
                        skipped_files,
                        total_bytes: total_bytes_sent,
                        error_message: Some(e),
                    },
                )));
                return;
            }
        };

        let mut inflight = 0usize;
        let mut entry_done = false;
        while !entry_done {
            while let Ok(ack) = ack_rx.try_recv() {
                if ack.entry_id != entry_id {
                    continue;
                }
                if let Some(err_code) = ack.error_code {
                    enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                        FileTransferComplete {
                            transfer_id,
                            success: false,
                            transferred_files,
                            skipped_files,
                            total_bytes: total_bytes_sent,
                            error_message: ack
                                .error_message
                                .or_else(|| Some(format!("{err_code:?}"))),
                        },
                    )));
                    return;
                }
                inflight = inflight.saturating_sub(1);
                if ack.completed {
                    entry_done = true;
                }
            }
            if entry_done {
                break;
            }

            if !reader.is_finished() && inflight < MAX_INFLIGHT_CHUNKS_PER_TRANSFER {
                let decision = pacer.next_step(video_pressure.snapshot());
                if !decision.yield_before_send.is_zero() {
                    tokio::select! {
                        _ = &mut cancel_rx => return,
                        _ = tokio::time::sleep(decision.yield_before_send) => {}
                    }
                }
                match reader.next_chunk(&transfer_id, entry_id, decision.chunk_bytes) {
                    Ok(Some((chunk, sent_len))) => {
                        total_bytes_sent += sent_len as u64;
                        inflight += 1;
                        enqueue(WireMessage::v1(MessageBody::FileTransferChunk(chunk)));
                        let pace_delay =
                            FileTrafficPacer::delay_for_sent_bytes(sent_len, &decision);
                        if !pace_delay.is_zero() {
                            tokio::select! {
                                _ = &mut cancel_rx => return,
                                _ = tokio::time::sleep(pace_delay) => {}
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                            FileTransferComplete {
                                transfer_id,
                                success: false,
                                transferred_files,
                                skipped_files,
                                total_bytes: total_bytes_sent,
                                error_message: Some(e),
                            },
                        )));
                        return;
                    }
                }
            } else {
                tokio::select! {
                    _ = &mut cancel_rx => return,
                    ack = ack_rx.recv() => match ack {
                        Some(ack) if ack.entry_id == entry_id => {
                            if let Some(err_code) = ack.error_code {
                                enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
                                    FileTransferComplete {
                                        transfer_id,
                                        success: false,
                                        transferred_files,
                                        skipped_files,
                                        total_bytes: total_bytes_sent,
                                        error_message: ack
                                            .error_message
                                            .or_else(|| Some(format!("{err_code:?}"))),
                                    },
                                )));
                                return;
                            }
                            inflight = inflight.saturating_sub(1);
                            if ack.completed {
                                entry_done = true;
                            }
                        }
                        Some(_) => {}
                        None => return,
                    }
                }
            }
        }
        transferred_files += 1;
    }

    enqueue(WireMessage::v1(MessageBody::FileTransferComplete(
        FileTransferComplete {
            transfer_id,
            success: true,
            transferred_files,
            skipped_files,
            total_bytes: total_bytes_sent,
            error_message: None,
        },
    )));
}

fn error_msg(code: ErrorCode, message: String) -> WireMessage {
    WireMessage::v1(MessageBody::Error(ErrorMessage {
        code,
        message,
        fatal: true,
    }))
}

async fn write_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    code: ErrorCode,
    message: String,
) -> Result<(), ()> {
    let _ = tokio::time::timeout(
        FINAL_WRITE_TIMEOUT,
        write_message(writer, &error_msg(code, message)),
    )
    .await;
    Ok(())
}
