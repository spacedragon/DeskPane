//! DeskPane discovery is only a routing hint. QUIC authenticates the key in
//! the ticket, and DeskPane separately requires pairing and a bearer token.
mod com;
mod identity;
pub mod in_flight;
pub mod trace;
use deskpane_protocol::messages::{TraceStage, VideoTrace};
mod interfaces;
pub use interfaces::{lan_address, RtcNetwork, UdpRouteCheck};

/// Read-only Windows comparison of system default vs source-bound UDP routing
/// for an already-selected destination. Sends no packets and changes no policy.
pub fn inspect_udp_route(
    local: std::net::IpAddr,
    if_index: u32,
    dest: std::net::SocketAddr,
) -> Option<UdpRouteCheck> {
    interfaces::inspect_udp_route(local, if_index, dest)
}

/// Private IPv4 for legacy peers. Full ICE may also use physical uplinks.
pub fn rtc_networks(full: bool) -> Vec<RtcNetwork> {
    if loopback_only() {
        return vec![RtcNetwork {
            net: netdev::ipnet::Ipv4Net::new(std::net::Ipv4Addr::LOCALHOST, 32)
                .unwrap()
                .into(),
            index: 0,
            kind: "loopback",
        }];
    }
    interfaces::rtc_networks(full)
}
mod lan;
use bytes::{BufMut, BytesMut};
use deskpane_protocol::{MediaDatagramHeader, MAX_UNI_VIDEO_FRAME_BYTES, MEDIA_HEADER_LEN};
pub use com::keep_com_alive;
pub use identity::load_secret;
pub use in_flight::{DeliveryEvent, InFlightVideoTracker};
use iroh::endpoint::SendDatagramError;
pub use iroh::endpoint::{
    BindError, BindOpts, Connection, QuicTransportConfig, RecvStream, SendStream, VarInt,
};
pub use iroh::{self, Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, Watcher};
pub use iroh_tickets::endpoint::EndpointTicket;
pub use lan::{advertise, browse, mdns, networks, public_routes, LanHost, LanPublisher};
use std::time::{Duration, Instant};

pub mod approval;
/// Set to keep every endpoint of this process on 127.0.0.1, without relays or
/// discovery. Isolated tests use it. It can only narrow what is reachable.
pub const LOOPBACK_VAR: &str = "DESKPANE_LOOPBACK_ONLY";

pub fn loopback_only() -> bool {
    std::env::var_os(LOOPBACK_VAR).is_some_and(|value| value == "1")
}

/// Applies `loopback_only` and the relay choice to an endpoint about to bind. Fails,
/// so that nothing binds, when `keep_com_alive` does.
pub fn confine(
    builder: iroh::endpoint::Builder,
    relay: RelayMode,
    port: u16,
) -> std::io::Result<iroh::endpoint::Builder> {
    confine_after(keep_com_alive, builder, relay, port)
}

fn confine_after(
    keep_com_alive: impl FnOnce() -> std::io::Result<()>,
    builder: iroh::endpoint::Builder,
    relay: RelayMode,
    port: u16,
) -> std::io::Result<iroh::endpoint::Builder> {
    keep_com_alive()?;
    if !loopback_only() {
        return Ok(builder.relay_mode(relay));
    }
    let local = |url: &RelayUrl| url.host_str() == Some("127.0.0.1");
    let relay = match relay {
        // A relay started by the test itself stays on this computer too.
        RelayMode::Custom(map) if map.urls::<Vec<_>>().iter().all(local) => RelayMode::Custom(map),
        _ => RelayMode::Disabled,
    };
    Ok(builder
        .relay_mode(relay)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, port))
        .expect("loopback is a valid address"))
}

pub mod pcm;
pub const ALPN: &[u8] = b"deskpane/control/1";
pub const ALPN_V2: &[u8] = b"deskpane/control/2";
pub const ALPNS: &[&[u8]] = &[ALPN_V2, ALPN];
pub const SERVICE: &str = "deskpane";
pub const PREFIX: &str = "iroh:";
/// Default fixed QUIC UDP port (aligned with DeskPane's default TCP control port).
pub const DEFAULT_QUIC_PORT: u16 = 39450;

