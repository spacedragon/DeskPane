//! One optional media path owned by one authenticated temporary desktop.
//! No standalone listener, signalling service, saved credentials or STUN servers.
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
    task: JoinHandle<Option<()>>,
}

impl Peer {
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
    negotiate(sdp, session, revoked)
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

async fn negotiate(
    sdp: &str,
    session: &str,
    revoked: impl std::future::Future<Output = ()> + Send + 'static,
) -> Option<(Peer, String)> {
    // ICE Lite is entirely passive. Learn the remote address only from
    // authenticated checks arriving on an eligible local socket.
    if sdp.lines().any(|l| l.starts_with("a=candidate:")) {
        return None;
    }
    let offer = SdpOffer::from_sdp_string(sdp).ok()?;
    let mut rtc = Rtc::builder()
        .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
        .set_ice_lite(true)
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
    for (net, kind) in deskpane_iroh::rtc_networks().into_iter().take(8) {
        let Ok(socket) = UdpSocket::bind((net.addr(), 0)).await else {
            continue;
        };
        let socket = Arc::new(socket);
        let local = socket.local_addr().ok()?;
        let candidate = Candidate::host(local, "udp").ok()?;
        if rtc.add_local_candidate(candidate).is_none() {
            continue;
        }
        sockets.push((local, socket.clone()));
        let counter = Arc::new(stats::Socket {
            kind,
            ..Default::default()
        });
        counters.push(counter.clone());
        let tx = packets.clone();
        readers.spawn(async move {
            let mut buf = [0; 2048];
            while let Ok((len, SocketAddr::V4(from))) = socket.recv_from(&mut buf).await {
                if stats::binding(&buf[..len], [0, 1]) {
                    counter.checks.fetch_add(1, Relaxed);
                    if net.contains(from.ip()) {
                        counter.on_link.fetch_add(1, Relaxed);
                    }
                }
                if net.contains(from.ip())
                    && (from.ip().is_private() || from.ip().is_loopback())
                    && tx
                        .send((local, SocketAddr::V4(from), buf[..len].to_vec()))
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });
    }
    if sockets.is_empty() {
        return None;
    }
    let answer = rtc.sdp_api().accept_offer(offer).ok()?.to_sdp_string();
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
                outcome = pump(rtc, sockets, rx, samples, commands, &progress) => outcome,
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
    sockets: Vec<(SocketAddr, Arc<UdpSocket>)>,
    mut packets: mpsc::Receiver<Packet>,
    mut media: mpsc::Receiver<Sample>,
    commands: mpsc::Sender<WireMessage>,
    stats: &Stats,
) -> Option<()> {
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
                    let i = sockets.iter().position(|(addr, _)| *addr == t.source)?;
                    sockets[i]
                        .1
                        .send_to(&t.contents, t.destination)
                        .await
                        .ok()?;
                    if stats::binding(&t.contents, [1, 1]) {
                        stats.sockets[i].responses.fetch_add(1, Relaxed);
                    }
                }
                Output::Event(event) => match event {
                    Event::IceConnectionStateChange(state) => {
                        stats.counts.lock().unwrap().ice = Some(state)
                    }
                    Event::PeerStats(peer) => {
                        let mut counts = stats.counts.lock().unwrap();
                        counts.rtp_bytes = peer.bytes_tx;
                        counts.selected = peer.selected_candidate_pair.and_then(|p| {
                            sockets.iter().position(|(addr, _)| *addr == p.local.addr)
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
            packet = packets.recv() => {
                let (destination, source, bytes) = packet?;
                let Ok(contents) = bytes.as_slice().try_into() else { continue };
                let input = Input::Receive(Instant::now(), Receive { proto: Protocol::Udp, source, destination, contents });
                if rtc.accepts(&input) { rtc.handle_input(input).ok()?; }
            }
            sample = media.recv(), if channel.is_some() => match sample? {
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
            task,
        });
        assert!(matches!(
            receive(&mut peer).await.body,
            MessageBody::RtcStop { .. }
        ));
    }
}
