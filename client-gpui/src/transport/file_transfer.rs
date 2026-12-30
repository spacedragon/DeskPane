//! Independent bidirectional file transfer connection.
//!
//! Uses its own authenticated connection (QUIC with `FILE_STREAM_PRIORITY` or TLS),
//! never touches the desktop control slot, paces uploads dynamically against live
//! video queue pressure, and verifies SHA-256 integrity on every chunk and file.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use deskpane_host::file_transfer::pacer::{FileTrafficPacer, VideoQueuePressure};
use deskpane_host::file_transfer::path_safety::{
    collect_multiple_sources_manifest, resolve_safe_destination,
};
use deskpane_host::file_transfer::transfer::{StreamingEntryReader, TransferReceiver};
use deskpane_i18n as tr;
use deskpane_protocol::{
    Capabilities, ConflictDecision, ConflictPolicy, ConflictResolution, ErrorCode,
    FILE_TRANSFER_MAX_ENTRIES, FileClipboardFetch, FileTransferAccept, FileTransferAck,
    FileTransferCancel, FileTransferConflictResolve, FileTransferDirListing, FileTransferDirection,
    FileTransferEntryPlan, FileTransferListDirRequest, FileTransferManifestEntry,
    FileTransferMkdirRequest, FileTransferMkdirResult, FileTransferStart, FileTransferWelcome,
    Hello, MessageBody, Ping, PrioritizedOutboundQueue, SessionRequest, WireMessage, read_message,
    write_message,
};
use parking_lot::Mutex;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::client::shared_runtime;
use super::{HostTransport, TransportTarget};
use crate::model::clipboard_owner::Attempt as ClaimAttempt;
use crate::model::file_clipboard::Basis;
use crate::model::state::TransportKind;
use crate::model::store::PairedHostRecord;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_INFLIGHT_CHUNKS: usize = 4;
const CLAIM_WAIT: Duration = Duration::from_millis(500);

// Hosts through 0.2.3-rc.2 reject the session kind before they can send Welcome.
// Match only their SessionRequest diagnostic. The column depends on the Hello.
fn legacy_session_error(error: &deskpane_protocol::ErrorMessage) -> bool {
    const PREFIX: &str = "json serialization error: unknown variant `file_transfer`, expected `desktop` or `terminal` at line 1 column ";
    error.fatal
        && error.code == ErrorCode::InvalidMessage
        && error.message.strip_prefix(PREFIX).is_some_and(|column| {
            !column.is_empty() && column.bytes().all(|b| b.is_ascii_digit())
        })
}

#[derive(Debug, Clone)]
pub enum FileTransferCommand {
    ListDir {
        request_id: String,
        path: Option<String>,
    },
    Mkdir {
        request_id: String,
        parent_dir: String,
        name: String,
    },
    Upload {
        transfer_id: String,
        local_sources: Vec<PathBuf>,
        remote_dest_dir: String,
        conflict_policy: ConflictPolicy,
        resume_token: Option<String>,
    },
    Download {
        transfer_id: String,
        remote_source_path: String,
        local_dest_dir: PathBuf,
        conflict_policy: ConflictPolicy,
        resume_token: Option<String>,
    },
    FetchClipboard {
        transfer_id: String,
        update_id: String,
        local_dest_dir: PathBuf,
        conflict_policy: ConflictPolicy,
    },
    ResolveConflict {
        transfer_id: String,
        entry_id: u32,
        decision: ConflictDecision,
        apply_to_all: bool,
    },
    Cancel {
        transfer_id: String,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum FileTransferClientEvent {
    Connecting,
    Ready(FileTransferWelcome),
    DirListing(FileTransferDirListing),
    MkdirResult(FileTransferMkdirResult),
    TransferStarted {
        transfer_id: String,
        direction: FileTransferDirection,
        label: String,
        total_files: u32,
        total_bytes: u64,
        resume_token: String,
    },
    TransferProgress {
        transfer_id: String,
        bytes_transferred: u64,
        total_bytes: u64,
        current_file: String,
        resumed: bool,
    },
    ConflictRequired {
        transfer_id: String,
        entry_id: u32,
        relative_path: String,
    },
    TransferCompleted {
        transfer_id: String,
        success: bool,
        transferred_files: u32,
        skipped_files: u32,
        total_bytes: u64,
        saved_paths: Vec<PathBuf>,
        error_message: Option<String>,
        resumable: bool,
    },
    Disconnected {
        reason: String,
        code: Option<ErrorCode>,
        retryable: bool,
    },
}

#[derive(Debug, Clone)]
pub struct FileTransferEvent {
    pub generation: u64,
    pub event: FileTransferClientEvent,
}

struct ActiveConnection {
    generation: u64,
    cmd_tx: mpsc::UnboundedSender<FileTransferCommand>,
    ready: Arc<AtomicBool>,
    _cancel: oneshot::Sender<()>,
}

pub struct FileTransferConnection {
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    transport: Arc<dyn HostTransport>,
    video_pressure: VideoQueuePressure,
    event_tx: Sender<FileTransferEvent>,
    active: Mutex<Option<ActiveConnection>>,
    last_generation: AtomicU64,
}

impl FileTransferConnection {
    pub fn new(
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        transport: Arc<dyn HostTransport>,
        video_pressure: VideoQueuePressure,
    ) -> (Self, Receiver<FileTransferEvent>) {
        let record = record.effective_pairing(&client_id).into_owned();
        let (event_tx, event_rx) = async_channel::bounded(512);
        (
            Self {
                client_id: record.client_id(client_id),
                record,
                client_name,
                transport,
                video_pressure,
                event_tx,
                active: Mutex::new(None),
                last_generation: AtomicU64::new(0),
            },
            event_rx,
        )
    }

    pub fn connect(&self, root_hint: Option<String>) {
        self.start(root_hint, None);
    }

    /// For copied files. Ends with `basis`, unlike a transfer whose files the
    /// user picked.
    pub(crate) fn connect_clipboard(&self, basis: Basis) {
        self.start(None, Some(basis));
    }

    fn start(&self, root_hint: Option<String>, basis: Option<Basis>) {
        let basis = basis.map(|basis| ClipboardTask { basis, stopped: watch::channel(false).0 });
        let generation = self.last_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let ready = Arc::new(AtomicBool::new(false));
        *self.active.lock() = Some(ActiveConnection {
            generation,
            cmd_tx,
            ready: ready.clone(),
            _cancel: cancel_tx,
        });

        let attempt = Attempt {
            generation,
            record: self.record.clone(),
            client_id: self.client_id.clone(),
            client_name: self.client_name.clone(),
            transport: self.transport.clone(),
            video_pressure: self.video_pressure.clone(),
            event_tx: self.event_tx.clone(),
            root_hint,
            basis: basis.clone(),
            ready: ready.clone(),
        };
        let events = self.event_tx.clone();
        shared_runtime().spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_rx => {}
                () = async {
                    match basis {
                        Some(mut task) => {
                            let mut stopped = task.stopped.subscribe();
                            tokio::select! {
                                _ = task.basis.ended() => {}
                                _ = stopped.wait_for(|ended| *ended) => {}
                            }
                        }
                        None => std::future::pending().await,
                    }
                } => {
                    ready.store(false, Ordering::SeqCst);
                    let _ = events.send(FileTransferEvent {
                        generation,
                        event: FileTransferClientEvent::Disconnected {
                            reason: tr::ft_clipboard_ended().into(),
                            code: None,
                            retryable: false,
                        },
                    }).await;
                }
                () = attempt.run(cmd_rx) => {}
            }
        });
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.active
            .lock()
            .as_ref()
            .is_some_and(|a| a.generation == generation)
    }

    pub fn send(&self, cmd: FileTransferCommand) -> bool {
        let guard = self.active.lock();
        let Some(active) = guard.as_ref() else {
            return false;
        };
        if !active.ready.load(Ordering::SeqCst) {
            return false;
        }
        active.cmd_tx.send(cmd).is_ok()
    }

    pub fn close(&self) {
        let _ = self.active.lock().take();
    }
}