/// QUIC application error code used when resetting a stale video uni-stream frame.
pub const VIDEO_FRAME_EXPIRED_RESET_CODE: u32 = 0x10;
/// Higher stream priority for the reliable bidirectional control/input/feedback stream.
pub const CONTROL_STREAM_PRIORITY: i32 = 10;
/// Stream priority for video keyframes (IDR), strictly below control and above normal deltas.
pub const VIDEO_KEYFRAME_STREAM_PRIORITY: i32 = 5;
/// Base stream priority for normal per-frame video delta uni-streams.
pub const VIDEO_STREAM_PRIORITY: i32 = 0;
/// Lowest stream priority for bulk file transfer streams, strictly below video.
pub const FILE_STREAM_PRIORITY: i32 = -10;

/// Returns the QUIC stream priority for a video frame (`IDR > normal delta`).
pub const fn video_frame_stream_priority(is_idr: bool) -> i32 {
    if is_idr {
        VIDEO_KEYFRAME_STREAM_PRIORITY
    } else {
        VIDEO_STREAM_PRIORITY
    }
}

/// Applies the file transfer QUIC priority and incremental scheduling to a bulk stream.
pub fn configure_file_transfer_stream(send: &SendStream) {
    let _ = send.set_priority(FILE_STREAM_PRIORITY);
    let _ = send.set_incremental(true);
}

/// QUIC transport configuration enabling RFC 9221 Unreliable Datagrams for low-latency audio.
/// Video uni-streams opt out of round-robin scheduling per stream (`set_incremental(false)`),
/// so they are sent in FIFO order while higher-priority control preempts video.
pub fn media_transport_config() -> QuicTransportConfig {
    transport_config(None)
}

/// Video sender transport configuration. Leaves ACK frequency updates disabled
/// to avoid instability in the underlying transport library.
pub fn video_sender_transport_config() -> QuicTransportConfig {
    transport_config(None)
}

const DATAGRAM_SEND_BUFFER: usize = 64 * 1024;

/// Bytes of datagrams that still wait here because the path takes no more.
pub fn queued_datagram_bytes(conn: &Connection) -> usize {
    DATAGRAM_SEND_BUFFER.saturating_sub(conn.datagram_send_buffer_space())
}

fn transport_config(ack: Option<iroh::endpoint::AckFrequencyConfig>) -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .ack_frequency_config(ack)
        .datagram_receive_buffer_size(Some(64 * 1024))
        .datagram_send_buffer_size(DATAGRAM_SEND_BUFFER)
        .send_window(4 * 1024 * 1024)
        .build()
}

/// Returns the current smoothed RTT of the active selected path on `conn`, if available.
pub fn selected_path_rtt(conn: &Connection) -> Option<Duration> {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .and_then(|p| conn.rtt(p.id()))
}

