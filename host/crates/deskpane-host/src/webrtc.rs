//! One optional media path owned by one authenticated temporary desktop.
//! No standalone listener, signalling service, saved credentials or TURN.
pub(crate) mod ice;
mod stats;
use stats::Stats;
use std::sync::atomic::Ordering::Relaxed;
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use deskpane_protocol::{MessageBody, WireMessage};
use str0m::{
    change::SdpOffer,
    channel::{ChannelId, Reliability},
    format::Codec,
    media::{Frequency, MediaKind, MediaTime, Mid},
    net::{Protocol, Receive},
    Candidate, Event, Input, Output, Rtc,
};
use tokio::{net::UdpSocket, sync::mpsc, task::JoinHandle};
use tracing::instrument::WithSubscriber;

pub(crate) enum Sample {
    Candidate(String),
    Video {
        generation: Option<deskpane_media_win::pipeline::CaptureGeneration>,
        epoch: u32,
        seq: u16,
        key: bool,
        data: Vec<u8>,
    },
    Audio {
        samples: u64,
        data: Vec<u8>,
    },
}

pub(crate) type Sink = mpsc::Sender<Sample>;

pub(crate) struct Peer {
    withdrawn: Arc<tokio::sync::Notify>,
    stats: Arc<Stats>,
    reason: &'static str,
    pub media: Sink,
    incoming: mpsc::Receiver<WireMessage>,
    deferred: Option<WireMessage>,
    candidates: usize,
    task: JoinHandle<Option<()>>,
}

impl Peer {
    pub(crate) fn completion(&self) -> tokio::task::AbortHandle {
        self.task.abort_handle()
    }

    pub fn candidate(&mut self, line: String) {
        if self.candidates < 8 {
            self.candidates += 1;
            let _ = self.media.try_send(Sample::Candidate(line));
        }
    }

    pub async fn guard_write<T>(&self, write: impl std::future::Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            output = write => Some(output),
            _ = self.withdrawn.notified() => None,
            _ = tokio::time::sleep(Duration::from_secs(2)) => None,
        }
    }

    pub fn defer(&mut self, msg: WireMessage) {
        debug_assert!(self.deferred.is_none());
        self.deferred = Some(msg);
    }

    pub fn report(&self) {
        self.stats.report("progress");
    }
    pub fn applied(&self) {
        self.stats.counts.lock().unwrap().input_applied += 1;
    }
    pub fn stopped(&mut self, reason: &str) {
        self.reason = match reason {
            "timeout" => "browser_negotiation_timeout",
            "picture" => "first_picture_timeout",
            "stalled" => "presentation_timeout",
            "pong" => "browser_pong_timeout",
            "channel" => "channel",
            "connection" => "connection",
            "audio" => "audio",
            "playback" => "playback",
            "answer" => "answer",
            "hidden" => "hidden",
            "display" => "display",
            "paused" => "paused",
            "revoked" => "revoked",
            "closed" => "closed",
            _ => "other",
        };
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
        self.stats.report(self.reason);
    }
}

pub(crate) async fn receive(peer: &mut Option<Peer>) -> WireMessage {
    let Some(peer) = peer else {
        return std::future::pending().await;
    };
    // A failed channel may still have pending presses. Discard the entire
    // backlog and send the session through its release barrier.
    let next = match peer.deferred.take() {
        Some(msg) => Some(msg),
        None => peer.incoming.recv().await,
    };
    next.filter(|_| !peer.incoming.is_closed())
        .unwrap_or_else(|| {
            WireMessage::v1(MessageBody::RtcStop {
                reason: "closed".into(),
            })
        })
}

pub(crate) async fn accept(
    sdp: &str,
    id: &str,
    session: &str,
    runtime: &crate::session::HostRuntime,
    connection: deskpane_iroh::Connection,
    full: bool,
) -> Option<(Peer, String)> {
    // Keep third-party diagnostics (including descriptions and ICE addresses)
    // out of the application's logs, even at trace level.
    let changes = runtime.control_tx.subscribe();
    let id = id.to_owned();
    let revoked = async move {
        tokio::select! {
            _ = connection.closed() => (),
            _ = revoked_by_host(changes, &id) => (),
        }
    };
    let stun = runtime.stun_server();
    negotiate(sdp, session, revoked, full, stun)
        .with_subscriber(tracing::Dispatch::none())
        .await
}

// The session can be blocked writing iroh. Stop RTP independently.
async fn revoked_by_host(
    mut changes: tokio::sync::broadcast::Receiver<crate::session::HostControlCommand>,
    id: &str,
) {
    use crate::session::HostControlCommand;
    loop {
        match changes.recv().await {
            Err(_) | Ok(HostControlCommand::SetControlEnabled(false)) => break,
            Ok(HostControlCommand::RevokeClient(who)) if who == id => break,
            _ => {}
        }
    }
}

trait PacketRecv {
    fn recv_from(
        &mut self,
        buf: &mut [u8],
    ) -> impl std::future::Future<Output = std::io::Result<(usize, SocketAddr)>> + Send;
}

impl PacketRecv for Arc<UdpSocket> {
    fn recv_from(
        &mut self,
        buf: &mut [u8],
    ) -> impl std::future::Future<Output = std::io::Result<(usize, SocketAddr)>> + Send {
        UdpSocket::recv_from(self, buf)
    }
}

fn recoverable_recv_error(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    if matches!(
        err.kind(),
        Interrupted
            | WouldBlock
            | ConnectionReset
            | ConnectionRefused
            | ConnectionAborted
            | TimedOut
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
    ) {
        return true;
    }
    // Windows Winsock reports per-datagram ICMP / MTU conditions with raw WSA
    // codes (WSAEMSGSIZE, WSAENETDOWN, WSAENETUNREACH, WSAENETRESET,
    // WSAECONNRESET, WSAECONNREFUSED, WSAEHOSTUNREACH) that do not always map
    // to a dedicated ErrorKind.
    #[cfg(windows)]
    if matches!(
        err.raw_os_error(),
        Some(10040 | 10050 | 10051 | 10052 | 10054 | 10061 | 10065)
    ) {
        return true;
    }
    false
}

const IMMEDIATE_RECV_RETRIES: u32 = 8;
const MAX_RECV_BACKOFF: Duration = Duration::from_millis(50);