impl Drop for FileTransferConnection {
    fn drop(&mut self) {
        self.close();
    }
}

struct UploadHandle {
    plan_tx: mpsc::UnboundedSender<Vec<FileTransferEntryPlan>>,
    ack_tx: mpsc::UnboundedSender<FileTransferAck>,
    sender: Option<std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>>,
}

struct DownloadEntry {
    name: String,
    acked_offset: u64,
    resumed: bool,
}

struct DownloadState {
    local_dest_dir: PathBuf,
    conflict_policy: ConflictPolicy,
    resume_token: String,
    label: String,
    receiver: Option<TransferReceiver>,
    total_bytes: u64,
    bytes_transferred: u64,
    entries: HashMap<u32, DownloadEntry>,
    resolved_paths: HashMap<u32, String>,
    saved_paths: Vec<PathBuf>,
}

struct Attempt {
    basis: Option<ClipboardTask>,
    generation: u64,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    transport: Arc<dyn HostTransport>,
    video_pressure: VideoQueuePressure,
    event_tx: Sender<FileTransferEvent>,
    root_hint: Option<String>,
    ready: Arc<AtomicBool>,
}

/// Scoped to one copied-file connection. The monitor and every transfer on
/// this stream must agree to stop even if a failed check later recovers.
#[derive(Clone)]
struct ClipboardTask {
    basis: Basis,
    stopped: watch::Sender<bool>,
}

