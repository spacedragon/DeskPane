//! Connection to one Host through its relay. A browser has no UDP sockets, so
//! there is no direct path here. The Host sees an ordinary client.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use deskpane_protocol::{
    encode_frame, framing::read_next, read_message, session_key::END_CODE, write_message, Capabilities, FrameError, Hello,
    MediaDatagramHeader, MediaKind, MessageBody, PairRequest, SessionRequest, WireMessage,
    MAX_UNI_VIDEO_FRAME_BYTES, MEDIA_HEADER_LEN,
};
use futures_util::{stream::FuturesUnordered, StreamExt};
use iroh::{
    endpoint::{presets, Connection, QuicTransportConfig, RecvStream, SendStream},
    Endpoint, RelayMode, SecretKey,
};
use js_sys::{Function, Uint8Array};
use n0_future::time::{sleep_until, timeout, Instant};
use tokio::sync::Notify;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::{
    attempt::Slot,
    failure,
    key::Key,
    order::{patience, Frame, Order},
    outbox::Outbox,
    refused,
};

/// These match `deskpane-iroh`, which needs sockets and cannot be built here.
const ALPN: &[u8] = b"deskpane/control/2";
const DEVICE_PREFIX: &str = "iroh:";
const CONTROL_PRIORITY: i32 = 10;

const RELAY_LIMIT: Duration = Duration::from_secs(10);
const HOST_LIMIT: Duration = Duration::from_secs(12);
const REDEEM_LIMIT: Duration = Duration::from_secs(20);
/// Frames read at the same time. A relay path can hold many at 60 fps.
const READS: usize = 32;

/// Session keys remain memory-only. Each code identity belongs to one Host.
#[wasm_bindgen]
pub struct Client {
    pub(crate) identity: SecretKey,
    pub(crate) key: Key,
    pub(crate) token: RefCell<Option<String>>,
    pub(crate) name: String,
    /// Closing this ends a dial that is still running.
    pub(crate) endpoint: RefCell<Slot<Endpoint>>,
}

pub(crate) fn release(endpoint: Endpoint) {
    spawn_local(async move { endpoint.close().await });
}

async fn reply(recv: &mut RecvStream, max: usize) -> Option<Vec<u8>> {
    let mut head = [0; 4];
    recv.read_exact(&mut head).await.ok()?;
    let length = u32::from_be_bytes(head) as usize;
    if !(1..=max).contains(&length) {
        return None;
    }
    let mut bytes = vec![0; length];
    recv.read_exact(&mut bytes).await.ok()?;
    Some(bytes)
}

// Only read the application close from this authenticated Host connection.
// Never promote a transport diagnostic or an arbitrary peer string to a reason.
fn close_reason(conn: &Connection) -> &'static str {
    match conn.close_reason() {
        Some(iroh::endpoint::ConnectionError::ApplicationClosed(close)) => match close.reason.as_ref() {
            b"taken_over" => "taken_over",
            b"revoked" => "revoked",
            _ => "",
        },
        _ => "",
    }
}

fn rtt(conn: &Connection) -> Option<Duration> {
    let path = conn.paths().iter().find(|p| p.is_selected()).map(|p| p.id())?;
    conn.rtt(path)
}

#[wasm_bindgen]
impl Client {
    /// `name` is what the Host shows for this browser.
    #[wasm_bindgen(constructor)]
    pub fn new(key: &str, name: String) -> Result<Client, JsValue> {
        Ok(Self {
            identity: SecretKey::generate(),
            key: crate::key::parse(key).map_err(refused)?,
            token: RefCell::default(),
            name,
            endpoint: RefCell::default(),
        })
    }

    /// Only a durable acknowledgment permits the page to claim removal
    /// on both sides. Never open a desktop or fall back to a legacy request.
    pub async fn unpair(&self) -> Result<(), JsValue> {
        let token = self.token.borrow().clone().ok_or_else(|| refused("storage"))?;
        let endpoint = self.bind().await?;
        let acknowledged = timeout(HOST_LIMIT, async {
            let conn = self.dial(&endpoint).await.ok()?;
            let (mut tx, mut rx) = conn.open_bi().await.ok()?;
            let body = serde_json::to_vec(&serde_json::json!({
                "version":1, "type":"unpair_browser", "payload":{"auth_token":token}
            })).ok()?;
            tx.write_all(&(body.len() as u32).to_be_bytes()).await.ok()?;
            tx.write_all(&body).await.ok()?;
            let raw: serde_json::Value = serde_json::from_slice(&reply(&mut rx, 512).await?).ok()?;
            (raw["version"] == 1 && raw["type"] == "browser_unpaired").then_some(())
        }).await;
        release(endpoint);
        acknowledged.ok().flatten().ok_or_else(|| refused("unpair_offline"))
    }

