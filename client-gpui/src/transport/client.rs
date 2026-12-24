use deskpane_i18n as tr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use deskpane_protocol::{
    AudioStreamStatus, Capabilities, ClipboardAck, ClipboardUpdate,
    ControlState as WireControlState, DisplayInfo, DisplayState, Hello, MessageBody, PairRequest,
    Ping, PrioritizedOutboundQueue, VideoStreamStatus, Welcome, WireMessage, read_message,
    write_message,
};
use parking_lot::Mutex;
use tokio::runtime::Runtime;
use tokio::sync::{Notify, mpsc};

use crate::bridge::NativeBridge;
use crate::model::link::{Heartbeats, LinkQuality};
use crate::model::state::TransportKind;
use crate::model::store::PairedHostRecord;
use crate::transport::media::{NetworkVideoMetrics, spawn_iroh_media_receiver};
use crate::transport::{HostTransport, TlsTcpTransport, TransportTarget};

// Only explicit QUIC desktop requests can wait on KDE consent. Bound both
// the silence between messages and the entire exchange.
async fn desktop_reply(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    explicit_iroh: bool,
) -> Result<Result<Option<WireMessage>, deskpane_protocol::FrameError>, tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(95), async {
        loop {
            let reply = tokio::time::timeout(Duration::from_secs(6), read_message(reader)).await?;
            if explicit_iroh
                && let Ok(Some(msg)) = &reply
                && matches!(msg.body, MessageBody::Ping(Ping { seq: 0, sent_at_ms: 0 }))
            {
                continue;
            }
            return Ok(reply);
        }
    })
    .await?
}

