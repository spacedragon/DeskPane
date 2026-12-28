//! One optional media path owned by one authenticated temporary desktop.
//! No standalone listener, signalling service, saved credentials or STUN servers.
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use deskpane_protocol::{MessageBody, WireMessage};
use str0m::{
    change::SdpOffer,
    channel::ChannelId,
    format::Codec,
    media::{Frequency, MediaKind, MediaTime, Mid},
    net::{Protocol, Receive},
    Candidate, Event, Input, Output, Rtc,
};
use tokio::{net::UdpSocket, sync::mpsc, task::JoinHandle};
use tracing::instrument::WithSubscriber;

pub(crate) enum Sample {
    Video {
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
    pub media: Sink,
    incoming: mpsc::Receiver<WireMessage>,
    task: JoinHandle<Option<()>>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) async fn receive(peer: &mut Option<Peer>) -> WireMessage {
    let Some(peer) = peer else {
        return std::future::pending().await;
    };
    peer.incoming.recv().await.unwrap_or_else(|| {
        WireMessage::v1(MessageBody::RtcStop {
            reason: "closed".into(),
        })
    })
}

pub(crate) async fn accept(sdp: &str) -> Option<(Peer, String)> {
    // Keep third-party diagnostics (including descriptions and ICE addresses)
    // out of the application's logs, even at trace level.
    negotiate(sdp)
        .with_subscriber(tracing::Dispatch::none())
        .await
}

async fn negotiate(sdp: &str) -> Option<(Peer, String)> {
    let offer = SdpOffer::from_sdp_string(sdp).ok()?;
    let mut rtc = Rtc::builder()
        .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
        .set_ice_lite(true)
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, false)
        .set_sctp_max_message_size(4096)
        .build(Instant::now());
    let mut sockets = Vec::new();
    let (packets, rx) = mpsc::channel(128);
    let mut readers = tokio::task::JoinSet::new();
    for net in deskpane_iroh::rtc_networks().into_iter().take(8) {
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
        let tx = packets.clone();
        readers.spawn(async move {
            let mut buf = [0; 2048];
            while let Ok((len, SocketAddr::V4(from))) = socket.recv_from(&mut buf).await {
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
    let task = tokio::spawn(
        async move {
            let _readers = readers;
            pump(rtc, sockets, rx, samples, commands).await
        }
        .with_subscriber(tracing::Dispatch::none()),
    );
    Some((
        Peer {
            media,
            incoming,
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
        MessageBody::InputEvent(_)
        | MessageBody::VideoPresented(_)
        | MessageBody::ReleaseAllInput(_) => {}
        MessageBody::ControlState(s) if s.active && s.reason == "ready" => {}
        _ => return None,
    }
    let msg = WireMessage::v1(body);
    msg.validate().ok()?;
    Some(msg)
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
) -> Option<()> {
    let start = Instant::now();
    let mut deadline = start + Duration::from_secs(8);
    let mut channel = None;
    let (mut video, mut audio): (Option<Mid>, Option<Mid>) = (None, None);
    let (mut ticks, mut sound) = (0u64, 0u64);
    let mut last_pli = None;
    while rtc.is_alive() && Instant::now() < deadline && !commands.is_closed() {
        let next = loop {
            match rtc.poll_output().ok()? {
                Output::Timeout(when) => break when,
                Output::Transmit(t) => {
                    let (_, socket) = sockets.iter().find(|(addr, _)| *addr == t.source)?;
                    socket.send_to(&t.contents, t.destination).await.ok()?;
                }
                Output::Event(event) => match event {
                    Event::MediaAdded(m) => match m.kind {
                        MediaKind::Video => video = Some(m.mid),
                        MediaKind::Audio => audio = Some(m.mid),
                    },
                    Event::ChannelOpen(id, label) => {
                        if label != "deskpane-v1" || channel.is_some() {
                            return None;
                        }
                        channel = Some(id);
                        send(&mut rtc, id, b"ready")?;
                    }
                    Event::ChannelClose(_) => return None,
                    Event::ChannelData(msg) if Some(msg.id) == channel && !msg.binary => {
                        if msg.data == b"ping" {
                            deadline = Instant::now() + Duration::from_secs(3);
                            send(&mut rtc, msg.id, b"pong")?;
                        } else {
                            commands.try_send(command(&msg.data)?).ok()?;
                        }
                    }
                    Event::KeyframeRequest(_)
                        if last_pli.is_none_or(|at: Instant| {
                            at.elapsed() >= Duration::from_millis(500)
                        }) =>
                    {
                        last_pli = Some(Instant::now());
                        commands
                            .try_send(WireMessage::v1(MessageBody::RequestIdr(
                                deskpane_protocol::RequestIdr {
                                    stream_id: 0,
                                    reason: "rtc_pli".into(),
                                    epoch: None,
                                    decoded_ltr: None,
                                },
                            )))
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
                    sound += samples;
                }
                Sample::Video { epoch, seq, key, data } => {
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
                }
            }
        }
    }
    None
}
