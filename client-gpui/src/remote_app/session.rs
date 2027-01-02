//! Independent single-application session transport and media lifecycle.
//!
//! Each `RemoteAppSessionHandle` owns its own authenticated connection,
//! allocated `stream_id` (`1..=65534`), isolated video decode slot in `NativeBridge`,
//! isolated per-stream audio player (when process audio isolation is available),
//! and scoped window input (`InputTarget::Window { stream_id }`).
//!
//! Dropping or calling `disconnect()` stops media and releases held input while
//! keeping the remote application running on the Host.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use deskpane_i18n as tr;
use deskpane_protocol::{
    AudioCaptureMode, AudioStreamState, AudioStreamStatus, Capabilities, CaptureTarget,
    ControlState, ErrorCode, Hello, InputEvent, InputEventMessage, InputTarget, KeyCode,
    MessageBody, MouseButton, Ping, ReleaseAllInput, RemoteAppAudioIsolation, RemoteAppFocus,
    RemoteAppLifecycleState, RemoteAppMove, RemoteAppQuit, RemoteAppQuitResult, RemoteAppResize,
    RemoteAppStateUpdate, RemoteAppTarget, RemoteWindowInfo, RequestIdr, SessionRequest,
    StartAudioStream, StartStream, StopAudioStream, StopStream, StreamCursorMode, VideoCodec,
    VideoStreamState, VideoStreamStatus, WireMessage, read_message, write_message,
};
use parking_lot::Mutex;
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};

use super::{RemoteAppError, RemoteAppSessionSummary};
use crate::bridge::NativeBridge;
use crate::model::state::TransportKind;
use crate::model::store::PairedHostRecord;
use crate::transport::client::shared_runtime;
use crate::sync::SharedQpcUnwrapper;
use crate::transport::media::{
    Frame, MediaRoute, NetworkVideoMetrics, WindowAudio, WindowAudioFormat,
    spawn_iroh_stream_media_receiver,
};
use crate::transport::{ConnectedTransport, HostTransport};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(8);
pub(crate) const QUIT_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_OUTBOUND: usize = 128;

/// The `StartStream` for a single-window stream. Non-game (no relative
/// mouse); read-only sessions keep the Host cursor because they send no
/// pointer positions, and legacy Hosts keep it via the capability gate.
fn remote_app_start_stream(
    stream_id: u16,
    window: &RemoteWindowInfo,
    codec_prefs: Vec<VideoCodec>,
    read_only: bool,
    host_supports_local_synced: bool,
) -> StartStream {
    StartStream {
        policy: None,
        stream_id,
        target: CaptureTarget::Window {
            hwnd: window.hwnd,
            pid: window.pid,
            include_popups: true,
        },
        codec_prefs,
        max_width: 0,
        max_height: 0,
        scale_factor: 1.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::default_for(
            false,
            !read_only,
            host_supports_local_synced,
        ),
    }
}

/// One replaceable slot owned by the control loop, independent of the
/// bounded input queue. Only a successful selection advances the sent
/// mode. A reversal before then cancels the pending replacement.
struct WindowCursor {
    sent: Option<StreamCursorMode>,
    pending: Option<(u16, StreamCursorMode)>,
}

impl WindowCursor {
    fn new(read_only: bool, negotiated: bool) -> Self {
        Self {
            sent: negotiated.then(|| StreamCursorMode::default_for(false, !read_only, true)),
            pending: None,
        }
    }

    fn update(&mut self, read_only: bool, closed: bool, stream_id: u16) {
        let desired = StreamCursorMode::default_for(false, !read_only, true);
        self.pending = self.sent.filter(|sent| *sent != desired && !closed).map(|_| (stream_id, desired));
    }

    async fn next_message(&mut self, queue: &mut mpsc::Receiver<WireMessage>) -> Option<WireMessage> {
        if let Some((stream_id, cursor_mode)) = self.pending.take() {
            self.sent = Some(cursor_mode);
            return Some(WireMessage::v1(MessageBody::SetCursorMode { stream_id, cursor_mode }));
        }
        queue.recv().await
    }
}

async fn write_control<W: AsyncWrite + Unpin>(writer: &mut W, msg: &WireMessage) -> Result<(), String> {
    tokio::time::timeout(WRITE_TIMEOUT, write_message(writer, msg)).await
        .map_err(|_| tr::remote_app_write_timeout().to_owned())?
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone)]
pub enum RemoteAppSessionEvent {
    Connecting,
    Ready(RemoteAppSessionSummary),
    StateUpdated(RemoteAppSessionSummary),
    VideoStatus(VideoStreamStatus),
    AudioStatus(AudioStreamStatus),
    Metrics(NetworkVideoMetrics),
    QuitResult(RemoteAppQuitResult),
    Disconnected {
        reason: String,
        code: Option<ErrorCode>,
    },
}

// A stopped GPUI task cannot block the control reader. Keep short bursts
// in order, then collapse pending snapshots of the same type. The wakeup
// carries no payload, so at most one notification is outstanding.
type EventQueue = Arc<Mutex<std::collections::VecDeque<RemoteAppSessionEvent>>>;

pub struct RemoteAppEvents {
    queue: EventQueue,
    wake: Receiver<()>,
}

impl RemoteAppEvents {
    pub(crate) fn push_front(&self, event: RemoteAppSessionEvent) {
        self.queue.lock().push_front(event);
    }

    pub async fn recv(&self) -> Result<RemoteAppSessionEvent, async_channel::RecvError> {
        loop {
            if let Some(event) = self.queue.lock().pop_front() {
                return Ok(event);
            }
            self.wake.recv().await?;
        }
    }
}

struct EventSender {
    queue: EventQueue,
    wake: Sender<()>,
}

impl EventSender {
    fn channel() -> (Self, RemoteAppEvents) {
        let (wake, receiver) = async_channel::bounded(1);
        let queue = EventQueue::default();
        (Self { queue: queue.clone(), wake }, RemoteAppEvents { queue, wake: receiver })
    }

    fn push(&self, event: RemoteAppSessionEvent) -> bool {
        use RemoteAppSessionEvent::*;
        let mut queue = self.queue.lock();
        let terminal = matches!(event, Disconnected { .. });
        if queue.len() >= 32 && matches!(event, StateUpdated(_) | VideoStatus(_) | AudioStatus(_) | Metrics(_)) {
            queue.retain(|old| std::mem::discriminant(old) != std::mem::discriminant(&event));
        }
        // Reserve a final slot for shutdown even during a flood of quit
        // results. Never evict a Ready, quit result or disconnect.
        if !terminal && queue.len() >= 64 {
            return false;
        }
        queue.push_back(event);
        let _ = self.wake.try_send(());
        if terminal {
            self.wake.close();
        }
        true
    }
}

/// Physical modifiers available to the remote application. Command stays local.
#[derive(Clone, Copy, Default)]
pub struct AppModifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
}

