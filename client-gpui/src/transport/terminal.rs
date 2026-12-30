//! One terminal tab, one connection. Reconnecting dials again, repeats the
//! saved-identity handshake and asks the Host for output after the last chunk
//! this tab received. Input is never kept across connections.

use deskpane_i18n as tr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use deskpane_protocol::{
    Capabilities, ErrorCode, Hello, MessageBody, Ping, SessionRequest, TerminalClose, TerminalExit,
    TerminalInput, TerminalResize, TerminalResume, TerminalWelcome, WireMessage,
    decode_terminal_bytes, encode_terminal_bytes, read_message, write_message,
};
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};

use super::client::shared_runtime;
use super::{ConnectedTransport, HostTransport, TransportError, TransportTarget};
use crate::model::state::TransportKind;
use crate::model::store::PairedHostRecord;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(8);
// Allow the Host's three-second PTY drain and final frame, with transit
// margin inside the MCP control deadline.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(4500);
const INPUT_CHUNK_BYTES: usize = 16 * 1024;
/// Typed or pasted bytes waiting for the network.
pub const MAX_QUEUED_INPUT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalResumeState {
    pub session_id: String,
    pub after_output_seq: u64,
}

#[derive(Debug, Clone)]
pub enum TerminalClientEvent {
    Connecting,
    Ready(TerminalWelcome),
    Output {
        seq: u64,
        bytes: Vec<u8>,
        /// The Host no longer had everything since the last connection.
        truncated: bool,
    },
    Exit(TerminalExit),
    /// The connection is over. `code` is present when the Host refused it.
    Disconnected {
        reason: String,
        code: Option<ErrorCode>,
        retryable: bool,
    },
}

/// Events name the connection attempt they belong to, so one that was queued
/// before a reconnect cannot be mistaken for the new connection's state.
#[derive(Debug, Clone)]
pub struct TerminalEvent {
    pub generation: u64,
    pub event: TerminalClientEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRejected {
    NotConnected,
    TooLarge,
}

/// Outcome of closing a terminal connection with the Host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalCloseOutcome {
    /// The Host sent TerminalExit for the attached shell.
    Confirmed,
    /// Writing `TerminalClose` failed or the transport broke before close
    /// confirmation arrived.
    TransportFailed,
    /// Timed out waiting for the Host to confirm closure.
    TimedOut,
}

/// Optional predicate checked right before writing an outbound terminal frame
/// to the wire. User-originated frames pass `None` and are never dropped;
/// agent-originated frames pass a live authorization guard so revoked or
/// emergency-stopped queued frames are discarded before transmission.
pub type OutboundGuard = Arc<dyn Fn() -> bool + Send + Sync>;

struct OutboundFrame {
    message: WireMessage,
    allow: Option<OutboundGuard>,
}

struct ActiveConnection {
    generation: u64,
    outbound: mpsc::UnboundedSender<OutboundFrame>,
    queued_input: Arc<AtomicUsize>,
    ready: Arc<AtomicBool>,
    /// Ends the shell on the Host, then the connection.
    close: Option<oneshot::Sender<()>>,
    /// Dropping it abandons the connection at once and leaves the shell.
    cancel: oneshot::Sender<()>,
}

pub struct TerminalConnection {
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    transport: Arc<dyn HostTransport>,
    event_tx: Sender<TerminalEvent>,
    active: Mutex<Option<ActiveConnection>>,
    last_done: Mutex<Option<watch::Receiver<Option<TerminalCloseOutcome>>>>,
    last_generation: AtomicU64,
}

impl TerminalConnection {
    pub fn new(
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        transport: Arc<dyn HostTransport>,
    ) -> (Self, Receiver<TerminalEvent>) {
        let record = record.effective_pairing(&client_id).into_owned();
        // Bounded: a busy window slows its own Host shell, not the process.
        let (event_tx, event_rx) = async_channel::bounded(256);
        (
            Self {
                client_id: record.client_id(client_id),
                record,
                client_name,
                transport,
                event_tx,
                active: Mutex::new(None),
                last_done: Mutex::new(None),
                last_generation: AtomicU64::new(0),
            },
            event_rx,
        )
    }

