//! Real sender, gate and QUIC over an emulated bottleneck. The encoder and
//! the picture are synthetic: no capture device, codec or relay is used.
//! The runs take minutes and depend on timers, so they are ignored by default:
//! `cargo test -p deskpane-host link_matrix -- --ignored --nocapture`
use super::*;
use deskpane_iroh::{
    iroh::endpoint::presets, media_transport_config, read_media_uni_frame, Endpoint, RelayMode,
    ALPN_V2,
};
use deskpane_media_win::{
    pipeline::{quality, quality::Quality, rates, Cadence, EncodeBudget, Sampler},
    EncoderTier,
};
use deskpane_protocol::{RequestIdr, VideoCodec};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::AtomicU64;
use tokio::time::{sleep, timeout};

const TIER: EncoderTier = EncoderTier::MediaFoundationHw;
const AUDIO_BYTES: usize = 960;

fn clamp_target(target: u32, fps: u32) -> u32 {
    target.clamp(2_000_000, rates(&format(fps), TIER).1)
}

/// The sampling of the real pipeline. Returns whether to take this update.
fn sample(sampler: &mut Sampler, now: Instant) -> bool {
    sampler.offer(now) || sampler.due(now)
}

fn format(fps: u32) -> deskpane_media_win::EncoderConfig {
    deskpane_media_win::EncoderConfig::for_display(
        VideoCodec::Hevc,
        3840,
        2160,
        fps,
        ColorMatrix::for_client_capabilities(true),
    )
}

/// A drop-tail bottleneck towards the client. Its capacity can change.
#[derive(Clone)]
struct Link {
    bps: Arc<AtomicU64>,
    /// Random loss in packets per million.
    loss: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl Link {
    /// The proxy joins two address families, so that no direct path between
    /// both endpoints can bypass it.
    fn start(host: SocketAddr, mbps: u64, delay: Duration, buffer: Duration) -> (Self, SocketAddr) {
        let link = Self {
            bps: Arc::new(AtomicU64::new(mbps * 1_000_000)),
            loss: Default::default(),
            stop: Default::default(),
        };
        let client_side = UdpSocket::bind("[::1]:0").unwrap();
        let host_side = UdpSocket::bind("127.0.0.1:0").unwrap();
        for s in [&client_side, &host_side] {
            s.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        }
        let addr = client_side.local_addr().unwrap();
        let peer = Arc::new(Mutex::new(None::<SocketAddr>));

        let (from, to) = (client_side.try_clone().unwrap(), host_side.try_clone().unwrap());
        let (seen, stop) = (peer.clone(), link.stop.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || deliver(rx, move |b| drop(to.send_to(b, host))));
        std::thread::spawn(move || {
            let mut buf = [0; 2048];
            while !stop.load(Ordering::Relaxed) {
                let Ok((n, a)) = from.recv_from(&mut buf) else { continue };
                *seen.lock().unwrap() = Some(a);
                let _ = tx.send((Instant::now() + delay, buf[..n].to_vec()));
            }
        });

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            deliver(rx, move |b| {
                if let Some(a) = *peer.lock().unwrap() {
                    let _ = client_side.send_to(b, a);
                }
            })
        });
        let shared = link.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 2048];
            let mut free = Instant::now();
            let mut random = 1u64;
            while !shared.stop.load(Ordering::Relaxed) {
                let Ok(n) = host_side.recv(&mut buf) else { continue };
                let now = Instant::now();
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let lost = (random >> 33) % 1_000_000 < shared.loss.load(Ordering::Relaxed);
                if lost || free.saturating_duration_since(now) > buffer {
                    continue;
                }
                let bps = shared.bps.load(Ordering::Relaxed);
                free = free.max(now) + Duration::from_nanos((n as u64 + 28) * 8_000_000_000 / bps);
                let _ = tx.send((free + delay, buf[..n].to_vec()));
            }
        });
        (link, addr)
    }
}