pub(crate) fn shared_runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("deskpane-net")
            .enable_all()
            .build()
            .expect("failed to build DeskPane Tokio runtime")
    })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct PairOutcome {
    pub approved: bool,
    pub host_id: String,
    pub host_name: String,
    pub auth_token: Option<String>,
    pub cert_fingerprint: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub enum HostClientEvent {
    Connecting {
        host_id: String,
        address: String,
        port: u16,
    },
    Connected {
        session_id: u64,
        host_id: String,
        transport: TransportKind,
        welcome: Welcome,
        routes: Option<Box<super::RouteRefresh>>,
    },
    RttUpdated {
        session_id: u64,
        quality: LinkQuality,
    },
    DisplayStateChanged(DisplayState),
    ControlStateChanged(WireControlState),
    VirtualDisplayStatus(deskpane_protocol::VirtualDisplayStatus),
    ClipboardUpdate(ClipboardUpdate),
    ClipboardAck(ClipboardAck),
    FileClipboardState(u64, Option<tokio::sync::watch::Receiver<()>>),
    FileClipboardUpdate(u64, deskpane_protocol::FileClipboardUpdate),
    FileClipboardAck(u64, deskpane_protocol::FileClipboardAck),
    VideoStreamStatus(VideoStreamStatus),
    VideoHealth(Box<deskpane_protocol::VideoHealth>, Instant, u64, u64),
    VideoGap(u32),
    VideoTrace(bool, Vec<deskpane_protocol::messages::VideoTrace>),
    VideoRequestWritten {
        started: Instant,
        written: Instant,
        connect_to_welcome_ms: u64,
    },
    AppScene(deskpane_protocol::AppScene),
    SceneChanged(deskpane_protocol::Scene),
    PcmAvailable(bool),
    AudioStreamStatus(AudioStreamStatus),
    NetworkVideoMetrics {
        stream_id: u16,
        metrics: NetworkVideoMetrics,
    },
    HostError {
        message: String,
        fatal: bool,
    },
    Disconnected {
        reason: String,
    },
    PairWaiting(u64, String),
    PairFinished(u64, Result<PairOutcome, String>),
}

#[derive(Default)]
struct InputTimes {
    entries: [Option<(u64, Instant)>; 32],
    peak_us: u64,
}

impl InputTimes {
    fn push(&mut self, msg: &WireMessage) {
        if let MessageBody::InputEvent(ev) = &msg.body {
            self.entries[ev.seq as usize % 32] = Some((ev.seq, Instant::now()));
        }
    }
    fn sent(&mut self, seq: u64) {
        if let Some((id, at)) = self.entries[seq as usize % 32]
            && seq == id
        {
            self.peak_us = self.peak_us.max(at.elapsed().as_micros() as u64);
        }
    }
}

// A grant lives only until the next local intent, Host state or disconnect.
// Dropping its sole sender also cancels deferred clipboard transfers, even
// when the UI hasn't drained the network events yet.
#[derive(Default)]
struct DesktopOutbound {
    queue: PrioritizedOutboundQueue,
    revision: u64,
    controlling: bool,
    clipboard_disabled: bool,
    grant: Option<tokio::sync::watch::Sender<()>>,
    /// Copied text leaves only under this grant. It ends here as soon as the
    /// Host ends control, while the UI may not have heard about that yet.
    text_grant: Option<tokio::sync::watch::Sender<()>>,
    /// Copied text was discarded, and the UI does not know yet.
    text_withdrawn: bool,
    host_control: bool,
    /// The displays of the Host changed, and control was not confirmed since.
    displays_changed: bool,
}

impl DesktopOutbound {
    fn end_text(&mut self) {
        self.text_grant = None;
        self.text_withdrawn |= self.queue.discard_clipboard_text();
    }

    /// Nothing may be granted before the Host allows control.
    fn host_control(&mut self, state: &WireControlState) {
        if state.active {
            self.host_control = true;
            self.displays_changed = false;
            return;
        }
        if state.reason == "display_changed" {
            self.displays_changed = true;
        } else {
            self.host_control = false;
        }
        self.invalidate();
        self.end_text();
    }

    fn grant_text(&mut self) -> Option<TextGrant> {
        self.end_text();
        if !self.host_control || self.displays_changed || self.clipboard_disabled {
            return None;
        }
        let (tx, rx) = tokio::sync::watch::channel(());
        self.text_grant = Some(tx);
        Some(TextGrant(rx))
    }

    /// False if `grant` has ended. The text is then dropped.
    fn push_text(&mut self, grant: &TextGrant, msg: WireMessage) -> bool {
        let current = self.text_grant.as_ref().is_some_and(|tx| grant.0.same_channel(&tx.subscribe()));
        current && self.queue.push(msg)
    }

    fn pop(&mut self) -> Option<WireMessage> {
        loop {
            let msg = self.queue.pop()?;
            if self.text_grant.is_some() || !matches!(msg.body, MessageBody::ClipboardUpdate(_)) {
                return Some(msg);
            }
            self.text_withdrawn = true;
        }
    }

    fn close(&mut self) {
        self.host_control = false;
        self.invalidate();
        self.end_text();
    }

    fn invalidate(&mut self) {
        self.grant = None;
        self.queue.discard_file_clipboard();
    }

    fn push(&mut self, msg: WireMessage) {
        // What ends access counts at once. What starts it counts only if the
        // Host will hear of it.
        let (control, sync) = match &msg.body {
            MessageBody::ControlState(state) => (Some(state.active), None),
            MessageBody::ClipboardToggle(toggle) => (None, Some(toggle.enabled)),
            // These need their grant.
            MessageBody::ClipboardUpdate(_)
            | MessageBody::FileClipboardUpdate(_)
            | MessageBody::FileClipboardAck(_) => return,
            _ => {
                self.queue.push(msg);
                return;
            }
        };
        if sync == Some(false) {
            self.clipboard_disabled = true;
            self.end_text();
        }
        // Count even a dropped request. The Host cannot confirm a revision
        // it never received, so queue saturation can only disable sharing.
        self.revision += 1;
        self.invalidate();
        let queued = self.queue.push(msg);
        if let Some(active) = control {
            self.controlling = active;
            // This confirms control for the new displays, as on the Host.
            self.displays_changed &= !(active && queued);
        }
        if sync == Some(true) && queued {
            self.clipboard_disabled = false;
        }
    }

    fn confirm(&mut self, revision: u64, enabled: bool) -> Option<tokio::sync::watch::Receiver<()>> {
        self.invalidate();
        if !enabled || !self.controlling || self.clipboard_disabled || revision != self.revision {
            return None;
        }
        let (tx, rx) = tokio::sync::watch::channel(());
        self.grant = Some(tx);
        Some(rx)
    }
}

/// The right to send copied text. Never valid again once it ended.
#[derive(Debug, Clone)]
pub struct TextGrant(tokio::sync::watch::Receiver<()>);

impl TextGrant {
    pub fn is_live(&self) -> bool {
        self.0.has_changed().is_ok()
    }
}

struct ActiveSessionHandle {
    input_times: Arc<Mutex<InputTimes>>,
    outbound: Arc<Mutex<DesktopOutbound>>,
    outbound_notify: Arc<Notify>,
    cancel_tx: mpsc::UnboundedSender<Option<WireMessage>>,
}

struct RevokeOnDrop(Arc<Mutex<DesktopOutbound>>);

impl Drop for RevokeOnDrop {
    fn drop(&mut self) {
        self.0.lock().close();
    }
}

pub struct HostSessionClient {
    transport: Arc<dyn HostTransport>,
    event_tx: Sender<HostClientEvent>,
    pair_task: Mutex<Option<tokio::task::AbortHandle>>,
    active: Mutex<Option<ActiveSessionHandle>>,
    media_bridge: Mutex<Option<Arc<NativeBridge>>>,
    /// Whether text on the local clipboard can be used at all.
    local_clipboard: AtomicBool,
    session_seq: AtomicU64,
    active_session_id: Arc<AtomicU64>,
}

impl HostSessionClient {
    pub fn new(transport: Arc<dyn HostTransport>) -> (Self, Receiver<HostClientEvent>) {
        let (event_tx, event_rx) = async_channel::unbounded();
        (
            Self {
                transport,
                event_tx,
                pair_task: Mutex::new(None),
                active: Mutex::new(None),
                media_bridge: Mutex::new(None),
                local_clipboard: AtomicBool::new(true),
                session_seq: AtomicU64::new(0),
                active_session_id: Arc::new(AtomicU64::new(0)),
            },
            event_rx,
        )
    }

    /// Terminals dial through the same transport, see `IrohTransport`.
    pub fn transport(&self) -> Arc<dyn HostTransport> {
        self.transport.clone()
    }

    pub fn set_media_bridge(&self, bridge: Arc<NativeBridge>) {
        *self.media_bridge.lock() = Some(bridge);
    }

    /// Applies to later connections. Without it the client offers no
    /// clipboard capability, neither for text nor for files or images.
    pub fn set_local_clipboard(&self, supported: bool) {
        self.local_clipboard.store(supported, Ordering::SeqCst);
    }

    pub fn with_default_tls() -> (Self, Receiver<HostClientEvent>) {
        Self::new(Arc::new(TlsTcpTransport))
    }

    pub fn connect(&self, record: PairedHostRecord, client_id: String, client_name: String) {
        self.connect_desktop(record, client_id, client_name, true, true);
    }

    pub(crate) fn connect_desktop(&self, record: PairedHostRecord, client_id: String, client_name: String, explicit: bool, frosted_preview: bool) {
        self.disconnect();
        let connecting = Instant::now();

        let session_id = self.session_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.active_session_id.store(session_id, Ordering::SeqCst);

        let outbound = Arc::new(Mutex::new(DesktopOutbound::default()));
        let outbound_notify = Arc::new(Notify::new());
        let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel::<Option<WireMessage>>();

        let input_times = Arc::new(Mutex::new(InputTimes::default()));
        *self.active.lock() = Some(ActiveSessionHandle {
            input_times: input_times.clone(),
            outbound: outbound.clone(),
            outbound_notify: outbound_notify.clone(),
            cancel_tx,
        });

        let transport = self.transport.clone();
        let event_tx = self.event_tx.clone();
        let active_session_id = self.active_session_id.clone();
        let media_bridge = self.media_bridge.lock().clone();
        let local_clipboard = self.local_clipboard.load(Ordering::SeqCst);

        shared_runtime().spawn(async move {
            let _revoke = RevokeOnDrop(outbound.clone());
            let is_current = || active_session_id.load(Ordering::SeqCst) == session_id;
            let emit = |ev: HostClientEvent| {
                let tx = event_tx.clone();
                let active_id = active_session_id.clone();
                async move {
                    if active_id.load(Ordering::SeqCst) == session_id {
                        let _ = tx.send(ev).await;
                    }
                }
            };

            emit(HostClientEvent::Connecting {
                host_id: record.host_id.clone(),
                address: record.route_label(),
                port: record.port,
            })
            .await;

            let target = TransportTarget::new(
                record.address.clone(),
                record.port,
                Some(record.cert_fingerprint.clone()),
            );

            let connected = tokio::select! {
                _ = cancel_rx.recv() => return,
                res = transport.connect(&target) => match res {
                    Ok(c) => c,
                    Err(e) => {
                        emit(HostClientEvent::Disconnected {
                            reason: e.to_string(),
                        })
                        .await;
                        return;
                    }
                }
            };

            if !is_current() {
                return;
            }

            let transport_kind = connected.transport_kind;
            let client_id = connected.client_id(client_id);
            if record.cert_fingerprint.is_empty()
                || (transport_kind == TransportKind::Iroh
                    && (record.host_id != format!("iroh:{}", connected.peer_fingerprint)
                        || record.cert_fingerprint != connected.peer_fingerprint))
                || (transport_kind != TransportKind::Iroh && record.host_id.starts_with(deskpane_iroh::PREFIX))
            {
                emit(HostClientEvent::Disconnected {
                    reason: tr::host_identity_changed().into(),
                })
                .await;
                return;
            }
            let iroh_conn = connected.iroh_connection.clone();
            let (mut reader, mut writer) = tokio::io::split(connected.stream);

            let mut capabilities = if transport_kind == TransportKind::Iroh {
                Capabilities {
                    video_stream: true,
                    audio_stream: true,
                    pcm_s16le: true,
                    host_scene: true,
                    gamepad: cfg!(any(windows, target_os = "macos")),
                    app_scene: true,
                    gpui_bt601_surface: true,
                    video_visibility: true,
                    frosted_preview,
                    desktop_input: true,
                    hevc_recovery: true,
                    video_policy: true,
                    virtual_display: true,
                    office_chroma_444: crate::bridge::NativeBridge::supports_hevc_444_decode(),
                    ..Capabilities::default()
                }
            } else {
                Capabilities::default()
            };
            capabilities.diagnostic_ids = true;
            capabilities.control_state = true;
            capabilities.file_transfer = true;
            // Legacy Hosts must not send offers before a confirmed grant.
            capabilities.file_clipboard_state = local_clipboard;
            capabilities.clipboard_text = local_clipboard;
            let explicit_iroh = explicit && transport_kind == TransportKind::Iroh;
            let hello = WireMessage::v1(MessageBody::Hello(Hello {
                client_id,
                client_name,
                auth_token: record.auth_token.clone(),
                capabilities,
                // Background retries must never open a desktop consent dialog.
                session: explicit_iroh.then_some(deskpane_protocol::SessionRequest::Desktop),
            }));

            let write_res = tokio::select! {
                _ = cancel_rx.recv() => return,
                res = write_message(&mut writer, &hello) => res,
            };
            if let Err(e) = write_res {
                emit(HostClientEvent::Disconnected {
                    reason: tr::hello_send_failed(&e),
                })
                .await;
                return;
            }

            let welcome_res = tokio::select! {
                _ = cancel_rx.recv() => return,
                res = desktop_reply(&mut reader, explicit_iroh) => res,
            };
            let welcome = match welcome_res {
                Ok(Ok(Some(msg))) => match msg.body {
                    MessageBody::Welcome(w) => w,
                    MessageBody::Error(err) => {
                        emit(HostClientEvent::HostError {
                            message: tr::peer_message(&err.message).to_owned(),
                            fatal: err.fatal,
                        })
                        .await;
                        emit(HostClientEvent::Disconnected {
                            reason: tr::host_refused(tr::peer_message(&err.message)),
                        })
                        .await;
                        return;
                    }
                    other => {
                        emit(HostClientEvent::Disconnected {
                            reason: tr::handshake_unexpected(format!("{other:?}")),
                        })
                        .await;
                        return;
                    }
                },
                Ok(Ok(None)) => {
                    emit(HostClientEvent::Disconnected {
                        reason: tr::host_closed_handshake().to_string(),
                    })
                    .await;
                    return;
                }
                Ok(Err(e)) => {
                    emit(HostClientEvent::Disconnected {
                        reason: tr::handshake_read_failed(&e),
                    })
                    .await;
                    return;
                }
                Err(_) => {
                    emit(HostClientEvent::Disconnected {
                        reason: tr::welcome_timeout().to_string(),
                    })
                    .await;
                    return;
                }
            };

            if !is_current() {
                return;
            }

            let app_scene = welcome.capabilities.app_scene;
            let host_scene = welcome.capabilities.host_scene;
            let pcm = welcome.capabilities.pcm_s16le;
            let connect_to_welcome_ms = connecting.elapsed().as_millis() as u64;
            let heartbeat_interval =
                Duration::from_millis(welcome.heartbeat_interval_ms.max(500) as u64);
            let heartbeat_timeout =
                Duration::from_millis(welcome.heartbeat_timeout_ms.max(2000) as u64);

            let routes = iroh_conn.as_ref().and_then(|conn| {
                super::RouteRefresh::after_welcome(&record, conn, welcome.route_ticket.as_deref())
            });
            let file_state = welcome.capabilities.file_clipboard_state
                && welcome.capabilities.file_clipboard
                && welcome.capabilities.clipboard_text
                && welcome.capabilities.keyboard
                && welcome.capabilities.mouse_absolute;
            outbound.lock().host_control = welcome.control_enabled;
            emit(HostClientEvent::Connected {
                session_id,
                routes: routes.map(Box::new),
                host_id: record.host_id.clone(),
                transport: transport_kind,
                welcome,
            })
            .await;

            // Attach QUIC Uni-Stream media receiver for iroh connections when NativeBridge is mounted.
            let media_task = match (iroh_conn, media_bridge) {
                (Some(conn), Some(bridge)) => {
                    let tx_gap = event_tx.clone();
                    let active_gap = active_session_id.clone();
                    let on_need_idr = Arc::new(move |epoch: u32| {
                        if active_gap.load(Ordering::SeqCst) == session_id {
                            let _ = tx_gap.try_send(HostClientEvent::VideoGap(epoch));
                        }
                    });
                    let tx_metrics = event_tx.clone();
                    let active_id_metrics = active_session_id.clone();
                    let on_metrics = Arc::new(move |stream_id: u16, metrics: NetworkVideoMetrics| {
                        if active_id_metrics.load(Ordering::SeqCst) == session_id {
                            let _ = tx_metrics.try_send(HostClientEvent::NetworkVideoMetrics {
                                stream_id,
                                metrics,
                            });
                        }
                    });
                    let tx_trace=event_tx.clone();
                    let active_trace=active_session_id.clone();
                    let on_trace=Arc::new(move |rows| {
                        if active_trace.load(Ordering::SeqCst)==session_id {
                            let _=tx_trace.try_send(HostClientEvent::VideoTrace(false,rows));
                        }
                    });
                    Some(spawn_iroh_media_receiver(conn, bridge, on_need_idr, on_metrics,on_trace))
                }
                _ => None,
            };
            struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);
            impl Drop for AbortOnDrop {
                fn drop(&mut self) {
                    if let Some(handle) = self.0.take() {
                        handle.abort();
                    }
                }
            }
            let _media_guard = AbortOnDrop(media_task);

            let mut ping_seq: u64 = 0;
            let mut probes = Heartbeats::default();
            let losses = || connected.iroh_connection.as_ref().map(|c| c.stats().lost_packets);
            let mut last_rx = Instant::now();
            let mut ping_timer = tokio::time::interval(heartbeat_interval);
            ping_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut watchdog_timer = tokio::time::interval(Duration::from_millis(500));

            // Cancellation is per connection. Finish an in-flight frame before
            // appending the optional exit request, never a partially written frame.
            const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
            let next = deskpane_protocol::framing::read_next(reader);
            tokio::pin!(next);

            let shutdown = 'session: loop {
                // Dequeue and disconnection use the same lock. Once the
                // handle is retired, only its cancellation path can write.
                loop {
                    let next_msg = {
                        let mut out = outbound.lock();
                        if is_current() { out.pop() } else { None }
                    };
                    match next_msg {
                        Some(msg) => {
                            if let MessageBody::InputEvent(ev) = &msg.body { input_times.lock().sent(ev.seq); }
                            let video_start = matches!(msg.body, MessageBody::StartStream(_)).then(Instant::now);
                            let write = write_message(&mut writer, &msg);
                            tokio::pin!(write);
                            tokio::select! {
                                biased;
                                final_msg = cancel_rx.recv() => {
                                    if !matches!(tokio::time::timeout(CLOSE_TIMEOUT, write).await, Ok(Ok(()))) {
                                        return;
                                    }
                                    break 'session Ok(final_msg.flatten());
                                }
                                result = &mut write => {
                                    if let Err(e) = result {
                                        break 'session Err(tr::send_failed(&e));
                                    }
                                    #[cfg(test)]
                                    wire_log::note(&msg.body);
                                }
                            }
                            if let Some(started) = video_start {
                                emit(HostClientEvent::VideoRequestWritten {
                                    started,
                                    written: Instant::now(),
                                    connect_to_welcome_ms,
                                }).await;
                            }
                        }
                        None => break,
                    }
                }

                tokio::select! {
                    biased;
                    final_msg = cancel_rx.recv() => break Ok(final_msg.flatten()),
                    _ = outbound_notify.notified() => {
                        continue;
                    }
                    _ = ping_timer.tick() => {
                        ping_seq = ping_seq.wrapping_add(1);
                        if let Some(quality) = probes.sent(ping_seq, Instant::now(), losses()) {
                            emit(HostClientEvent::RttUpdated { session_id, quality }).await;
                        }
                        outbound.lock().push(WireMessage::v1(MessageBody::Ping(Ping {
                            seq: ping_seq,
                            sent_at_ms: now_epoch_ms(),
                        })));
                    }
                    _ = watchdog_timer.tick() => {
                        if last_rx.elapsed() > heartbeat_timeout {
                            break Err(tr::heartbeat_timeout().to_string());
                        }
                    }
                    (reader, incoming) = &mut next => {
                        next.set(deskpane_protocol::framing::read_next(reader));
                        match incoming {
                            Ok(Some(msg)) => {
                                last_rx = Instant::now();
                                #[cfg(test)]
                                wire_log::note(&msg.body);
                                match msg.body {
                                    MessageBody::Pong(pong) => {
                                        if let Some(quality) = probes.pong(pong.seq, Instant::now(), losses()) {
                                            emit(HostClientEvent::RttUpdated { session_id, quality }).await;
                                        }
                                    }
                                    MessageBody::Ping(ping) => {
                                        outbound.lock().push(WireMessage::v1(MessageBody::Pong(
                                            deskpane_protocol::Pong {
                                                seq: ping.seq,
                                                sent_at_ms: ping.sent_at_ms,
                                            }
                                        )));
                                    }
                                    MessageBody::DisplayState(ds) => {
                                        emit(HostClientEvent::DisplayStateChanged(ds)).await;
                                    }
                                    MessageBody::ControlState(cs) => {
                                        outbound.lock().host_control(&cs);
                                        emit(HostClientEvent::ControlStateChanged(cs)).await;
                                    }
                                    MessageBody::VirtualDisplayStatus(status) => {
                                        emit(HostClientEvent::VirtualDisplayStatus(status)).await;
                                    }
                                    MessageBody::ClipboardUpdate(cu) => {
                                        emit(HostClientEvent::ClipboardUpdate(cu)).await;
                                    }
                                    MessageBody::ClipboardAck(ack) => {
                                        emit(HostClientEvent::ClipboardAck(ack)).await;
                                    }
                                    MessageBody::FileClipboardState { revision, enabled } if file_state => {
                                        let grant = outbound.lock().confirm(revision, enabled);
                                        emit(HostClientEvent::FileClipboardState(session_id, grant)).await;
                                    }
                                    MessageBody::FileClipboardUpdate(fcu) if outbound.lock().grant.is_some() => {
                                        emit(HostClientEvent::FileClipboardUpdate(session_id, fcu)).await;
                                    }
                                    MessageBody::FileClipboardAck(ack) => {
                                        if !ack.applied {
                                            outbound.lock().invalidate();
                                        }
                                        emit(HostClientEvent::FileClipboardAck(session_id, ack)).await;
                                    }
                                    MessageBody::VideoTrace(rows) => emit(HostClientEvent::VideoTrace(true,rows)).await,
                                    MessageBody::VideoHealth(health) => {
                                        let peak = std::mem::take(&mut input_times.lock().peak_us);
                                        emit(HostClientEvent::VideoHealth(health,Instant::now(),peak,session_id)).await;
                                    }
                                    MessageBody::VideoStreamStatus(status) => {
                                        emit(HostClientEvent::VideoStreamStatus(status)).await;
                                    }
                                    MessageBody::AppScene(state) if app_scene => emit(HostClientEvent::AppScene(state)).await,
                                    MessageBody::SceneChanged(scene) if host_scene => emit(HostClientEvent::SceneChanged(scene)).await,
                                    MessageBody::PcmAvailable(ok) if pcm => emit(HostClientEvent::PcmAvailable(ok)).await,
                                    MessageBody::AudioStreamStatus(status) => {
                                        emit(HostClientEvent::AudioStreamStatus(status)).await;
                                    }
                                    MessageBody::Error(err) => {
                                        let fatal = err.fatal;
                                        let msg_text = tr::peer_message(&err.message).to_owned();
                                        emit(HostClientEvent::HostError {
                                            message: msg_text.clone(),
                                            fatal,
                                        }).await;
                                        if fatal {
                                            break Err(tr::host_error(&msg_text));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Ok(None) => break Err(tr::host_closed_connection().to_string()),
                            Err(e) => break Err(tr::connection_lost(&e)),
                        }
                    }
                }
            };

            match shutdown {
                Ok(Some(msg)) => {
                    let _ = tokio::time::timeout(CLOSE_TIMEOUT, write_message(&mut writer, &msg)).await;
                }
                Ok(None) => {}
                Err(reason) => emit(HostClientEvent::Disconnected { reason }).await,
            }
        });
    }

    pub(crate) fn send_file_clipboard(&self, grant: &tokio::sync::watch::Receiver<()>, msg: WireMessage) {
        if let Some(handle) = self.active.lock().as_ref() {
            let mut outbound = handle.outbound.lock();
            if outbound.grant.as_ref().is_some_and(|tx| grant.same_channel(&tx.subscribe())) {
                outbound.queue.push(msg);
                handle.outbound_notify.notify_one();
            }
        }
    }

    pub fn send(&self, msg: WireMessage) {
        let guard = self.active.lock();
        if let Some(handle) = guard.as_ref() {
            handle.input_times.lock().push(&msg);
            handle.outbound.lock().push(msg);
            handle.outbound_notify.notify_one();
        }
    }

    pub fn send_batch(&self, msgs: Vec<WireMessage>) {
        if msgs.is_empty() {
            return;
        }
        let guard = self.active.lock();
        if let Some(handle) = guard.as_ref() {
            {
                let mut q = handle.outbound.lock();
                for msg in msgs {
                    handle.input_times.lock().push(&msg);
                    q.push(msg);
                }
            }
            handle.outbound_notify.notify_one();
        }
    }

    /// Allows copied text to leave, until the Host ends control or
    /// `withdraw_clipboard_text`. Ends any earlier grant. None while the Host
    /// allows no control. The caller answers for control on this side.
    pub fn grant_clipboard_text(&self) -> Option<TextGrant> {
        self.active.lock().as_ref()?.outbound.lock().grant_text()
    }

    /// The only way for copied text to leave. False if it will not.
    pub fn send_clipboard_text(&self, grant: &TextGrant, msg: WireMessage) -> bool {
        self.active.lock().as_ref().is_some_and(|handle| {
            let sent = handle.outbound.lock().push_text(grant, msg);
            handle.outbound_notify.notify_one();
            sent
        })
    }

    /// Ends the grant and takes back text that has not left yet. Returns
    /// whether there was any since the last call, also if the Host ended
    /// control meanwhile.
    pub(crate) fn withdraw_clipboard_text(&self) -> bool {
        self.active.lock().as_ref().is_some_and(|handle| {
            let mut out = handle.outbound.lock();
            out.end_text();
            std::mem::take(&mut out.text_withdrawn)
        })
    }

    pub(crate) fn is_current_session(&self, id: u64) -> bool {
        self.active_session_id.load(Ordering::SeqCst) == id
    }

    pub fn disconnect(&self) {
        self.shutdown(None);
    }

    /// Sends one final control message (e.g. removing the virtual display on
    /// explicit exit) before closing the session.
    pub fn disconnect_after_sending(&self, msg: WireMessage) {
        self.shutdown(Some(msg));
    }

    fn shutdown(&self, final_msg: Option<WireMessage>) {
        if let Some(handle) = self.active.lock().take() {
            let mut out = handle.outbound.lock();
            self.active_session_id.store(0, Ordering::SeqCst);
            out.close();
            let _ = handle.cancel_tx.send(final_msg);
        }
    }

    /// Runs a one-shot pairing request asynchronously and emits `HostClientEvent::PairFinished`.
    pub fn pair(
        &self,
        address: String,
        port: u16,
        expected_fingerprint: Option<String>,
        client_id: String,
        client_name: String,
        pairing_code: Option<String>,
        generation: u64,
    ) {
        self.cancel_pairing();
        let transport = self.transport.clone();
        let event_tx = self.event_tx.clone();
        let task = shared_runtime().spawn(async move {
            let res = perform_pairing(
                transport,
                address,
                port,
                expected_fingerprint,
                client_id,
                client_name,
                pairing_code.map_or_else(
                    || PairMode::Lan(generation, event_tx.clone()),
                    PairMode::Code,
                ),
            )
            .await;
            let _ = event_tx
                .send(HostClientEvent::PairFinished(generation, res))
                .await;
        });
        *self.pair_task.lock() = Some(task.abort_handle());
    }

    pub fn cancel_pairing(&self) {
        if let Some(task) = self.pair_task.lock().take() {
            task.abort();
        }
    }

    /// Blocking/async helper for tests and direct callers.
    pub async fn pair_async(
        transport: Arc<dyn HostTransport>,
        address: String,
        port: u16,
        expected_fingerprint: Option<String>,
        client_id: String,
        client_name: String,
        pairing_code: String,
    ) -> Result<PairOutcome, String> {
        perform_pairing(
            transport,
            address,
            port,
            expected_fingerprint,
            client_id,
            client_name,
            PairMode::Code(pairing_code),
        )
        .await
    }
}

impl Drop for HostSessionClient {
    fn drop(&mut self) {
        self.cancel_pairing();
        self.disconnect();
    }
}

enum PairMode {
    Code(String),
    Lan(u64, Sender<HostClientEvent>),
}

async fn perform_pairing(
    transport: Arc<dyn HostTransport>,
    address: String,
    port: u16,
    expected_fingerprint: Option<String>,
    client_id: String,
    client_name: String,
    mode: PairMode,
) -> Result<PairOutcome, String> {
    let mut target = TransportTarget::new(address, port, expected_fingerprint);
    target.lan_approval = matches!(mode, PairMode::Lan(..));
    if target.lan_approval
        && (!target.address.starts_with(deskpane_iroh::PREFIX)
            || target.expected_fingerprint.is_none())
    {
        return Err(tr::reselect_lan_device().into());
    }
    let first = pair_once(&*transport, &target, &client_id, &client_name, &mode).await?;
    // Only a pinned peer's explicit pre-review failure is safe to redial.
    // The first endpoint has already been dropped. No retry on EOF or a decision.
    if target.lan_approval && first.route_pending() {
        return pair_once(&*transport, &target, &client_id, &client_name, &mode).await;
    }
    Ok(first)
}

impl PairOutcome {
    fn route_pending(&self) -> bool {
        !self.approved
            && self.auth_token.is_none()
            && self.reason.as_deref() == Some(deskpane_iroh::approval::ROUTE_PENDING)
    }
}

#[test]
fn only_a_negative_pre_review_route_result_permits_redial() {
    let mut outcome = PairOutcome {
        approved: false,
        host_id: String::new(),
        host_name: String::new(),
        auth_token: None,
        cert_fingerprint: String::new(),
        reason: None,
    };
    assert!(!outcome.route_pending());
    for reason in [
        "pairing_busy",
        "pairing_rejected_by_host",
        "pairing_approval_timeout",
        "pairing_cancelled",
        deskpane_iroh::approval::ROUTE_INVALID,
        deskpane_iroh::approval::ROUTE_CHANGED,
        deskpane_iroh::approval::REQUEST_INVALID,
    ] {
        outcome.reason = Some(reason.into());
        assert!(!outcome.route_pending());
    }
    outcome.reason = Some(deskpane_iroh::approval::ROUTE_PENDING.into());
    assert!(outcome.route_pending());
    outcome.approved = true;
    assert!(!outcome.route_pending());
    outcome.approved = false;
    outcome.auth_token = Some(String::new());
    assert!(!outcome.route_pending());
}

async fn pair_once(
    transport: &dyn HostTransport,
    target: &TransportTarget,
    client_id: &str,
    client_name: &str,
    mode: &PairMode,
) -> Result<PairOutcome, String> {
    let mut connected = transport.connect(target).await.map_err(|e| e.to_string())?;
    let cert_fingerprint = connected.peer_fingerprint.clone();

    let mut lan_path = None;
    match mode {
        PairMode::Lan(generation, tx) => {
            let c = connected
                .iroh_connection
                .as_ref()
                .ok_or(tr::lan_unverifiable())?;
            if c.remote_id().to_string() != cert_fingerprint
                || target.expected_fingerprint.as_ref() != Some(&cert_fingerprint)
            {
                return Err(tr::lan_identity_changed().into());
            }
            let sa =
                deskpane_iroh::approval::direct(c).ok_or(tr::lan_direct_lost())?;
            let addr = deskpane_iroh::parse_ticket(
                target
                    .address
                    .strip_prefix(deskpane_iroh::PREFIX)
                    .ok_or(tr::rediscover_device())?,
            )?;
            if addr.id != c.remote_id()
                || !addr.ip_addrs().any(|a| *a == sa)
                || !deskpane_iroh::approval::nearby(sa.ip())
            {
                return Err(tr::lan_address_mismatch().into());
            }
            lan_path = Some((c, sa));
            let tag = deskpane_iroh::approval::send(&mut connected.stream, c, client_name).await?;
            tx.send(HostClientEvent::PairWaiting(*generation, tag))
                .await
                .map_err(|_| tr::pairing_cancelled_here())?;
        }
        PairMode::Code(pairing_code) => {
            let clean_code: String = pairing_code
                .trim()
                .chars()
                .filter(|c| *c != '-' && !c.is_whitespace())
                .collect();

            if clean_code.len() != 6 || !clean_code.bytes().all(|b| b.is_ascii_digit()) {
                return Err(tr::enter_six_digits().into());
            }
            let req = WireMessage::v1(MessageBody::PairRequest(PairRequest {
                client_id: connected.client_id(client_id.to_owned()),
                client_name: client_name.to_owned(),
                pairing_code: clean_code,
            }));
            write_message(&mut connected.stream, &req)
                .await
                .map_err(|e| tr::pair_send_failed(&e))?;
        }
    }
    let response =
        tokio::time::timeout(Duration::from_secs(65), read_message(&mut connected.stream));
    let msg = if let Some((conn, addr)) = lan_path {
        tokio::select! {
            biased;
            _ = deskpane_iroh::approval::path_lost(conn, addr) => return Err(tr::lan_path_lost().into()),
            result = response => result,
        }
    } else {
        response.await
    }
    .map_err(|_| tr::pair_confirm_timeout().to_string())?
    .map_err(|e| tr::pair_read_failed(&e))?
    .ok_or_else(|| if target.lan_approval {
        tr::lan_pair_closed_early().to_string()
    } else {
        tr::host_closed_before_paired().to_string()
    })?;

    match msg.body {
        MessageBody::PairResponse(resp) => Ok(PairOutcome {
            approved: resp.approved,
            host_id: if connected.transport_kind == TransportKind::Iroh {
                format!("iroh:{cert_fingerprint}")
            } else if resp.host_id.starts_with(deskpane_iroh::PREFIX) {
                return Err(tr::tls_identity_invalid().into());
            } else {
                resp.host_id
            },
            host_name: resp.host_name,
            auth_token: resp.auth_token,
            cert_fingerprint,
            reason: resp.reason,
        }),
        _ => Err(tr::pair_reply_unexpected().into()),
    }
}

/// Formats a DisplayInfo label: localized display number, then the device name in parentheses.
pub fn format_display_label(index: usize, disp: &DisplayInfo) -> String {
    let clean_name = disp.name.trim_start_matches("\\\\.\\");
    if clean_name.is_empty() {
        tr::display_number(index + 1)
    } else {
        tr::display_number_name(index + 1, clean_name)
    }
}

#[tokio::test]
async fn only_explicit_desktop_waits_for_consent_heartbeats() {
    let pending = WireMessage::v1(MessageBody::Ping(Ping { seq: 0, sent_at_ms: 0 }));
    let denied = WireMessage::v1(MessageBody::Error(deskpane_protocol::ErrorMessage {
        code: deskpane_protocol::ErrorCode::Unauthorized,
        message: "cancelled".into(),
        fatal: true,
    }));
    let mut bytes = Vec::new();
    for msg in [&pending, &pending, &denied] {
        write_message(&mut bytes, msg).await.unwrap();
    }
    for (explicit, expected) in [(true, denied), (false, pending)] {
        let received = desktop_reply(&mut bytes.as_slice(), explicit).await.unwrap().unwrap();
        assert_eq!(received, Some(expected));
    }
}

#[cfg(test)]
pub(crate) mod wire_log;
#[cfg(test)]
mod file_clipboard;

#[cfg(test)]
mod clipboard_limit;

#[cfg(test)]
mod text_grant;

#[cfg(test)]
pub(crate) mod shutdown;