async fn read_socket(
    mut source: impl PacketRecv,
    on_link: impl Fn(std::net::IpAddr) -> bool,
    local: SocketAddr,
    full: bool,
    counter: Arc<stats::Socket>,
    tx: mpsc::Sender<Packet>,
) {
    let mut buf = [0; 2048];
    let mut consecutive_errors: u32 = 0;
    loop {
        let result = tokio::select! {
            biased;
            _ = tx.closed() => break,
            res = source.recv_from(&mut buf) => res,
        };
        let (len, from) = match result {
            Ok(packet) => {
                consecutive_errors = 0;
                packet
            }
            Err(err) if recoverable_recv_error(&err) => {
                counter.recoverable_errors.fetch_add(1, Relaxed);
                consecutive_errors = consecutive_errors.saturating_add(1);
                if consecutive_errors > IMMEDIATE_RECV_RETRIES {
                    let shift = (consecutive_errors - IMMEDIATE_RECV_RETRIES - 1).min(6);
                    let delay = Duration::from_millis(1 << shift).min(MAX_RECV_BACKOFF);
                    tokio::select! {
                        biased;
                        _ = tx.closed() => break,
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                continue;
            }
            Err(_) => break,
        };
        if stats::binding(&buf[..len], [0, 1]) {
            counter.checks.fetch_add(1, Relaxed);
            if on_link(from.ip()) {
                counter.on_link.fetch_add(1, Relaxed);
            }
        } else if stats::binding(&buf[..len], [1, 1]) {
            counter.inbound_responses.fetch_add(1, Relaxed);
        } else {
            counter.inbound_other.fetch_add(1, Relaxed);
        }
        let lan = on_link(from.ip())
            && matches!(from.ip(), std::net::IpAddr::V4(ip) if ip.is_private() || ip.is_loopback());
        if lan || (full && !local.ip().is_loopback() && ice::public(from.ip())) {
            if tx
                .send((local, from, buf[..len].to_vec()))
                .await
                .is_err()
            {
                break;
            }
            counter.forwarded.fetch_add(1, Relaxed);
        } else {
            counter.dropped_source.fetch_add(1, Relaxed);
        }
    }
}

#[derive(Clone, Copy)]
struct IceMode {
    full: bool,
    isolated: bool,
}

impl IceMode {
    fn normal(full: bool) -> Self {
        Self {
            full,
            isolated: deskpane_iroh::loopback_only(),
        }
    }
}

struct NetworkEntry {
    addr: std::net::IpAddr,
    index: u32,
    on_link: Box<dyn Fn(std::net::IpAddr) -> bool + Send + 'static>,
    kind: &'static str,
}

struct BoundSocket {
    local: SocketAddr,
    index: u32,
    socket: Arc<UdpSocket>,
}

type RouteInspectFn = Arc<
    dyn Fn(std::net::IpAddr, u32, SocketAddr) -> Option<deskpane_iroh::UdpRouteCheck>
        + Send
        + Sync,
>;

struct RouteJob {
    socket: std::sync::Weak<stats::Socket>,
    is_stun: bool,
    local: std::net::IpAddr,
    if_index: u32,
    dest: SocketAddr,
}

const ROUTE_SAMPLE_QUEUE: usize = 16;
const ROUTE_SAMPLE_CONCURRENCY: usize = 2;

static SHARED_ROUTE_PERMITS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
    std::sync::OnceLock::new();

fn shared_route_permits() -> Arc<tokio::sync::Semaphore> {
    SHARED_ROUTE_PERMITS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(ROUTE_SAMPLE_CONCURRENCY)))
        .clone()
}

struct RouteSampler {
    tx: Option<mpsc::Sender<RouteJob>>,
    _cancel: Option<tokio::sync::oneshot::Sender<()>>,
}

impl RouteSampler {
    fn system() -> Self {
        if cfg!(windows) {
            Self::spawn_with_permits(
                Arc::new(deskpane_iroh::inspect_udp_route),
                shared_route_permits(),
            )
        } else {
            Self {
                tx: None,
                _cancel: None,
            }
        }
    }

    #[cfg(test)]
    fn spawn(inspect: RouteInspectFn) -> Self {
        Self::spawn_with_permits(
            inspect,
            Arc::new(tokio::sync::Semaphore::new(ROUTE_SAMPLE_CONCURRENCY)),
        )
    }

    fn spawn_with_permits(
        inspect: RouteInspectFn,
        permits: Arc<tokio::sync::Semaphore>,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<RouteJob>(ROUTE_SAMPLE_QUEUE);
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                let job = tokio::select! {
                    biased;
                    _ = &mut cancel_rx => break,
                    job = rx.recv() => match job {
                        Some(job) => job,
                        None => break,
                    },
                };
                if job.socket.upgrade().is_none() {
                    continue;
                }
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    if let Some(socket) = job.socket.upgrade() {
                        socket.routes.lock().unwrap().publish(job.is_stun, None);
                    }
                    continue;
                };
                if job.socket.upgrade().is_none() {
                    drop(permit);
                    continue;
                }
                let inspect = inspect.clone();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    if job.socket.upgrade().is_none() {
                        return;
                    }
                    let result = inspect(job.local, job.if_index, job.dest);
                    if let Some(socket) = job.socket.upgrade() {
                        socket.routes.lock().unwrap().publish(job.is_stun, result);
                    }
                });
            }
        });
        Self {
            tx: Some(tx),
            _cancel: Some(cancel_tx),
        }
    }

    fn request(
        &self,
        socket: &Arc<stats::Socket>,
        is_stun: bool,
        local: std::net::IpAddr,
        if_index: u32,
        dest: SocketAddr,
    ) {
        let Some(tx) = &self.tx else {
            return;
        };
        if !socket.routes.lock().unwrap().reserve(is_stun) {
            return;
        }
        let job = RouteJob {
            socket: Arc::downgrade(socket),
            is_stun,
            local,
            if_index,
            dest,
        };
        if tx.try_send(job).is_err() {
            socket.routes.lock().unwrap().publish(is_stun, None);
        }
    }
}

struct PumpConfig {
    mode: IceMode,
    routes: RouteSampler,
    stun: ice::StunConfig,
    #[cfg(test)]
    stun_server: Option<SocketAddr>,
}

async fn negotiate(
    sdp: &str,
    session: &str,
    revoked: impl std::future::Future<Output = ()> + Send + 'static,
    full: bool,
    stun: ice::StunConfig,
) -> Option<(Peer, String)> {
    let mode = IceMode::normal(full);
    let networks: Vec<NetworkEntry> = deskpane_iroh::rtc_networks(mode.full)
        .into_iter()
        .take(8)
        .map(|entry| {
            let net = entry.net;
            NetworkEntry {
                addr: net.addr(),
                index: entry.index,
                on_link: Box::new(move |ip| net.contains(&ip)),
                kind: entry.kind,
            }
        })
        .collect();
    let config = PumpConfig {
        mode,
        routes: RouteSampler::system(),
        stun,
        #[cfg(test)]
        stun_server: None,
    };
    negotiate_on(sdp, session, revoked, config, networks).await
}

async fn negotiate_on(
    sdp: &str,
    session: &str,
    revoked: impl std::future::Future<Output = ()> + Send + 'static,
    config: PumpConfig,
    networks: Vec<NetworkEntry>,
) -> Option<(Peer, String)> {
    let mode = config.mode;
    // All remote candidates must pass the bounded trickle filter.
    if sdp.contains("a=candidate:") {
        return None;
    }
    let offer = SdpOffer::from_sdp_string(sdp).ok()?;
    let mut rtc = Rtc::builder()
        .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
        .set_ice_lite(!mode.full)
        .set_stats_interval(Some(Duration::from_secs(1)))
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        .set_sctp_max_message_size(4096)
        .build(Instant::now());
    let mut sockets = Vec::new();
    let (packets, rx) = mpsc::channel(128);
    let mut readers = tokio::task::JoinSet::new();
    let mut counters = Vec::new();
    for NetworkEntry {
        addr,
        index,
        on_link,
        kind,
    } in networks.into_iter().take(8)
    {
        if addr.is_ipv6() && !ice::public(addr) {
            continue;
        }
        let Ok(socket) = UdpSocket::bind((addr, 0)).await else {
            continue;
        };
        let socket = Arc::new(socket);
        let local = socket.local_addr().ok()?;
        let candidate = Candidate::host(local, "udp").ok()?;
        if rtc.add_local_candidate(candidate).is_none() {
            continue;
        }
        sockets.push(BoundSocket {
            local,
            index,
            socket: socket.clone(),
        });
        let counter = Arc::new(stats::Socket {
            kind,
            family: if local.is_ipv6() { "IPv6" } else { "IPv4" },
            ..Default::default()
        });
        counters.push(counter.clone());
        let tx = packets.clone();
        readers.spawn(read_socket(socket, on_link, local, mode.full, counter, tx));
    }
    if sockets.is_empty() {
        return None;
    }
    let mut answer = rtc.sdp_api().accept_offer(offer).ok()?.to_sdp_string();
    if mode.full {
        answer = answer.replace("a=end-of-candidates\r\n", "");
    }
    let (media, samples) = mpsc::channel(24);
    let (commands, incoming) = mpsc::channel(128);
    let stats = Arc::new(Stats::new(session, counters));
    let progress = stats.clone();
    let withdrawn = Arc::new(tokio::sync::Notify::new());
    let interrupt = withdrawn.clone();
    let task = tokio::spawn(
        async move {
            let _readers = readers;
            tokio::select! {
                biased;
                _ = revoked => {
                    interrupt.notify_one();
                    progress.counts.lock().unwrap().ended = Some("authority_closed");
                    None
                },
                outcome = pump(rtc, sockets, rx, samples, commands, &progress, config) => outcome,
            }
        }
        .with_subscriber(tracing::Dispatch::none()),
    );
    Some((
        Peer {
            withdrawn,
            stats,
            reason: "session_end",
            media,
            incoming,
            deferred: None,
            candidates: 0,
            task,
        },
        answer,
    ))
}