fn queue_batch(
    tx: &mpsc::Sender<WireMessage>,
    bodies: impl ExactSizeIterator<Item = MessageBody>,
) -> Result<(), mpsc::error::TrySendError<()>> {
    if bodies.len() == 0 {
        return Ok(());
    }
    // A failed move cannot leave a press aimed at the old cursor position.
    let permits = tx.try_reserve_many(bodies.len())?;
    for (permit, body) in permits.zip(bodies) {
        permit.send(WireMessage::v1(body));
    }
    Ok(())
}

struct SessionRuntimeState {
    summary: RemoteAppSessionSummary,
    connected: bool,
    input_negotiated: bool,
    // Snapshots invalidate our estimate of what the Host holds. They do
    // not acknowledge more recent key-downs still in flight.
    modifiers: AppModifiers,
    owed_key_ups: AppModifiers,
    audio_requested: bool,
    /// Whether audio was eligible at initial negotiation. A later loss
    /// clears `audio_requested`; returning to Available must renegotiate.
    audio_eligible: bool,
    audio: WindowAudio,
    terminal: Option<RemoteAppSessionEvent>,
    video_epoch: Option<u32>,
    missing_epoch: bool,
    video_codec: Option<VideoCodec>,
    video_width: u32,
    video_height: u32,
    metrics: NetworkVideoMetrics,
    outbound: Option<mpsc::Sender<WireMessage>>,
    cancel: Option<oneshot::Sender<()>>,
    pending_quit: Option<oneshot::Sender<Result<RemoteAppQuitResult, RemoteAppError>>>,
}