/// Packets sent and lost so far on the active selected path of `conn`.
pub fn selected_path_packets(conn: &Connection) -> Option<(u64, u64)> {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .map(|p| p.stats())
        .map(|s| (s.sent_packets, s.lost_packets))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DatagramMediaSendStats {
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub packets_dropped_mtu: u64,
    pub packets_unsupported: u64,
    pub packets_failed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatagramMediaSendOutcome {
    Sent,
    DroppedTooLarge {
        packet_len: usize,
        max_datagram_size: usize,
    },
    Unsupported,
}

/// Sends a single media packet (16-byte `MediaDatagramHeader` + payload) over an `iroh` QUIC
/// Unreliable Datagram (RFC 9221) with zero head-of-line blocking.
pub fn send_media_datagram(
    conn: &Connection,
    header: &MediaDatagramHeader,
    payload: &[u8],
    stats: &mut DatagramMediaSendStats,
) -> Result<DatagramMediaSendOutcome, String> {
    let total_len = MEDIA_HEADER_LEN + payload.len();
    let Some(max_size) = conn.max_datagram_size() else {
        stats.packets_unsupported = stats.packets_unsupported.saturating_add(1);
        return Ok(DatagramMediaSendOutcome::Unsupported);
    };
    if total_len > max_size {
        stats.packets_dropped_mtu = stats.packets_dropped_mtu.saturating_add(1);
        return Ok(DatagramMediaSendOutcome::DroppedTooLarge {
            packet_len: total_len,
            max_datagram_size: max_size,
        });
    }

    let mut buf = BytesMut::with_capacity(total_len);
    buf.put_slice(&header.encode());
    buf.put_slice(payload);

    match conn.send_datagram(buf.freeze()) {
        Ok(()) => {
            stats.packets_sent = stats.packets_sent.saturating_add(1);
            stats.bytes_sent = stats.bytes_sent.saturating_add(total_len as u64);
            Ok(DatagramMediaSendOutcome::Sent)
        }
        Err(SendDatagramError::UnsupportedByPeer | SendDatagramError::Disabled) => {
            stats.packets_unsupported = stats.packets_unsupported.saturating_add(1);
            Ok(DatagramMediaSendOutcome::Unsupported)
        }
        Err(SendDatagramError::TooLarge) => {
            stats.packets_dropped_mtu = stats.packets_dropped_mtu.saturating_add(1);
            Ok(DatagramMediaSendOutcome::DroppedTooLarge {
                packet_len: total_len,
                max_datagram_size: max_size,
            })
        }
        Err(SendDatagramError::ConnectionLost(e)) => {
            stats.packets_failed = stats.packets_failed.saturating_add(1);
            Err(format!("datagram send failed (connection lost): {e}"))
        }
    }
}

/// Receives a single media packet (16-byte `MediaDatagramHeader` + payload) from an `iroh` QUIC
/// Unreliable Datagram.
pub async fn read_media_datagram(
    conn: &Connection,
) -> Result<(MediaDatagramHeader, Vec<u8>), String> {
    let bytes = conn
        .read_datagram()
        .await
        .map_err(|e| format!("read media datagram failed: {e}"))?;
    let (header, payload) =
        MediaDatagramHeader::decode_packet(&bytes).map_err(|e| e.to_string())?;
    Ok((header, payload.to_vec()))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UniMediaSendStats {
    pub last: VideoTrace,
    pub frames_sent: u64,
    pub bytes_sent: u64,
    pub frames_dropped_timeout: u64,
    pub frames_failed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UniMediaSendOutcome {
    Sent,
    DroppedTimeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacedUniSendConfig {
    pub frame_timeout: Duration,
    /// Optional intra-frame chunk pacing rate in bits/sec. `None` writes unpaced.
    pub pacing_bps: Option<u32>,
    /// Maximum slice written per pacing step when `pacing_bps` is active.
    pub chunk_bytes: usize,
}

impl Default for PacedUniSendConfig {
    fn default() -> Self {
        Self {
            frame_timeout: Duration::from_millis(50),
            pacing_bps: None,
            chunk_bytes: 32 * 1024,
        }
    }
}

pub enum TrackedUniSendOutcome {
    Sent {
        stream: SendStream,
        bytes: usize,
        sent_at: Instant,
    },
    DroppedTimeout,
    Cancelled,
}

impl std::fmt::Debug for TrackedUniSendOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sent { bytes, .. } => f
                .debug_struct("Sent")
                .field("bytes", bytes)
                .finish_non_exhaustive(),
            Self::DroppedTimeout => write!(f, "DroppedTimeout"),
            Self::Cancelled => write!(f, "Cancelled"),
        }
    }
}

// Tokio timers can wake a full Windows tick late. At 4 Mbps even a
// modest delta needs many batches and a late wake per batch exhausts
// the frame deadline. Rust's Windows sleep uses a high-resolution
// waitable timer when available. Keep the sleep off the I/O workers,
// and recompute the remaining interval after the blocking queue.
async fn wait_for_batch(due: tokio::time::Instant) {
    #[cfg(windows)]
    if due.saturating_duration_since(tokio::time::Instant::now()) <= Duration::from_millis(16) {
        let deadline = due.into_std();
        if tokio::task::spawn_blocking(move || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                std::thread::sleep(remaining);
            }
        })
        .await
        .is_ok()
        {
            return;
        }
    }
    tokio::time::sleep_until(due).await;
}

// Dropping an unfinished QUIC stream implicitly finishes it. A cancelled
// sender task must instead reset the partial access unit, even during write().
struct PendingWrite(Option<SendStream>);

impl Drop for PendingWrite {
    fn drop(&mut self) {
        if let Some(stream) = &mut self.0 {
            let _ = stream.reset(VarInt::from_u32(VIDEO_FRAME_EXPIRED_RESET_CODE));
        }
    }
}