// Never forward a general control message from SCTP. In particular the
// authority, heartbeat, stream selection and shutdown all stay on iroh.
fn command(bytes: &[u8]) -> Option<WireMessage> {
    let body = serde_json::from_slice(bytes).ok()?;
    match &body {
        MessageBody::InputEvent(event) if event.video_epoch.is_some() => {}
        MessageBody::VideoPresented(_) => {}
        MessageBody::ReleaseAllInput(rel) if rel.reason.len() <= 64 => {}
        MessageBody::ControlState(s) if s.active && s.reason == "ready" => {}
        _ => return None,
    }
    let msg = WireMessage::v1(body);
    msg.validate().ok()?;
    Some(msg)
}

pub(crate) fn pli(epoch: u32) -> deskpane_protocol::RequestIdr {
    deskpane_protocol::RequestIdr {
        stream_id: 0,
        reason: "rtc_pli".into(),
        epoch: Some(epoch),
        decoded_ltr: None,
    }
}

pub(crate) fn can_poll(connected: bool, pending: bool) -> bool {
    connected && !pending
}

fn send(rtc: &mut Rtc, id: ChannelId, data: &[u8]) -> Option<()> {
    rtc.channel(id)?.write(false, data).ok()?.then_some(())
}

type Packet = (SocketAddr, SocketAddr, Vec<u8>);
async fn pump(
    mut rtc: Rtc,
    sockets: Vec<BoundSocket>,
    mut packets: mpsc::Receiver<Packet>,
    mut media: mpsc::Receiver<Sample>,
    commands: mpsc::Sender<WireMessage>,
    stats: &Stats,
    config: PumpConfig,
) -> Option<()> {
    let mode = config.mode;
    let routes = config.routes;
    let stun_config = config.stun;
    let mut probes = Vec::new();
    {
        let mut counts = stats.counts.lock().unwrap();
        counts.stun_mode = Some(stun_config.mode_str());
        if stun_config == ice::StunConfig::Disabled {
            counts.stun.outcome = ice::StunLookupOutcome::Disabled;
        }
    }
    #[cfg(test)]
    let has_stun_override = if let Some(server) = config.stun_server {
        for (i, bound) in sockets.iter().enumerate() {
            if bound.local.is_ipv4() {
                routes.request(&stats.sockets[i], true, bound.local.ip(), bound.index, server);
                probes.push((i, ice::Probe::new(server)));
            }
        }
        true
    } else {
        false
    };
    #[cfg(not(test))]
    let has_stun_override = false;
    let mut resolving = !has_stun_override
        && mode.full
        && !mode.isolated
        && stun_config != ice::StunConfig::Disabled
        && sockets.iter().any(|s| s.local.is_ipv4());
    let service = ice::server(stun_config);
    tokio::pin!(service);
    let mut attempts = 0;
    let mut retry = tokio::time::Instant::now();
    let mut mappings = Vec::new();
    let start = Instant::now();
    let mut deadline = start + Duration::from_secs(8);
    let mut channel = None;
    let (mut video, mut audio): (Option<Mid>, Option<Mid>) = (None, None);
    let (mut ticks, mut sound) = (0u64, 0u64);
    let mut last_pli = None;
    let mut sent_epoch = None;
    while rtc.is_alive() && Instant::now() < deadline && !commands.is_closed() {
        let next = loop {
            match rtc.poll_output().ok()? {
                Output::Timeout(when) => break when,
                Output::Transmit(t) => {
                    let i = sockets.iter().position(|s| s.local == t.source)?;
                    let check = stats::binding(&t.contents, [0, 1]);
                    if sockets[i]
                        .socket
                        .send_to(&t.contents, t.destination)
                        .await
                        .is_err()
                    {
                        // One unreachable ICE destination must not kill another path.
                        if check || stats::binding(&t.contents, [1, 1]) {
                            stats.sockets[i].outbound_fail.fetch_add(1, Relaxed);
                            continue;
                        }
                        return None;
                    }
                    if check {
                        stats.sockets[i].outbound.fetch_add(1, Relaxed);
                    }
                    if stats::binding(&t.contents, [1, 1]) {
                        stats.sockets[i].responses.fetch_add(1, Relaxed);
                    }
                }
                Output::Event(event) => match event {
                    Event::IceConnectionStateChange(state) => {
                        stats.counts.lock().unwrap().set_ice(state)
                    }
                    Event::PeerStats(peer) => {
                        let mut counts = stats.counts.lock().unwrap();
                        counts.rtp_bytes = peer.bytes_tx;
                        counts.select(peer.selected_candidate_pair, |local| {
                            sockets
                                .iter()
                                .position(|s| s.local == local)
                                .or_else(|| {
                                    mappings
                                        .iter()
                                        .find_map(|(a, i)| (*a == local).then_some(*i))
                                })
                        });
                    }
                    Event::MediaAdded(m) => match m.kind {
                        MediaKind::Video => video = Some(m.mid),
                        MediaKind::Audio => audio = Some(m.mid),
                    },
                    Event::ChannelOpen(id, label) => {
                        if label != "deskpane-v1" || channel.is_some() {
                            return None;
                        }
                        let opened = rtc.channel(id)?;
                        let config = opened.config()?;
                        if !config.ordered || !matches!(config.reliability, Reliability::Reliable) {
                            return None;
                        }
                        channel = Some(id);
                        stats.counts.lock().unwrap().ready_ms =
                            Some(stats.start.elapsed().as_millis() as u64);
                        send(&mut rtc, id, b"ready")?;
                    }
                    Event::ChannelClose(_) => return None,
                    Event::ChannelData(msg) if Some(msg.id) == channel && !msg.binary => {
                        let mut counts = stats.counts.lock().unwrap();
                        counts.dc_messages += 1;
                        counts.dc_bytes += msg.data.len() as u64;
                        if msg.data == b"ping" {
                            deadline = Instant::now() + Duration::from_secs(3);
                            send(&mut rtc, msg.id, b"pong")?;
                        } else {
                            let msg = command(&msg.data)?;
                            match &msg.body {
                                MessageBody::InputEvent(_) => counts.input_received += 1,
                                MessageBody::VideoPresented(_) => counts.presentation_reports += 1,
                                _ => {}
                            }
                            commands.try_send(msg).ok()?;
                        }
                    }
                    Event::KeyframeRequest(req) if Some(req.mid) == video => {
                        let Some(epoch) = sent_epoch else { continue };
                        if last_pli.is_some_and(|(last, at): (u32, Instant)| {
                            last == epoch && at.elapsed() < Duration::from_millis(500)
                        }) {
                            continue;
                        }
                        last_pli = Some((epoch, Instant::now()));
                        commands
                            .try_send(WireMessage::v1(MessageBody::RequestIdr(pli(epoch))))
                            .ok()?;
                    }
                    _ => {}
                },
            }
        };
        tokio::select! {
            _ = tokio::time::sleep_until(next.min(deadline).into()) => {
                rtc.handle_input(Input::Timeout(Instant::now())).ok()?;
            }
            (server, discovery) = &mut service, if resolving && channel.is_none() => {
                resolving = false;
                stats.counts.lock().unwrap().stun = discovery;
                if let Some(server) = server {
                    for (i, bound) in sockets.iter().enumerate() {
                        if bound.local.is_ipv4() {
                            routes.request(&stats.sockets[i], true, bound.local.ip(), bound.index, server);
                            probes.push((i, ice::Probe::new(server)));
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(retry), if !probes.is_empty() && attempts < 3 && channel.is_none() => {
                for (i, probe) in &probes {
                    probe.send(&sockets[*i].socket, stats, *i).await;
                }
                retry = tokio::time::Instant::now() + Duration::from_millis(500 << attempts);
                attempts += 1;
            }
            packet = packets.recv() => {
                let (destination, source, bytes) = packet?;
                if channel.is_none() && stats::binding(&bytes, [1, 1]) {
                    if let Some((i, probe)) = probes.iter_mut().find(|(i, _)| sockets[*i].local == destination) {
                        if let Some(addr) = probe.mapped(source, &bytes) {
                            stats.sockets[*i].mapped.fetch_add(1, Relaxed);
                            if let Ok(c) = Candidate::server_reflexive(addr, destination, "udp") {
                                if let Some(c) = rtc.add_local_candidate(c) {
                                    mappings.push((addr, *i));
                                    let candidate = c.to_sdp_string();
                                    commands.try_send(WireMessage::v1(MessageBody::RtcCandidate { candidate })).ok()?;
                                }
                            }
                            continue;
                        }
                    }
                }
                let Ok(contents) = bytes.as_slice().try_into() else { continue };
                let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination, contents });
                if rtc.accepts(&input) { rtc.handle_input(input).ok()?; }
            }
            sample = media.recv() => match sample? {
                Sample::Candidate(line) => {
                    if mode.full && channel.is_none() {
                        if let Some(candidate) = ice::remote(&line, mode.isolated) {
                            let dest = candidate.addr();
                            for (i, bound) in sockets.iter().enumerate() {
                                if bound.local.is_ipv4() == dest.is_ipv4() {
                                    routes.request(&stats.sockets[i], false, bound.local.ip(), bound.index, dest);
                                }
                            }
                            rtc.add_remote_candidate(candidate);
                            // Before the first inbound datagram the ICE agent has
                            // no clock. Start checks even behind two closed NATs.
                            rtc.handle_input(Input::Timeout(Instant::now())).ok()?;
                            stats.counts.lock().unwrap().remote_candidates += 1;
                        }
                    }
                }
                _ if channel.is_none() => continue,
                Sample::Audio { samples, data } => {
                    let w = rtc.writer(audio?)?;
                    let pt = w.payload_params().find(|p| p.spec().codec == Codec::Opus)?.pt();
                    w.write(pt, Instant::now(), MediaTime::new(sound, Frequency::FORTY_EIGHT_KHZ), data).ok()?;
                    stats.counts.lock().unwrap().audio += 1;
                    sound += samples;
                }
                Sample::Video { generation, epoch, seq, key, data } => {
                    if generation.is_some_and(|g| !g.current()) { continue; }
                    let now = Instant::now();
                    ticks = (ticks + 1).max((now.duration_since(start).as_micros() * 9 / 100) as u64);
                    // The browser confirms the exact RTP timestamp it drew, even
                    // when its jitter buffer skipped intermediate pictures.
                    let tag = format!("[{},{epoch},{seq},{key}]", ticks as u32);
                    send(&mut rtc, channel?, tag.as_bytes())?;
                    let w = rtc.writer(video?)?;
                    let pt = w.payload_params().filter(|p| p.spec().codec == Codec::H264
                        && p.spec().format.packetization_mode == Some(1))
                        .max_by_key(|p| p.spec().format.profile_level_id).map(|p| p.pt())?;
                    w.playout_delay(MediaTime::ZERO, MediaTime::ZERO)
                        .write(pt, now, MediaTime::new(ticks, Frequency::NINETY_KHZ), data).ok()?;
                    stats.counts.lock().unwrap().video += 1; sent_epoch = Some(epoch);
                }
            }
        }
    }
    if Instant::now() >= deadline {
        stats.counts.lock().unwrap().ended = Some(if channel.is_some() {
            "host_ping_timeout"
        } else {
            "host_negotiation_timeout"
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn withdrawal_interrupts_a_blocked_signalling_write() {
        use crate::session::HostControlCommand;
        use tokio::io::AsyncWriteExt;
        let (changes, rx) = tokio::sync::broadcast::channel(4);
        let (mut writer, _reader) = tokio::io::duplex(1);
        let (media, _samples) = mpsc::channel(1);
        let (_commands, incoming) = mpsc::channel(1);
        let withdrawn = Arc::new(tokio::sync::Notify::new());
        let interrupt = withdrawn.clone();
        let peer = Peer {
            media,
            incoming,
            deferred: None,
            candidates: 0,
            withdrawn,
            stats: Arc::new(Stats::new("test", vec![])),
            reason: "test",
            task: tokio::spawn(async move {
                revoked_by_host(rx, "guest").await;
                interrupt.notify_one();
                None
            }),
        };
        let write = peer.guard_write(writer.write_all(&[0; 8]));
        tokio::pin!(write);
        changes
            .send(HostControlCommand::RevokeClient("other".into()))
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut write)
            .await
            .is_err());
        changes
            .send(HostControlCommand::RevokeClient("guest".into()))
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), write)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn pending_notices_do_not_consume_ready() {
        let (tx, incoming) = mpsc::channel(1);
        let (media, _rx) = mpsc::channel(1);
        tx.try_send(
            command(br#"{"type":"control_state","payload":{"active":true,"reason":"ready"}}"#)
                .unwrap(),
        )
        .unwrap();
        let mut peer = Some(Peer {
            withdrawn: Arc::default(),
            stats: Arc::new(Stats::new("test", vec![])),
            reason: "test",
            media,
            incoming,
            deferred: None,
            candidates: 0,
            task: tokio::spawn(std::future::pending()),
        });
        let (notices, mut rx) = tokio::sync::broadcast::channel(4);
        notices
            .send(crate::session::HostControlCommand::ClipboardPolicyChanged)
            .unwrap();
        tokio::select! {
            biased;
            _ = receive(&mut peer), if can_poll(peer.is_some(), !rx.is_empty()) => panic!("consumed ready while notice pending"),
            _ = rx.recv() => (),
        }
        assert!(can_poll(peer.is_some(), !rx.is_empty()));
        // A notice can arrive between the precheck and select returning.
        let ready = receive(&mut peer).await;
        notices
            .send(crate::session::HostControlCommand::ClipboardPolicyChanged)
            .unwrap();
        peer.as_mut().unwrap().defer(ready);
        assert!(!can_poll(peer.is_some(), !rx.is_empty()));
        rx.recv().await.unwrap();
        assert!(matches!(receive(&mut peer).await.body, MessageBody::ControlState(s) if s.active));
        assert!(peer.unwrap().incoming.is_empty());
    }

    #[test]
    fn data_channel_only_accepts_desktop_input_and_feedback() {
        for body in [
            r#"{"type":"input_event","payload":{"seq":7,"video_epoch":5,"event":{"kind":"mouse_move_abs","x":0.1,"y":0.5}}}"#,
            r#"{"type":"release_all_input","payload":{"reason":"window_blur"}}"#,
            r#"{"type":"control_state","payload":{"active":true,"reason":"ready"}}"#,
            r#"{"type":"video_presented","payload":{"epoch":5,"seq":20}}"#,
        ] {
            assert!(command(body.as_bytes()).is_some());
        }
        for body in [
            r#"{"type":"input_event","payload":{"seq":7,"event":{"kind":"mouse_move_abs","x":0.1,"y":0.5}}}"#,
            r#"{"type":"control_state","payload":{"active":false,"reason":"paused"}}"#,
            r#"{"type":"rtc_offer","payload":{"sdp":"other"}}"#,
            r#"{"type":"ping","payload":{"seq":1,"sent_at_ms":0}}"#,
            r#"{"type":"stop_stream","payload":{"stream_id":0}}"#,
            r#"{"type":"clipboard_toggle","payload":{"enabled":true}}"#,
        ] {
            assert!(command(body.as_bytes()).is_none());
        }
    }

    #[tokio::test]
    async fn a_closed_channel_discards_commands_already_in_the_queue() {
        let (tx, incoming) = mpsc::channel(1);
        let (media, _rx) = mpsc::channel(1);
        tx.try_send(WireMessage::v1(MessageBody::VideoPresented(
            deskpane_protocol::VideoPresented { epoch: 1, seq: 8 },
        )))
        .unwrap();
        drop(tx);
        let task = tokio::spawn(std::future::pending());
        let mut peer = Some(Peer {
            withdrawn: Arc::default(),
            stats: Arc::new(Stats::new("test", vec![])),
            reason: "test",
            media,
            incoming,
            deferred: None,
            candidates: 0,
            task,
        });
        assert!(matches!(
            receive(&mut peer).await.body,
            MessageBody::RtcStop { .. }
        ));
    }

    struct ScriptedRecv {
        steps: std::collections::VecDeque<std::io::Result<(Vec<u8>, SocketAddr)>>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl PacketRecv for ScriptedRecv {
        async fn recv_from(&mut self, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
            self.calls.fetch_add(1, Relaxed);
            match self.steps.pop_front() {
                Some(Ok((data, from))) => {
                    buf[..data.len()].copy_from_slice(&data);
                    Ok((data.len(), from))
                }
                Some(Err(err)) => Err(err),
                None => std::future::pending().await,
            }
        }
    }

    fn binding_request_packet() -> Vec<u8> {
        let mut packet = vec![0u8; 20];
        packet[1] = 1;
        packet[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        packet
    }

    #[tokio::test]
    async fn reader_survives_recoverable_errors_and_forwards_subsequent_packets() {
        use std::io::{Error, ErrorKind::*};
        let local: SocketAddr = "127.0.0.1:41000".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let packet = binding_request_packet();
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut steps = std::collections::VecDeque::from([
            Err(Error::from(ConnectionReset)),
            Err(Error::from(ConnectionRefused)),
            Err(Error::from(Interrupted)),
            Err(Error::from(WouldBlock)),
            Err(Error::from(HostUnreachable)),
            Err(Error::from(NetworkUnreachable)),
            Err(Error::from(NetworkDown)),
            Err(Error::from(TimedOut)),
            Ok((packet.clone(), peer)),
            Err(Error::from(ConnectionReset)),
            Ok((packet.clone(), peer)),
        ]);
        #[cfg(windows)]
        {
            steps.push_front(Err(Error::from_raw_os_error(10040)));
            steps.push_front(Err(Error::from_raw_os_error(10052)));
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = ScriptedRecv {
            steps,
            calls: calls.clone(),
        };
        let counter = Arc::new(stats::Socket::default());
        let (tx, mut rx) = mpsc::channel(4);
        let task = tokio::spawn(read_socket(
            source,
            move |ip| ip == local.ip(),
            local,
            true,
            counter.clone(),
            tx,
        ));
        for _ in 0..2 {
            let (dst, src, bytes) = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!((dst, src, bytes), (local, peer, packet.clone()));
        }
        assert_eq!(counter.checks.load(Relaxed), 2);
        assert_eq!(counter.on_link.load(Relaxed), 2);
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn reader_exits_immediately_on_fatal_error() {
        use std::io::{Error, ErrorKind::*};
        for kind in [InvalidInput, PermissionDenied] {
            let local: SocketAddr = "127.0.0.1:41010".parse().unwrap();
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let source = ScriptedRecv {
                steps: std::collections::VecDeque::from([
                    Err(Error::from(kind)),
                    Ok((binding_request_packet(), "127.0.0.1:41011".parse().unwrap())),
                ]),
                calls: calls.clone(),
            };
            let counter = Arc::new(stats::Socket::default());
            let (tx, mut rx) = mpsc::channel(4);
            let task = tokio::spawn(read_socket(
                source,
                move |ip| ip == local.ip(),
                local,
                true,
                counter.clone(),
                tx,
            ));
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(calls.load(Relaxed), 1);
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reader_resets_backoff_budget_after_successful_receive() {
        use std::io::{Error, ErrorKind::ConnectionReset};
        let local: SocketAddr = "127.0.0.1:41015".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:41016".parse().unwrap();
        let packet = binding_request_packet();
        let mut steps = std::collections::VecDeque::new();
        for _ in 0..(IMMEDIATE_RECV_RETRIES + 2) {
            steps.push_back(Err(Error::from(ConnectionReset)));
        }
        steps.push_back(Ok((packet.clone(), peer)));
        for _ in 0..IMMEDIATE_RECV_RETRIES {
            steps.push_back(Err(Error::from(ConnectionReset)));
        }
        steps.push_back(Ok((packet.clone(), peer)));
        for _ in 0..(IMMEDIATE_RECV_RETRIES + 1) {
            steps.push_back(Err(Error::from(ConnectionReset)));
        }
        steps.push_back(Ok((packet.clone(), peer)));

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::new(stats::Socket::default());
        let (tx, mut rx) = mpsc::channel(4);
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(read_socket(
            ScriptedRecv { steps, calls },
            move |ip| ip == local.ip(),
            local,
            true,
            counter.clone(),
            tx,
        ));

        assert!(rx.recv().await.is_some());
        let after_first = tokio::time::Instant::now();
        assert_eq!(after_first - start, Duration::from_millis(3));

        assert!(rx.recv().await.is_some());
        let after_second = tokio::time::Instant::now();
        assert_eq!(after_second - after_first, Duration::ZERO);

        assert!(rx.recv().await.is_some());
        let after_third = tokio::time::Instant::now();
        assert_eq!(after_third - after_second, Duration::from_millis(1));

        assert_eq!(
            counter.recoverable_errors.load(Relaxed),
            u64::from(IMMEDIATE_RECV_RETRIES * 3 + 3)
        );
        assert_eq!(counter.checks.load(Relaxed), 3);
        drop(rx);
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn reader_backs_off_on_persistent_recoverable_errors_and_exits_on_close() {
        struct AlwaysReset(Arc<std::sync::atomic::AtomicUsize>);
        impl PacketRecv for AlwaysReset {
            async fn recv_from(&mut self, _buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
                self.0.fetch_add(1, Relaxed);
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
            }
        }
        let local: SocketAddr = "127.0.0.1:41020".parse().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::new(stats::Socket::default());
        let (tx, rx) = mpsc::channel(4);
        let task = tokio::spawn(read_socket(
            AlwaysReset(calls.clone()),
            move |ip| ip == local.ip(),
            local,
            true,
            counter,
            tx,
        ));
        // 8 immediate errors at t=0, then backoff sleeps of 1+2+4+8+16+32+50 = 113 ms,
        // leaving the 16th error actively parked inside a 50 ms backoff at t=120 ms.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let observed = calls.load(Relaxed);
        assert_eq!(observed, IMMEDIATE_RECV_RETRIES as usize + 8);
        let closed_at = tokio::time::Instant::now();
        drop(rx);
        task.await.unwrap();
        assert_eq!(tokio::time::Instant::now(), closed_at);
        assert_eq!(calls.load(Relaxed), observed);
    }

    #[tokio::test]
    async fn negotiate_reaches_ready_despite_a_closed_remote_candidate() {
        use std::net::{IpAddr, Ipv4Addr};
        let closed = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);

        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_sock.local_addr().unwrap();
        let mut client = Rtc::builder()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_sctp_max_message_size(4096)
            .build(Instant::now());
        let mut changes = client.sdp_api();
        changes.add_media(
            MediaKind::Video,
            str0m::media::Direction::RecvOnly,
            None,
            None,
            None,
        );
        let client_dc = changes.add_channel("deskpane-v1".into());
        let (offer, pending) = changes.apply().unwrap();
        let offer_sdp = offer.to_sdp_string();
        assert!(!offer_sdp.contains("a=candidate:"));

        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (mut peer, answer_sdp) = negotiate_on(
            &offer_sdp,
            "closed-candidate-test",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: true,
                },
                routes: RouteSampler::system(),
                stun: ice::StunConfig::Default,
                stun_server: None,
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .expect("negotiate_on should bind loopback socket");
        let answer = str0m::change::SdpAnswer::from_sdp_string(&answer_sdp).unwrap();
        client.sdp_api().accept_answer(pending, answer).unwrap();
        client
            .add_local_candidate(Candidate::host(client_addr, "udp").unwrap())
            .unwrap();

        // Force the Host to probe a closed loopback port first. On Windows this
        // delivers WSAECONNRESET to the Host socket's recv_from; wait until that
        // receive error is actually observed before trickling the live candidate.
        peer.candidate(format!(
            "candidate:closed 1 udp 2113929215 127.0.0.1 {closed_port} typ host"
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while peer.stats.sockets[0].outbound.load(Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("host should send check to closed candidate");
        #[cfg(windows)]
        tokio::time::timeout(Duration::from_secs(2), async {
            while peer.stats.sockets[0].recoverable_errors.load(Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("host reader should observe recoverable receive error before live candidate");

        // Now trickle the live peer candidate and run the real str0m handshake.
        peer.candidate(format!(
            "candidate:live 1 udp 2113929214 127.0.0.1 {} typ host",
            client_addr.port()
        ));
        let mut buf = [0u8; 2048];
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let next = loop {
                    match client.poll_output().unwrap() {
                        Output::Timeout(when) => break when,
                        Output::Transmit(t) => {
                            let _ = client_sock.send_to(&t.contents, t.destination).await;
                        }
                        Output::Event(Event::ChannelData(msg))
                            if msg.id == client_dc && msg.data == b"ready" =>
                        {
                            return true;
                        }
                        Output::Event(_) => {}
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep_until(next.into()) => {
                        client.handle_input(Input::Timeout(Instant::now())).unwrap();
                    }
                    res = client_sock.recv_from(&mut buf) => match res {
                        Ok((len, source)) => {
                            if let Ok(contents) = buf[..len].try_into() {
                                let input = Input::Receive(
                                    Instant::now(),
                                    Receive {
                                        proto: Protocol::Udp,
                                        source,
                                        destination: client_addr,
                                        contents,
                                    },
                                );
                                if client.accepts(&input) {
                                    client.handle_input(input).unwrap();
                                }
                            }
                        }
                        Err(err) if recoverable_recv_error(&err) => continue,
                        Err(err) => panic!("client recv_from failed: {err}"),
                    },
                }
            }
        })
        .await
        .expect("WebRTC DataChannel should reach ready despite closed candidate");
        assert!(ready);
        assert!(peer.stats.counts.lock().unwrap().ready_ms.is_some());
        assert!(peer.stats.sockets[0].checks.load(Relaxed) >= 1);
        assert!(peer.stats.sockets[0].responses.load(Relaxed) >= 1);
        assert!(peer.stats.sockets[0].forwarded.load(Relaxed) >= 1);
    }

    #[tokio::test]
    async fn reader_classifies_requests_responses_other_and_dropped_sources() {
        let local: SocketAddr = "192.168.10.4:41030".parse().unwrap();
        let lan_peer: SocketAddr = "192.168.10.5:41031".parse().unwrap();
        let pub_peer: SocketAddr = "8.8.8.8:41032".parse().unwrap();
        let bench_peer: SocketAddr = "198.18.0.5:41033".parse().unwrap();
        let req = binding_request_packet();
        let mut resp = req.clone();
        resp[0] = 1;
        let other = vec![0x16, 0xfe, 0xff, 0x00];
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = ScriptedRecv {
            steps: std::collections::VecDeque::from([
                Ok((req.clone(), lan_peer)),
                Ok((resp.clone(), pub_peer)),
                Ok((other.clone(), pub_peer)),
                Ok((resp.clone(), bench_peer)),
            ]),
            calls,
        };
        let counter = Arc::new(stats::Socket {
            kind: "ethernet",
            family: "IPv4",
            ..Default::default()
        });
        let (tx, mut rx) = mpsc::channel(8);
        let task = tokio::spawn(read_socket(
            source,
            move |ip| ip == lan_peer.ip(),
            local,
            true,
            counter.clone(),
            tx,
        ));
        for expected_from in [lan_peer, pub_peer, pub_peer] {
            let (_dst, from, _bytes) = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(from, expected_from);
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while counter.dropped_source.load(Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(counter.checks.load(Relaxed), 1);
        assert_eq!(counter.on_link.load(Relaxed), 1);
        assert_eq!(counter.inbound_responses.load(Relaxed), 2);
        assert_eq!(counter.inbound_other.load(Relaxed), 1);
        assert_eq!(counter.forwarded.load(Relaxed), 3);
        assert_eq!(counter.dropped_source.load(Relaxed), 1);
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn reader_counts_forwarded_only_after_send_succeeds() {
        let local: SocketAddr = "127.0.0.1:41040".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:41041".parse().unwrap();
        let req = binding_request_packet();

        // Dropped receiver before any send: packet is received and counted in checks,
        // never counted as forwarded.
        let counter = Arc::new(stats::Socket::default());
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let task = tokio::spawn(read_socket(
            ScriptedRecv {
                steps: std::collections::VecDeque::from([Ok((req.clone(), peer))]),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
            move |ip| ip == local.ip(),
            local,
            true,
            counter.clone(),
            tx,
        ));
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(counter.forwarded.load(Relaxed), 0);

        // Full queue: first packet enters queue (forwarded == 1); second packet blocks
        // in tx.send and must NOT increment forwarded until dequeued or if receiver closes.
        let counter = Arc::new(stats::Socket::default());
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(read_socket(
            ScriptedRecv {
                steps: std::collections::VecDeque::from([
                    Ok((req.clone(), peer)),
                    Ok((req.clone(), peer)),
                ]),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
            move |ip| ip == local.ip(),
            local,
            true,
            counter.clone(),
            tx,
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while counter.checks.load(Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(counter.forwarded.load(Relaxed), 1);
        assert!(rx.recv().await.is_some());
        tokio::time::timeout(Duration::from_secs(1), async {
            while counter.forwarded.load(Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();

        // Blocked on full queue, then receiver drops: blocked packet is never counted.
        let counter = Arc::new(stats::Socket::default());
        let (tx, rx) = mpsc::channel(1);
        let task = tokio::spawn(read_socket(
            ScriptedRecv {
                steps: std::collections::VecDeque::from([
                    Ok((req.clone(), peer)),
                    Ok((req, peer)),
                ]),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
            move |ip| ip == local.ip(),
            local,
            true,
            counter.clone(),
            tx,
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while counter.checks.load(Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(counter.forwarded.load(Relaxed), 1);
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(counter.forwarded.load(Relaxed), 1);
    }

    struct BoundedGate {
        state: std::sync::Mutex<(usize, bool)>,
        cv: std::sync::Condvar,
    }

    struct GateGuard(Arc<BoundedGate>);

    impl Drop for GateGuard {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    impl BoundedGate {
        fn new() -> (Arc<Self>, GateGuard) {
            let gate = Arc::new(Self {
                state: std::sync::Mutex::new((0, false)),
                cv: std::sync::Condvar::new(),
            });
            let guard = GateGuard(gate.clone());
            (gate, guard)
        }

        fn enter_and_wait(&self, limit: Duration) -> bool {
            let mut guard = self.state.lock().unwrap();
            guard.0 += 1;
            self.cv.notify_all();
            let (guard, _) = self
                .cv
                .wait_timeout_while(guard, limit, |s| !s.1)
                .unwrap();
            guard.1
        }

        fn wait_entered(&self, count: usize, limit: Duration) -> bool {
            let guard = self.state.lock().unwrap();
            let (guard, _) = self
                .cv
                .wait_timeout_while(guard, limit, |s| s.0 < count && !s.1)
                .unwrap();
            guard.0 >= count
        }

        fn entered(&self) -> usize {
            self.state.lock().unwrap().0
        }

        fn release(&self) {
            let mut guard = self.state.lock().unwrap();
            guard.1 = true;
            self.cv.notify_all();
        }
    }

    fn loopback_route_sample() -> deskpane_iroh::UdpRouteCheck {
        deskpane_iroh::UdpRouteCheck {
            sys_ok: true,
            sys_if_kind: "loopback",
            sys_same_if: false,
            sys_same_src: true,
            sys_on_link: true,
            src_ok: true,
            src_if_kind: "loopback",
            src_same_if: false,
            src_matches_sys_if: true,
            unbound_connect_ok: true,
            unbound_connect_same_src: true,
            bound_connect_ok: true,
            weak_host_send: None,
            weak_host_recv: None,
        }
    }

    fn make_test_client() -> (Rtc, ChannelId, String, str0m::change::SdpPendingOffer) {
        let mut client = Rtc::builder()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_sctp_max_message_size(4096)
            .build(Instant::now());
        let mut changes = client.sdp_api();
        changes.add_media(
            MediaKind::Video,
            str0m::media::Direction::RecvOnly,
            None,
            None,
            None,
        );
        let dc = changes.add_channel("deskpane-v1".into());
        let (offer, pending) = changes.apply().unwrap();
        (client, dc, offer.to_sdp_string(), pending)
    }

    #[tokio::test]
    async fn paused_route_inspector_does_not_block_probes_candidates_stats_or_new_sessions() {
        use std::net::{IpAddr, Ipv4Addr};

        let sample = loopback_route_sample();
        let fake_stun = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fake_stun_addr = fake_stun.local_addr().unwrap();
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_sock.local_addr().unwrap();
        let (mut client, client_dc, offer_sdp, pending) = make_test_client();

        let (gate, _gate_guard) = BoundedGate::new();
        let gate_in = gate.clone();
        let inspector: RouteInspectFn = Arc::new(move |_, _, _| {
            let released = gate_in.enter_and_wait(Duration::from_secs(3));
            released.then_some(sample)
        });

        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (mut peer, answer_sdp) = negotiate_on(
            &offer_sdp,
            "route-async-test",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: true,
                },
                routes: RouteSampler::spawn(inspector),
                stun: ice::StunConfig::Default,
                stun_server: Some(fake_stun_addr),
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .expect("negotiate_on should start with paused route inspector");

        let answer = str0m::change::SdpAnswer::from_sdp_string(&answer_sdp).unwrap();
        client.sdp_api().accept_answer(pending, answer).unwrap();
        client
            .add_local_candidate(Candidate::host(client_addr, "udp").unwrap())
            .unwrap();

        let g = gate.clone();
        assert!(
            tokio::task::spawn_blocking(move || g.wait_entered(1, Duration::from_secs(2)))
                .await
                .unwrap()
        );

        let mut stun_buf = [0u8; 64];
        let (n, _) =
            tokio::time::timeout(Duration::from_secs(2), fake_stun.recv_from(&mut stun_buf))
                .await
                .expect("STUN probe must proceed while route inspector is paused")
                .unwrap();
        assert!(stats::binding(&stun_buf[..n], [0, 1]));

        peer.candidate(format!(
            "candidate:live 1 udp 2113929214 127.0.0.1 {} typ host",
            client_addr.port()
        ));
        let g2 = gate.clone();
        assert!(
            tokio::task::spawn_blocking(move || g2.wait_entered(2, Duration::from_secs(2)))
                .await
                .unwrap()
        );
        peer.report();

        let mut buf = [0u8; 2048];
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let next = loop {
                    match client.poll_output().unwrap() {
                        Output::Timeout(when) => break when,
                        Output::Transmit(t) => {
                            let _ = client_sock.send_to(&t.contents, t.destination).await;
                        }
                        Output::Event(Event::ChannelData(msg))
                            if msg.id == client_dc && msg.data == b"ready" =>
                        {
                            return true;
                        }
                        Output::Event(_) => {}
                    }
                };
                tokio::select! {
                    _ = tokio::time::sleep_until(next.into()) => {
                        client.handle_input(Input::Timeout(Instant::now())).unwrap();
                    }
                    res = client_sock.recv_from(&mut buf) => {
                        let (len, source) = res.unwrap();
                        if let Ok(contents) = buf[..len].try_into() {
                            let input = Input::Receive(
                                Instant::now(),
                                Receive {
                                    proto: Protocol::Udp,
                                    source,
                                    destination: client_addr,
                                    contents,
                                },
                            );
                            if client.accepts(&input) {
                                client.handle_input(input).unwrap();
                            }
                        }
                    }
                }
            }
        })
        .await
        .expect("ICE/DTLS/DataChannel must reach ready while route inspector is paused");
        assert!(ready);
        assert!(peer.stats.counts.lock().unwrap().ready_ms.is_some());
        assert_eq!(peer.stats.sockets[0].routes.lock().unwrap().stun.ready(), None);
        assert_eq!(peer.stats.sockets[0].routes.lock().unwrap().remote.ready(), None);

        gate.release();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (s, r) = {
                    let routes = peer.stats.sockets[0].routes.lock().unwrap();
                    (routes.stun.ready(), routes.remote.ready())
                };
                if s == Some(sample) && r == Some(sample) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("released inspector should publish route samples");
        drop(peer);

        // Late completion after session shutdown must not block drop or pollute a new session.
        let (gate_late, _gate_late_guard) = BoundedGate::new();
        let gate_late_in = gate_late.clone();
        let late_inspector: RouteInspectFn = Arc::new(move |_, _, _| {
            let released = gate_late_in.enter_and_wait(Duration::from_secs(3));
            released.then_some(sample)
        });
        let (_c1, _dc1, offer1, _p1) = make_test_client();
        let (peer1, _) = negotiate_on(
            &offer1,
            "route-late-session-1",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: true,
                },
                routes: RouteSampler::spawn(late_inspector),
                stun: ice::StunConfig::Default,
                stun_server: Some(fake_stun_addr),
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .unwrap();
        let gl = gate_late.clone();
        assert!(
            tokio::task::spawn_blocking(move || gl.wait_entered(1, Duration::from_secs(2)))
                .await
                .unwrap()
        );
        let weak_socket = Arc::downgrade(&peer1.stats.sockets[0]);
        drop(peer1);

        let (_c2, _dc2, offer2, _p2) = make_test_client();
        let (peer2, _) = negotiate_on(
            &offer2,
            "route-late-session-2",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: true,
                },
                routes: RouteSampler::system(),
                stun: ice::StunConfig::Default,
                stun_server: None,
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .unwrap();

        gate_late.release();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(weak_socket.upgrade().is_none());
        assert_eq!(
            peer2.stats.sockets[0].routes.lock().unwrap().stun,
            stats::RouteSlot::Empty
        );
        assert_eq!(
            peer2.stats.sockets[0].routes.lock().unwrap().remote,
            stats::RouteSlot::Empty
        );
    }

    #[tokio::test]
    async fn shared_route_sampler_bounds_concurrency_across_reconnects() {
        use std::net::{IpAddr, Ipv4Addr};

        let sample = loopback_route_sample();
        let fake_stun = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fake_stun_addr = fake_stun.local_addr().unwrap();
        let shared = Arc::new(tokio::sync::Semaphore::new(ROUTE_SAMPLE_CONCURRENCY));
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);

        let (gate1, _guard1) = BoundedGate::new();
        let g1_in = gate1.clone();
        let blocking: RouteInspectFn = Arc::new(move |_, _, _| {
            let released = g1_in.enter_and_wait(Duration::from_secs(3));
            released.then_some(sample)
        });

        let (_c1, _dc1, offer1, _p1) = make_test_client();
        let (mut peer1, _) = negotiate_on(
            &offer1,
            "reconnect-1",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: true,
                },
                routes: RouteSampler::spawn_with_permits(blocking, shared.clone()),
                stun: ice::StunConfig::Default,
                stun_server: Some(fake_stun_addr),
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .unwrap();
        peer1.candidate(format!(
            "candidate:1 1 udp 100 127.0.0.1 {} typ host",
            fake_stun_addr.port()
        ));
        let g1_wait = gate1.clone();
        assert!(
            tokio::task::spawn_blocking(move || {
                g1_wait.wait_entered(ROUTE_SAMPLE_CONCURRENCY, Duration::from_secs(2))
            })
            .await
            .unwrap()
        );
        assert_eq!(shared.available_permits(), 0);
        drop(peer1);

        // Reconnect while both shared permits are still held by session 1:
        // session 2 must not spawn more blocking work and must still send its STUN probe.
        let (gate2, _guard2) = BoundedGate::new();
        let g2_in = gate2.clone();
        let second_inspector: RouteInspectFn = Arc::new(move |_, _, _| {
            g2_in.enter_and_wait(Duration::from_secs(3));
            Some(sample)
        });
        let (_c2, _dc2, offer2, _p2) = make_test_client();
        let (mut peer2, _) = negotiate_on(
            &offer2,
            "reconnect-2",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: true,
                },
                routes: RouteSampler::spawn_with_permits(second_inspector, shared.clone()),
                stun: ice::StunConfig::Default,
                stun_server: Some(fake_stun_addr),
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .unwrap();
        peer2.candidate(format!(
            "candidate:2 1 udp 100 127.0.0.1 {} typ host",
            fake_stun_addr.port()
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while peer2.stats.sockets[0].probes.load(Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("reconnected session must still probe while shared permits are busy");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (s, r) = {
                    let routes = peer2.stats.sockets[0].routes.lock().unwrap();
                    (routes.stun, routes.remote)
                };
                if s == stats::RouteSlot::Unavailable && r == stats::RouteSlot::Unavailable {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("saturated shared sampler should drop without waiting");
        assert_eq!(gate2.entered(), 0);
        drop(peer2);

        // Releasing session 1 returns permits so session 3 inspects and publishes cleanly.
        gate1.release();
        tokio::time::timeout(Duration::from_secs(2), async {
            while shared.available_permits() < ROUTE_SAMPLE_CONCURRENCY {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        let immediate: RouteInspectFn = Arc::new(move |_, _, _| Some(sample));
        let (_c3, _dc3, offer3, _p3) = make_test_client();
        let (peer3, _) = negotiate_on(
            &offer3,
            "reconnect-3",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: true,
                },
                routes: RouteSampler::spawn_with_permits(immediate, shared),
                stun: ice::StunConfig::Default,
                stun_server: Some(fake_stun_addr),
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while peer3.stats.sockets[0].routes.lock().unwrap().stun.ready() != Some(sample) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("session after permit release should publish its route sample");
    }

    #[test]
    fn paused_route_inspector_timeout_allows_prompt_runtime_shutdown() {
        use std::net::{IpAddr, Ipv4Addr};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (gate, guard) = BoundedGate::new();
        // Exercise the timeout path directly without releasing before drop(rt);
        // keep guard alive until after shutdown so panics still wake the worker.
        let gate_in = gate.clone();
        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timed_out_in = timed_out.clone();

        rt.block_on(async {
            let fake_stun = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let fake_stun_addr = fake_stun.local_addr().unwrap();
            let (_c, _dc, offer, _p) = make_test_client();
            let inspector: RouteInspectFn = Arc::new(move |_, _, _| {
                if !gate_in.enter_and_wait(Duration::from_millis(60)) {
                    timed_out_in.store(true, Relaxed);
                }
                None
            });
            let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
            let (peer, _) = negotiate_on(
                &offer,
                "route-timeout-shutdown",
                std::future::pending(),
                PumpConfig {
                    mode: IceMode {
                        full: true,
                        isolated: true,
                    },
                    routes: RouteSampler::spawn(inspector),
                    stun: ice::StunConfig::Default,
                    stun_server: Some(fake_stun_addr),
                },
                vec![NetworkEntry {
                    addr: loopback,
                    index: 0,
                    on_link: Box::new(move |ip| ip == loopback),
                    kind: "loopback",
                }],
            )
            .await
            .unwrap();
            let g = gate.clone();
            assert!(
                tokio::task::spawn_blocking(move || g.wait_entered(1, Duration::from_secs(1)))
                    .await
                    .unwrap()
            );
            // Simulate early exit / timeout without releasing the gate manually.
            drop(peer);
        });

        let start = Instant::now();
        drop(rt);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "runtime shutdown took {:?}",
            start.elapsed()
        );
        assert!(timed_out.load(Relaxed));
        drop(guard);
    }

    #[tokio::test]
    async fn disabled_stun_skips_external_discovery_without_breaking_local_ready() {
        use std::net::{IpAddr, Ipv4Addr};
        let (mut client, dc_id, offer_sdp, pending) = make_test_client();
        let client_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_sock.local_addr().unwrap();
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (peer, answer_sdp) = negotiate_on(
            &offer_sdp,
            "disabled-stun-local-ready",
            std::future::pending(),
            PumpConfig {
                mode: IceMode {
                    full: true,
                    isolated: false,
                },
                routes: RouteSampler::system(),
                stun: ice::StunConfig::Disabled,
                stun_server: None,
            },
            vec![NetworkEntry {
                addr: loopback,
                index: 0,
                on_link: Box::new(move |ip| ip == loopback),
                kind: "loopback",
            }],
        )
        .await
        .unwrap();
        let answer = str0m::change::SdpAnswer::from_sdp_string(&answer_sdp).unwrap();
        client.sdp_api().accept_answer(pending, answer).unwrap();
        client
            .add_local_candidate(Candidate::host(client_addr, "udp").unwrap())
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut ready = false;
        let mut buf = [0u8; 4096];
        while Instant::now() < deadline && !ready {
            let next = loop {
                match client.poll_output().unwrap() {
                    Output::Timeout(when) => break when,
                    Output::Transmit(t) => {
                        let _ = client_sock.send_to(&t.contents, t.destination).await;
                    }
                    Output::Event(Event::ChannelData(msg))
                        if msg.id == dc_id && msg.data == b"ready" =>
                    {
                        ready = true;
                    }
                    Output::Event(_) => {}
                }
            };
            if ready {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(next.min(deadline).into()) => {
                    client.handle_input(Input::Timeout(Instant::now())).unwrap();
                }
                Ok((n, from)) = client_sock.recv_from(&mut buf) => {
                    if let Ok(contents) = buf[..n].try_into() {
                        let input = Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source: from,
                                destination: client_addr,
                                contents,
                            },
                        );
                        if client.accepts(&input) {
                            client.handle_input(input).unwrap();
                        }
                    }
                }
            }
        }
        assert!(ready, "local loopback WebRTC should still reach ready with stun=off");
        assert_eq!(peer.stats.sockets[0].probes.load(Relaxed), 0);
        let counts = peer.stats.counts.lock().unwrap();
        assert_eq!(counts.stun_mode, Some("off"));
        assert_eq!(counts.stun.outcome, ice::StunLookupOutcome::Disabled);
    }
}