fn deliver(rx: std::sync::mpsc::Receiver<(Instant, Vec<u8>)>, send: impl Fn(&[u8])) {
    while let Ok((at, packet)) = rx.recv() {
        let wait = at.saturating_duration_since(Instant::now());
        if wait > Duration::from_micros(300) {
            std::thread::sleep(wait - Duration::from_micros(200));
        }
        while Instant::now() < at {
            std::hint::spin_loop();
        }
        send(&packet);
    }
}

/// What the picture asks for, as a bitrate at full quality and full cadence.
type Content = fn(Duration) -> u64;
const BUSY: Content = |_| u64::MAX;

struct Encoder {
    content: Content,
    /// Refresh rate of the remote desktop.
    source: f64,
}

struct Stop(Arc<AtomicBool>, Arc<AtomicBool>);
impl VideoStreamProducerHandle for Stop {
    fn request_idr(&self) {
        self.1.store(true, Ordering::Release);
    }
    fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl VideoStreamProvider for Encoder {
    /// Mirrors the admission order of the Windows capture loop.
    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        let (stop, idr) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let handle = Stop(stop.clone(), idr.clone());
        let (content, source) = (self.content, self.source);
        std::thread::spawn(move || {
            let ctrl = config.recovery.unwrap();
            let start = Instant::now();
            // An encoder that insists on its ten second GOP.
            let periodic = std::env::var_os("LINK_KEYS").is_some();
            let hz = Some(source.round() as u32);
            let mut cadence = Cadence::new(config.max_fps, VideoCodec::Hevc, 3840, 2160, hz);
            let mut fps = cadence.budget_fps();
            let mut sampler = Sampler::new(cadence.fps());
            let mut update = 0u64;
            sink.push(StreamPipelineEvent::Started {
                stream_id: 0,
                codec: VideoCodec::Hevc,
                tier: TIER,
                width: 3840,
                height: 2160,
                fps,
            });
            let mut budget = EncodeBudget::new(start, fps, clamp_target(u32::MAX, fps));
            let initial = quality::initial_target(
                ctrl.target_bps.load(Ordering::Acquire), TIER, ctrl.media.load(Ordering::Acquire),
            );
            let mut quality = Quality::new(initial, start);
            let mut since_key = u64::MAX;
            let mut random = 7u64;
            while !stop.load(Ordering::Acquire) {
                // Wait for the next update or for the slot of a held one.
                let now = Instant::now();
                let next = start + Duration::from_secs_f64((update + 1) as f64 / source);
                let wait = next.saturating_duration_since(now);
                let slot = sampler.wait(now).unwrap_or(wait);
                std::thread::sleep(slot.min(wait));
                let now = Instant::now();
                let fresh = if now >= next {
                    update += 1;
                    sample(&mut sampler, now)
                } else {
                    sampler.due(now)
                };
                if !fresh {
                    continue;
                }
                cadence.sampled(now);
                let asked = ctrl.target_fps.load(Ordering::Acquire);
                if asked != 0 {
                    cadence.request(asked);
                    sampler.set_fps(cadence.fps());
                }
                if cadence.budget_fps() != fps {
                    quality.set_fps(fps, cadence.budget_fps());
                    fps = cadence.budget_fps();
                    budget.set_fps(now, fps);
                }
                let target = clamp_target(ctrl.target_bps.load(Ordering::Acquire), fps);
                if budget.target_bps() != target {
                    budget.change(now, target);
                }
                let media = ctrl.media.load(Ordering::Acquire);
                let (native, ceiling) = rates(&format(fps), TIER);
                quality.set_native(native);
                let bps = quality.target(target, ceiling, TIER, media, now);
                if quality.request(bps, now) {
                    quality.accepted(true);
                }
                let plan = std::mem::take(&mut *ctrl.pending.lock().unwrap());
                let explicit = plan != Recovery::Normal;
                let skip = ctrl.hold.load(Ordering::Acquire)
                    || ctrl.backpressure.load(Ordering::Acquire)
                    || budget.blocked(now);
                if !explicit && !ctrl.hold.load(Ordering::Acquire)
                    && !ctrl.backpressure.load(Ordering::Acquire) && budget.blocked(now)
                {
                    quality.budget_skip();
                }
                let demand = content(start.elapsed());
                if sink.frames.is_closed() {
                    break;
                }
                let natural = (periodic && since_key >= u64::from(fps) * 10) || idr.swap(false, Ordering::AcqRel);
                sink.push(StreamPipelineEvent::Capture {
                    acquire: deskpane_media_win::pipeline::AcquireSample { fps: cadence.fps(), ..Default::default() },
                    polled_at: now,
                    desktop_id: 1,
                    idle: skip && !explicit,
                    reused: false,
                    wait_us: 0,
                    convert_us: 0,
                    encode_us: 0,
                    target_bps: bps,
                    rate: (true, Some(0)),
                });
                if skip && !explicit {
                    continue;
                }
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let jitter = 85 + (random >> 33) % 31;
                let is_idr = explicit || (natural && demand > 1_000_000) || since_key == u64::MAX;
                // Observed hardware keys at 45 Mbps reach about 1.1 MB, and
                // compact repairs at QP 40 about 150 KB.
                let bytes = if explicit {
                    150_000
                } else if is_idr {
                    1_100_000 * u64::from(bps) / 45_000_000
                } else {
                    (u64::from(bps).min(demand) / 8 / u64::from(fps) * jitter / 100).max(500)
                };
                since_key = if is_idr { 0 } else { since_key + 1 };
                let frame = EncodedVideoFrame {
                    recovery: if explicit { Recovery::Compact } else { Recovery::Normal },
                    codec: VideoCodec::Hevc,
                    is_idr,
                    capture_ts_us: start.elapsed().as_micros() as u64,
                    width: 3840,
                    height: 2160,
                    annex_b: vec![0x5a; bytes as usize],
                };
                sink.push(budget.stream_event(now, frame, &ctrl, &mut quality));
            }
        });
        Ok(Box::new(handle))
    }
}