pub struct RemoteAppSessionHandle {
    local_id: String,
    host_id: String,
    host_name: String,
    stream_id: u16,
    bridge: Arc<NativeBridge>,
    input_seq: AtomicU64,
    audio_ready: Arc<tokio::sync::Notify>,
    disconnected: AtomicBool,
    state: Mutex<SessionRuntimeState>,
    event_tx: EventSender,
    media_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RemoteAppSessionHandle {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        local_id: String,
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        target: RemoteAppTarget,
        stream_id: u16,
        transport: Arc<dyn HostTransport>,
        bridge: Arc<NativeBridge>,
        on_close: Box<dyn FnOnce() + Send>,
    ) -> (Arc<Self>, RemoteAppEvents) {
        let (event_tx, event_rx) = EventSender::channel();
        // Friendly placeholder until Welcome: never surface a raw
        // `app:` / `win:` id as the window title if the connection fails.
        let placeholder_title = tr::remote_apps_title().to_string();
        let placeholder_window = RemoteWindowInfo {
            window_id: match &target {
                RemoteAppTarget::Attach { window_id } => window_id.clone(),
                RemoteAppTarget::Launch { .. } => String::new(),
            },
            hwnd: 0,
            pid: 0,
            app_id: match &target {
                RemoteAppTarget::Launch { app_id } => Some(app_id.clone()),
                RemoteAppTarget::Attach { .. } => None,
            },
            app_name: placeholder_title.clone(),
            title: placeholder_title,
            x: 0,
            y: 0,
            width: 960,
            height: 640,
            dpi_scale: 1.0,
            minimized: false,
            elevated: false,
            protected: false,
            attachable: true,
            unavailable_reason: None,
            composite_rect: None,
        };
        let summary = RemoteAppSessionSummary {
            session_id: local_id.clone(),
            host_id: record.host_id.clone(),
            host_name: record.host_name.clone(),
            stream_id,
            window: placeholder_window,
            lifecycle: RemoteAppLifecycleState::Launching,
            audio_isolation: RemoteAppAudioIsolation::Unavailable {
                reason: tr::app_audio_unsupported().into(),
            },
            audio_active: false,
            audio_packets_delivered: 0,
            audio_error: None,
            audio_muted: false,
            read_only: false,
            focused: false,
            disabled_features: Vec::new(),
            status_reason: None,
        };

        let (outbound_tx, outbound_rx) = mpsc::channel(MAX_OUTBOUND);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let handle = Arc::new(Self {
            local_id: local_id.clone(),
            host_id: record.host_id.clone(),
            host_name: record.host_name.clone(),
            stream_id,
            bridge,
            input_seq: AtomicU64::new(0),
            audio_ready: Arc::default(),
            disconnected: AtomicBool::new(false),
            state: Mutex::new(SessionRuntimeState {
                summary,
                connected: false,
                input_negotiated: false,
                modifiers: AppModifiers::default(),
                owed_key_ups: AppModifiers::default(),
                audio_requested: false,
                audio_eligible: false,
                audio: WindowAudio::default(),
                terminal: None,
                video_epoch: None,
                missing_epoch: false,
                video_codec: None,
                video_width: 0,
                video_height: 0,
                metrics: NetworkVideoMetrics::default(),
                outbound: Some(outbound_tx),
                cancel: Some(cancel_tx),
                pending_quit: None,
            }),
            event_tx,
            media_task: Mutex::new(None),
        });

        let runner = handle.clone();
        shared_runtime().spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_rx => {}
                () = runner.run_connection(record, client_id, client_name, target, transport, outbound_rx) => {}
            }
            runner.disconnect();
            // Cancellation drops serve_stream at any await. Join the receiver
            // before closing a decoder or releasing its local slot for reuse.
            let media = runner.media_task.lock().take();
            if let Some(task) = media {
                task.abort();
                let _ = task.await;
            }
            runner.cleanup_media();
            on_close();
            // This is the sole terminal event producer, including cancellation,
            // a failed write, EOF and a fatal Host error. A saturated metrics
            // channel must never strand the view or delay slot cleanup.
            let terminal = runner.state.lock().terminal.take().unwrap_or_else(|| {
                RemoteAppSessionEvent::Disconnected {
                    reason: tr::disconnected().into(),
                    code: None,
                }
            });
            runner.event_tx.push(terminal);
        });

        (handle, event_rx)
    }

    pub fn session_id(&self) -> &str {
        &self.local_id
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn host_name(&self) -> &str {
        &self.host_name
    }

    pub fn stream_id(&self) -> u16 {
        self.stream_id
    }

    pub fn summary(&self) -> RemoteAppSessionSummary {
        self.state.lock().summary.clone()
    }

    pub fn video_dimensions(&self) -> (u32, u32) {
        let st = self.state.lock();
        if st.video_width > 0 && st.video_height > 0 {
            (st.video_width, st.video_height)
        } else {
            let rect = st.summary.window.effective_rect();
            (rect.width, rect.height)
        }
    }

    pub fn is_connected(&self) -> bool {
        !self.disconnected.load(Ordering::Acquire) && self.state.lock().connected
    }

    /// Terminal disconnect (runner finished / `disconnect()` called).
    /// Unlike `is_connected`, this stays false during setup before
    /// Welcome, so background loops must use it for stop decisions.
    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    fn decoded<T>(&self, st: &SessionRuntimeState, read: impl FnOnce(&crate::bridge::IncomingFrame) -> T) -> Option<T> {
        if !st.connected || self.disconnected.load(Ordering::Acquire)
            || st.summary.lifecycle != RemoteAppLifecycleState::Active {
            return None;
        }
        let epoch = st.video_epoch?;
        let slot = self.bridge.shared().slot_for(self.stream_id);
        let slot = slot.lock();
        // The network frame tag survives asynchronous VideoToolbox decode.
        // An old run may finish after Running, or a new keyframe may beat
        // its control message. Only read the announced epoch from the bounded
        // queue and leave concurrent epochs untouched.
        slot.pending.iter().rev().find(|frame|
            frame.sequence >> 63 != 0 && (frame.sequence >> 16) as u32 == epoch
        ).map(read)
    }

    pub(crate) fn with_current_frame<T>(&self, read: impl FnOnce(&crate::bridge::IncomingFrame) -> T) -> Option<T> {
        self.decoded(&self.state.lock(), read)
    }

    pub fn video_running(&self) -> bool {
        self.with_current_frame(|_| ()).is_some()
    }

    pub(crate) fn current_epoch(&self) -> Option<u32> {
        self.state.lock().video_epoch
    }

    pub fn bridge(&self) -> &Arc<NativeBridge> {
        &self.bridge
    }

    fn send_wire(&self, body: MessageBody) -> Result<(), RemoteAppError> {
        let mut st = self.state.lock();
        if matches!(body, MessageBody::ReleaseAllInput(_)
            | MessageBody::ControlState(ControlState { active: false, .. }))
        {
            st.modifiers = AppModifiers::default();
            st.owed_key_ups = AppModifiers::default();
        }
        self.enqueue(st, std::iter::once(body))
    }

    fn enqueue(
        &self,
        mut guard: parking_lot::MutexGuard<'_, SessionRuntimeState>,
        bodies: impl ExactSizeIterator<Item = MessageBody>,
    ) -> Result<(), RemoteAppError> {
        if self.disconnected.load(Ordering::Acquire) || !guard.connected {
            return Err(RemoteAppError::NotConnected);
        }
        let tx = guard.outbound.as_ref().ok_or(RemoteAppError::NotConnected)?;
        match queue_batch(tx, bodies) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(RemoteAppError::NotConnected),
            Err(mpsc::error::TrySendError::Full(_)) => {
                guard.terminal.get_or_insert(RemoteAppSessionEvent::Disconnected {
                    reason: tr::remote_app_input_backlog().into(),
                    code: None,
                });
                drop(guard);
                self.disconnect();
                Err(RemoteAppError::Transport(tr::remote_app_input_backlog().into()))
            }
        }
    }

    /// Bind a gesture to the image used for hit testing. Check the epoch,
    /// assign sequence numbers and queue all events under the same state lock.
    pub fn send_frame_input<const N: usize>(
        &self,
        displayed_epoch: u32,
        events: [InputEvent; N],
    ) -> Result<(), RemoteAppError> {
        self.send_modified_input(displayed_epoch, None, events)
    }

    pub fn send_modified_input<const N: usize>(
        &self,
        displayed_epoch: u32,
        modifiers: Option<AppModifiers>,
        events: [InputEvent; N],
    ) -> Result<(), RemoteAppError> {
        let mut guard = self.state.lock();
        if guard.summary.read_only || guard.video_epoch != Some(displayed_epoch)
            || self.decoded(&guard, |_| ()).is_none()
        {
            return Err(RemoteAppError::Unavailable(tr::app_capture_failed().into()));
        }
        let stream_id = guard.summary.stream_id;
        // Host release and the next GPUI event may both precede delivery
        // of a coalesced UI notification. Reconcile inside the same lock
        // that processes Host transitions, then reserve the whole shortcut.
        let mut batch = Vec::with_capacity(N + 3);
        if let Some(next) = modifiers {
            let held = guard.modifiers;
            let owed = guard.owed_key_ups;
            for (key, assumed, pending, pressed) in [
                (KeyCode::ShiftLeft, held.shift, owed.shift, next.shift),
                (KeyCode::ControlLeft, held.control, owed.control, next.control),
                (KeyCode::AltLeft, held.alt, owed.alt, next.alt),
            ] {
                // An old loss of focus may arrive after a newer press.
                // Redundant releases are ignored by the Host.
                if (pressed && !assumed) || (!pressed && pending) {
                    batch.push(InputEvent::Key { key, pressed, repeat: false });
                }
            }
            guard.owed_key_ups = next;
            guard.modifiers = next;
        }
        batch.extend(events);
        let bodies = batch.into_iter().map(|event| MessageBody::InputEvent(InputEventMessage {
            seq: self.input_seq.fetch_add(1, Ordering::Relaxed) + 1,
            event,
            video_epoch: Some(displayed_epoch),
            target: InputTarget::Window { stream_id },
        }));
        self.enqueue(guard, bodies)
    }

    fn send_current_input<const N: usize>(&self, events: [InputEvent; N]) -> Result<(), RemoteAppError> {
        let epoch = self.current_epoch().ok_or_else(||
            RemoteAppError::Unavailable(tr::app_capture_failed().into()))?;
        self.send_frame_input(epoch, events)
    }

    pub fn validate_target(&self, expected_window_id: &str) -> Result<u16, RemoteAppError> {
        let st = self.state.lock();
        if !st.connected || self.disconnected.load(Ordering::Acquire) {
            return Err(RemoteAppError::NotConnected);
        }
        if st.summary.window.window_id != expected_window_id {
            return Err(RemoteAppError::TargetMismatch);
        }
        if st.summary.lifecycle != RemoteAppLifecycleState::Active {
            return Err(RemoteAppError::Unavailable(
                st.summary
                    .status_reason
                    .clone()
                    .unwrap_or_else(|| tr::app_capture_failed().into()),
            ));
        }
        Ok(st.summary.stream_id)
    }

    pub fn send_mouse_move(&self, norm_x: f64, norm_y: f64) -> Result<(), RemoteAppError> {
        self.send_current_input([InputEvent::MouseMoveAbs {
            x: norm_x.clamp(0.0, 1.0), y: norm_y.clamp(0.0, 1.0),
        }])
    }

    pub fn send_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), RemoteAppError> {
        self.send_current_input([InputEvent::MouseButton { button, pressed }])
    }

    pub(super) fn send_button_at(&self, x: f64, y: f64, button: MouseButton, pressed: bool) -> Result<(), RemoteAppError> {
        self.send_current_input([
            InputEvent::MouseMoveAbs { x: x.clamp(0.0, 1.0), y: y.clamp(0.0, 1.0) },
            InputEvent::MouseButton { button, pressed },
        ])
    }

    pub fn send_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), RemoteAppError> {
        self.send_current_input([InputEvent::MouseWheel { delta_x, delta_y }])
    }

    pub fn send_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), RemoteAppError> {
        self.send_current_input([InputEvent::Key { key, pressed, repeat }])
    }

    pub fn release_all_input(&self, reason: impl Into<String>) {
        let _ = self.send_wire(MessageBody::ReleaseAllInput(ReleaseAllInput {
            reason: reason.into(),
        }));
    }

    pub fn set_control_active(&self, active: bool, reason: impl Into<String>) {
        let _ = self.send_wire(MessageBody::ControlState(ControlState {
            active,
            reason: reason.into(),
            text_control_epoch: None,
        }));
    }

    pub fn focus(&self, restore: bool) -> Result<(), RemoteAppError> {
        let stream_id = {
            let st = self.state.lock();
            if !st.connected || st.summary.read_only {
                return Err(RemoteAppError::NotConnected);
            }
            st.summary.stream_id
        };
        self.send_wire(MessageBody::RemoteAppFocus(RemoteAppFocus {
            stream_id,
            restore,
        }))
    }

    pub fn resize(&self, width: u32, height: u32) -> Result<(), RemoteAppError> {
        let w = width.clamp(
            deskpane_protocol::REMOTE_APP_MIN_WIDTH,
            deskpane_protocol::REMOTE_APP_MAX_WIDTH,
        );
        let h = height.clamp(
            deskpane_protocol::REMOTE_APP_MIN_HEIGHT,
            deskpane_protocol::REMOTE_APP_MAX_HEIGHT,
        );
        let stream_id = self.state.lock().summary.stream_id;
        self.send_wire(MessageBody::RemoteAppResize(RemoteAppResize {
            stream_id,
            width: w,
            height: h,
        }))
    }

    pub fn move_window(&self, x: i32, y: i32) -> Result<(), RemoteAppError> {
        let stream_id = self.state.lock().summary.stream_id;
        self.send_wire(MessageBody::RemoteAppMove(RemoteAppMove { stream_id, x, y }))
    }

    pub(crate) fn request_keyframe(&self, epoch: u32) {
        let stream_id = self.state.lock().summary.stream_id;
        let _ = self.send_wire(MessageBody::RequestIdr(RequestIdr {
            epoch: (epoch != 0).then_some(epoch),
            decoded_ltr: None,
            stream_id,
            reason: "remote_app_gap".into(),
        }));
    }

    pub fn request_takeover(&self) -> Result<(), RemoteAppError> {
        self.send_wire(MessageBody::RemoteAppTakeover)
    }

    pub fn set_audio_muted(&self, muted: bool) {
        self.state.lock().summary.audio_muted = muted;
        self.bridge.set_stream_audio_muted(self.stream_id, muted);
    }

    pub(crate) fn quit_pending(&self) -> bool {
        self.state.lock().pending_quit.is_some()
    }

    fn begin_quit(
        &self,
        confirm: bool,
    ) -> Result<oneshot::Receiver<Result<RemoteAppQuitResult, RemoteAppError>>, RemoteAppError> {
        if !confirm {
            return Err(RemoteAppError::QuitUnconfirmed);
        }
        let mut st = self.state.lock();
        if !st.connected {
            return Err(RemoteAppError::NotConnected);
        }
        if st.pending_quit.is_some() {
            return Err(RemoteAppError::QuitPending);
        }
        let (tx, rx) = oneshot::channel();
        let stream_id = st.summary.stream_id;
        st.pending_quit = Some(tx);
        self.enqueue(st, std::iter::once(MessageBody::RemoteAppQuit(RemoteAppQuit {
            stream_id,
            confirm: true,
        })))?;
        Ok(rx)
    }

    /// Ask the Host to close this window. The UI receives the reply as an event.
    pub fn request_quit(&self, confirm: bool) -> Result<(), RemoteAppError> {
        self.begin_quit(confirm).map(drop)
    }

    /// Quit results have no request ID. A timeout or cancelled waiter leaves
    /// the slot occupied until its reply arrives or the connection ends.
    pub async fn request_quit_wait(
        &self,
        confirm: bool,
    ) -> Result<RemoteAppQuitResult, RemoteAppError> {
        let rx = self.begin_quit(confirm)?;
        tokio::time::timeout(QUIT_TIMEOUT, rx)
            .await
            .map_err(|_| RemoteAppError::Transport(tr::remote_app_quit_unknown().into()))?
            .map_err(|_| RemoteAppError::NotConnected)?
    }

    /// Disconnects this local session and closes media while keeping the remote application running.
    pub fn disconnect(&self) {
        if self.disconnected.swap(true, Ordering::AcqRel) {
            return;
        }
        let (outbound, cancel, pending_quit) = {
            let mut st = self.state.lock();
            st.connected = false;
            st.video_epoch = None;
            st.summary.audio_active = false;
            (st.outbound.take(), st.cancel.take(), st.pending_quit.take())
        };
        if let Some(tx) = outbound {
            let stream_id = self.state.lock().summary.stream_id;
            let _ = tx.try_send(WireMessage::v1(MessageBody::ReleaseAllInput(
                ReleaseAllInput {
                    reason: "disconnect".into(),
                },
            )));
            let _ = tx.try_send(WireMessage::v1(MessageBody::StopStream(StopStream {
                stream_id,
            })));
            let _ = tx.try_send(WireMessage::v1(MessageBody::StopAudioStream(
                StopAudioStream { stream_id },
            )));
        }
        if let Some(pq) = pending_quit {
            let _ = pq.send(Err(RemoteAppError::NotConnected));
        }
        if let Some(cancel) = cancel {
            let _ = cancel.send(());
        }
    }

    fn cleanup_media(&self) {
        self.bridge.close_network_video(self.stream_id);
        self.bridge.stop_stream_audio(self.stream_id);
    }

    fn emit(&self, ev: RemoteAppSessionEvent) {
        if matches!(ev, RemoteAppSessionEvent::Disconnected { .. }) {
            self.state.lock().terminal.get_or_insert(ev);
        } else if !self.event_tx.push(ev) {
            self.state.lock().terminal.get_or_insert(RemoteAppSessionEvent::Disconnected {
                reason: tr::disconnected().into(),
                code: None,
            });
        }
    }

    async fn run_connection(
        self: &Arc<Self>,
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        target: RemoteAppTarget,
        transport: Arc<dyn HostTransport>,
        outbound_rx: mpsc::Receiver<WireMessage>,
    ) {
        self.emit(RemoteAppSessionEvent::Connecting);
        let record = record.effective_pairing(&client_id);
        let connected = match super::connect_paired(&record, transport.as_ref(), HANDSHAKE_TIMEOUT).await {
            Ok(c) => c,
            Err(error) => {
                self.emit(RemoteAppSessionEvent::Disconnected {
                    reason: error.to_string(),
                    code: matches!(error, RemoteAppError::Restricted(_)).then_some(ErrorCode::Unauthorized),
                });
                return;
            }
        };
        let iroh = connected.transport_kind == TransportKind::Iroh;
        let eff_client_id = connected.client_id(record.client_id(client_id));
        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id: eff_client_id,
            client_name,
            auth_token: record.auth_token.clone(),
            capabilities: Capabilities {
                keyboard: true,
                mouse_absolute: true,
                mouse_relative: false,
                clipboard_text: false,
                video_stream: iroh,
                audio_stream: iroh,
                pcm_s16le: false,
                gpui_bt601_surface: cfg!(target_os = "macos"),
                video_policy: iroh,
                diagnostic_ids: true,
                control_state: true,
                remote_apps: true,
                remote_app_audio: iroh,
                // Without this, the Host answers `local_synced_cursor`
                // false and the window stream keeps the double cursor.
                // The Host gates this on video being available.
                local_synced_cursor: true,
                ..Default::default()
            },
            session: Some(SessionRequest::RemoteApp {
                target,
                stream_id: Some(self.stream_id),
            }),
        }));

        self.serve_stream(connected, hello, outbound_rx, &record, transport.as_ref()).await;
        // A write or EOF may have overtaken a refusal. Recheck without
        // asserting that the pairing has been revoked.
        let lost = {
            let st = self.state.lock();
            st.summary.lifecycle != RemoteAppLifecycleState::Closed
                && matches!(st.terminal, Some(RemoteAppSessionEvent::Disconnected { code: None, .. }))
        };
        if lost && !self.disconnected.load(Ordering::Acquire) {
            transport.recheck_pairing(&record);
        }
    }

    async fn serve_stream(
        self: &Arc<Self>,
        mut connected: ConnectedTransport,
        hello: WireMessage,
        mut outbound_rx: mpsc::Receiver<WireMessage>,
        record: &PairedHostRecord,
        transport: &dyn HostTransport,
    ) {
        let stream = &mut connected.stream;
        let iroh_conn = connected.iroh_connection.take();
        let started = Instant::now();
        if write_control(stream, &hello).await.is_err() {
            self.emit(RemoteAppSessionEvent::Disconnected {
                reason: "failed to send remote app handshake".into(),
                code: None,
            });
            return;
        }

        let welcome_msg = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_message(stream)).await
        {
            Ok(Ok(Some(msg))) => msg,
            Ok(Ok(None)) => {
                self.emit(RemoteAppSessionEvent::Disconnected {
                    reason: "Host closed connection during remote app open".into(),
                    code: None,
                });
                return;
            }
            Ok(Err(e)) => {
                self.emit(RemoteAppSessionEvent::Disconnected {
                    reason: e.to_string(),
                    code: None,
                });
                return;
            }
            Err(_) => {
                self.emit(RemoteAppSessionEvent::Disconnected {
                    reason: tr::app_launch_timeout().into(),
                    code: Some(ErrorCode::RemoteAppLaunchFailed),
                });
                return;
            }
        };

        let welcome = match welcome_msg.body {
            MessageBody::Welcome(w) => w,
            MessageBody::Error(err) => {
                transport.refusal(record, &err);
                self.emit(RemoteAppSessionEvent::Disconnected {
                    reason: super::handshake_error(&err),
                    code: Some(err.code),
                });
                return;
            }
            _ => {
                self.emit(RemoteAppSessionEvent::Disconnected {
                    reason: tr::app_unsupported_host().into(),
                    code: Some(ErrorCode::RemoteAppUnavailable),
                });
                return;
            }
        };

        let Some(remote_app) = welcome.remote_app.filter(|_| welcome.capabilities.remote_apps) else {
            self.emit(RemoteAppSessionEvent::Disconnected {
                reason: tr::app_unsupported_host().into(),
                code: Some(ErrorCode::RemoteAppUnavailable),
            });
            return;
        };

        let assigned_stream_id = remote_app.stream_id;
        let target_matches = match &hello.body {
            MessageBody::Hello(request) => match &request.session {
                Some(SessionRequest::RemoteApp { target: RemoteAppTarget::Attach { window_id }, .. }) =>
                    *window_id == remote_app.window.window_id,
                Some(SessionRequest::RemoteApp { target: RemoteAppTarget::Launch { .. }, .. }) => true,
                _ => false,
            },
            _ => false,
        };
        if !target_matches || remote_app.session_id != welcome.session_id
            || deskpane_protocol::validate_remote_app_stream_id(assigned_stream_id).is_err()
            || remote_app.window.hwnd == 0 || remote_app.window.pid == 0
        {
            self.emit(RemoteAppSessionEvent::Disconnected {
                reason: RemoteAppError::TargetMismatch.to_string(),
                code: Some(ErrorCode::InvalidMessage),
            });
            return;
        }
        if let Some(endpoint) = &mut connected.endpoint {
            endpoint.accepted();
        }
        transport.pairing_verified(record, started);
        let bound_pid = remote_app.window.pid;
        let can_video = iroh_conn.is_some() && welcome.capabilities.video_stream;
        let can_audio = can_video
            && welcome.capabilities.audio_stream
            && welcome.capabilities.remote_app_audio
            && matches!(
                remote_app.audio_isolation,
                RemoteAppAudioIsolation::Available { pid } if pid == bound_pid
            );

        let ready_summary = {
            let mut st = self.state.lock();
            st.connected = true;
            st.summary.stream_id = assigned_stream_id;
            st.summary.window = remote_app.window.clone();
            st.summary.lifecycle = if remote_app.window.minimized {
                RemoteAppLifecycleState::Minimized
            } else {
                RemoteAppLifecycleState::Active
            };
            st.summary.audio_isolation = remote_app.audio_isolation.clone();
            st.summary.disabled_features = remote_app.disabled_features.clone();
            st.input_negotiated = welcome.capabilities.keyboard && welcome.capabilities.mouse_absolute;
            st.summary.read_only = remote_app.read_only || !st.input_negotiated;
            st.audio_requested = can_audio;
            st.audio_eligible = can_audio;
            if !can_audio && matches!(st.summary.audio_isolation, RemoteAppAudioIsolation::Available { .. }) {
                st.summary.audio_error = Some(tr::app_audio_unsupported().into());
            }
            st.summary.focused = false;
            if !can_video {
                st.summary.status_reason = Some(tr::app_capture_failed().into());
            }
            st.summary.clone()
        };

        let initial_read_only = ready_summary.read_only;
        let mut cursor = WindowCursor::new(
            initial_read_only,
            can_video && welcome.capabilities.local_synced_cursor,
        );
        self.emit(RemoteAppSessionEvent::Ready(ready_summary));

        // Open isolated video decoder slot + spawn QUIC media receiver for this stream_id.
        if let Some(conn) = iroh_conn {
            if can_video {
                let codec = self
                    .bridge
                    .supported_codecs()
                    .first()
                    .copied()
                    .unwrap_or(VideoCodec::Hevc);
                let label = format!("{} — {}", remote_app.window.app_name, self.host_name);
                if self.bridge.open_network_video(self.stream_id, codec, Some(&label)).is_err() {
                    self.emit(RemoteAppSessionEvent::Disconnected {
                        reason: tr::app_capture_failed().into(),
                        code: Some(ErrorCode::RemoteAppUnavailable),
                    });
                    return;
                }

                let weak = Arc::downgrade(self);
                let on_need_idr: Arc<dyn Fn(u32) + Send + Sync> = {
                    let weak = weak.clone();
                    Arc::new(move |epoch| {
                        if let Some(this) = weak.upgrade() {
                            this.request_keyframe(epoch);
                        }
                    })
                };
                let on_metrics: Arc<dyn Fn(u16, NetworkVideoMetrics) + Send + Sync> = {
                    let weak = weak.clone();
                    Arc::new(move |_sid, metrics| {
                        if let Some(this) = weak.upgrade() {
                            this.state.lock().metrics = metrics;
                            this.event_tx.push(RemoteAppSessionEvent::Metrics(metrics));
                        }
                    })
                };
                let on_trace: Arc<dyn Fn(Vec<deskpane_protocol::messages::VideoTrace>) + Send + Sync> =
                    Arc::new(|_| {});
                let is_current = {
                    let weak = weak.clone();
                    move || weak.upgrade().is_some_and(|t| t.is_connected())
                };
                *self.media_task.lock() = Some(spawn_iroh_stream_media_receiver(
                    MediaRoute::Window {
                        wire_id: assigned_stream_id,
                        slot: self.stream_id,
                        audio_ready: self.audio_ready.clone(),
                        audio: Box::new(move |packet, qpc| {
                            weak.upgrade()?.receive_audio(packet, qpc)
                        }),
                    },
                    conn,
                    self.bridge.clone(),
                    on_need_idr,
                    on_metrics,
                    on_trace,
                    is_current,
                ));

                // Request native single-window capture on the Host.
                let start_video = WireMessage::v1(MessageBody::StartStream(remote_app_start_stream(
                    assigned_stream_id,
                    &remote_app.window,
                    self.bridge.supported_codecs(),
                    initial_read_only,
                    welcome.capabilities.local_synced_cursor,
                )));
                if let Err(e) = write_control(stream, &start_video).await {
                    self.emit(RemoteAppSessionEvent::Disconnected { reason: e.to_string(), code: None });
                    return;
                }
            }

            if can_audio {
                let start_audio = WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
                    stream_id: assigned_stream_id,
                    capture_mode: AudioCaptureMode::ProcessLoopback { pid: bound_pid },
                    ..Default::default()
                }));
                if let Err(e) = write_control(stream, &start_audio).await {
                    self.emit(RemoteAppSessionEvent::Disconnected { reason: e.to_string(), code: None });
                    return;
                }
            }
        }

        let (reader, mut writer) = tokio::io::split(stream);
        let next = deskpane_protocol::framing::read_next(reader);
        tokio::pin!(next);

        let heartbeat_ms = u64::from(welcome.heartbeat_interval_ms.max(1000));
        let mut ping_interval = tokio::time::interval(Duration::from_millis(heartbeat_ms));
        let mut ping_seq: u64 = 0;
        let mut last_rx = Instant::now();

        loop {
            tokio::select! {
                maybe_out = cursor.next_message(&mut outbound_rx) => {
                    let Some(msg) = maybe_out else { break };
                    if let Err(e) = write_control(&mut writer, &msg).await {
                        self.emit(RemoteAppSessionEvent::Disconnected { reason: e.to_string(), code: None });
                        break;
                    }
                }
                _ = ping_interval.tick() => {
                    if last_rx.elapsed() > HEARTBEAT_TIMEOUT.max(Duration::from_millis(u64::from(welcome.heartbeat_timeout_ms))) {
                        self.emit(RemoteAppSessionEvent::Disconnected {
                            reason: "heartbeat timed out".into(),
                            code: None,
                        });
                        break;
                    }
                    ping_seq = ping_seq.wrapping_add(1);
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let ping = WireMessage::v1(MessageBody::Ping(Ping {
                        seq: ping_seq,
                        sent_at_ms: now_ms,
                    }));
                    if let Err(e) = write_control(&mut writer, &ping).await {
                        self.emit(RemoteAppSessionEvent::Disconnected { reason: e.to_string(), code: None });
                        break;
                    }
                }
                (reader, incoming) = &mut next => {
                    next.set(deskpane_protocol::framing::read_next(reader));
                    match incoming {
                        Ok(Some(wire)) => {
                            last_rx = Instant::now();
                            if let MessageBody::Error(err) = &wire.body {
                                transport.refusal(record, err);
                            }
                            self.handle_host_message(wire.body, &mut cursor);
                            if self.state.lock().terminal.is_some() {
                                break;
                            }
                        }
                        Ok(None) => {
                            let closed = self.state.lock().summary.lifecycle == RemoteAppLifecycleState::Closed;
                            self.emit(RemoteAppSessionEvent::Disconnected {
                                reason: if closed { tr::app_window_closed() } else { tr::disconnected() }.into(),
                                code: None,
                            });
                            break;
                        }
                        Err(e) => {
                            self.emit(RemoteAppSessionEvent::Disconnected {
                                reason: e.to_string(),
                                code: None,
                            });
                            break;
                        }
                    }
                }
            }
        }

        self.state.lock().connected = false;
    }

    fn handle_host_message(&self, body: MessageBody, cursor: &mut WindowCursor) {
        match body {
            MessageBody::Pong(_) => {}
            MessageBody::RemoteAppState(update) => {
                {
                    let st = self.state.lock();
                    let bound = &st.summary.window;
                    if update.stream_id != st.summary.stream_id || update.window.as_ref().is_some_and(|w|
                        w.window_id != bound.window_id || w.hwnd != bound.hwnd || w.pid != bound.pid)
                    {
                        return;
                    }
                }
                let updated = self.apply_state_update(update);
                let closed = updated.lifecycle == RemoteAppLifecycleState::Closed;
                cursor.update(updated.read_only, closed, updated.stream_id);
                if closed {
                    self.bridge.stop_stream_audio(self.stream_id);
                }
                self.emit(RemoteAppSessionEvent::StateUpdated(updated));
            }
            MessageBody::VideoStreamStatus(status) if status.stream_id == self.summary().stream_id => {
                {
                    let mut st = self.state.lock();
                    let previous = st.video_epoch;
                    st.video_epoch = if status.state == VideoStreamState::Running {
                        status.window_epoch.filter(|epoch| *epoch != 0)
                    } else {
                        None
                    };
                    if previous != st.video_epoch || st.video_epoch.is_none() {
                        st.modifiers = AppModifiers::default();
                    }
                    if let Some(c) = status.codec {
                        st.video_codec = Some(c);
                    }
                    if let (Some(w), Some(h)) = (status.width, status.height) {
                        st.video_width = w;
                        st.video_height = h;
                    }
                    if status.state == VideoStreamState::Running {
                        st.missing_epoch = st.video_epoch.is_none();
                    }
                    if st.missing_epoch {
                        st.summary.status_reason = Some(tr::remote_app_epoch_required().into());
                    } else if let Some(reason) = &status.reason {
                        st.summary.status_reason = Some(tr::peer_message(reason).to_string());
                    } else if status.state == VideoStreamState::Running {
                        st.summary.status_reason = None;
                    }
                }
                // Opening again here would discard an IDR that beat the
                // control stream to the decoder. Each AU carries its codec.
                self.emit(RemoteAppSessionEvent::VideoStatus(status));
            }
            MessageBody::AudioStreamStatus(status) if status.stream_id == self.summary().stream_id => {
                // Unsupported can precede the window update. Retire the
                // codec and its player under the packet-delivery lock.
                {
                    let mut st = self.state.lock();
                    let eligible = st.connected && st.audio_requested && matches!(st.summary.audio_isolation,
                        RemoteAppAudioIsolation::Available { pid } if pid == st.summary.window.pid);
                    let mut running = status.state == AudioStreamState::Running && eligible && status.codec.is_some();
                    let mut reuse = false;
                    if running {
                        let format = WindowAudioFormat {
                            pcm: status.codec == Some(deskpane_protocol::AudioCodec::PcmS16le),
                            sample_rate: status.sample_rate.unwrap_or(48_000),
                            channels: status.channels.unwrap_or(2),
                            frame_duration_ms: status.frame_duration_ms.unwrap_or(5),
                        };
                        // Starting another player stops the previous one,
                        // including any early notification it has buffered.
                        reuse = st.audio.confirm(status.stream_id, format, status.first_seq);
                        if !reuse {
                            running = self.bridge.start_stream_audio(
                                format.pcm, self.stream_id, format.sample_rate,
                                format.channels, format.frame_duration_ms,
                            ).is_ok();
                            self.bridge.set_stream_audio_muted(self.stream_id, st.summary.audio_muted);
                        }
                    } else {
                        self.bridge.stop_stream_audio(self.stream_id);
                    }
                    st.summary.audio_active &= reuse;
                    // Starting and Running describe playback, not who owns
                    // the process. Only Welcome and RemoteAppState can attest
                    // that the bound PID is still isolated.
                    st.summary.audio_error = match status.state {
                        AudioStreamState::Starting if eligible => None,
                        AudioStreamState::Running if running => None,
                        _ => Some(status.reason.as_deref().map(|r| tr::peer_message(r).to_string())
                            .unwrap_or_else(|| tr::app_audio_unsupported().into())),
                    };
                    if eligible && status.state == AudioStreamState::Starting {
                        st.audio.starting();
                    } else if !running {
                        st.audio_requested = false;
                        st.audio = WindowAudio::default();
                    }
                    // Publish Running before waking the receiver, even when
                    // a datagram is already waiting for the state lock.
                    if !self.event_tx.push(RemoteAppSessionEvent::AudioStatus(status)) {
                        st.terminal.get_or_insert(RemoteAppSessionEvent::Disconnected {
                            reason: tr::disconnected().into(),
                            code: None,
                        });
                    }
                    if running {
                        self.audio_ready.notify_one();
                    }
                }
            }
            MessageBody::RemoteAppQuitResult(res) if res.stream_id == self.summary().stream_id => {
                let Some(tx) = self.state.lock().pending_quit.take() else { return };
                let _ = tx.send(Ok(res.clone()));
                self.emit(RemoteAppSessionEvent::QuitResult(res));
            }
            MessageBody::Error(err) => {
                let reason = tr::peer_message(&err.message).to_string();
                if err.fatal {
                    self.emit(RemoteAppSessionEvent::Disconnected {
                        reason,
                        code: Some(err.code),
                    });
                } else {
                    let mut st = self.state.lock();
                    if !st.missing_epoch {
                        st.summary.status_reason = Some(reason);
                    }
                }
            }
            _ => {}
        }
    }

    fn receive_audio(&self, packet: Option<Frame>, qpc: &SharedQpcUnwrapper) -> Option<Instant> {
        let mut st = self.state.lock();
        if !st.connected || !st.audio_requested {
            return None;
        }
        let (frames, deadline) = st.audio.drain(packet, Instant::now());
        for (header, payload) in frames {
            let pcm = header.kind == deskpane_protocol::MediaKind::PcmAudio;
            let ts = qpc.unwrap(header.capture_ts_us).unwrap_or(0);
            self.deliver_audio(&mut st, pcm, header.frame_seq, ts, &payload);
        }
        deadline
    }

    fn deliver_audio(&self, st: &mut SessionRuntimeState, pcm: bool, seq: u16, timestamp: u64, payload: &[u8]) {
        // Announce active playback only once a matching packet has reached
        // this window's native player. Never route to the desktop player.
        let delivered = match self.bridge.push_stream_audio_packet(
            pcm, self.stream_id, seq, timestamp, payload,
        ) {
            // The player ignores duplicates and out-of-order packets.
            // They neither prove playback nor interrupt an active stream.
            Ok(0) => return,
            Ok(frames) => frames > 0,
            Err(_) => false,
        };
        if delivered {
            st.summary.audio_packets_delivered = st.summary.audio_packets_delivered.saturating_add(1);
        }
        if delivered != st.summary.audio_active {
            st.summary.audio_active = delivered;
            self.event_tx.push(RemoteAppSessionEvent::StateUpdated(st.summary.clone()));
        }
    }

    pub fn can_retry_audio(&self) -> bool {
        let st = self.state.lock();
        !self.is_disconnected() && st.can_request_audio()
    }

    /// Only a return to isolation or an explicit retry may restart a failed
    /// stream. The Host checks isolation again before starting capture.
    pub fn retry_audio(&self) {
        self.request_audio(self.state.lock());
    }

    fn request_audio(&self, mut st: parking_lot::MutexGuard<'_, SessionRuntimeState>) {
        if !st.can_request_audio() {
            return;
        }
        st.audio = WindowAudio::default();
        st.audio_requested = true;
        let request = MessageBody::StartAudioStream(StartAudioStream {
            stream_id: st.summary.stream_id,
            capture_mode: AudioCaptureMode::ProcessLoopback { pid: st.summary.window.pid },
            ..Default::default()
        });
        let _ = self.enqueue(st, std::iter::once(request));
    }

    fn apply_state_update(&self, update: RemoteAppStateUpdate) -> RemoteAppSessionSummary {
        let mut st = self.state.lock();
        let read_only = update.read_only || !st.input_negotiated;
        // Welcome omits focus. The first positive confirmation can follow
        // accepted key-downs. A loss invalidates assumed holds but never
        // cancels the matching releases.
        if read_only || !update.focused || update.state != RemoteAppLifecycleState::Active {
            st.modifiers = AppModifiers::default();
        }
        st.summary.lifecycle = update.state;
        if update.state != RemoteAppLifecycleState::Active {
            // Media can outrun the control stream. Retire only the displayed
            // run: a static window's next IDR may already be in the bounded
            // decoder queue. decoded() requires Active and a matching Running.
            if let Some(retired) = st.video_epoch.take() {
                self.bridge.shared().slot_for(self.stream_id).lock().pending
                    .retain(|frame| (frame.sequence >> 16) as u32 != retired);
            }
        }
        if let Some(win) = update.window {
            st.summary.window = win;
        }
        let isolation_changed = st.summary.audio_isolation != update.audio_isolation;
        st.summary.audio_isolation = update.audio_isolation;
        if !matches!(
            st.summary.audio_isolation,
            RemoteAppAudioIsolation::Available { pid } if pid == st.summary.window.pid
        ) {
            st.audio_requested = false;
            st.audio = WindowAudio::default();
            st.summary.audio_active = false;
            self.bridge.stop_stream_audio(self.stream_id);
        }
        st.summary.read_only = read_only;
        st.summary.focused = update.focused;
        st.summary.status_reason = if st.missing_epoch {
            Some(tr::remote_app_epoch_required().into())
        } else {
            update.reason.map(|r| tr::peer_message(&r).to_string())
        };
        let summary = st.summary.clone();
        if isolation_changed {
            self.request_audio(st);
        }
        summary
    }
}