    /// Ends the current attempt, if any.
    pub fn abort(&self) {
        if let Some(endpoint) = self.endpoint.borrow_mut().abort() {
            release(endpoint);
        }
    }

    /// Opens a desktop session, or opens it again after the connection was
    /// lost. A Linux Host may first ask someone sitting in front of it, which
    /// `abort` can end. Opening again ends an attempt that is still running.
    pub async fn open(&self, sound: bool, automatic: bool, take_over: bool) -> Result<Session, JsValue> {
        let (attempt, endpoint) = self.begin().await?;
        let session = self.greet(&endpoint, sound, automatic, take_over && !automatic).await;
        // Whoever began a newer attempt has already released this endpoint.
        let Some(endpoint) = self.endpoint.borrow_mut().finish(attempt) else {
            return Err(refused("connection_lost"));
        };
        if session.is_err() {
            release(endpoint);
        }
        session
    }
}

impl Client {
    /// Register the pending dial before it can use this identity. An abort
    /// during binding also prevents a late endpoint from starting a dial.
    pub(crate) async fn begin(&self) -> Result<(u32, Endpoint), JsValue> {
        self.abort();
        let attempt = self.endpoint.borrow().newest();
        let endpoint = self.bind().await?;
        let held = self.endpoint.borrow_mut().hold(attempt, endpoint.clone());
        if let Err(endpoint) = held {
            release(endpoint);
            return Err(refused("connection_lost"));
        }
        Ok((attempt, endpoint))
    }

    pub(crate) async fn bind(&self) -> Result<Endpoint, JsValue> {
        let transport = QuicTransportConfig::builder()
            .datagram_receive_buffer_size(Some(64 * 1024))
            .datagram_send_buffer_size(64 * 1024)
            .build();
        let endpoint = Endpoint::builder(presets::Minimal)
            .transport_config(transport)
            .secret_key(self.identity.clone())
            .relay_mode(RelayMode::custom([self.key.relay.clone()]))
            .bind()
            .await
            .map_err(|_| refused("network_unavailable"))?;
        Ok(endpoint)
    }