/// Sends a single encoded media frame over a dedicated QUIC Uni-Stream with optional intra-frame
/// chunked pacing and returns the `finish()`ed `SendStream` so the caller can track peer ACKs
/// and immediately `reset()` it upon `STOP_SENDING`, expiry, or epoch supersession.
pub async fn send_media_uni_frame_tracked(
    conn: &Connection,
    header: &MediaDatagramHeader,
    payload: &[u8],
    config: PacedUniSendConfig,
    mut cancel: Option<&mut tokio::sync::oneshot::Receiver<()>>,
    stats: &mut UniMediaSendStats,
) -> Result<TrackedUniSendOutcome, String> {
    let start = tokio::time::Instant::now();
    let end = start + config.frame_timeout;
    let r = &mut stats.last;
    *r = VideoTrace {
        epoch: header.video_epoch(),
        seq: Some(header.frame_seq),
        bytes: payload.len() as u32,
        deadline_ms: config.frame_timeout.as_millis() as u32,
        ..Default::default()
    };

    let open = match cancel.as_mut() {
        Some(rx) => tokio::select! {
            _ = &mut **rx => {
                r.stage = TraceStage::Superseded;
                r.elapsed_us = start.elapsed().as_micros() as u64;
                return Ok(TrackedUniSendOutcome::Cancelled);
            }
            res = tokio::time::timeout_at(end, conn.open_uni()) => res,
        },
        None => tokio::time::timeout_at(end, conn.open_uni()).await,
    };

    r.open_us = start.elapsed().as_micros() as u64;
    r.elapsed_us = r.open_us;
    let send = match open {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            stats.frames_failed = stats.frames_failed.saturating_add(1);
            r.stage = TraceStage::OpenFailed;
            return Err(format!("open_uni failed: {e}"));
        }
        Err(_) => {
            stats.frames_dropped_timeout = stats.frames_dropped_timeout.saturating_add(1);
            r.stage = TraceStage::OpenTimeout;
            return Ok(TrackedUniSendOutcome::DroppedTimeout);
        }
    };

    let _ = send.set_priority(video_frame_stream_priority(header.is_idr()));
    // Non-incremental streams of equal priority are sent in stream ID order,
    // so frames never split bandwidth round-robin.
    let _ = send.set_incremental(false);
    r.uni = Some(send.id().index());

    let mut pending = PendingWrite(Some(send));
    let send = pending.0.as_mut().unwrap();
    let pace_bps = config.pacing_bps.filter(|&b| b > 0);
    let chunk_max = config.chunk_bytes.max(1024);
    let write_fut = async {
        send.write_all(&header.encode()).await?;
        let mut due = tokio::time::Instant::now();
        while (r.progress as usize) < payload.len() {
            let offset = r.progress as usize;
            let remaining = payload.len() - offset;
            let slice_len = if pace_bps.is_some() {
                remaining.min(chunk_max)
            } else {
                remaining
            };
            let n = send.write(&payload[offset..offset + slice_len]).await?;
            r.progress += n as u32;
            r.last_progress_us = start.elapsed().as_micros() as u64;
            if let Some(bps) = pace_bps {
                if (r.progress as usize) < payload.len() {
                    // Preserve sub-tick timing, but never accumulate burst
                    // credit while blocked by QUIC or a delayed wakeup.
                    let step = Duration::from_secs_f64(n as f64 * 8.0 / f64::from(bps));
                    due = (due + step).max(tokio::time::Instant::now() + step / 2);
                    wait_for_batch(due).await;
                }
            }
        }
        send.finish()?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let result = tokio::select! {
        biased;
        _ = async {
            match cancel {
                Some(rx) => { let _ = rx.await; }
                None => std::future::pending::<()>().await,
            }
        } => None,
        res = tokio::time::timeout_at(end, write_fut) => Some(res),
    };
    let mut send = pending.0.take().unwrap();
    r.elapsed_us = start.elapsed().as_micros() as u64;
    let Some(result) = result else {
        r.stage = TraceStage::Superseded;
        r.reset_sent = send
            .reset(VarInt::from_u32(VIDEO_FRAME_EXPIRED_RESET_CODE))
            .is_ok();
        return Ok(TrackedUniSendOutcome::Cancelled);
    };
    match result {
        Ok(Ok(())) => {
            let total_bytes = MEDIA_HEADER_LEN + payload.len();
            stats.frames_sent = stats.frames_sent.saturating_add(1);
            stats.bytes_sent = stats.bytes_sent.saturating_add(total_bytes as u64);
            Ok(TrackedUniSendOutcome::Sent {
                stream: send,
                bytes: total_bytes,
                sent_at: Instant::now(),
            })
        }
        Ok(Err(e)) => {
            r.stage = if matches!(
                e.downcast_ref::<iroh::endpoint::WriteError>(),
                Some(iroh::endpoint::WriteError::Stopped(_))
            ) {
                TraceStage::PeerStop
            } else {
                TraceStage::WriteFailed
            };
            r.reset_sent = send
                .reset(VarInt::from_u32(VIDEO_FRAME_EXPIRED_RESET_CODE))
                .is_ok();
            stats.frames_failed = stats.frames_failed.saturating_add(1);
            Err(format!("uni video write failed: {e}"))
        }
        Err(_) => {
            r.stage = TraceStage::WriteTimeout;
            r.reset_sent = send
                .reset(VarInt::from_u32(VIDEO_FRAME_EXPIRED_RESET_CODE))
                .is_ok();
            stats.frames_dropped_timeout = stats.frames_dropped_timeout.saturating_add(1);
            Ok(TrackedUniSendOutcome::DroppedTimeout)
        }
    }
}