impl SessionRuntimeState {
    fn can_request_audio(&self) -> bool {
        self.summary.lifecycle != RemoteAppLifecycleState::Closed
            && should_renegotiate_audio(
                self.audio_eligible,
                self.connected,
                self.audio_requested,
                &self.summary.audio_isolation,
                self.summary.window.pid,
            )
    }
}

fn should_renegotiate_audio(
    audio_eligible: bool,
    connected: bool,
    audio_requested: bool,
    isolation: &RemoteAppAudioIsolation,
    pid: u32,
) -> bool {
    audio_eligible
        && connected
        && !audio_requested
        && matches!(isolation, RemoteAppAudioIsolation::Available { pid: p } if *p == pid)
}

impl Drop for RemoteAppSessionHandle {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_window() -> RemoteWindowInfo {
        RemoteWindowInfo {
            window_id: "win:1".into(),
            hwnd: 0x1234,
            pid: 42,
            app_id: Some("app".into()),
            app_name: "App".into(),
            title: "App".into(),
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
    fn window_stream_cursor_tracks_read_only_in_both_directions() {
        // Controlling on a capable Host: client-rendered cursor.
        assert_eq!(
            remote_app_start_stream(7, &test_window(), vec![], false, true).cursor_mode,
            StreamCursorMode::LocalSynced
        );
        // Losing control: Host cursor must reappear in the frame.
        assert_eq!(
            remote_app_start_stream(7, &test_window(), vec![], true, true).cursor_mode,
            StreamCursorMode::RemoteOnly
        );
        // Gaining control again returns to the client-rendered cursor.
        assert_eq!(
            remote_app_start_stream(7, &test_window(), vec![], false, true).cursor_mode,
            StreamCursorMode::LocalSynced
        );
        // Legacy Host: never send LocalSynced, in either direction.
        for read_only in [false, true] {
            assert_eq!(
                remote_app_start_stream(7, &test_window(), vec![], read_only, false).cursor_mode,
                StreamCursorMode::RemoteOnly
            );
        }
        let req = remote_app_start_stream(7, &test_window(), vec![VideoCodec::Hevc], false, true);
        assert_eq!(
            req.target,
            CaptureTarget::Window { hwnd: 0x1234, pid: 42, include_popups: true }
        );
        assert_eq!(req.stream_id, 7);
    }

    #[tokio::test]
    async fn window_cursor_survives_a_full_queue_and_coalesces_reversals() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(WireMessage::v1(MessageBody::RemoteAppTakeover)).unwrap();
        let update = |cursor: &mut WindowCursor, read_only| {
            cursor.update(read_only, false, 7);
        };
        let mut cursor = WindowCursor::new(false, true);
        update(&mut cursor, true);
        update(&mut cursor, false);
        assert!(cursor.pending.is_none());
        for read_only in [true, false] {
            update(&mut cursor, read_only);
            assert_eq!(tx.capacity(), 0);
            let MessageBody::SetCursorMode { stream_id, cursor_mode } = cursor.next_message(&mut rx).await.unwrap().body
            else { panic!("expected replacement before queued input") };
            assert_eq!(stream_id, 7);
            assert_eq!(cursor_mode, if read_only {
                StreamCursorMode::RemoteOnly
            } else {
                StreamCursorMode::LocalSynced
            });
            update(&mut cursor, read_only);
            assert!(cursor.pending.is_none());
        }
        update(&mut cursor, true);
        cursor.update(true, true, 7);
        assert!(matches!(cursor.next_message(&mut rx).await.unwrap().body, MessageBody::RemoteAppTakeover));
        let mut legacy = WindowCursor::new(true, false);
        update(&mut legacy, false);
        assert!(legacy.pending.is_none());
    }