    async fn greet(&self, endpoint: &Endpoint, sound: bool, automatic: bool, take_over: bool) -> Result<Session, JsValue> {
        if timeout(RELAY_LIMIT, endpoint.online()).await.is_err() {
            return Err(refused("relay_unreachable"));
        }
        let known = self.token.borrow().clone();
        let token = match known {
            Some(token) => token,
            None => self.redeem(endpoint).await?,
        };
        let conn = self.dial(endpoint).await?;
        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id: self.device_id(),
            client_name: self.name.clone(),
            auth_token: token,
            capabilities: capabilities(sound),
            session: Some(SessionRequest::Desktop),
        }));
        let greeting = async {
            let (mut send, mut recv) = conn.open_bi().await.ok()?;
            let _ = send.set_priority(CONTROL_PRIORITY);
            if self.key.secret.is_some() {
                write_message(&mut send, &hello).await.ok()?;
            } else {
                // The optional extensions are outside the legacy Hello type.
                let mut wire = serde_json::to_value(hello).ok()?;
                wire["payload"]["capabilities"]["guest_takeover"] = true.into();
                wire["payload"]["automatic"] = automatic.into();
                if take_over {
                    wire["payload"]["take_over"] = true.into();
                }
                let data = serde_json::to_vec(&wire).ok()?;
                send.write_all(&(data.len() as u32).to_be_bytes()).await.ok()?;
                send.write_all(&data).await.ok()?;
            }
            loop {
                let bytes = reply(&mut recv, deskpane_protocol::MAX_FRAME_BYTES).await?;
                let message: WireMessage = serde_json::from_slice(&bytes).ok()?;
                message.validate().ok()?;
                match message.body {
                    // Sent while the Host waits for consent. It takes any
                    // answer before `welcome` for a cancellation.
                    MessageBody::Ping(_) => {}
                    body => return Some((send, recv, body, bytes)),
                }
            }
        }
        .await;
        match greeting {
            Some((send, recv, MessageBody::Welcome(welcome), _)) => {
                let welcome = serde_json::to_string(&welcome).expect("a welcome is valid JSON");
                Ok(Session::start(endpoint.clone(), conn, send, recv, welcome))
            }
            Some((.., MessageBody::Error(e), bytes)) => {
                let error = host_error(&e);
                if e.code == deskpane_protocol::ErrorCode::SessionBusy {
                    if let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        let payload = &raw["payload"];
                        if payload["holder"] == "guest" {
                            let name = deskpane_protocol::code::clean_name(payload["name"].as_str().unwrap_or_default());
                            let _ = js_sys::Reflect::set(&error, &"holder".into(), &"guest".into());
                            let _ = js_sys::Reflect::set(&error, &"guestName".into(), &name.into());
                        }
                    }
                }
                Err(error)
            }
            _ => Err(match close_reason(&conn) {
                "revoked" => failure("host", "unauthorized", "deskpane:revoked"),
                "taken_over" => failure("host", "session_busy", "taken_over"),
                _ => refused("connection_lost"),
            }),
        }
    }

    /// QUIC checks that the Host owns the public key in the session key, so a
    /// relay can neither read nor redirect the connection.
    pub(crate) async fn dial(&self, endpoint: &Endpoint) -> Result<Connection, JsValue> {
        match timeout(HOST_LIMIT, endpoint.connect(self.key.host.clone(), ALPN)).await {
            Ok(Ok(conn)) if conn.remote_id() == self.key.host.id => Ok(conn),
            _ => Err(refused("host_unreachable")),
        }
    }

    /// Exchanges the secret for a token that only this identity can use. The
    /// Host repeats its answer to this identity if the first one gets lost.
    async fn redeem(&self, endpoint: &Endpoint) -> Result<String, JsValue> {
        let conn = self.dial(endpoint).await?;
        let request = WireMessage::v1(MessageBody::PairRequest(PairRequest {
            client_id: self.device_id(),
            client_name: self.name.clone(),
            pairing_code: self.key.secret.as_ref().ok_or_else(|| refused("storage"))?.redeem_code(),
        }));
        let reply = timeout(REDEEM_LIMIT, async {
            let (mut send, mut recv) = conn.open_bi().await.ok()?;
            write_message(&mut send, &request).await.ok()?;
            read_message(&mut recv).await.ok()?
        })
        .await;
        conn.close(0u32.into(), b"redeemed");
        match reply.map(|msg| msg.map(|msg| msg.body)) {
            Ok(Some(MessageBody::PairResponse(reply))) => {
                let token = reply.auth_token.filter(|_| reply.approved).ok_or_else(|| refused("key_spent"))?;
                self.token.replace(Some(token.clone()));
                Ok(token)
            }
            Ok(Some(MessageBody::Error(e))) => Err(host_error(&e)),
            Ok(_) => Err(refused("connection_lost")),
            Err(_) => Err(refused("host_timeout")),
        }
    }

    fn device_id(&self) -> String {
        format!("{DEVICE_PREFIX}{}", self.identity.public())
    }
}

fn host_error(e: &deskpane_protocol::ErrorMessage) -> JsValue {
    let code = serde_json::to_value(e.code).ok();
    failure("host", code.as_ref().and_then(|c| c.as_str()).unwrap_or("unknown"), &e.message)
}

/// Only what the page really does. Everything else stays off, so that a Host
/// never offers files, a terminal or its clipboard to a browser session.
fn capabilities(sound: bool) -> Capabilities {
    Capabilities {
        clipboard_text: false,
        video_stream: true,
        webrtc_lan: true,
        webrtc_ice: Some(true),
        audio_stream: sound,
        video_visibility: true,
        desktop_input: true,
        // Turns on adaptation to the path. Repairs that depend on an earlier
        // reference picture are only sent on request, and the page asks for
        // complete key frames.
        hevc_recovery: true,
        video_policy: true,
        adaptive_encoding: true,
        adaptive_encoding_steps: true,
        diagnostic_ids: true,
        control_state: true,
        ..Capabilities::default()
    }
}

struct Shared {
    conn: Connection,
    outbox: RefCell<Outbox>,
    queued: Notify,
    closed: Cell<bool>,
    stopped: Notify,
}

impl Shared {
    fn stop(&self) {
        self.closed.set(true);
        self.stopped.notify_waiters();
        self.queued.notify_one();
    }
}