/// Sends a single encoded media frame over a dedicated QUIC Uni-Stream (M1 video path).
///
/// Prepends the 16-byte `MediaDatagramHeader` before `payload`. If writing exceeds `frame_timeout`,
/// the stream is immediately reset (`reset()`) to drop the stale frame without head-of-line blocking.
pub async fn send_media_uni_frame(
    conn: &Connection,
    header: &MediaDatagramHeader,
    payload: &[u8],
    frame_timeout: Duration,
    stats: &mut UniMediaSendStats,
) -> Result<UniMediaSendOutcome, String> {
    match send_media_uni_frame_tracked(
        conn,
        header,
        payload,
        PacedUniSendConfig {
            frame_timeout,
            pacing_bps: None,
            chunk_bytes: 32 * 1024,
        },
        None,
        stats,
    )
    .await?
    {
        TrackedUniSendOutcome::Sent { .. } => Ok(UniMediaSendOutcome::Sent),
        TrackedUniSendOutcome::DroppedTimeout | TrackedUniSendOutcome::Cancelled => {
            Ok(UniMediaSendOutcome::DroppedTimeout)
        }
    }
}

/// Reads a single media frame (16-byte `MediaDatagramHeader` + payload) from a QUIC Uni-Stream.
pub async fn read_media_uni_frame(
    recv: &mut RecvStream,
) -> Result<(MediaDatagramHeader, Vec<u8>), String> {
    let mut hdr_buf = [0u8; MEDIA_HEADER_LEN];
    recv.read_exact(&mut hdr_buf)
        .await
        .map_err(|e| format!("read media header failed: {e}"))?;
    let header = MediaDatagramHeader::decode(&hdr_buf).map_err(|e| e.to_string())?;
    let payload = recv
        .read_to_end(MAX_UNI_VIDEO_FRAME_BYTES)
        .await
        .map_err(|e| format!("read media payload failed: {e}"))?;
    if header.payload_len != 0 && header.payload_len as usize != payload.len() {
        return Err(format!(
            "media payload length mismatch: header declared {}, got {}",
            header.payload_len,
            payload.len()
        ));
    }
    Ok((header, payload))
}

/// Whether the visitor closed the connection to end a temporary session.
pub fn ended_session(conn: &Connection) -> bool {
    let code = VarInt::from_u32(deskpane_protocol::session_key::END_CODE);
    matches!(conn.close_reason(),
        Some(iroh::endpoint::ConnectionError::ApplicationClosed(close)) if close.error_code == code)
}

pub fn device_id(id: EndpointId) -> String {
    format!("{PREFIX}{id}")
}

pub fn parse_ticket(raw: &str) -> Result<EndpointAddr, String> {
    let raw = raw.trim();
    if raw.len() > 8192 {
        return Err("Ticket too long".into());
    }
    let ticket = raw
        .parse::<EndpointTicket>()
        .map_err(|_| "Invalid Ticket")?;
    let addr = ticket.endpoint_addr();
    if addr.is_empty()
        || addr.addrs.iter().any(|a| !a.is_ip() && !a.is_relay())
        || addr.relay_urls().any(|url| !valid_relay(url))
    {
        return Err("Invalid Ticket routes".into());
    }
    Ok(ticket.into())
}

