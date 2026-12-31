//! Real sender, gate and loopback QUIC with an encoder that cannot rewind.
//! Payloads are synthetic. No portal, capture device or relay is used.
use super::*;
use deskpane_iroh::{
    iroh::endpoint::presets, media_transport_config, read_media_uni_frame, Endpoint, RelayMode,
    ALPN_V2,
};
use deskpane_media_win::EncoderTier;
use deskpane_protocol::{RequestIdr, VideoCodec};
use std::sync::atomic::AtomicUsize;
use tokio::time::{sleep, timeout};

const KEY: usize = 52172;

struct Mock(Mutex<Option<VideoSink>>, Arc<AtomicUsize>);
struct Handle(Arc<AtomicUsize>);
impl VideoStreamProducerHandle for Handle {
    fn stop(&self) {}
    fn request_idr(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
impl VideoStreamProvider for Mock {
    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        assert!(config.recovery.is_none());
        *self.0.lock().unwrap() = Some(sink);
        Ok(Box::new(Handle(self.1.clone())))
    }
}

struct Rig {
    _ends: (Endpoint, Endpoint),
    tx: Connection,
    rx: Connection,
    idr: Arc<AtomicUsize>,
}

struct Live {
    video: ActiveVideoStream,
    sink: VideoSink,
    _status: mpsc::UnboundedReceiver<(u32, VideoStreamStatus)>,
}

impl Rig {
    async fn new() -> Self {
        let endpoint = || {
            Endpoint::builder(presets::Minimal)
                .transport_config(media_transport_config())
                .alpns(vec![ALPN_V2.to_vec()])
                .relay_mode(RelayMode::Disabled)
                .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
                .unwrap()
                .bind()
        };
        let (host, client) = (endpoint().await.unwrap(), endpoint().await.unwrap());
        let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(
            host.bound_sockets()
                .into_iter()
                .find(|a| a.ip().is_loopback())
                .unwrap(),
        );
        let (rx, tx) = tokio::join!(client.connect(addr, ALPN_V2), async {
            host.accept().await.unwrap().await.unwrap()
        });
        Self {
            rx: rx.unwrap(),
            tx,
            _ends: (host, client),
            idr: Default::default(),
        }
    }

    fn start(&self) -> Live {
        let provider = Mock(Mutex::new(None), self.idr.clone());
        let (status_tx, status) = mpsc::unbounded_channel();
        let video = ActiveVideoStream::start(
            &provider,
            &StartStream {
                policy: None,
                stream_id: 0,
                target: CaptureTarget::Display {
                    display_id: "fixture".into(),
                },
                codec_prefs: vec![VideoCodec::H264],
                max_width: 1280,
                max_height: 800,
                scale_factor: 1.,
                max_fps: 30,
                cursor_mode: Default::default(),
            },
            None,
            true,
            self.tx.clone(),
            status_tx,
            (true, false, false, false),
        )
        .unwrap();
        let sink = provider.0.lock().unwrap().take().unwrap();
        sink.push(StreamPipelineEvent::Started {
            stream_id: 0,
            codec: VideoCodec::H264,
            tier: EncoderTier::X264,
            width: 1280,
            height: 800,
            fps: 30,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        });
        Live {
            video,
            sink,
            _status: status,
        }
    }
}

impl Live {
    // Mirror the portal route: a capture sample precedes every access unit.
    fn push(&self, is_idr: bool, bytes: usize) {
        self.sink.push(StreamPipelineEvent::Capture {
            acquire: Default::default(),
            polled_at: Instant::now(),
            desktop_id: 1,
            idle: false,
            reused: false,
            wait_us: 0,
            convert_us: 0,
            encode_us: 0,
            target_bps: 3_500_000,
            rate: (false, None),
        });
        self.sink
            .push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                recovery: Default::default(),
                codec: VideoCodec::H264,
                is_idr,
                capture_ts_us: 1,
                width: 1280,
                height: 800,
                annex_b: vec![if is_idr { 0x65 } else { 0x41 }; bytes],
            }));
    }

    fn ack(&self, h: &MediaDatagramHeader) {
        self.video.ack(VideoPresented {
            epoch: h.video_epoch().unwrap(),
            seq: h.frame_seq,
        });
    }

    fn resync(&self) {
        // Clients without HEVC recovery cannot name the rejected epoch.
        self.video.resync(&RequestIdr {
            stream_id: 0,
            epoch: None,
            decoded_ltr: None,
            reason: "fixture".into(),
        });
    }

    fn stats(&self) -> (u32, u32, u32) {
        let g = self.video.gate.lock().unwrap();
        (g.stats.queue_full, g.stats.expired, g.stats.timeouts)
    }
}