/// An authenticated desktop session.
#[wasm_bindgen]
pub struct Session {
    endpoint: Endpoint,
    shared: Rc<Shared>,
    welcome: String,
    recv: Cell<Option<RecvStream>>,
}

#[wasm_bindgen]
impl Session {
    /// The `welcome` payload as JSON.
    pub fn welcome(&self) -> String {
        self.welcome.clone()
    }

    /// Starts delivery. The callbacks get `message(json)`,
    /// `video(epoch, seq, key, codec, capture_us, bytes)`, `gap(epoch, why)`,
    /// `audio(stream, seq, bytes)` and once `closed(reason)`.
    pub fn listen(
        &self,
        message: Function,
        video: Function,
        gap: Function,
        audio: Function,
        closed: Function,
    ) {
        let Some(recv) = self.recv.take() else { return };
        let shared = self.shared.clone();
        spawn_local(async move {
            // Listed before the check, so that no stop is missed in between.
            let ended = shared.stopped.notified();
            if !shared.closed.get() {
                tokio::select! {
                    biased;
                    _ = ended => (),
                    _ = control(recv, &message) => (),
                    _ = pictures(&shared.conn, &video, &gap) => (),
                    _ = sound(&shared.conn, &audio) => (),
                }
            }
            shared.stop();
            let reason = close_reason(&shared.conn);
            shared.conn.close(0u32.into(), b"session ended");
            let _ = closed.call1(&JsValue::NULL, &reason.into());
        });
    }

    /// Queues a control message given as `{"type": …, "payload": …}`.
    pub fn send(&self, body: &str) -> Result<(), JsValue> {
        if self.shared.closed.get() {
            return Ok(());
        }
        let msg = parse_outbound(body).map_err(refused)?;
        if !self.shared.outbox.borrow_mut().push(msg) {
            self.shared.stop();
        }
        self.shared.queued.notify_one();
        Ok(())
    }

    /// Round trip through the relay in milliseconds, as QUIC measures it.
    pub fn rtt_ms(&self) -> Option<f64> {
        rtt(&self.shared.conn).map(|d| d.as_secs_f64() * 1000.0)
    }

    /// The Host releases held keys and frees the desktop as soon as this
    /// arrives. If it cannot arrive, the Host does so after its own time limit.
    /// With `end` it also forgets this browser, which then needs a new key.
    pub fn close(&self, end: bool) {
        self.shared.stop();
        let code = if end { END_CODE } else { 0 };
        self.shared.conn.close(code.into(), b"session ended");
        release(self.endpoint.clone());
    }
}

impl Session {
    fn start(endpoint: Endpoint, conn: Connection, send: SendStream, recv: RecvStream, welcome: String) -> Self {
        let shared = Rc::new(Shared {
            conn,
            outbox: RefCell::default(),
            queued: Notify::new(),
            closed: Cell::new(false),
            stopped: Notify::new(),
        });
        spawn_local(write_queued(send, shared.clone()));
        Self { endpoint, shared, welcome, recv: Cell::new(Some(recv)) }
    }
}

async fn write_queued(mut send: SendStream, shared: Rc<Shared>) {
    while !shared.closed.get() {
        let next = shared.outbox.borrow_mut().pop();
        let Some(msg) = next else {
            shared.queued.notified().await;
            continue;
        };
        let written = match encode_frame(&msg) {
            Ok(frame) => send.write_all(&frame).await.is_ok(),
            Err(_) => true,
        };
        if !written {
            shared.stop();
        }
    }
}

async fn control(recv: RecvStream, message: &Function) {
    let mut reader = recv;
    loop {
        let (next, result) = read_next(reader).await;
        reader = next;
        match result {
            Ok(Some(msg)) => {
                let json = serde_json::to_string(&msg.body).expect("a message is valid JSON");
                let _ = message.call1(&JsValue::NULL, &json.into());
            }
            // A message of a newer Host. The frame was read completely.
            Err(FrameError::Json(_) | FrameError::Validation(_)) => {}
            _ => return,
        }
    }
}

enum Read {
    Whole(Frame),
    /// The Host cancelled the frame after its header had arrived.
    Cancelled(u32, u16),
    Nothing,
}