fn valid_relay(url: &RelayUrl) -> bool {
    matches!(url.scheme(), "https" | "http")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

pub fn relay_mode(option: Option<&str>) -> Result<RelayMode, String> {
    match option {
        Some("off") => Ok(RelayMode::Disabled),
        None => Ok(RelayMode::Default),
        Some(value) => {
            let url = value.parse::<RelayUrl>().map_err(|_| "Invalid relay URL")?;
            if !valid_relay(&url) {
                return Err("Expected an HTTP(S) relay URL without credentials or query".into());
            }
            Ok(RelayMode::custom([url]))
        }
    }
}

#[test]
fn video_transport_config_leaves_ack_frequency_unset() {
    let cfg = format!("{:?}", video_sender_transport_config());
    assert!(
        cfg.contains("ack_frequency_config: None"),
        "expected ACK frequency config to stay unset, got: {cfg}"
    );
}

#[test]
fn ticket_contains_only_public_address() {
    let addr = EndpointAddr::new(SecretKey::generate().public())
        .with_relay_url("https://relay.example.org".parse().unwrap())
        .with_ip_addr("127.0.0.1:12345".parse().unwrap());
    let ticket = EndpointTicket::new(addr.clone()).to_string();
    assert_eq!(parse_ticket(&ticket).unwrap(), addr);
    assert!(parse_ticket("endpoint").is_err());
    assert!(relay_mode(Some("https://name:pass@relay.example.org")).is_err());
    assert!(matches!(relay_mode(Some("off")), Ok(RelayMode::Disabled)));
}

#[tokio::test]
async fn quic_media_datagram_roundtrip() {
    use deskpane_protocol::{MediaKind, BROADCAST_STREAM_ID};
    use iroh::endpoint::presets;

    let server = confine(
        Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .alpns(vec![ALPN_V2.to_vec()]),
        RelayMode::Disabled,
        0,
    )
    .unwrap()
    .bind()
    .await
    .unwrap();
    let client = confine(
        Endpoint::builder(presets::Minimal).transport_config(media_transport_config()),
        RelayMode::Disabled,
        0,
    )
    .unwrap()
    .bind()
    .await
    .unwrap();

    let server_addr = server.addr();
    let accept_task = tokio::spawn(async move {
        let incoming = server.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let res = read_media_datagram(&conn).await.unwrap();
        let pcm = read_media_datagram(&conn).await.unwrap();
        (server, conn, res, pcm)
    });

    let conn = client.connect(server_addr, ALPN_V2).await.unwrap();
    let payload = [0xFCu8, 0xAA, 0xBB, 0xCC, 0xDD];
    let hdr =
        MediaDatagramHeader::audio_opus_datagram(BROADCAST_STREAM_ID, 42, 999_000, payload.len());
    let mut stats = DatagramMediaSendStats::default();
    let outcome = send_media_datagram(&conn, &hdr, &payload, &mut stats).unwrap();
    assert_eq!(outcome, DatagramMediaSendOutcome::Sent);
    assert_eq!(stats.packets_sent, 1);

    let samples:Vec<i16> = (0..480).map(|n| (n as i16).wrapping_mul(-317)).collect();
    let raw:Vec<_> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    let pcm = MediaDatagramHeader::audio_datagram(deskpane_protocol::AudioCodec::PcmS16le,1,43,123,raw.len());
    assert_eq!(send_media_datagram(&conn,&pcm,&raw,&mut stats).unwrap(),DatagramMediaSendOutcome::Sent);
    let (server, _sconn, (rx_hdr, rx_payload), (received,bytes)) = accept_task.await.unwrap();
    assert_eq!(pcm,received);
    assert!(received.valid_audio(bytes.len()));
    assert_eq!(bytes.as_chunks::<2>().0.iter().map(|v|i16::from_le_bytes([v[0],v[1]])).collect::<Vec<_>>(),samples);
    assert_eq!(rx_hdr, hdr);
    assert_eq!(rx_hdr.kind, MediaKind::OpusAudio);
    assert_eq!(rx_payload, payload);

    client.close().await;
    server.close().await;
}