async fn next(conn: &Connection) -> Result<(MediaDatagramHeader, Vec<u8>), String> {
    let mut stream = timeout(Duration::from_secs(1), conn.accept_uni())
        .await
        .map_err(|_| "no frame")?
        .map_err(|e| e.to_string())?;
    timeout(Duration::from_secs(1), read_media_uni_frame(&mut stream))
        .await
        .map_err(|_| "stalled frame".to_string())?
        .map_err(|e| e.to_string())
}

// The observed receiver consumed 8192 bytes, then was still waiting when the
// stream was reset. Continue reading after `burst` and a further delay.
async fn slow_key(
    conn: &Connection,
    delay: u64,
    burst: impl FnOnce(),
) -> Result<MediaDatagramHeader, String> {
    let mut stream = conn.accept_uni().await.map_err(|e| e.to_string())?;
    let mut head = [0; deskpane_protocol::MEDIA_HEADER_LEN];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| e.to_string())?;
    stream
        .read_exact(&mut [0; 8192])
        .await
        .map_err(|e| e.to_string())?;
    burst();
    sleep(Duration::from_millis(delay)).await;
    let rest = timeout(Duration::from_secs(1), stream.read_to_end(KEY))
        .await
        .map_err(|_| "stalled key".to_string())?
        .map_err(|e| e.to_string())?;
    assert_eq!(rest.len() + 8192, KEY);
    Ok(MediaDatagramHeader::decode(&head).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn burst_behind_a_slow_first_key_cannot_reset_it() {
    let rig = Rig::new().await;
    let live = rig.start();
    live.push(true, KEY);
    let key = slow_key(&rig.rx, 140, || {
        for _ in 0..3 {
            live.push(false, 2000);
        }
    })
    .await
    .expect("first key frame must survive the burst");
    assert!(key.is_idr());
    live.ack(&key);
    // Accepted successors stay in order. Nothing after the gap may follow.
    live.push(false, 2000);
    for n in 1..=2 {
        let (h, _) = next(&rig.rx).await.unwrap();
        assert_eq!(h.frame_seq, key.frame_seq + n);
        assert_eq!(h.video_epoch(), key.video_epoch());
    }
    assert!(timeout(Duration::from_millis(80), rig.rx.accept_uni())
        .await
        .is_err());
    // A desktop that then goes static still receives its latest content.
    live.video.health(true);
    assert_eq!(rig.idr.load(Ordering::SeqCst), 1);
    live.push(true, KEY);
    live.push(false, 2000);
    let (a, _) = next(&rig.rx).await.unwrap();
    let (b, _) = next(&rig.rx).await.unwrap();
    assert!(a.is_idr() && b.frame_seq == a.frame_seq + 1);
    assert_eq!(live.stats(), (1, 0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn deltas_waiting_for_a_slow_key_neither_expire_nor_reset_it() {
    let rig = Rig::new().await;
    let live = rig.start();
    // Near the reference decoder's key size bound at 4 Mbit/s.
    live.push(true, 180_000);
    let mut stream = rig.rx.accept_uni().await.unwrap();
    live.push(false, 2000);
    live.push(false, 2000);
    let (key, body) = timeout(Duration::from_secs(1), read_media_uni_frame(&mut stream))
        .await
        .unwrap()
        .expect("key frame must survive waiting deltas");
    assert_eq!(body.len(), 180_000);
    for n in 1..=2 {
        assert_eq!(next(&rig.rx).await.unwrap().0.frame_seq, key.frame_seq + n);
    }
    assert_eq!(live.stats(), (0, 0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn lone_static_key_needs_no_successor_or_replacement() {
    let rig = Rig::new().await;
    let live = rig.start();
    live.push(true, KEY);
    let key = slow_key(&rig.rx, 140, || ()).await.unwrap();
    live.ack(&key);
    for _ in 0..3 {
        let health = live.video.health(true);
        assert_eq!(health.latest, Some(key.frame_seq));
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(rig.idr.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn explicit_resync_restarts_once_and_spares_its_replacement() {
    let rig = Rig::new().await;
    let live = rig.start();
    live.push(true, KEY);
    let (old, _) = next(&rig.rx).await.unwrap();
    live.ack(&old);
    live.resync();
    assert_eq!(rig.idr.load(Ordering::SeqCst), 1);
    live.push(false, 2000); // A leftover of the rejected chain.
    live.push(true, KEY);
    sleep(Duration::from_millis(260)).await; // Past the request rate limit.
    let (key, _) = next(&rig.rx).await.unwrap();
    assert!(key.is_idr() && key.video_epoch() != old.video_epoch());
    // A rejected epoch must also be left when the tail was already cut.
    live.resync();
    live.push(true, KEY);
    let (last, _) = next(&rig.rx).await.unwrap();
    assert_ne!(last.video_epoch(), key.video_epoch());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn every_restart_on_one_connection_delivers_its_first_key() {
    let rig = Rig::new().await;
    for _ in 0..4 {
        let live = rig.start();
        live.push(true, KEY);
        let key = slow_key(&rig.rx, 60, || {
            for _ in 0..5 {
                live.push(false, 2000);
            }
        })
        .await
        .expect("visibility restart must show its first key");
        live.ack(&key);
        for n in 1..=2 {
            assert_eq!(next(&rig.rx).await.unwrap().0.frame_seq, key.frame_seq + n);
        }
        live.video.stop();
    }
}

// Periodic keys arrive in a live epoch, where the client allows 200 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn sustained_stream_delivers_periodic_keys_in_the_reader_budget() {
    let rig = Rig::new().await;
    let mut live = rig.start();
    // Like the capture helper, skip a picture before encoding it unless the
    // send queue has room. Scheduling delays must not turn into lost frames.
    let queued = Arc::new(AtomicUsize::new(0));
    let encoded = AtomicUsize::new(0);
    let sent = queued.clone();
    live.sink.on_release(move || {
        sent.fetch_sub(1, Ordering::SeqCst);
    });
    let produce = async {
        let mut tick = tokio::time::interval(Duration::from_millis(33));
        for _ in 0..150 {
            tick.tick().await;
            if queued.load(Ordering::SeqCst) < 2 {
                queued.fetch_add(1, Ordering::SeqCst);
                let key = encoded.fetch_add(1, Ordering::SeqCst).is_multiple_of(30);
                live.push(key, if key { 110_000 } else { 9_000 });
            }
        }
        sleep(Duration::from_millis(300)).await;
    };
    let mut seen = Vec::new();
    let consume = async {
        loop {
            let mut stream = rig.rx.accept_uni().await.unwrap();
            let at = Instant::now();
            let (h, _) = read_media_uni_frame(&mut stream)
                .await
                .expect("no frame may be reset");
            if h.is_idr() {
                assert!(
                    at.elapsed() < Duration::from_millis(200),
                    "{:?}",
                    at.elapsed()
                );
            } else {
                assert_eq!(h.frame_seq, seen.last().unwrap() + 1);
            }
            live.ack(&h);
            seen.push(h.frame_seq);
        }
    };
    tokio::select! { _ = produce => (), _ = consume => () }
    assert_eq!(live.stats(), (0, 0, 0));
    assert_eq!(seen.len(), encoded.load(Ordering::SeqCst));
}

fn gate_with_key(key: u16) -> Gate {
    let mut g = Gate::new(30);
    g.chain = true;
    g.awaiting_key = false;
    g.key = Some(key);
    g.sent.extend([key, key.wrapping_add(1)]);
    g
}

fn event(g: &Gate, seq: u16, is_idr: bool, ok: bool) -> DeliveryEvent {
    if ok {
        DeliveryEvent::Acked {
            epoch: g.epoch,
            seq,
            bytes: 1,
            is_idr,
            delivery_ms: 1,
            quic_rtt_ms: 1,
        }
    } else {
        DeliveryEvent::Expired {
            epoch: g.epoch,
            seq,
            bytes: 1,
            is_idr,
            elapsed_ms: 1,
        }
    }
}

#[test]
fn lost_successor_waits_for_its_key_before_changing_epoch() {
    // Include sequence wraparound.
    for key in [5, u16::MAX] {
        let mut g = gate_with_key(key);
        let epoch = g.epoch;
        g.delivery(event(&g, key.wrapping_add(1), false, false));
        assert!(g.epoch == epoch && g.awaiting_key && g.fence && g.lost.is_some());
        g.delivery(event(&g, key, true, true));
        assert!(g.epoch != epoch && g.awaiting_key && !g.fence && g.key.is_none());
    }
    // A local expiry was never visible. The same epoch can continue.
    let mut g = gate_with_key(5);
    let epoch = g.epoch;
    assert!(g.cut(6, false));
    g.delivery(event(&g, 5, true, true));
    assert!(g.epoch == epoch && g.awaiting_key && g.key.is_none());
    // Loss in the previous chain does not damage a newer pending key.
    let mut g = gate_with_key(5);
    assert!(g.cut(4, true) && !g.awaiting_key && !g.fence);
    // Until that key is written, the rest of the old chain stays cut.
    assert_eq!(g.lost, Some(4));
}

#[test]
fn failed_or_usable_key_keeps_the_normal_reset() {
    let mut g = gate_with_key(5);
    let epoch = g.epoch;
    g.delivery(event(&g, 5, true, false));
    assert!(g.epoch != epoch && g.awaiting_key);
    let mut g = gate_with_key(5);
    let epoch = g.epoch;
    g.delivery(event(&g, 5, true, true));
    assert!(g.epoch == epoch && g.key.is_none());
    g.delivery(event(&g, 6, false, false));
    assert!(g.epoch != epoch && g.awaiting_key);
    // Encoders with other contracts never enter this path.
    let mut g = gate_with_key(5);
    g.chain = false;
    assert!(!g.cut(6, false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn every_frame_is_released_once_on_every_exit() {
    let rig = Rig::new().await;
    let mut live = rig.start();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    live.sink.on_release(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    });
    live.push(false, 100); // No key yet.
    assert_eq!(count.load(Ordering::SeqCst), 1);
    live.push(true, KEY);
    for _ in 0..5 {
        live.push(false, 2000); // Two or three fit, the rest is cut.
    }
    while next(&rig.rx).await.is_ok() {}
    assert_eq!(count.load(Ordering::SeqCst), 7);
    live.push(true, KEY);
    live.push(false, 2000);
    live.video.stop();
    live.push(false, 2000);
    sleep(Duration::from_millis(50)).await;
    assert_eq!(count.load(Ordering::SeqCst), 10);
}

// A request sent before the client learned of the new epoch arrives while
// the replacement is still being written.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn delayed_duplicate_request_spares_the_replacement_key() {
    let rig = Rig::new().await;
    let live = rig.start();
    live.push(true, KEY);
    let (old, _) = next(&rig.rx).await.unwrap();
    live.resync();
    live.push(true, KEY);
    live.video.gate.lock().unwrap().last_request = None;
    live.resync();
    let (key, _) = next(&rig.rx).await.unwrap();
    assert_ne!(key.video_epoch(), old.video_epoch());
    assert_eq!(rig.idr.load(Ordering::SeqCst), 1);
}

type Arrival = (Instant, Option<(u32, u16, bool)>);

// A receiver on its own thread. Blocking that thread stops reads and ACKs
// alike, as a wireless latency spike does, without losing any data.
struct Remote {
    stall: std::sync::mpsc::Sender<Duration>,
    seen: Arc<Mutex<Vec<Arrival>>>,
}

async fn remote(idr: Arc<AtomicUsize>) -> (Rig, Remote) {
    let endpoint = || {
        Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .alpns(vec![ALPN_V2.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind()
    };
    let host = endpoint().await.unwrap();
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(
        host.bound_sockets()
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .unwrap(),
    );
    let seen: Arc<Mutex<Vec<Arrival>>> = Default::default();
    let (stall, stalls) = std::sync::mpsc::channel::<Duration>();
    let (ready_tx, ready) = tokio::sync::oneshot::channel();
    let rows = seen.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let client = endpoint().await.unwrap();
            let conn = client.connect(addr, ALPN_V2).await.unwrap();
            let _ = ready_tx.send((client, conn.clone()));
            let mut tick = tokio::time::interval(Duration::from_millis(5));
            let mut reads = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    stream = conn.accept_uni() => {
                        let Ok(mut stream) = stream else { return };
                        reads.spawn(async move {
                            read_media_uni_frame(&mut stream).await.ok().map(|(h, _)| {
                                (h.video_epoch().unwrap(), h.frame_seq, h.is_idr())
                            })
                        });
                    }
                    Some(frame) = reads.join_next(), if !reads.is_empty() => {
                        rows.lock().unwrap().push((Instant::now(), frame.unwrap()));
                    }
                    _ = tick.tick() => match stalls.try_recv() {
                        Ok(time) => std::thread::sleep(time),
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                        _ => (),
                    }
                }
            }
        });
    });
    let tx = host.accept().await.unwrap().await.unwrap();
    let (client, rx) = ready.await.unwrap();
    let rig = Rig {
        _ends: (host, client),
        tx,
        rx,
        idr,
    };
    (rig, Remote { stall, seen })
}

// Produce for `frames` periods with the helper's credit. A requested IDR
// replaces the next picture, as an encoder restart would.
async fn produce(
    live: &mut Live,
    idr: &AtomicUsize,
    frames: usize,
    period: u64,
    faults: &Mutex<[u32; 4]>,
) {
    produce_with_keys(live, idr, frames, period, 0, faults).await;
}

// The same with every `key_every`th picture as a key, unless that is zero.
async fn produce_with_keys(
    live: &mut Live,
    idr: &AtomicUsize,
    frames: usize,
    period: u64,
    key_every: usize,
    faults: &Mutex<[u32; 4]>,
) {
    let queued = Arc::new(AtomicUsize::new(0));
    let sent = queued.clone();
    live.sink.on_release(move || {
        let _ = sent.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
    });
    let mut served = idr.load(Ordering::SeqCst);
    let mut since_key = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(period));
    for n in 0..frames {
        tick.tick().await;
        if n % 5 == 4 {
            // Each report clears the counters, so add up all of them.
            if let Some(w) = live.video.health(true).window {
                let mut sum = faults.lock().unwrap();
                for (total, n) in
                    sum.iter_mut()
                        .zip([w.queue_full, w.expired, w.timeouts, w.send_failed])
                {
                    *total += n;
                }
            }
        }
        if queued.load(Ordering::SeqCst) < 2 {
            queued.fetch_add(1, Ordering::SeqCst);
            let asked = idr.load(Ordering::SeqCst);
            since_key += 1;
            let key = asked != served || since_key == key_every;
            served = asked;
            if key {
                since_key = 0;
            }
            live.push(key, if key { 70_000 } else { 14_000 });
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn latency_spikes_neither_change_epoch_nor_restart_the_encoder() {
    // Full motion, then the sparse repeats of a static screen. Then the
    // same with frequent periodic keys in the stream.
    for (frames, period, spike, key_every) in [
        (45, 33, 250, 0),
        (45, 33, 400, 0),
        (6, 400, 300, 0),
        (45, 33, 250, 6),
        (45, 33, 400, 6),
    ] {
        let idr = Arc::new(AtomicUsize::new(0));
        let (rig, remote) = remote(idr.clone()).await;
        let mut live = rig.start();
        live.push(true, 70_000);
        sleep(Duration::from_millis(200)).await;
        let epoch = live.video.gate.lock().unwrap().epoch;
        let faults = Mutex::default();
        let spikes = async {
            sleep(Duration::from_millis(390)).await;
            remote.stall.send(Duration::from_millis(spike)).unwrap();
            std::future::pending::<()>().await
        };
        tokio::select! {
            _ = produce_with_keys(&mut live, &idr, frames, period, key_every, &faults) => (),
            _ = spikes => (),
        }
        sleep(Duration::from_millis(300)).await;
        let seen = remote.seen.lock().unwrap();
        let (full, expired, timeouts) = live.stats();
        let total = *faults.lock().unwrap();
        assert!(
            seen.iter().all(|r| r.1.is_some()) && total == [0; 4],
            "reset at {spike} ms, full/expired/timeouts/failed {total:?} + {full}/{expired}/{timeouts}"
        );
        assert_eq!((full, expired, timeouts), (0, 0, 0));
        assert!(
            seen.iter().all(|r| r.1.unwrap().0 == epoch),
            "epoch at {spike} ms"
        );
        assert_eq!(idr.load(Ordering::SeqCst), 0, "encoder restart");
        // QUIC streams may complete out of order, but none may be missing.
        let mut order: Vec<_> = seen.iter().map(|r| r.1.unwrap().1).collect();
        order.sort_unstable();
        assert!(order.windows(2).all(|w| w[1] == w[0] + 1));
        assert!(seen.len() > 5);
    }
}

// The Host abandons an epoch on its own. The client's request about that
// epoch is already under way and cannot name it.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn request_about_an_abandoned_epoch_spares_the_replacement_key() {
    let rig = Rig::new().await;
    let live = rig.start();
    live.push(true, KEY);
    let (old, _) = next(&rig.rx).await.unwrap();
    live.ack(&old);
    live.video.gate.lock().unwrap().failure();
    live.video.health(true);
    live.push(true, KEY);
    let key = slow_key(&rig.rx, 60, || {
        live.video.gate.lock().unwrap().last_request = None;
        live.resync();
    })
    .await
    .expect("replacement key must survive the old request");
    assert_ne!(key.video_epoch(), old.video_epoch());
    assert_eq!(rig.idr.load(Ordering::SeqCst), 1);
    // A repeated request is about this epoch and must still be honoured.
    live.video.gate.lock().unwrap().last_request = None;
    live.resync();
    assert_eq!(rig.idr.load(Ordering::SeqCst), 2);
}

// No credit at all: twice the negotiated rate and above the pacing rate.
// Overflow may drop tails, but never resets a frame or breaks the chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn sustained_overload_without_credit_only_cuts_tails() {
    let rig = Rig::new().await;
    let live = rig.start();
    let epoch = live.video.gate.lock().unwrap().epoch;
    let produce = async {
        let mut tick = tokio::time::interval(Duration::from_millis(16));
        for n in 0..240 {
            tick.tick().await;
            live.push(n % 30 == 0, if n % 30 == 0 { 110_000 } else { 20_000 });
        }
        sleep(Duration::from_millis(300)).await;
    };
    let (mut last, mut keys, mut deltas) = (None, 0, 0);
    let consume = async {
        loop {
            let (h, _) = next(&rig.rx).await.expect("no frame may be reset");
            assert_eq!(h.video_epoch(), Some(epoch));
            if h.is_idr() {
                keys += 1;
            } else {
                deltas += 1;
                assert_eq!(Some(h.frame_seq), last.map(|n: u16| n + 1));
            }
            last = Some(h.frame_seq);
            live.ack(&h);
        }
    };
    tokio::select! { _ = produce => (), _ = consume => () }
    let (full, expired, timeouts) = live.stats();
    assert!(full > 0 && keys >= 6 && deltas > keys);
    assert_eq!((expired, timeouts), (0, 0));
}

// Tolerance must not hide a dead path. Past the limits the epoch is fenced
// and a fresh key continues the stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn long_outage_is_fenced_and_resumes_from_a_new_key() {
    let idr = Arc::new(AtomicUsize::new(0));
    let (rig, remote) = remote(idr.clone()).await;
    let mut live = rig.start();
    live.push(true, 70_000);
    sleep(Duration::from_millis(200)).await;
    let epoch = live.video.gate.lock().unwrap().epoch;
    remote.stall.send(Duration::from_millis(1800)).unwrap();
    produce(&mut live, &idr, 110, 33, &Mutex::default()).await;
    sleep(Duration::from_millis(300)).await;
    assert!(idr.load(Ordering::SeqCst) >= 1);
    let seen = remote.seen.lock().unwrap();
    let fresh: Vec<_> = seen
        .iter()
        .filter_map(|r| r.1)
        .filter(|f| f.0 != epoch)
        .collect();
    assert!(fresh.iter().any(|f| f.2), "no replacement key");
    assert!(fresh.len() > 10, "stream did not resume");
}

// A periodic key written during the outage may continue the same epoch. Then
// no restart is needed, but the picture must return as soon and stay whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn long_outage_resumes_from_a_newer_periodic_key() {
    let idr = Arc::new(AtomicUsize::new(0));
    let (rig, remote) = remote(idr.clone()).await;
    let mut live = rig.start();
    live.push(true, 70_000);
    sleep(Duration::from_millis(200)).await;
    let end = Instant::now() + Duration::from_millis(1800);
    remote.stall.send(Duration::from_millis(1800)).unwrap();
    produce_with_keys(&mut live, &idr, 110, 33, 6, &Mutex::default()).await;
    sleep(Duration::from_millis(300)).await;
    let seen = remote.seen.lock().unwrap();
    let back: Vec<_> = seen.iter().filter(|r| r.0 >= end).collect();
    let first = back.iter().find(|r| r.1.is_some_and(|f| f.2));
    let first = first.expect("no key after the outage");
    assert!(first.0 - end < Duration::from_millis(400));
    // From the newest epoch's first key on, no frame may be missing.
    let epoch_now = back.iter().filter_map(|r| r.1).map(|f| f.0).max().unwrap();
    let mut fresh: Vec<_> = back
        .iter()
        .filter_map(|r| r.1)
        .filter(|f| f.0 == epoch_now)
        .collect();
    fresh.sort_by_key(|f| f.1);
    fresh.drain(..fresh.iter().position(|f| f.2).unwrap());
    assert!(fresh.len() > 10, "stream did not resume");
    assert!(fresh.windows(2).all(|w| w[1].1 == w[0].1 + 1));
}

async fn until(what: &str, done: impl Fn() -> bool) {
    timeout(Duration::from_secs(3), async {
        while !done() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

// Frame 2 fails only after the next key, frame 3, was written. The failure is
// injected, everything else is the real sender. Include sequence wraparound.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn late_failure_before_a_written_key_spares_the_new_chain() {
    for (start, acked) in [
        (0, false),
        (0, true),
        (u16::MAX - 2, false),
        (u16::MAX - 2, true),
    ] {
        let idr = Arc::new(AtomicUsize::new(0));
        let (rig, remote) = remote(idr.clone()).await;
        let live = rig.start();
        live.video.gate.lock().unwrap().seq = start;
        let nth = |n| start.wrapping_add(n);
        live.push(true, KEY);
        live.push(false, 2000);
        until("old chain", || remote.seen.lock().unwrap().len() == 2).await;
        until("old acks", || live.video.tracker.in_flight_frames() == 0).await;
        if !acked {
            remote.stall.send(Duration::from_millis(200)).unwrap();
            sleep(Duration::from_millis(20)).await;
        }
        live.push(true, KEY);
        let gate = || live.video.gate.lock().unwrap();
        until("key written", || gate().sent.back() == Some(&nth(3))).await;
        if acked {
            until("key acked", || gate().key.is_none()).await;
        }
        let epoch = {
            let mut g = gate();
            assert_eq!(g.key, (!acked).then_some(nth(3)));
            let late = event(&g, nth(2), false, false);
            let epoch = g.epoch;
            g.delivery(late);
            epoch
        };
        for _ in 0..3 {
            live.push(false, 2000);
            sleep(Duration::from_millis(33)).await;
        }
        sleep(Duration::from_millis(300)).await;
        let mut seen: Vec<_> = remote.seen.lock().unwrap().iter().map(|r| r.1).collect();
        seen.sort_by_key(|f| f.map(|f| f.1.wrapping_sub(start)));
        let expected: Vec<_> = (1..=6)
            .map(|n| Some((epoch, nth(n), n == 1 || n == 3)))
            .collect();
        assert_eq!(seen, expected, "start {start}, key acked {acked}");
        assert_eq!(gate().epoch, epoch);
        live.video.health(true);
        assert_eq!(idr.load(Ordering::SeqCst), 0, "encoder restart");
    }
}

// Fill the flight window while the receiver stalls, then queue a periodic key.
async fn key_behind_a_full_window(stall: u64) -> (Rig, Remote, Live, u32) {
    let (rig, remote) = remote(Default::default()).await;
    let live = rig.start();
    live.push(true, 70_000);
    until("first key", || remote.seen.lock().unwrap().len() == 1).await;
    until("first ack", || live.video.tracker.in_flight_frames() == 0).await;
    let epoch = live.video.gate.lock().unwrap().epoch;
    remote.stall.send(Duration::from_millis(stall)).unwrap();
    sleep(Duration::from_millis(20)).await;
    for n in 1..=4 {
        live.push(false, 14_000);
        until("window", || live.video.tracker.in_flight_frames() == n).await;
    }
    live.push(true, 70_000);
    live.push(false, 14_000);
    (rig, remote, live, epoch)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn periodic_key_waits_out_a_latency_spike_behind_a_full_window() {
    for spike in [250, 400] {
        let (rig, remote, live, epoch) = key_behind_a_full_window(spike).await;
        sleep(Duration::from_millis(120)).await;
        assert_eq!(live.stats(), (0, 0, 0), "{spike} ms");
        // Waiting must not exceed the frame limit.
        assert_eq!(live.video.tracker.in_flight_frames(), 4);
        sleep(Duration::from_millis(spike + 200)).await;
        let mut seen: Vec<_> = remote.seen.lock().unwrap().iter().map(|r| r.1).collect();
        seen.sort_by_key(|f| f.map(|f| f.1));
        let expected: Vec<_> = (1..=7)
            .map(|n| Some((epoch, n, n == 1 || n == 6)))
            .collect();
        assert_eq!(seen, expected, "{spike} ms");
        assert_eq!(live.stats(), (0, 0, 0));
        live.video.health(true);
        assert_eq!(rig.idr.load(Ordering::SeqCst), 0, "encoder restart");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn periodic_key_stops_waiting_in_a_long_outage() {
    let (rig, remote, live, epoch) = key_behind_a_full_window(1800).await;
    let start = Instant::now();
    until("fenced", || live.video.gate.lock().unwrap().epoch != epoch).await;
    // The wait, then at most the acknowledgement limit of a written key.
    assert!(start.elapsed() < Duration::from_millis(1600));
    // Capture resumes once the queue has drained, and then asks for a key.
    live.push(false, 14_000);
    live.video.health(true);
    assert_eq!(rig.idr.load(Ordering::SeqCst), 1);
    sleep(Duration::from_millis(1900).saturating_sub(start.elapsed())).await;
    live.push(true, 70_000);
    live.push(false, 14_000);
    let fresh = || {
        let seen = remote.seen.lock().unwrap();
        seen.iter()
            .filter_map(|r| r.1)
            .filter(|f| f.0 != epoch)
            .count()
    };
    until("resumed", || fresh() == 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_format_switch_fences_old_video_and_keeps_the_rate_controller() {
    let rig = Rig::new().await;
    let live = rig.start();
    live.push(true, KEY);
    let (first, _) = next(&rig.rx).await.unwrap();
    live.ack(&first);
    assert!(live.sink.portal_presented());
    live.sink.portal_updates(12, 30);
    live.sink.portal_boundary();
    live.ack(&first);
    assert!(!live.sink.portal_presented());
    live.sink.push(StreamPipelineEvent::Started {
        stream_id: 0,
        codec: VideoCodec::H264,
        tier: EncoderTier::Vaapi,
        width: 1920,
        height: 1080,
        fps: 60,
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
    });
    let policy = |max_mbps| VideoPolicy { max_mbps, ..Default::default() };
    let before = live.sink.portal_updates(1, 60);
    live.video.set_policy(policy(Some(4)));
    assert_eq!(live.sink.portal_updates(0, 60), before.min(3_800_000));
    live.video.set_policy(policy(None));
    assert_eq!(live.sink.portal_updates(0, 60), before);
    {
        let g = live.video.gate.lock().unwrap();
        assert!(g.chain && !g.software && g.recovery.is_none());
        assert_eq!(g.stats.source_updates, Some(1));
        assert_eq!(g.format.as_ref().unwrap().width, Some(1920));
    }
    live.push(false, 200);
    live.push(true, KEY);
    let (next_key, _) = next(&rig.rx).await.unwrap();
    assert!(next_key.is_idr());
    assert_ne!(first.video_epoch(), next_key.video_epoch());
    assert!(!live.sink.portal_presented());
    live.ack(&next_key);
    assert!(live.sink.portal_presented());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn coding_boundary_keeps_confirmed_input_and_desktop_geometry() {
    let rig = Rig::new().await;
    let live = rig.start();
    live.push(true, KEY);
    let (first, _) = next(&rig.rx).await.unwrap();
    live.ack(&first);
    let token = live.video.gate.lock().unwrap().input_epoch;
    assert!(token.is_some());
    live.sink.portal_coding_boundary();
    {
        let g = live.video.gate.lock().unwrap();
        assert!(g.accepts_input(token, true));
        let status = g.format.as_ref().unwrap();
        assert_eq!((status.width, status.height), (Some(1280), Some(800)));
    }
    live.push(true, KEY);
    let (new, _) = next(&rig.rx).await.unwrap();
    assert!(new.is_idr());
    assert_ne!(first.video_epoch(), new.video_epoch());
    assert!(live.video.gate.lock().unwrap().accepts_input(token, true));
}