async fn read_frame(mut recv: RecvStream) -> Read {
    let mut head = [0; MEDIA_HEADER_LEN];
    if recv.read_exact(&mut head).await.is_err() {
        return Read::Nothing;
    }
    let Ok(header) = MediaDatagramHeader::decode(&head) else { return Read::Nothing };
    if header.kind != MediaKind::VideoFrameShard {
        return Read::Nothing;
    }
    match recv.read_to_end(MAX_UNI_VIDEO_FRAME_BYTES).await {
        Ok(data) if header.payload_len == 0 || usize::from(header.payload_len) == data.len() => {
            Read::Whole((header, data))
        }
        _ => Read::Cancelled(header.video_epoch().unwrap_or(0), header.frame_seq),
    }
}

async fn pictures(conn: &Connection, video: &Function, gap: &Function) {
    let mut order = Order::default();
    let mut reads = FuturesUnordered::new();
    loop {
        let deadline = order.deadline(patience(rtt(conn)));
        let expired = async {
            match deadline {
                Some(at) => sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let mut lost = None;
        tokio::select! {
            biased;
            Some(read) = reads.next(), if !reads.is_empty() => match read {
                Read::Whole(frame) => {
                    for (h, data) in order.accept(frame, Instant::now()) {
                        let args = js_sys::Array::of5(
                            &h.video_epoch().unwrap_or(0).into(),
                            &h.frame_seq.into(),
                            &h.is_idr().into(),
                            &h.codec_mode.into(),
                            &h.capture_ts_us.into(),
                        );
                        args.push(&Uint8Array::from(data.as_slice()));
                        let _ = video.apply(&JsValue::NULL, &args);
                    }
                }
                Read::Cancelled(epoch, seq) => if order.cancelled(epoch, seq) {
                    lost = Some("cancelled");
                },
                Read::Nothing => {}
            },
            incoming = conn.accept_uni(), if reads.len() < READS => match incoming {
                Ok(recv) => reads.push(read_frame(recv)),
                Err(_) => return,
            },
            _ = expired => {
                order.give_up();
                lost = Some("late");
            }
        }
        if let Some(why) = lost {
            let _ = gap.call2(&JsValue::NULL, &order.epoch().unwrap_or(0).into(), &why.into());
        }
    }
}

async fn sound(conn: &Connection, audio: &Function) {
    while let Ok(packet) = conn.read_datagram().await {
        let Ok((header, data)) = MediaDatagramHeader::decode_packet(&packet) else { continue };
        if header.kind == MediaKind::OpusAudio && header.valid_audio(data.len()) {
            let _ = audio.call3(&JsValue::NULL, &header.stream_id.into(), &header.frame_seq.into(), &Uint8Array::from(data).into());
        }
    }
}

fn parse_outbound(body: &str) -> Result<WireMessage, &'static str> {
    let body: MessageBody = serde_json::from_str(body).map_err(|_| "invalid_message")?;
    let msg = WireMessage::v1(body);
    msg.validate().map_err(|_| "invalid_message")?;
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    #[test]
    fn outbound_serializer_rejects_u16_overflow_and_accepts_valid_audio_controls() {
        let invalid = r#"{"type":"stop_audio_stream","payload":{"stream_id":65536}}"#;
        assert_eq!(parse_outbound(invalid).unwrap_err(), "invalid_message");

        for json in [
            r#"{"type":"start_audio_stream","payload":{"stream_id":65535}}"#,
            r#"{"type":"stop_audio_stream","payload":{"stream_id":65535}}"#,
            r#"{"type":"start_audio_stream","payload":{"stream_id":1}}"#,
        ] {
            let msg = parse_outbound(json).expect("valid audio control message");
            assert!(!encode_frame(&msg).expect("encodes frame").is_empty());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn desktop_early_mute_and_failed_startup_serialize_valid_wire_messages() {
        let desktop_js = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../web/js/desktop.js")
            .canonicalize()
            .expect("desktop.js exists");
        let script = r#"
import { pathToFileURL } from 'node:url';
const { Desktop } = await import(pathToFileURL(process.argv[1]).href);

function runScenario(fn) {
  const sent = [];
  let host;
  const link = {
    route: 'relay',
    welcome: {
      displays: [{ id: 'a', name: 'a', x: 0, y: 0, width: 1920, height: 1080, dpi_scale: 1, is_primary: true }],
      selected_display: null,
      control_enabled: true,
      capabilities: { video_stream: true, video_policy: true, audio_stream: true },
    },
    send: (type, payload) => sent.push(JSON.stringify({ type, payload })),
    listen: (on) => { host = on; },
    rtt: () => 5,
    close: () => {},
  };
  const desktop = new Desktop(link, {
    picture: { accept() {}, stop() {}, lost() {} },
    input: { active: false, epoch: null, allow() {} },
    sound: { format: { codec: 'opus' }, accept() {}, reset() {}, resetStream() {} },
    listening: true,
    codecs: ['h264'],
    control: true,
    policy: { game: false },
    on: { change() {}, ended() {} },
    now: () => 0,
  });
  desktop.start();
  fn(desktop, host);
  desktop.stop();
  return sent;
}

const scenarios = [
  // 1. Mute before first Running, then unmute and receive Running twice.
  runScenario((desktop, host) => {
    desktop.listening = false;
    if (desktop.listening !== false) throw new Error('local mute did not take effect');
    desktop.listening = true;
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
  }),
  // 2. Video startup failure followed by mute, then unmute and Running.
  runScenario((desktop, host) => {
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error', reason: 'boom' } });
    desktop.listening = false;
    if (desktop.listening !== false) throw new Error('local mute did not take effect after video error');
    desktop.listening = true;
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
  }),
  // 3. Audio startup failure followed by mute, then unmute while Running and late stale status.
  runScenario((desktop, host) => {
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
    host.message({ type: 'audio_stream_status', payload: { stream_id: 65535, state: 'error', reason: 'failed' } });
    desktop.listening = false;
    desktop.listening = true;
    host.message({ type: 'audio_stream_status', payload: { stream_id: 65535, state: 'stopped' } });
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
    desktop.listening = false;
  }),
  // 4. Failed display switch stops the old relay stream before clearing its ID; mute stays silent.
  runScenario((desktop, host) => {
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
    host.message({ type: 'display_state', payload: { displays: [{ id: 'b', name: 'b', x: 0, y: 0, width: 1920, height: 1080, dpi_scale: 1, is_primary: true }], selected_display_id: 'b' } });
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'error', reason: 'failed' } });
    desktop.listening = false;
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
  }),
  // 5. Hide stops the old relay stream; delayed resume with mute sends no stop and starts nothing.
  runScenario((desktop, host) => {
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
    desktop.visible = false;
    desktop.visible = true;
    desktop.listening = false;
    host.message({ type: 'video_stream_status', payload: { stream_id: 0, state: 'running' } });
  }),
];
console.log(JSON.stringify(scenarios));
"#;
        let output = Command::new("node")
            .args(["--input-type=module", "-e", script])
            .arg(&desktop_js)
            .output()
            .expect("node runs desktop.js scenario");
        assert!(
            output.status.success(),
            "node failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let scenarios: Vec<Vec<String>> =
            serde_json::from_slice(&output.stdout).expect("valid JSON scenario output");
        assert_eq!(scenarios.len(), 5);

        let parse_audio = |messages: &[String]| -> Vec<(bool, u16)> {
            let mut audio = Vec::new();
            for raw in messages {
                let msg = parse_outbound(raw).unwrap_or_else(|e| panic!("rejected {raw}: {e}"));
                assert!(!encode_frame(&msg).expect("encodes frame").is_empty());
                match msg.body {
                    MessageBody::StartAudioStream(req) => audio.push((true, req.stream_id)),
                    MessageBody::StopAudioStream(req) => audio.push((false, req.stream_id)),
                    _ => {}
                }
            }
            audio
        };

        // Scenario 1: no invalid stop; exactly one start on Running.
        assert_eq!(parse_audio(&scenarios[0]), vec![(true, 65535)]);
        // Scenario 2: no stop after video error; exactly one start on Running.
        assert_eq!(parse_audio(&scenarios[1]), vec![(true, 65535)]);
        // Scenario 3: start 65535 -> failed -> mute sends no stop -> unmute starts 65534 ->
        // late 65535 stopped ignored -> duplicate Running starts nothing -> mute stops 65534.
        assert_eq!(
            parse_audio(&scenarios[2]),
            vec![(true, 65535), (true, 65534), (false, 65534)]
        );
        // Scenario 4: display switch stops 65535 immediately; mute after failed switch sends no extra stop; Running while muted starts nothing.
        assert_eq!(parse_audio(&scenarios[3]), vec![(true, 65535), (false, 65535)]);
        // Scenario 5: hide stops 65535 immediately; mute during delayed resume sends no extra stop; Running while muted starts nothing.
        assert_eq!(parse_audio(&scenarios[4]), vec![(true, 65535), (false, 65535)]);
    }
}