#[derive(Default)]
struct Seen {
    /// Display time, delay since capture and size of every decodable frame.
    frames: Vec<(Duration, Duration, usize)>,
    /// Arrival time and one-way delay of every audio packet.
    audio: Vec<(Duration, Duration)>,
    rates: Vec<(Duration, u32)>,
    repairs: u32,
}

struct Case {
    name: &'static str,
    mbps: u64,
    rtt: u64,
    buffer: u64,
    game: bool,
    limit: Option<u16>,
    content: Content,
    seconds: u64,
    /// Refresh rate of the remote desktop and requested frame rate.
    source: f64,
    fps: u32,
    /// Changes the requested frame rate at a given second.
    refps: Option<(u64, u16)>,
    /// Capacity changes in Mbps at a given second.
    steps: &'static [(u64, u64)],
    loss: u64,
}

const CASE: Case = Case {
    name: "",
    mbps: 1000,
    rtt: 4,
    buffer: 100,
    game: true,
    limit: None,
    content: BUSY,
    seconds: 30,
    source: 60.,
    fps: 60,
    refps: None,
    steps: &[],
    loss: 0,
};

async fn run(case: &Case) -> Seen {
    let endpoint = |addr: &str| {
        Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .alpns(vec![ALPN_V2.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr(addr.parse::<SocketAddr>().unwrap())
            .unwrap()
            .bind()
    };
    let host = endpoint("127.0.0.1:0").await.unwrap();
    let client = endpoint("[::1]:0").await.unwrap();
    let (link, proxy) = Link::start(
        host.bound_sockets()[0],
        case.mbps,
        Duration::from_micros(case.rtt * 500),
        Duration::from_millis(case.buffer),
    );
    link.loss.store(case.loss, Ordering::Relaxed);
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(proxy);
    let (rx, tx) = tokio::join!(client.connect(addr, ALPN_V2), async {
        host.accept().await.unwrap().await.unwrap()
    });
    let rx = rx.unwrap();
    let (status, _statuses) = mpsc::unbounded_channel();
    let provider = Encoder { content: case.content, source: case.source };
    let video = Arc::new(
        ActiveVideoStream::start(
            &provider,
            &StartStream {
                policy: Some(VideoPolicy { game: case.game, max_mbps: case.limit, ..Default::default() }),
                stream_id: 0,
                target: CaptureTarget::Display { display_id: "fixture".into() },
                codec_prefs: vec![VideoCodec::Hevc],
                max_width: 3840,
                max_height: 2160,
                scale_factor: 1.,
                max_fps: case.fps,
                cursor_mode: Default::default(),
            },
            None,
            true,
            tx.clone(),
            status,
            (true, true),
        )
        .unwrap(),
    );
    let start = Instant::now();
    let seen = Arc::new(Mutex::new(Seen::default()));

    let audio_tx = tx.clone();
    let audio_send = tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(5));
        loop {
            timer.tick().await;
            let mut packet = vec![0; AUDIO_BYTES + 16];
            packet[..8].copy_from_slice(&(start.elapsed().as_micros() as u64).to_le_bytes());
            if audio_tx.send_datagram(packet.into()).is_err() {
                break;
            }
        }
    });
    let (audio_rx, audio_seen) = (rx.clone(), seen.clone());
    let audio_read = tokio::spawn(async move {
        while let Ok(p) = audio_rx.read_datagram().await {
            let now = start.elapsed();
            let at = Duration::from_micros(u64::from_le_bytes(p[..8].try_into().unwrap()));
            audio_seen.lock().unwrap().audio.push((now, now.saturating_sub(at)));
        }
    });

    // Follows the client: six reads at once, a 200 ms frame limit, display in
    // order, and one repair request per gap after the 22 ms reorder window.
    let back = Duration::from_micros(case.rtt * 500);
    let (frames, live, sink) = (rx.clone(), video.clone(), seen.clone());
    let reader = tokio::spawn(async move {
        let mut reads = tokio::task::JoinSet::new();
        let mut last = None::<(u32, u16)>;
        let mut early = std::collections::BTreeMap::new();
        let mut gap = None::<Instant>;
        loop {
            let due = gap.map(|g| tokio::time::Instant::from_std(g + Duration::from_millis(22)));
            tokio::select! {
                stream = frames.accept_uni(), if reads.len() < 6 => {
                    let Ok(mut stream) = stream else { break };
                    reads.spawn(async move {
                        timeout(Duration::from_millis(400), read_media_uni_frame(&mut stream)).await
                    });
                }
                Some(done) = reads.join_next() => {
                    let Ok(Ok(Ok((h, payload)))) = done else {
                        gap = gap.or(Some(Instant::now()));
                        continue;
                    };
                    let id = (h.video_epoch().unwrap(), h.frame_seq);
                    if h.is_idr() {
                        if last.is_some_and(|l| l.0 != id.0) {
                            early.clear();
                        }
                        early.retain(|&(e, s), _| e == id.0 && after(s, id.1));
                        last = Some((id.0, id.1.wrapping_sub(1)));
                        gap = None;
                    }
                    if last.is_some_and(|l| l.0 == id.0 && !after(id.1, l.1)) {
                        continue;
                    }
                    early.insert(id, (h.capture_ts_us, payload.len()));
                    while let Some(next) = last.map(|(e, s)| (e, s.wrapping_add(1))) {
                        let Some((at, bytes)) = early.remove(&next) else { break };
                        let now = start.elapsed();
                        sink.lock().unwrap().frames.push((
                            now,
                            now.saturating_sub(Duration::from_micros(at.into())),
                            bytes,
                        ));
                        last = Some(next);
                        gap = None;
                        let live = live.clone();
                        tokio::spawn(async move {
                            sleep(back).await;
                            live.ack(VideoPresented { epoch: next.0, seq: next.1 });
                        });
                    }
                    if !early.is_empty() {
                        gap = gap.or(Some(Instant::now()));
                    }
                }
                _ = async { tokio::time::sleep_until(due.unwrap()).await }, if due.is_some() => {
                    gap = None;
                    early.clear();
                    if let Some((epoch, _)) = last {
                        sink.lock().unwrap().repairs += 1;
                        let live = live.clone();
                        tokio::spawn(async move {
                            sleep(back).await;
                            live.resync(&RequestIdr {
                                epoch: Some(epoch),
                                decoded_ltr: None,
                                stream_id: 0,
                                reason: String::new(),
                            });
                        });
                    }
                }
            }
        }
    });

    let mut steps = case.steps.iter().peekable();
    let mut refps = case.refps;
    while start.elapsed() < Duration::from_secs(case.seconds) {
        if let Some((_, fps)) = refps.take_if(|r| start.elapsed() >= Duration::from_secs(r.0)) {
            video.set_policy(VideoPolicy {
                game: case.game,
                max_mbps: case.limit,
                max_fps: Some(fps),
                ..Default::default()
            });
        }
        sleep(Duration::from_millis(50)).await;
        video.health(true);
        let rate = video.gate.lock().unwrap().rate.effective();
        seen.lock().unwrap().rates.push((start.elapsed(), rate));
        if let Some(&&(at, mbps)) = steps.peek() {
            if start.elapsed() >= Duration::from_secs(at) {
                link.bps.store(mbps * 1_000_000, Ordering::Relaxed);
                steps.next();
            }
        }
    }
    video.stop();
    audio_send.abort();
    audio_read.abort();
    reader.abort();
    link.stop.store(true, Ordering::Relaxed);
    tx.close(0u32.into(), b"done");
    let out = std::mem::take(&mut *seen.lock().unwrap());
    out
}