    /// Replaces any current connection.
    pub fn connect(&self, size: (u16, u16), resume: Option<TerminalResumeState>) {
        let generation = self.last_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (outbound, outbound_rx) = mpsc::unbounded_channel();
        let (close, close_rx) = oneshot::channel();
        let (cancel, cancel_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = watch::channel(None);
        let queued_input = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new(AtomicBool::new(false));
        *self.last_done.lock() = Some(done_rx);
        *self.active.lock() = Some(ActiveConnection {
            generation,
            outbound,
            queued_input: queued_input.clone(),
            ready: ready.clone(),
            close: Some(close),
            cancel,
        });
        let attempt = Attempt {
            generation,
            record: self.record.clone(),
            client_id: self.client_id.clone(),
            client_name: self.client_name.clone(),
            transport: self.transport.clone(),
            event_tx: self.event_tx.clone(),
            size,
            resume,
            queued_input,
            ready,
        };
        shared_runtime().spawn(async move {
            let outcome = tokio::select! {
                // First, so that a replaced attempt does nothing further.
                biased;
                _ = cancel_rx => TerminalCloseOutcome::TransportFailed,
                outcome = attempt.run(outbound_rx, close_rx) => outcome,
            };
            let _ = done_tx.send(Some(outcome));
        });
    }

    /// Whether an event is from the connection this tab is using now.
    pub fn is_current(&self, generation: u64) -> bool {
        self.active
            .lock()
            .as_ref()
            .is_some_and(|active| active.generation == generation)
    }

    /// All or nothing: a rejected paste is not sent in part.
    pub fn send_input(&self, bytes: &[u8]) -> Result<(), InputRejected> {
        self.send_input_inner(bytes, None)
    }

    /// Sends input guarded by `allow`, which is re-evaluated right before each
    /// chunk is written to the wire so revoked or stopped agent writes queued
    /// behind backpressure are dropped without affecting user input.
    pub fn send_input_guarded(
        &self,
        bytes: &[u8],
        allow: OutboundGuard,
    ) -> Result<(), InputRejected> {
        self.send_input_inner(bytes, Some(allow))
    }

    fn send_input_inner(
        &self,
        bytes: &[u8],
        allow: Option<OutboundGuard>,
    ) -> Result<(), InputRejected> {
        let guard = self.active.lock();
        let active = guard
            .as_ref()
            .filter(|active| active.ready.load(Ordering::SeqCst))
            .ok_or(InputRejected::NotConnected)?;
        let queued = active.queued_input.load(Ordering::SeqCst);
        if queued + bytes.len() > MAX_QUEUED_INPUT_BYTES {
            return Err(InputRejected::TooLarge);
        }
        active.queued_input.fetch_add(bytes.len(), Ordering::SeqCst);
        for chunk in bytes.chunks(INPUT_CHUNK_BYTES) {
            let message = WireMessage::v1(MessageBody::TerminalInput(TerminalInput {
                data: encode_terminal_bytes(chunk),
            }));
            active
                .outbound
                .send(OutboundFrame {
                    message,
                    allow: allow.clone(),
                })
                .map_err(|_| InputRejected::NotConnected)?;
        }
        Ok(())
    }

    /// Ignored while disconnected. The next connection sends its own size.
    pub fn resize(&self, cols: u16, rows: u16) {
        self.resize_inner(cols, rows, None);
    }

    /// Like `resize`, but drops the queued resize frame before writing to the
    /// wire if `allow()` returns `false`.
    pub fn resize_guarded(&self, cols: u16, rows: u16, allow: OutboundGuard) {
        self.resize_inner(cols, rows, Some(allow));
    }

    fn resize_inner(&self, cols: u16, rows: u16, allow: Option<OutboundGuard>) {
        if let Some(active) = self.active.lock().as_ref()
            && active.ready.load(Ordering::SeqCst)
        {
            let _ = active.outbound.send(OutboundFrame {
                message: WireMessage::v1(MessageBody::TerminalResize(TerminalResize {
                    cols,
                    rows,
                })),
                allow,
            });
        }
    }

    /// Ends the remote shell. Delivery happens in the background.
    pub fn close(&self) {
        let Some(mut active) = self.active.lock().take() else {
            return;
        };
        if let Some(close) = active.close.take() {
            let _ = close.send(());
        }
        shared_runtime().spawn(async move {
            tokio::time::sleep(HANDSHAKE_TIMEOUT + CLOSE_TIMEOUT).await;
            drop(active.cancel);
        });
    }

    /// Waits until the most recent connection attempt has finished tearing down
    /// and reports whether the Host actually confirmed shell closure.
    pub async fn wait_closed(&self) -> TerminalCloseOutcome {
        let done_rx = self.last_done.lock().clone();
        let Some(mut done_rx) = done_rx else {
            return TerminalCloseOutcome::TransportFailed;
        };
        match tokio::time::timeout(CLOSE_TIMEOUT + Duration::from_millis(500), async {
            let _ = done_rx.wait_for(Option::is_some).await;
            *done_rx.borrow()
        })
        .await
        {
            Ok(Some(outcome)) => outcome,
            Ok(None) => TerminalCloseOutcome::TransportFailed,
            Err(_) => TerminalCloseOutcome::TimedOut,
        }
    }

    /// Ends the remote shell and waits for the Host's close outcome.
    pub async fn close_and_wait(&self) -> TerminalCloseOutcome {
        self.close();
        self.wait_closed().await
    }
}

impl Drop for TerminalConnection {
    /// Closing the window drops its tabs without visiting each of them.
    fn drop(&mut self) {
        self.close();
    }
}

enum Failure {
    Lost(String),
    Refused(ErrorCode, String),
    Permanent(String),
}

impl Failure {
    fn into_event(self) -> TerminalClientEvent {
        let (reason, code, retryable) = match self {
            Self::Lost(reason) => (reason, None, true),
            // Dialling again by itself cannot change the Host's answer.
            Self::Refused(code, reason) => (reason, Some(code), false),
            Self::Permanent(reason) => (reason, None, false),
        };
        TerminalClientEvent::Disconnected {
            reason,
            code,
            retryable,
        }
    }
}

struct Attempt {
    generation: u64,
    record: PairedHostRecord,
    client_id: String,
    client_name: String,
    transport: Arc<dyn HostTransport>,
    event_tx: Sender<TerminalEvent>,
    size: (u16, u16),
    resume: Option<TerminalResumeState>,
    queued_input: Arc<AtomicUsize>,
    ready: Arc<AtomicBool>,
}

impl Attempt {
    async fn emit(&self, event: TerminalClientEvent) {
        let _ = self
            .event_tx
            .send(TerminalEvent {
                generation: self.generation,
                event,
            })
            .await;
    }