impl ClipboardTask {
    /// A successful check protects exactly one nonblocking operation. Release
    /// the claim on Pending too, and recheck when the writer wakes.
    async fn checked<T>(&self, mut submit: impl FnMut(&mut Context<'_>) -> Poll<T>) -> T {
        let mut busy = None;
        loop {
            let result = std::future::poll_fn(|cx| {
                if *self.stopped.borrow() {
                    return Poll::Pending;
                }
                match self.basis.try_submit(|| submit(cx)) {
                    Ok(result) => {
                        busy = None;
                        result.map(Some)
                    }
                    Err(ClaimAttempt::Busy) if busy.get_or_insert_with(Instant::now).elapsed() < CLAIM_WAIT => {
                        Poll::Ready(None)
                    }
                    _ => {
                        // Wake start() to drop the entire attempt. A partial
                        // frame must never be finished or followed by another.
                        self.stopped.send_replace(true);
                        Poll::Pending
                    }
                }
            }).await;
            if let Some(result) = result {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

async fn proceed(task: Option<&ClipboardTask>) {
    if let Some(task) = task {
        task.checked(|_| Poll::Ready(())).await;
    }
}

/// Drive the actual check and monitor independently so the monitor cannot
/// rescue a check that forgot to arrange its own wakeup.
#[cfg(all(test, deskpane_isolated_tests))]
pub(super) async fn check_busy_order(basis: &Basis, path: &std::path::Path) {
    use std::{pin::pin, task::{Wake, Waker}};

    struct Retry(Notify);
    impl Wake for Retry {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }

    let block = || {
        let focus = std::fs::File::options().read(true).write(true).open(path).unwrap();
        let focus = crate::model::clipboard_owner::hold_record(focus);
        assert!(!basis.holds());
        assert!(matches!(basis.try_hold(), ClaimAttempt::Busy));
        focus
    };
    let mut monitor = basis.clone();
    let mut ended = pin!(monitor.ended());
    let mut idle = Context::from_waker(Waker::noop());
    assert!(ended.as_mut().poll(&mut idle).is_pending());

    let task = ClipboardTask { basis: basis.clone(), stopped: watch::channel(false).0 };
    let retry = Arc::new(Retry(Notify::new()));
    let waker = Waker::from(retry.clone());
    let mut check = pin!(proceed(Some(&task)));
    {
        let _focus = block();
        assert!(check.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
    }
    // No monitor poll between contention and a successful retry.
    tokio::time::timeout(Duration::from_secs(1), retry.0.notified()).await.expect("no retry wake");
    assert!(check.as_mut().poll(&mut idle).is_ready());
    assert!(!*task.stopped.borrow());
    assert!(ended.as_mut().poll(&mut idle).is_pending());

    // A separate monitor's very first check collides with the focus lock.
    let mut other = basis.clone();
    let mut observing = pin!(other.ended());
    {
        let _focus = block();
        assert!(observing.as_mut().poll(&mut idle).is_pending());
    }
    assert!(matches!(basis.try_hold(), ClaimAttempt::Held(_)));
    assert!(observing.as_mut().poll(&mut idle).is_pending());
}

async fn send_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    msg: &WireMessage,
    task: Option<&ClipboardTask>,
) -> Result<(), deskpane_protocol::FrameError> {
    let Some(task) = task else { return write_message(writer, msg).await };
    let frame = deskpane_protocol::encode_frame(msg)?;
    let mut bytes = frame.as_slice();
    while !bytes.is_empty() {
        let sent = task.checked(|cx| Pin::new(&mut *writer).poll_write(cx, bytes)).await?;
        if sent == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
        }
        bytes = &bytes[sent..];
    }
    writer.flush().await?;
    Ok(())
}

impl Attempt {
    async fn emit(&self, event: FileTransferClientEvent) {
        let _ = self
            .event_tx
            .send(FileTransferEvent {
                generation: self.generation,
                event,
            })
            .await;
    }

    async fn transfer_failed(&self, transfer_id: String, reason: String) {
        self.emit(FileTransferClientEvent::TransferCompleted {
            transfer_id,
            success: false,
            transferred_files: 0,
            skipped_files: 0,
            total_bytes: 0,
            saved_paths: Vec::new(),
            error_message: Some(reason),
            resumable: false,
        })
        .await;
    }

    async fn run(self, mut cmd_rx: mpsc::UnboundedReceiver<FileTransferCommand>) {
        self.emit(FileTransferClientEvent::Connecting).await;

        let mut target = TransportTarget::new(
            self.record.address.clone(),
            self.record.port,
            Some(self.record.cert_fingerprint.clone()),
        );
        target.stream_priority = Some(deskpane_iroh::FILE_STREAM_PRIORITY);
        target.wanted = true;

        let mut connected = match self.transport.connect(&target).await {
            Ok(c) => c,
            Err(e) => {
                if matches!(e, super::TransportError::FingerprintMismatch { .. }) {
                    self.transport.identity_changed(&self.record);
                }
                self.emit(FileTransferClientEvent::Disconnected {
                    reason: e.to_string(),
                    code: None,
                    retryable: true,
                })
                .await;
                return;
            }
        };

        let transport_kind = connected.transport_kind;
        let client_id = connected.client_id(self.client_id.clone());
        if self.record.cert_fingerprint.is_empty()
            || (transport_kind == TransportKind::Iroh
                && (self.record.host_id != format!("iroh:{}", connected.peer_fingerprint)
                    || self.record.cert_fingerprint != connected.peer_fingerprint))
            || (transport_kind != TransportKind::Iroh
                && self.record.host_id.starts_with(deskpane_iroh::PREFIX))
        {
            self.transport.identity_changed(&self.record);
            self.emit(FileTransferClientEvent::Disconnected {
                reason: tr::host_identity_changed().into(),
                code: Some(ErrorCode::Unauthorized),
                retryable: false,
            })
            .await;
            return;
        }

        self.transport.watch_close(&self.record, &mut connected);
        let (mut reader, mut writer) = tokio::io::split(connected.stream);

        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id,
            client_name: self.client_name.clone(),
            auth_token: self.record.auth_token.clone(),
            capabilities: Capabilities {
                keyboard: false,
                mouse_absolute: false,
                mouse_relative: false,
                clipboard_text: false,
                file_transfer: true,
                file_clipboard: true,
                diagnostic_ids: true,
                ..Default::default()
            },
            session: Some(SessionRequest::FileTransfer {
                root_hint: self.root_hint.clone(),
            }),
        }));

        let started = Instant::now();
        let hello = send_frame(&mut writer, &hello, self.basis.as_ref());
        if let Err(e) = tokio::time::timeout(HANDSHAKE_TIMEOUT, hello)
            .await
            .map_err(|_| "handshake timed out".to_string())
            .and_then(|r| r.map_err(|e| e.to_string()))
        {
            self.emit(FileTransferClientEvent::Disconnected {
                reason: e,
                code: None,
                retryable: true,
            })
            .await;
            return;
        }

        let welcome_msg =
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_message(&mut reader)).await {
                Ok(Ok(Some(msg))) => msg,
                Ok(Ok(None)) => {
                    self.emit(FileTransferClientEvent::Disconnected {
                        reason: tr::host_closed_handshake().into(),
                        code: None,
                        retryable: true,
                    })
                    .await;
                    return;
                }
                Ok(Err(deskpane_protocol::FrameError::Json(_))) => {
                    self.emit(FileTransferClientEvent::Disconnected {
                        reason: tr::ft_protocol_error().into(),
                        code: Some(ErrorCode::InvalidMessage),
                        retryable: false,
                    })
                    .await;
                    return;
                }
                Ok(Err(e)) => {
                    self.emit(FileTransferClientEvent::Disconnected {
                        reason: e.to_string(),
                        code: None,
                        retryable: true,
                    })
                    .await;
                    return;
                }
                Err(_) => {
                    self.emit(FileTransferClientEvent::Disconnected {
                        reason: "handshake timed out".into(),
                        code: None,
                        retryable: true,
                    })
                    .await;
                    return;
                }
            };

        let ft_welcome = match welcome_msg.body {
            MessageBody::Welcome(w) => match w.file_transfer {
                Some(ft) => ft,
                None => {
                    self.emit(FileTransferClientEvent::Disconnected {
                        reason: tr::ft_host_unsupported().into(),
                        code: Some(ErrorCode::Unsupported),
                        retryable: false,
                    })
                    .await;
                    return;
                }
            },
            MessageBody::Error(err) => {
                self.transport.refusal(&self.record, &err);
                let code = if legacy_session_error(&err) {
                    ErrorCode::Unsupported
                } else {
                    err.code
                };
                let reason = match code {
                    ErrorCode::FileTransferPermissionDenied => tr::ft_permission_denied().into(),
                    ErrorCode::Unsupported => tr::ft_host_unsupported().into(),
                    ErrorCode::InvalidMessage => tr::ft_protocol_error().into(),
                    _ => tr::peer_message(&err.message).to_owned(),
                };
                self.emit(FileTransferClientEvent::Disconnected {
                    reason,
                    code: Some(code),
                    retryable: false,
                })
                .await;
                return;
            }
            _ => {
                self.emit(FileTransferClientEvent::Disconnected {
                    reason: tr::ft_protocol_error().into(),
                    code: Some(ErrorCode::InvalidMessage),
                    retryable: false,
                })
                .await;
                return;
            }
        };

        if let Some(guard) = &mut connected.endpoint {
            guard.accepted();
        }
        self.transport.pairing_verified(&self.record, started);
        self.ready.store(true, Ordering::SeqCst);
        self.emit(FileTransferClientEvent::Ready(ft_welcome)).await;

        let outbound = Arc::new(Mutex::new(PrioritizedOutboundQueue::new(512)));
        let outbound_notify = Arc::new(Notify::new());
        let (writer_stop_tx, mut writer_stop_rx) = oneshot::channel::<()>();

        let out_q = outbound.clone();
        let out_n = outbound_notify.clone();
        let basis = self.basis.as_ref();
        let writer_fut = async move {
            loop {
                let next = out_q.lock().pop();
                if let Some(msg) = next {
                    // A manifest can take time to collect after the user clicked Send.
                    if send_frame(&mut writer, &msg, basis).await.is_err() {
                        return;
                    }
                    continue;
                }
                tokio::select! {
                    biased;
                    _ = &mut writer_stop_rx => return,
                    () = out_n.notified() => {}
                }
            }
        };
        tokio::pin!(writer_fut);

        let enqueue = |msg: WireMessage| {
            outbound.lock().push(msg);
            outbound_notify.notify_one();
        };

        let mut uploads: HashMap<String, UploadHandle> = HashMap::new();
        let mut downloads: HashMap<String, DownloadState> = HashMap::new();
        let mut ping_seq = 0u64;
        let mut ping_tick = tokio::time::interval(HEARTBEAT_INTERVAL);
        let mut last_rx = Instant::now();
        let mut next_read = Box::pin(deskpane_protocol::framing::read_next(reader));
        let mut locally_closed = false;
        let mut disconnect = (tr::ft_disconnected().to_string(), None, true);
        let mut writer_alive = true;

        loop {
            tokio::select! {
                biased;
                () = &mut writer_fut, if writer_alive => {
                    writer_alive = false;
                    break;
                }
                _ = ping_tick.tick() => {
                    if last_rx.elapsed() > HEARTBEAT_TIMEOUT {
                        disconnect = ("heartbeat timeout".into(), None, true);
                        break;
                    }
                    ping_seq += 1;
                    enqueue(WireMessage::v1(MessageBody::Ping(Ping {
                        seq: ping_seq,
                        sent_at_ms: now_epoch_ms(),
                    })));
                }
                // Own the sender here so cancellation drops it synchronously and a
                // late peer completion cannot finish the same upload a second time.
                (id, result) = std::future::poll_fn(|cx| {
                    for (id, up) in &mut uploads {
                        if let Some(sender) = &mut up.sender {
                            if let std::task::Poll::Ready(result) = sender.as_mut().poll(cx) {
                                return std::task::Poll::Ready((id.clone(), result));
                            }
                        }
                    }
                    std::task::Poll::Pending
                }) => {
                    if let Err(reason) = result {
                        uploads.remove(&id);
                        enqueue(WireMessage::v1(MessageBody::FileTransferCancel(FileTransferCancel {
                            transfer_id: id.clone(),
                            reason: "upload failed".into(),
                        })));
                        self.transfer_failed(id, reason).await;
                    } else if let Some(up) = uploads.get_mut(&id) {
                        // All chunks acknowledged. Only the Host can confirm completion.
                        up.sender = None;
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { locally_closed = true; break; };
                    proceed(basis).await;
                    match cmd {
                        FileTransferCommand::ListDir { request_id, path } => {
                            enqueue(WireMessage::v1(MessageBody::FileTransferListDir(
                                FileTransferListDirRequest { request_id, path },
                            )));
                        }
                        FileTransferCommand::Mkdir { request_id, parent_dir, name } => {
                            enqueue(WireMessage::v1(MessageBody::FileTransferMkdir(
                                FileTransferMkdirRequest { request_id, parent_dir, name },
                            )));
                        }
                        FileTransferCommand::Upload {
                            transfer_id,
                            local_sources,
                            remote_dest_dir,
                            conflict_policy,
                            resume_token,
                        } => {
                            let label = local_sources
                                .first()
                                .and_then(|p| p.file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| transfer_id.clone());
                            let label = if local_sources.len() > 1 {
                                format!("{label} (+{})", local_sources.len() - 1)
                            } else {
                                label
                            };
                            let collected = match collect_multiple_sources_manifest(
                                &local_sources,
                                FILE_TRANSFER_MAX_ENTRIES,
                            ) {
                                Ok(c) if !c.is_empty() => c,
                                Ok(_) => {
                                    self.emit(FileTransferClientEvent::TransferCompleted {
                                        transfer_id,
                                        success: false,
                                        transferred_files: 0,
                                        skipped_files: 0,
                                        total_bytes: 0,
                                        saved_paths: Vec::new(),
                                        error_message: Some("no transferable regular files found".into()),
                                        resumable: false,
                                    }).await;
                                    continue;
                                }
                                Err(e) => {
                                    self.emit(FileTransferClientEvent::TransferCompleted {
                                        transfer_id,
                                        success: false,
                                        transferred_files: 0,
                                        skipped_files: 0,
                                        total_bytes: 0,
                                        saved_paths: Vec::new(),
                                        error_message: Some(e),
                                        resumable: false,
                                    }).await;
                                    continue;
                                }
                            };
                            let entries: Vec<FileTransferManifestEntry> =
                                collected.iter().map(|(e, _)| e.clone()).collect();
                            let total_files = entries.iter().filter(|e| !e.is_dir).count() as u32;
                            let total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();
                            let token = resume_token.unwrap_or_else(|| transfer_id.clone());
                            let path_map: HashMap<u32, (FileTransferManifestEntry, PathBuf)> =
                                collected.into_iter().map(|(e, p)| (e.entry_id, (e, p))).collect();

                            self.emit(FileTransferClientEvent::TransferStarted {
                                transfer_id: transfer_id.clone(),
                                direction: FileTransferDirection::Upload,
                                label,
                                total_files,
                                total_bytes,
                                resume_token: token.clone(),
                            }).await;

                            let (plan_tx, plan_rx) = mpsc::unbounded_channel();
                            let (ack_tx, ack_rx) = mpsc::unbounded_channel();
                            let start = WireMessage::v1(MessageBody::FileTransferStart(
                                FileTransferStart {
                                    transfer_id: transfer_id.clone(),
                                    direction: FileTransferDirection::Upload,
                                    source_path: String::new(),
                                    dest_dir: remote_dest_dir,
                                    conflict_policy,
                                    resume_token: Some(token),
                                    entries,
                                },
                            ));
                            if let Err(error) = deskpane_protocol::framing::encode_frame(&start) {
                                self.transfer_failed(transfer_id, format!("cannot start upload: {error}")).await;
                                continue;
                            }
                            let sender = run_paced_upload_sender(
                                self.generation,
                                transfer_id.clone(),
                                total_bytes,
                                path_map,
                                plan_rx,
                                ack_rx,
                                outbound.clone(),
                                outbound_notify.clone(),
                                self.video_pressure.clone(),
                                self.event_tx.clone(),
                                self.basis.clone(),
                            );
                            uploads.insert(transfer_id, UploadHandle {
                                plan_tx, ack_tx, sender: Some(Box::pin(sender)),
                            });
                            enqueue(start);
                        }
                        FileTransferCommand::Download {
                            transfer_id,
                            remote_source_path,
                            local_dest_dir,
                            conflict_policy,
                            resume_token,
                        } => {
                            let label = PathBuf::from(&remote_source_path)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| remote_source_path.clone());
                            let token = resume_token.unwrap_or_else(|| transfer_id.clone());
                            downloads.insert(
                                transfer_id.clone(),
                                DownloadState {
                                    local_dest_dir,
                                    conflict_policy,
                                    resume_token: token.clone(),
                                    label,
                                    receiver: None,
                                    total_bytes: 0,
                                    bytes_transferred: 0,
                                    entries: HashMap::new(),
                                    resolved_paths: HashMap::new(),
                                    saved_paths: Vec::new(),
                                },
                            );
                            let start = WireMessage::v1(MessageBody::FileTransferStart(
                                FileTransferStart {
                                    transfer_id: transfer_id.clone(),
                                    direction: FileTransferDirection::Download,
                                    source_path: remote_source_path,
                                    dest_dir: String::new(),
                                    conflict_policy,
                                    resume_token: Some(token),
                                    entries: Vec::new(),
                                },
                            ));
                            if let Err(error) = deskpane_protocol::framing::encode_frame(&start) {
                                downloads.remove(&transfer_id);
                                self.transfer_failed(transfer_id, format!("cannot start download: {error}")).await;
                                continue;
                            }
                            enqueue(start);
                        }
                        FileTransferCommand::FetchClipboard {
                            transfer_id,
                            update_id,
                            local_dest_dir,
                            conflict_policy,
                        } => {
                            let token = transfer_id.clone();
                            downloads.insert(
                                transfer_id.clone(),
                                DownloadState {
                                    local_dest_dir,
                                    conflict_policy,
                                    resume_token: token,
                                    label: "Clipboard files".into(),
                                    receiver: None,
                                    total_bytes: 0,
                                    bytes_transferred: 0,
                                    entries: HashMap::new(),
                                    resolved_paths: HashMap::new(),
                                    saved_paths: Vec::new(),
                                },
                            );
                            enqueue(WireMessage::v1(MessageBody::FileClipboardFetch(
                                FileClipboardFetch {
                                    update_id,
                                    transfer_id,
                                    dest_dir: String::new(),
                                    conflict_policy,
                                },
                            )));
                        }
                        FileTransferCommand::ResolveConflict {
                            transfer_id,
                            entry_id,
                            decision,
                            apply_to_all,
                        } => {
                            if let Some(dl) = downloads.get_mut(&transfer_id) {
                                if let Some(rx) = dl.receiver.as_mut() {
                                    match rx.resolve_conflict(entry_id, decision, apply_to_all) {
                                        Ok(updated_plans) => {
                                            for p in &updated_plans {
                                                dl.resolved_paths.insert(
                                                    p.entry_id,
                                                    p.resolved_relative_path.clone(),
                                                );
                                            }
                                            enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                                                FileTransferAccept {
                                                    transfer_id: transfer_id.clone(),
                                                    accepted: true,
                                                    resolved_entries: updated_plans,
                                                    error_code: None,
                                                    error_message: None,
                                                },
                                            )));
                                            if rx.is_finished() {
                                                let (transferred_files, skipped_files, _) =
                                                    rx.summary();
                                                let total_bytes = dl.bytes_transferred;
                                                let saved_paths = std::mem::take(&mut dl.saved_paths);
                                                downloads.remove(&transfer_id);
                                                self.emit(FileTransferClientEvent::TransferCompleted {
                                                    transfer_id,
                                                    success: true,
                                                    transferred_files,
                                                    skipped_files,
                                                    total_bytes,
                                                    saved_paths,
                                                    error_message: None,
                                                    resumable: false,
                                                }).await;
                                            }
                                        }
                                        Err((code, msg)) => {
                                            enqueue(WireMessage::v1(MessageBody::FileTransferCancel(
                                                FileTransferCancel {
                                                    transfer_id: transfer_id.clone(),
                                                    reason: msg.clone(),
                                                },
                                            )));
                                            downloads.remove(&transfer_id);
                                            self.emit(FileTransferClientEvent::TransferCompleted {
                                                transfer_id,
                                                success: false,
                                                transferred_files: 0,
                                                skipped_files: 0,
                                                total_bytes: 0,
                                                saved_paths: Vec::new(),
                                                error_message: Some(format!("{code:?}: {msg}")),
                                                resumable: false,
                                            }).await;
                                        }
                                    }
                                }
                            } else {
                                // Upload conflict: forward resolution to Host receiver.
                                enqueue(WireMessage::v1(
                                    MessageBody::FileTransferConflictResolve(
                                        FileTransferConflictResolve {
                                            transfer_id,
                                            entry_id,
                                            decision,
                                            apply_to_all,
                                        },
                                    ),
                                ));
                            }
                        }
                        FileTransferCommand::Cancel { transfer_id, reason } => {
                            if uploads.remove(&transfer_id).is_none() && !downloads.contains_key(&transfer_id) {
                                continue;
                            }
                            if let Some(dl) = downloads.remove(&transfer_id) {
                                if let Some(rx) = dl.receiver {
                                    rx.cleanup_partials();
                                }
                            }
                            enqueue(WireMessage::v1(MessageBody::FileTransferCancel(
                                FileTransferCancel {
                                    transfer_id: transfer_id.clone(),
                                    reason: reason.clone(),
                                },
                            )));
                            self.emit(FileTransferClientEvent::TransferCompleted {
                                transfer_id,
                                success: false,
                                transferred_files: 0,
                                skipped_files: 0,
                                total_bytes: 0,
                                saved_paths: Vec::new(),
                                error_message: Some(tr::ft_status_cancelled().into()),
                                resumable: false,
                            }).await;
                        }
                    }
                }
                (r, incoming) = &mut next_read => {
                    reader = r;
                    next_read = Box::pin(deskpane_protocol::framing::read_next(reader));
                    let msg = match incoming {
                        Ok(Some(m)) => m,
                        Ok(None) => {
                            disconnect = (tr::host_closed_connection().into(), None, true);
                            break;
                        }
                        Err(e) => {
                            disconnect = (tr::connection_lost(&e), None, true);
                            break;
                        }
                    };
                    last_rx = Instant::now();
                    proceed(basis).await;
                    match msg.body {
                        MessageBody::Pong(_) => {}
                        MessageBody::Ping(ping) => {
                            enqueue(WireMessage::v1(MessageBody::Pong(deskpane_protocol::Pong {
                                seq: ping.seq,
                                sent_at_ms: ping.sent_at_ms,
                            })));
                        }
                        MessageBody::FileTransferDirListing(listing) => {
                            self.emit(FileTransferClientEvent::DirListing(listing)).await;
                        }
                        MessageBody::FileTransferMkdirResult(res) => {
                            self.emit(FileTransferClientEvent::MkdirResult(res)).await;
                        }
                        MessageBody::FileTransferManifest(manifest) => {
                            let Some(dl) = downloads.get_mut(&manifest.transfer_id) else {
                                continue;
                            };
                            let directories: Vec<_> = manifest.entries.iter()
                                .filter(|entry| entry.is_dir && !entry.relative_path.contains('/'))
                                .map(|entry| entry.relative_path.clone()).collect();
                            let total_files = manifest.entries.iter().filter(|e| !e.is_dir).count() as u32;
                            dl.total_bytes = manifest.total_bytes;
                            for entry in &manifest.entries {
                                dl.entries.insert(entry.entry_id, DownloadEntry {
                                    name: entry.relative_path.clone(),
                                    acked_offset: 0,
                                    resumed: false,
                                });
                            }
                            self.emit(FileTransferClientEvent::TransferStarted {
                                transfer_id: manifest.transfer_id.clone(),
                                direction: FileTransferDirection::Download,
                                label: dl.label.clone(),
                                total_files,
                                total_bytes: manifest.total_bytes,
                                resume_token: dl.resume_token.clone(),
                            }).await;

                            // A busy user interface can hold up that event.
                            proceed(basis).await;
                            match TransferReceiver::prepare(
                                manifest.transfer_id.clone(),
                                &dl.local_dest_dir,
                                dl.conflict_policy,
                                Some(dl.resume_token.clone()),
                                manifest.entries,
                            ) {
                                Ok((rx, plans)) => {
                                    for dir in directories {
                                        if let Ok(path) = resolve_safe_destination(&dl.local_dest_dir, &dir) {
                                            dl.saved_paths.push(path);
                                        }
                                    }
                                    for plan in &plans {
                                        dl.resolved_paths.insert(
                                            plan.entry_id,
                                            plan.resolved_relative_path.clone(),
                                        );
                                        if plan.action == ConflictResolution::ConflictPending {
                                            self.emit(FileTransferClientEvent::ConflictRequired {
                                                transfer_id: manifest.transfer_id.clone(),
                                                entry_id: plan.entry_id,
                                                relative_path: plan.resolved_relative_path.clone(),
                                            }).await;
                                        }
                                    }
                                    let finished = rx.is_finished();
                                    let summary = rx.summary();
                                    dl.receiver = Some(rx);
                                    enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                                        FileTransferAccept {
                                            transfer_id: manifest.transfer_id.clone(),
                                            accepted: true,
                                            resolved_entries: plans,
                                            error_code: None,
                                            error_message: None,
                                        },
                                    )));
                                    if finished {
                                        let saved_paths = std::mem::take(&mut dl.saved_paths);
                                        downloads.remove(&manifest.transfer_id);
                                        self.emit(FileTransferClientEvent::TransferCompleted {
                                            transfer_id: manifest.transfer_id,
                                            success: true,
                                            transferred_files: summary.0,
                                            skipped_files: summary.1,
                                            total_bytes: summary.2,
                                            saved_paths,
                                            error_message: None,
                                            resumable: false,
                                        }).await;
                                    }
                                }
                                Err((code, msg)) => {
                                    enqueue(WireMessage::v1(MessageBody::FileTransferAccept(
                                        FileTransferAccept {
                                            transfer_id: manifest.transfer_id.clone(),
                                            accepted: false,
                                            resolved_entries: Vec::new(),
                                            error_code: Some(code),
                                            error_message: Some(msg.clone()),
                                        },
                                    )));
                                    downloads.remove(&manifest.transfer_id);
                                    self.emit(FileTransferClientEvent::TransferCompleted {
                                        transfer_id: manifest.transfer_id,
                                        success: false,
                                        transferred_files: 0,
                                        skipped_files: 0,
                                        total_bytes: 0,
                                        saved_paths: Vec::new(),
                                        error_message: Some(msg),
                                        resumable: false,
                                    }).await;
                                }
                            }
                        }
                        MessageBody::FileTransferAccept(accept) => {
                            if let Some(up) = uploads.get_mut(&accept.transfer_id) {
                                if !accept.accepted {
                                    uploads.remove(&accept.transfer_id);
                                    self.emit(FileTransferClientEvent::TransferCompleted {
                                        transfer_id: accept.transfer_id,
                                        success: false,
                                        transferred_files: 0,
                                        skipped_files: 0,
                                        total_bytes: 0,
                                        saved_paths: Vec::new(),
                                        error_message: accept.error_message,
                                        resumable: false,
                                    }).await;
                                } else {
                                    for plan in &accept.resolved_entries {
                                        if plan.action == ConflictResolution::ConflictPending {
                                            self.emit(FileTransferClientEvent::ConflictRequired {
                                                transfer_id: accept.transfer_id.clone(),
                                                entry_id: plan.entry_id,
                                                relative_path: plan.resolved_relative_path.clone(),
                                            }).await;
                                        }
                                    }
                                    let _ = up.plan_tx.send(accept.resolved_entries);
                                }
                            }
                        }
                        MessageBody::FileTransferChunk(chunk) => {
                            if let Some(dl) = downloads.get_mut(&chunk.transfer_id) {
                                let Some(rx) = dl.receiver.as_mut() else {
                                    continue;
                                };
                                let ack = rx.apply_chunk(&chunk);
                                let completed = ack.completed && ack.error_code.is_none();
                                let failed_msg = ack.error_code.map(|c| {
                                    ack.error_message
                                        .clone()
                                        .unwrap_or_else(|| format!("{c:?}"))
                                });
                                if completed {
                                    if let Some(rel) = dl.resolved_paths.get(&chunk.entry_id) {
                                        if !rel.contains('/') && let Ok(full) = resolve_safe_destination(&dl.local_dest_dir, rel) {
                                            dl.saved_paths.push(full);
                                        }
                                    }
                                }
                                let transfer_id = chunk.transfer_id.clone();
                                let acked_offset = ack.acked_offset;
                                let total_bytes = dl.total_bytes;
                                let all_done = failed_msg.is_none() && rx.is_finished();
                                let summary = rx.summary();
                                enqueue(WireMessage::v1(MessageBody::FileTransferAck(ack)));
                                if let Some(err) = failed_msg {
                                    let bytes_transferred = dl.bytes_transferred;
                                    downloads.remove(&transfer_id);
                                    self.emit(FileTransferClientEvent::TransferCompleted {
                                        transfer_id,
                                        success: false,
                                        transferred_files: summary.0,
                                        skipped_files: summary.1,
                                        total_bytes: bytes_transferred,
                                        saved_paths: Vec::new(),
                                        error_message: Some(err),
                                        resumable: true,
                                    }).await;
                                } else if let Some(entry) = dl.entries.get_mut(&chunk.entry_id) {
                                    // A checkpoint is only a proposal. The sender starts at zero
                                    // if its prefix differs. Replace this entry's contribution
                                    // with the receiver's verified offset, including on restart.
                                    if entry.acked_offset == 0 || chunk.offset == 0 {
                                        entry.resumed = chunk.offset > 0;
                                    }
                                    dl.bytes_transferred = dl.bytes_transferred
                                        .saturating_sub(entry.acked_offset)
                                        .saturating_add(acked_offset);
                                    entry.acked_offset = acked_offset;
                                    let bytes_transferred = dl.bytes_transferred;
                                    self.emit(FileTransferClientEvent::TransferProgress {
                                        transfer_id: transfer_id.clone(),
                                        bytes_transferred,
                                        total_bytes,
                                        current_file: entry.name.clone(),
                                        resumed: entry.resumed,
                                    }).await;
                                    if all_done {
                                        let saved_paths = std::mem::take(&mut dl.saved_paths);
                                        downloads.remove(&transfer_id);
                                        self.emit(FileTransferClientEvent::TransferCompleted {
                                            transfer_id,
                                            success: true,
                                            transferred_files: summary.0,
                                            skipped_files: summary.1,
                                            total_bytes: bytes_transferred,
                                            saved_paths,
                                            error_message: None,
                                            resumable: false,
                                        }).await;
                                    }
                                }
                            }
                        }
                        MessageBody::FileTransferAck(ack) => {
                            if let Some(up) = uploads.get(&ack.transfer_id) {
                                let _ = up.ack_tx.send(ack);
                            }
                        }
                        MessageBody::FileTransferComplete(done) => {
                            if uploads.remove(&done.transfer_id).is_some() {
                                self.emit(FileTransferClientEvent::TransferCompleted {
                                    transfer_id: done.transfer_id,
                                    success: done.success,
                                    transferred_files: done.transferred_files,
                                    skipped_files: done.skipped_files,
                                    total_bytes: done.total_bytes,
                                    saved_paths: Vec::new(),
                                    error_message: done.error_message,
                                    resumable: !done.success,
                                }).await;
                            } else if let Some(dl) = downloads.remove(&done.transfer_id) {
                                // A completed receiver is removed above after local verification.
                                // A peer cannot declare an unfinished download successful.
                                self.emit(FileTransferClientEvent::TransferCompleted {
                                    transfer_id: done.transfer_id,
                                    success: false,
                                    transferred_files: done.transferred_files,
                                    skipped_files: done.skipped_files,
                                    total_bytes: done.total_bytes,
                                    saved_paths: Vec::new(),
                                    error_message: done.error_message.or(Some(dl.label)),
                                    resumable: true,
                                }).await;
                            }
                        }
                        MessageBody::Error(err) => {
                            self.transport.refusal(&self.record, &err);
                            let reason = match err.code {
                                ErrorCode::FileTransferPermissionDenied => {
                                    tr::ft_permission_denied().into()
                                }
                                _ => tr::peer_message(&err.message).to_owned(),
                            };
                            if err.fatal {
                                disconnect = (reason, Some(err.code), false);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        // An ACK write can fail before the reader sees the Host's refusal.
        // A lost connection or a file-only refusal cannot prove revocation.
        if !locally_closed && matches!(disconnect.1, None | Some(ErrorCode::FileTransferPermissionDenied)) {
            self.transport.recheck_pairing(&self.record);
        }

        // Notify interrupted transfers as resumable (partial `.part` checkpoints stay intact).
        for (id, _) in uploads.drain() {
            self.emit(FileTransferClientEvent::TransferCompleted {
                transfer_id: id,
                success: false,
                transferred_files: 0,
                skipped_files: 0,
                total_bytes: 0,
                saved_paths: Vec::new(),
                error_message: Some(disconnect.0.clone()),
                resumable: true,
            })
            .await;
        }
        for (id, _dl) in downloads.drain() {
            self.emit(FileTransferClientEvent::TransferCompleted {
                transfer_id: id,
                success: false,
                transferred_files: 0,
                skipped_files: 0,
                total_bytes: 0,
                saved_paths: Vec::new(),
                error_message: Some(disconnect.0.clone()),
                resumable: true,
            })
            .await;
        }

        self.ready.store(false, Ordering::SeqCst);
        if writer_alive {
            let _ = writer_stop_tx.send(());
            let _ = tokio::time::timeout(Duration::from_secs(1), &mut writer_fut).await;
        }
        self.emit(FileTransferClientEvent::Disconnected {
            reason: disconnect.0,
            code: disconnect.1,
            retryable: disconnect.2,
        })
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_paced_upload_sender(
    generation: u64,
    transfer_id: String,
    total_bytes: u64,
    entries: HashMap<u32, (FileTransferManifestEntry, PathBuf)>,
    mut plan_rx: mpsc::UnboundedReceiver<Vec<FileTransferEntryPlan>>,
    mut ack_rx: mpsc::UnboundedReceiver<FileTransferAck>,
    outbound: Arc<Mutex<PrioritizedOutboundQueue>>,
    outbound_notify: Arc<Notify>,
    video_pressure: VideoQueuePressure,
    event_tx: Sender<FileTransferEvent>,
    basis: Option<ClipboardTask>,
) -> Result<(), String> {
    let enqueue = |msg: WireMessage| {
        outbound.lock().push(msg);
        outbound_notify.notify_one();
    };

    let mut pacer = FileTrafficPacer::new();
    let mut plans: HashMap<u32, FileTransferEntryPlan> = HashMap::new();
    let mut sent_total = 0u64;

    let initial = plan_rx.recv().await.ok_or("upload plan channel closed")?;
    for plan in initial {
        plans.insert(plan.entry_id, plan);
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
            if let Some(p) = plans.get(&entry_id) {
                if p.action != ConflictResolution::ConflictPending {
                    break p.clone();
                }
            }
            for p in plan_rx.recv().await.ok_or("upload plan channel closed")? {
                plans.insert(p.entry_id, p);
            }
        };

        if plan.action == ConflictResolution::Skip {
            continue;
        }

        proceed(basis.as_ref()).await;
        // Resuming hashes everything sent before. Doing that here would hold up the
        // heartbeat until a large upload loses its own connection.
        let (path, checkpoint) = (path.clone(), plan.resume_prefix_sha256);
        let mut reader = tokio::task::spawn_blocking(move || {
            StreamingEntryReader::open(&path, plan.resume_offset, checkpoint.as_deref())
        })
        .await
        .map_err(|e| e.to_string())??;
        let resumed = reader.offset() > 0;
        sent_total = sent_total.saturating_add(reader.offset());

        let mut inflight = 0usize;
        let mut entry_done = false;
        while !entry_done {
            while let Ok(ack) = ack_rx.try_recv() {
                if ack.entry_id != entry_id {
                    continue;
                }
                if let Some(code) = ack.error_code {
                    return Err(ack.error_message.unwrap_or_else(|| format!("{code:?}")));
                }
                inflight = inflight.saturating_sub(1);
                if ack.completed {
                    entry_done = true;
                }
            }
            if entry_done {
                break;
            }

            if !reader.is_finished() && inflight < MAX_INFLIGHT_CHUNKS {
                let decision = pacer.next_step(video_pressure.snapshot());
                if !decision.yield_before_send.is_zero() {
                    tokio::time::sleep(decision.yield_before_send).await;
                }
                proceed(basis.as_ref()).await;
                match reader.next_chunk(&transfer_id, entry_id, decision.chunk_bytes) {
                    Ok(Some((chunk, sent_len))) => {
                        sent_total = sent_total.saturating_add(sent_len as u64);
                        inflight += 1;
                        enqueue(WireMessage::v1(MessageBody::FileTransferChunk(chunk)));
                        let _ = event_tx
                            .send(FileTransferEvent {
                                generation,
                                event: FileTransferClientEvent::TransferProgress {
                                    transfer_id: transfer_id.clone(),
                                    bytes_transferred: sent_total,
                                    total_bytes,
                                    current_file: manifest.relative_path.clone(),
                                    resumed,
                                },
                            })
                            .await;
                        let pace_delay =
                            FileTrafficPacer::delay_for_sent_bytes(sent_len, &decision);
                        if !pace_delay.is_zero() {
                            tokio::time::sleep(pace_delay).await;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            } else {
                let ack = ack_rx.recv().await.ok_or("upload ACK channel closed")?;
                if ack.entry_id == entry_id {
                    if let Some(code) = ack.error_code {
                        return Err(ack.error_message.unwrap_or_else(|| format!("{code:?}")));
                    }
                    inflight = inflight.saturating_sub(1);
                    entry_done = ack.completed;
                }
            }
        }
    }
    Ok(())
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