    #[test]
    fn audio_renegotiation_requires_eligibility_connection_and_available_isolation() {
        let avail = RemoteAppAudioIsolation::Available { pid: 4100 };
        let other = RemoteAppAudioIsolation::Available { pid: 9999 };
        let down = RemoteAppAudioIsolation::Unavailable {
            reason: "deskpane:app_window_unavailable".into(),
        };
        assert!(should_renegotiate_audio(true, true, false, &avail, 4100));
        assert!(!should_renegotiate_audio(false, true, false, &avail, 4100));
        assert!(!should_renegotiate_audio(true, false, false, &avail, 4100));
        assert!(!should_renegotiate_audio(true, true, true, &avail, 4100));
        assert!(!should_renegotiate_audio(true, true, false, &other, 4100));
        assert!(!should_renegotiate_audio(true, true, false, &down, 4100));
    }

#[test]
    fn one_free_slot_cannot_accept_half_of_a_click() {
        let (tx, mut rx) = mpsc::channel(2);
        tx.try_send(WireMessage::v1(MessageBody::RemoteAppTakeover)).unwrap();
        let click = [
            InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            InputEvent::MouseButton { button: MouseButton::Left, pressed: true },
        ].into_iter().map(|event| MessageBody::InputEvent(InputEventMessage {
            seq: 1, event, video_epoch: Some(7), target: InputTarget::Window { stream_id: 1 },
        }));
        assert_eq!(tx.capacity(), 1);
        assert!(matches!(queue_batch(&tx, click), Err(mpsc::error::TrySendError::Full(()))));
        assert!(matches!(rx.try_recv().unwrap().body, MessageBody::RemoteAppTakeover));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn stalled_critical_events_leave_room_for_exactly_one_disconnect() {
        let (tx, rx) = EventSender::channel();
        for i in 0..=64 {
            let event = RemoteAppSessionEvent::QuitResult(RemoteAppQuitResult {
                stream_id: 1,
                accepted: false,
                closed: false,
                reason: Some(i.to_string()),
            });
            assert_eq!(tx.push(event), i < 64);
        }
        assert!(tx.push(RemoteAppSessionEvent::Disconnected {
            reason: "closed".into(),
            code: None,
        }));
        for i in 0..64 {
            let RemoteAppSessionEvent::QuitResult(result) = rx.recv().await.unwrap() else { panic!() };
            assert_eq!(result.reason, Some(i.to_string()));
        }
        assert!(matches!(rx.recv().await.unwrap(), RemoteAppSessionEvent::Disconnected { .. }));
        assert!(rx.recv().await.is_err());
    }
}