    async fn run(
        self,
        outbound_rx: mpsc::UnboundedReceiver<OutboundFrame>,
        mut close_rx: oneshot::Receiver<()>,
    ) -> TerminalCloseOutcome {
        self.emit(TerminalClientEvent::Connecting).await;
        let connected = tokio::select! {
            // A cancelled dial cannot confirm exit (especially on resume).
            () = closed(&mut close_rx) => return TerminalCloseOutcome::TransportFailed,
            connected = self.dial() => connected,
        };
        let result = match connected {
            Ok(connected) => self.serve(connected, outbound_rx, close_rx).await,
            Err(failure) => Err(failure),
        };
        self.ready.store(false, Ordering::SeqCst);
        match result {
            Ok(outcome) => outcome,
            Err(failure) => {
                self.emit(failure.into_event()).await;
                TerminalCloseOutcome::TransportFailed
            }
        }
    }

    async fn dial(&self) -> Result<ConnectedTransport, Failure> {
        let mut target = TransportTarget::new(
            self.record.address.clone(),
            self.record.port,
            Some(self.record.cert_fingerprint.clone()),
        );
        target.wanted = true;
        let mut connected = self
            .transport
            .connect(&target)
            .await
            .map_err(|error| match error {
                TransportError::FingerprintMismatch { .. } => {
                    self.transport.identity_changed(&self.record);
                    Failure::Permanent(error.to_string())
                }
                TransportError::Config(_) => {
                    Failure::Permanent(error.to_string())
                }
                _ => Failure::Lost(error.to_string()),
            })?;
        let iroh = connected.transport_kind == TransportKind::Iroh;
        let matches_pairing = !self.record.cert_fingerprint.is_empty()
            && if iroh {
                self.record.host_id == format!("iroh:{}", connected.peer_fingerprint)
            } else {
                !self.record.host_id.starts_with(deskpane_iroh::PREFIX)
            };
        if !matches_pairing {
            self.transport.identity_changed(&self.record);
            return Err(Failure::Permanent(
                tr::terminal_identity_changed().into(),
            ));
        }
        self.transport.watch_close(&self.record, &mut connected);
        Ok(connected)
    }