struct Summary {
    target: f64,
    delivered: f64,
    fps: f64,
    p50: u128,
    p99: u128,
    /// 5th and 95th percentile of the display interval in ms.
    step: (f64, f64),
    gap: u128,
    audio_lost: f64,
    audio_p99: u128,
    audio_max: u128,
}

fn summary(seen: &Seen, from: u64, to: u64) -> Summary {
    let (from, to) = (Duration::from_secs(from), Duration::from_secs(to));
    let secs = (to - from).as_secs_f64();
    let within = |t: &Duration| (from..to).contains(t);
    let frames: Vec<_> = seen.frames.iter().filter(|f| within(&f.0)).collect();
    let rates: Vec<_> = seen.rates.iter().filter(|r| within(&r.0)).map(|r| f64::from(r.1)).collect();
    let mut delay: Vec<_> = frames.iter().map(|f| f.1.as_millis()).collect();
    delay.sort_unstable();
    let mut audio: Vec<_> =
        seen.audio.iter().filter(|a| within(&a.0)).map(|a| a.1.as_millis()).collect();
    audio.sort_unstable();
    let at = |v: &[u128], q: usize| v.get(v.len() * q / 100).copied().unwrap_or(0);
    let mut steps: Vec<_> =
        frames.windows(2).map(|w| (w[1].0 - w[0].0).as_secs_f64() * 1e3).collect();
    steps.sort_by(f64::total_cmp);
    let step = |q: usize| steps.get(steps.len() * q / 100).copied().unwrap_or(0.);
    Summary {
        step: (step(5), step(95)),
        target: rates.iter().sum::<f64>() / rates.len().max(1) as f64 / 1e6,
        delivered: frames.iter().map(|f| f.2 as f64 * 8e-6).sum::<f64>() / secs,
        fps: frames.len() as f64 / secs,
        p50: at(&delay, 50),
        p99: at(&delay, 99),
        gap: frames.windows(2).map(|w| (w[1].0 - w[0].0).as_millis()).max().unwrap_or(9999),
        audio_lost: 100. - audio.len() as f64 / secs / 2.,
        audio_p99: at(&audio, 99),
        audio_max: audio.last().copied().unwrap_or(0),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes minutes, see the module comment"]
async fn link_matrix() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("video_feedback=info")
        .without_time()
        .with_ansi(false)
        .try_init();
    const DESKTOP: Content = |t| if t.as_secs() % 20 < 14 { 100_000 } else { u64::MAX };
    const CAPPED: Content = |_| 10_000_000;
    let cases = [
        Case { name: "12 game", mbps: 12, ..CASE },
        Case { name: "12 media", mbps: 12, game: false, ..CASE },
        Case { name: "50 game", mbps: 50, ..CASE },
        Case { name: "50 media", mbps: 50, game: false, ..CASE },
        Case { name: "50 game 40ms", mbps: 50, rtt: 40, ..CASE },
        Case { name: "200 game", mbps: 200, ..CASE },
        Case { name: "200 media", mbps: 200, game: false, ..CASE },
        Case { name: "200 game 40ms", mbps: 200, rtt: 40, ..CASE },
        Case { name: "1000 game", ..CASE },
        Case { name: "1000 media", game: false, ..CASE },
        Case { name: "1000 limit 80", limit: Some(80), ..CASE },
        Case { name: "1000 idle/busy", content: DESKTOP, seconds: 40, ..CASE },
        Case { name: "1000 demand 10", content: CAPPED, ..CASE },
        Case { name: "200>30>200", mbps: 200, steps: &[(12, 30), (22, 200)], seconds: 40, ..CASE },
        Case { name: "200 loss 0.5%", mbps: 200, loss: 5000, ..CASE },
        Case { name: "1000 fps 144>60", source: 144., seconds: 20, ..CASE },
        Case { name: "1000 fps 144>120", source: 144., fps: 120, seconds: 20, ..CASE },
        Case { name: "1000 fps 60>120", fps: 120, seconds: 20, ..CASE },
        Case { name: "1000 fps 144>60>120", source: 144., refps: Some((10, 120)), seconds: 20, ..CASE },
        Case { name: "12 fps 144>120 game", mbps: 12, source: 144., fps: 120, ..CASE },
        Case { name: "12 fps 144>120 media", mbps: 12, source: 144., fps: 120, game: false, ..CASE },
        Case { name: "50 small buffer", mbps: 50, buffer: 20, ..CASE },
    ];
    let only = std::env::var("LINK_CASE").unwrap_or_default();
    println!("| case | window s | target | delivered Mbps | fps | delay p50/p99 ms | interval p5/p95 ms | longest gap ms | repairs | audio lost % | audio delay p99/max ms |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for case in cases.iter().filter(|c| c.name.contains(&only)) {
        let seen = run(case).await;
        let half = case.seconds / 2;
        let mut windows = vec![(1, half), (half, case.seconds - 1)];
        if let Some((at, _)) = case.refps {
            windows = vec![(1, at), (at, case.seconds - 1)];
        }
        if !case.steps.is_empty() {
            windows = vec![(1, 12), (12, 22), (22, case.seconds - 1)];
        }
        for (from, to) in windows {
            let s = summary(&seen, from, to);
            println!(
                "| {} | {from}-{to} | {:.1} | {:.1} | {:.1} | {}/{} | {:.1}/{:.1} | {} | {} | {:.1} | {}/{} |",
                case.name, s.target, s.delivered, s.fps, s.p50, s.p99, s.step.0, s.step.1, s.gap, seen.repairs,
                s.audio_lost, s.audio_p99, s.audio_max
            );
        }
        if !only.is_empty() {
            let rates: Vec<_> =
                seen.rates.iter().step_by(10).map(|r| r.1 / 1_000_000).collect();
            println!("target every 500 ms: {rates:?}");
        }
    }
}