    async fn serve(
        &self,
        connected: ConnectedTransport,
        outbound_rx: mpsc::UnboundedReceiver<OutboundFrame>,
        mut close_rx: oneshot::Receiver<()>,
    ) -> Result<TerminalCloseOutcome, Failure> {
        let client_id = connected.client_id(self.client_id.clone());
        // The QUIC endpoint has to outlive the stream.
        let ConnectedTransport {
            stream,
            mut endpoint,
            iroh_connection: _connection,
            ..
        } = connected;
        let (mut reader, mut writer) = tokio::io::split(stream);

        let started = Instant::now();
        let welcome = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            self.handshake(client_id, &mut reader, &mut writer),
        )
        .await
        .unwrap_or_else(|_| Err(Failure::Lost(tr::terminal_reply_timeout().into())))?;
        if let Some(guard) = &mut endpoint {
            guard.accepted();
        }
        let session_id = welcome.session_id.clone();
        let last_rx = Mutex::new(Instant::now());
        // read_message may already have consumed part of the next frame when
        // transmit returns. Keep polling this exact future through close.
        let receive = self.receive(&mut reader, &last_rx, &session_id);
        tokio::pin!(receive);
        // A close during the handshake still needs to end the new shell.
        if close_rx.try_recv().is_err() {
            self.transport.pairing_verified(&self.record, started);
            self.ready.store(true, Ordering::SeqCst);
            self.emit(TerminalClientEvent::Ready(welcome)).await;
            let transmit = self.transmit(&mut writer, outbound_rx, close_rx);
            let watchdog = async {
                let mut tick = tokio::time::interval(Duration::from_millis(500));
                loop {
                    tick.tick().await;
                    if last_rx.lock().elapsed() > HEARTBEAT_TIMEOUT {
                        return;
                    }
                }
            };
            tokio::select! {
                result = &mut receive => return result.map(|()| TerminalCloseOutcome::Confirmed),
                result = transmit => result?,
                () = watchdog => return Err(Failure::Lost(tr::terminal_heartbeat_timeout().into())),
            }
        }
        self.ready.store(false, Ordering::SeqCst);
        let close = WireMessage::v1(MessageBody::TerminalClose(TerminalClose {
            reason: "tab_closed".into(),
        }));
        Ok(match tokio::time::timeout(CLOSE_TIMEOUT, async {
            write_message(&mut writer, &close)
                .await
                .map_err(|error| Failure::Lost(tr::terminal_send_failed(&error)))?;
            receive.await
        })
        .await
        {
            Ok(Ok(())) => TerminalCloseOutcome::Confirmed,
            Ok(Err(_)) => TerminalCloseOutcome::TransportFailed,
            Err(_) => TerminalCloseOutcome::TimedOut,
        })
    }

    async fn handshake(
        &self,
        client_id: String,
        reader: &mut (impl AsyncRead + Unpin),
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<TerminalWelcome, Failure> {
        let (cols, rows) = self.size;
        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id,
            client_name: self.client_name.clone(),
            auth_token: self.record.auth_token.clone(),
            capabilities: Capabilities {
                // A pre-terminal Host may interpret this as a desktop Hello.
                keyboard: false,
                mouse_absolute: false,
                mouse_relative: false,
                clipboard_text: false,
                terminal: true,
                diagnostic_ids: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Terminal {
                cols,
                rows,
                resume: self.resume.clone().map(|state| TerminalResume {
                    session_id: state.session_id,
                    after_output_seq: state.after_output_seq,
                }),
            }),
        }));
        write_message(writer, &hello)
            .await
            .map_err(|error| Failure::Lost(tr::terminal_request_failed(&error)))?;
        let outdated =
            || Failure::Permanent(tr::terminal_needs_upgrade().into());
        match read_message(reader).await {
            Ok(Some(message)) => match message.body {
                // A Host that predates terminals ignores the request and
                // answers as if the desktop had been asked for.
                MessageBody::Welcome(welcome) => {
                    let terminal = welcome.terminal.ok_or_else(outdated)?;
                    // Never splice output or carry grants across shells on a
                    // reconnect. A fresh shell must start with a fresh open.
                    if terminal.resumed != self.resume.is_some()
                        || self.resume.as_ref().is_some_and(|resume| {
                            resume.session_id != terminal.session_id
                        })
                    {
                        return Err(Failure::Permanent(tr::terminal_identity_changed().into()));
                    }
                    Ok(terminal)
                }
                MessageBody::Error(error) if error.code == ErrorCode::SessionBusy => {
                    Err(outdated())
                }
                MessageBody::Error(error) => {
                    self.transport.refusal(&self.record, &error);
                    Err(Failure::Refused(error.code, error.message))
                }
                _ => Err(outdated()),
            },
            Ok(None) => Err(Failure::Lost(tr::terminal_closed_handshake().into())),
            Err(error) => Err(Failure::Lost(tr::terminal_read_failed(&error))),
        }
    }

    async fn receive(
        &self,
        reader: &mut (impl AsyncRead + Unpin),
        last_rx: &Mutex<Instant>,
        session_id: &str,
    ) -> Result<(), Failure> {
        loop {
            let message = match read_message(reader).await {
                Ok(Some(message)) => message,
                Ok(None) => return Err(Failure::Lost(tr::terminal_closed_by_host().into())),
                Err(error) => return Err(Failure::Lost(tr::terminal_connection_lost(&error))),
            };
            match message.body {
                MessageBody::TerminalOutput(output) => {
                    if output.session_id != session_id {
                        return Err(Failure::Permanent(tr::terminal_identity_changed().into()));
                    }
                    let bytes = decode_terminal_bytes(&output.data).map_err(Failure::Permanent)?;
                    self.emit(TerminalClientEvent::Output {
                        seq: output.seq,
                        bytes,
                        truncated: output.truncated,
                    })
                    .await;
                }
                MessageBody::TerminalExit(exit) => {
                    if exit.session_id != session_id {
                        return Err(Failure::Permanent(tr::terminal_identity_changed().into()));
                    }
                    self.ready.store(false, Ordering::SeqCst);
                    self.emit(TerminalClientEvent::Exit(exit)).await;
                    return Ok(());
                }
                MessageBody::Error(error) => {
                    self.transport.refusal(&self.record, &error);
                    if error.fatal || !self.ready.load(Ordering::SeqCst) {
                        return Err(Failure::Refused(error.code, error.message));
                    }
                }
                _ => {}
            }
            // After the event is queued, so a slow window is not a dead Host.
            *last_rx.lock() = Instant::now();
        }
    }

    /// Returns without an error once the tab asks for its shell to end.
    async fn transmit(
        &self,
        writer: &mut (impl AsyncWrite + Unpin),
        mut outbound_rx: mpsc::UnboundedReceiver<OutboundFrame>,
        mut close_rx: oneshot::Receiver<()>,
    ) -> Result<(), Failure> {
        let mut ping = tokio::time::interval(Duration::from_secs(2));
        let mut seq = 0u64;
        loop {
            let frame = tokio::select! {
                biased;
                () = closed(&mut close_rx) => return Ok(()),
                _ = ping.tick() => {
                    seq = seq.wrapping_add(1);
                    OutboundFrame {
                        message: WireMessage::v1(MessageBody::Ping(Ping {
                            seq,
                            sent_at_ms: now_epoch_ms(),
                        })),
                        allow: None,
                    }
                }
                frame = outbound_rx.recv() => match frame {
                    Some(frame) => frame,
                    // The tab is gone. close_rx reports that, or cancellation.
                    None => std::future::pending().await,
                },
            };
            let input = match &frame.message.body {
                MessageBody::TerminalInput(input) => {
                    decode_terminal_bytes(&input.data).map_or(0, |bytes| bytes.len())
                }
                _ => 0,
            };
            if let Some(allow) = &frame.allow
                && !allow()
            {
                self.queued_input.fetch_sub(input, Ordering::SeqCst);
                continue;
            }
            write_message(writer, &frame.message)
                .await
                .map_err(|error| Failure::Lost(tr::terminal_send_failed(&error)))?;
            self.queued_input.fetch_sub(input, Ordering::SeqCst);
        }
    }
}

/// Only an explicit request counts. A dropped sender means this attempt was
/// replaced by a reconnect, which must not end the shell it is resuming.
async fn closed(close_rx: &mut oneshot::Receiver<()>) {
    if close_rx.await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}
