//! Real sender, gate and QUIC over an emulated bottleneck. The encoder and
//! the picture are synthetic: no capture device, codec or relay is used.
//! The runs take minutes and depend on timers, so they are ignored by default:
//! `cargo test -p deskpane-host link_matrix -- --ignored --nocapture`
//! Set LINK_CASE to a substring, or prefix a full case name with '=' for a single run.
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

const AUDIO_BYTES: usize = 960;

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
    /// Nothing leaves before this time. What arrives meanwhile is only late.
    held: Arc<Mutex<Option<Instant>>>,
    stop: Arc<AtomicBool>,
    /// First forward packet in each active millisecond, before it joins the queue.
    queue: Arc<Mutex<Vec<(Instant, Duration)>>>,
    /// Times of actual buffer overflows, separate from injected random loss.
    overflows: Arc<Mutex<Vec<Instant>>>,
    /// Start of a competing flow on the forward link.
    competing: Arc<Mutex<Option<Instant>>>,
}

impl Link {
    /// The proxy joins two address families, so that no direct path between
    /// both endpoints can bypass it.
    fn start(host: SocketAddr, mbps: u64, delay: Duration, buffer: Duration) -> (Self, SocketAddr) {
        let link = Self {
            bps: Arc::new(AtomicU64::new(mbps * 1_000_000)),
            loss: Default::default(),
            held: Default::default(),
            stop: Default::default(),
            queue: Default::default(),
            overflows: Default::default(),
            competing: Default::default(),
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
            let mut last_sample = free;
            let mut occupied = free;
            while !shared.stop.load(Ordering::Relaxed) {
                let Ok(n) = host_side.recv(&mut buf) else { continue };
                let now = Instant::now();
                if let Some(at) = *shared.competing.lock().unwrap() {
                    // A second flow sends a burst every 10 ms for ten seconds.
                    // It occupies 8 ms per burst on a 200 Mbps link.
                    let end = at + Duration::from_secs(10);
                    occupied = occupied.max(at);
                    while occupied < end && occupied <= now {
                        free = free.max(occupied) + Duration::from_millis(8);
                        occupied += Duration::from_millis(10);
                    }
                }
                if now.duration_since(last_sample) >= Duration::from_millis(1) {
                    shared
                        .queue
                        .lock()
                        .unwrap()
                        .push((now, free.saturating_duration_since(now)));
                    last_sample = now;
                }
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let lost = (random >> 33) % 1_000_000 < shared.loss.load(Ordering::Relaxed);
                if lost {
                    continue;
                }
                if free.saturating_duration_since(now) > buffer {
                    shared.overflows.lock().unwrap().push(now);
                    continue;
                }
                let bps = shared.bps.load(Ordering::Relaxed);
                let start = shared.held.lock().unwrap().map_or(now, |t| t.max(now));
                free =
                    free.max(start) + Duration::from_nanos((n as u64 + 28) * 8_000_000_000 / bps);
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
    /// The encoder leaves a quarter of the requested bitrate unused.
    sparse: bool,
    /// Size of the pictures that show a new scene, every five seconds.
    scenes: Option<usize>,
    /// Refresh rate of the remote desktop.
    source: f64,
    client_pauses: bool,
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
        let (sparse, scenes) = (self.sparse, self.scenes);
        let client_pauses = self.client_pauses;
        let tier = if sparse {
            EncoderTier::Amf
        } else {
            EncoderTier::MediaFoundationHw
        };
        std::thread::spawn(move || {
            let clamp_target =
                |target: u32, fps| target.clamp(2_000_000, rates(&format(fps), tier).1);
            let ctrl = config.recovery.unwrap();
            let start = Instant::now();
            // Windows checks that the pictures belong to the current desktop.
            #[cfg(windows)]
            let desktop = deskpane_media_win::capture::dxgi::current_desktop_id().unwrap();
            #[cfg(not(windows))]
            let desktop = 1;
            // An encoder that insists on its ten second GOP.
            let periodic = std::env::var_os("LINK_KEYS").is_some();
            let mut cadence = Cadence::new(config.max_fps);
            let mut fps = cadence.budget_fps();
            let mut sampler = Sampler::new(cadence.fps());
            let mut update = 0u64;
            sink.push(StreamPipelineEvent::Started {
                cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                stream_id: 0,
                codec: VideoCodec::Hevc,
                tier,
                width: 3840,
                height: 2160,
                fps,
            });
            let mut budget = EncodeBudget::new(start, fps, clamp_target(u32::MAX, fps));
            let initial = quality::initial_target(
                ctrl.target_bps.load(Ordering::Acquire),
                tier,
            );
            let mut quality = Quality::new(initial, start);
            let mut since_key = u64::MAX;
            let mut random = 7u64;
            let mut scene = 1;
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
                let (_, ceiling) = rates(&format(fps), tier);
                let bps = quality.target(target, ceiling, tier, now);
                if quality.request(bps, now) {
                    quality.accepted(true);
                }
                let plan = std::mem::take(&mut *ctrl.pending.lock().unwrap());
                let explicit = plan != Recovery::Normal;
                let held = ctrl.hold.load(Ordering::Acquire);
                let pressure = ctrl.backpressure.load(Ordering::Acquire);
                let skip = held || pressure || budget.blocked(now);
                if !explicit && !ctrl.hold.load(Ordering::Acquire)
                    && budget.under_pressure(now)
                {
                    quality.budget_pressure();
                }
                let demand = content(start.elapsed());
                if sink.frames.is_closed() {
                    break;
                }
                let natural = (periodic && since_key >= u64::from(fps) * 10) || idr.swap(false, Ordering::AcqRel);
                sink.push(StreamPipelineEvent::Capture {
                    acquire: deskpane_media_win::pipeline::AcquireSample {
                        fps: cadence.fps(),
                        pressure_skip: pressure && !held && !explicit,
                        hold_skip: held && !explicit,
                        budget_skip: budget.blocked(now) && !pressure && !held && !explicit,
                        ..Default::default()
                    },
                    polled_at: now,
                    desktop_id: desktop,
                    idle: false,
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
                let ltr = matches!(plan, Recovery::Ltr(_));
                let is_idr =
                    (explicit && !ltr) || (natural && demand > 1_000_000) || since_key == u64::MAX;
                // Observed hardware keys at 45 Mbps reach about 1.1 MB, and
                // compact repairs at QP 40 about 150 KB.
                let bytes = if ltr {
                    (u64::from(bps) / 480).clamp(8_000, 230_000)
                } else if client_pauses && explicit {
                    75_000
                } else if explicit {
                    150_000
                } else if is_idr {
                    1_100_000 * u64::from(bps) / 45_000_000
                } else {
                    let fill = if client_pauses && start.elapsed().as_secs() >= 21 && sparse {
                        // The tail of the real clip needs much less than the encoder target.
                        45
                    } else if sparse && !client_pauses && start.elapsed().as_secs() >= 10 {
                        75
                    } else {
                        100
                    };
                    let rate = (u64::from(bps) * fill / 100).min(demand);
                    (rate / 8 / u64::from(fps) * jitter / 100).max(500)
                };
                let bytes = match scenes {
                    Some(size) if !is_idr && start.elapsed().as_secs() / 5 >= scene => {
                        scene += 1;
                        size as u64
                    }
                    _ => bytes,
                };
                since_key = if is_idr { 0 } else { since_key + 1 };
                let frame = EncodedVideoFrame {
                    recovery: if ltr {
                        plan
                    } else if explicit {
                        Recovery::Compact
                    } else if client_pauses && !is_idr && since_key % 6 == 2 {
                        Recovery::Mark(start.elapsed().as_micros() as u64)
                    } else {
                        Recovery::Normal
                    },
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
    audio_sent: Vec<Duration>,
    /// Send time and one-way delay of every received audio packet.
    audio: Vec<(Duration, Duration)>,
    rates: Vec<(Duration, u32)>,
    repairs: u32,
    decoded_mark: Option<(u32, u16)>,
    ltr: u32,
    keys: u32,
    encoded: u32,
    expired: u32,
    queue: Vec<(Duration, Duration)>,
    overflows: Vec<Duration>,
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
    sparse: bool,
    scenes: Option<usize>,
    /// Pauses of the link in ms at a given time in ms.
    stalls: &'static [(u64, u64)],
    /// Times in ms at which the client asks for a repair.
    repairs: &'static [u64],
    competing: bool,
    /// Last delta ACK before a Mac pause, pause duration and repair request
    /// time (ms), plus whether the client still had a valid reference.
    pauses: &'static [(u64, u64, u64, bool)],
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
    sparse: false,
    scenes: None,
    stalls: &[],
    repairs: &[],
    pauses: &[],
    competing: false,
};

#[test]
fn send_time_excludes_gate_contention_after_the_return_trace() {
    let gate = Arc::new(Mutex::new(Gate::new(60)));
    let held = gate.lock().unwrap();
    let shared = gate.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let sender = std::thread::spawn(move || {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || {
                let _ = tx.send(Instant::now());
                std::io::sink()
            })
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let start = Instant::now();
            let (end, us, _guard) = finish_send(&shared, 1, 2, 900, false, true, start);
            (start, end, us)
        })
    });
    let traced = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let released = Instant::now();
    drop(held);
    let (start, end, us) = sender.join().unwrap();
    assert!(end <= traced && traced < released);
    assert_eq!(us, (end - start).as_micros() as u64);
}

#[test]
fn amf_mft_round_trip_preserves_the_live_path_and_frame_rate_targets() {
    use EncoderTier::{Amf, MediaFoundationHw};
    let ctrl = Arc::new(RecoveryControl::default());
    let mut g = Gate::new(120);
    g.recovery = Some(ctrl.clone());
    g.set_policy(VideoPolicy {
        max_fps: Some(120),
        ..Default::default()
    });
    let (frames, _rx) = mpsc::channel(2);
    let (status, _control) = mpsc::unbounded_channel();
    let sink = VideoSink {
        frames,
        status,
        gate: Arc::new(Mutex::new(g)),
        token: 1,
        release: None,
    };
    for (i, tier) in [Amf, MediaFoundationHw, Amf].into_iter().enumerate() {
        assert!(sink.push(StreamPipelineEvent::Started {
            stream_id: 1,
            codec: VideoCodec::Hevc,
            tier,
            width: 1920,
            height: 1080,
            fps: 120,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        }));
        if i == 0 {
            let mut g = sink.gate.lock().unwrap();
            g.rate.target = 30_000_000;
            g.publish_rate();
        }
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 30_000_000);
        assert_eq!(ctrl.target_fps.load(Ordering::Acquire), 120);
        assert!(sink.push(StreamPipelineEvent::MediaRestart {
            stream_id: 1,
            reason: "test".into(),
        }));
    }
}

async fn loopback_endpoint(addr: &str) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .transport_config(media_transport_config())
        .alpns(vec![ALPN_V2.to_vec()])
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr(addr.parse::<SocketAddr>().unwrap())
        .unwrap()
        .bind()
        .await
        .unwrap()
}

/// Two windows of 12 kB hold less than one picture here.
#[tokio::test]
async fn a_distant_path_takes_the_next_picture_once_the_last_one_has_arrived() {
    let host = loopback_endpoint("127.0.0.1:0").await;
    let client = loopback_endpoint("127.0.0.1:0").await;
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(host.bound_sockets()[0]);
    let (rx, tx) = tokio::join!(client.connect(addr, ALPN_V2), async {
        host.accept().await.unwrap().await.unwrap()
    });
    let rx = rx.unwrap();
    let ctrl = Arc::new(RecoveryControl::default());
    let mut g = Gate::new(15);
    g.recovery = Some(ctrl.clone());
    g.rate = rate::Rate::new(8_000_000, 600);
    let route = Route {
        id: deskpane_iroh::iroh::endpoint::PathId::ZERO,
        rtt: Duration::from_millis(600),
        sent: 1,
        lost: 0,
        cwnd: 12_000,
    };
    g.select_route(route);
    let blocked = || ctrl.backpressure.load(Ordering::Acquire);
    let (events, mut delivered) = mpsc::unbounded_channel();
    // The second one stands for a repair, the last for one of an earlier epoch.
    for (seq, is_idr, epoch) in [(0, false, g.epoch), (1, true, g.epoch), (2, false, g.epoch + 1)] {
        g.publish_rate();
        assert!(!blocked(), "picture {seq} may go");
        g.seq = seq;
        g.sent.push_back(seq);
        let mut stream = tx.open_uni().await.unwrap();
        stream.write_all(&[0; 60_000]).await.unwrap();
        stream.finish().unwrap();
        g.tracker.register(
            stream, epoch, seq, 60_000, is_idr, Instant::now(), Duration::from_secs(10), tx.clone(),
            Some(events.clone()),
        );
        g.publish_rate();
        assert!(blocked(), "the next one waits for picture {seq}");
        let mut recv = rx.accept_uni().await.unwrap();
        recv.read_to_end(60_000).await.unwrap();
        let event = timeout(Duration::from_secs(5), delivered.recv()).await.unwrap().unwrap();
        assert!(matches!(event, DeliveryEvent::Acked { .. }));
        g.delivery(event);
        assert!(!blocked(), "picture {seq} has arrived");
    }
}

#[tokio::test]
async fn send_return_samples_pressure_before_clearing_each_write() {
    use crate::file_transfer::VideoQueuePressure;
    use std::future::Future;
    use std::task::{Context, Wake, Waker};

    // Dropping the sender wakes a pending receiver synchronously. Observe the
    // published sample at that boundary, before we can inspect the final gate.
    struct OnClear(VideoQueuePressure, AtomicU64);
    impl Wake for OnClear {
        fn wake(self: Arc<Self>) {
            self.1
                .store(self.0.snapshot().queue_delay_us, Ordering::SeqCst);
        }
    }

    let host = loopback_endpoint("127.0.0.1:0").await;
    let client = loopback_endpoint("127.0.0.1:0").await;
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(host.bound_sockets()[0]);
    let (rx, tx) = tokio::join!(client.connect(addr, ALPN_V2), async {
        host.accept().await.unwrap().await.unwrap()
    });
    let _peer = rx.unwrap();
    let gate = Mutex::new(Gate::new(60));
    let pressure = VideoQueuePressure::new();
    gate.lock().unwrap().video_pressure = Some(pressure.clone());

    for (seq, stage) in [
        TraceStage::Complete,
        TraceStage::Superseded,
        TraceStage::WriteTimeout,
        TraceStage::Expired,
        TraceStage::OpenFailed,
    ]
    .into_iter()
    .enumerate()
    {
        let seq = seq as u16;
        let key = seq.is_multiple_of(2);
        let delay = 25_000 + u64::from(seq);
        let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
        let epoch = {
            let mut g = gate.lock().unwrap();
            g.active_send_cancel = Some(cancel);
            g.set_paced_media(true);
            if stage == TraceStage::Superseded {
                g.cancel_write();
            }
            g.epoch
        };
        if stage == TraceStage::OpenFailed {
            tx.close(0u32.into(), b"test");
        }
        let mut stats = UniMediaSendStats::default();
        let payload = [0; 4096];
        let header = MediaDatagramHeader::video_uni_frame(
            0,
            seq,
            1000,
            VideoCodec::Hevc,
            payload.len(),
            key,
            true,
        );
        let start = Instant::now();
        let outcome = if stage == TraceStage::Expired {
            None
        } else {
            let config = if stage == TraceStage::WriteTimeout {
                // The second chunk would be due more than eight seconds later.
                PacedUniSendConfig {
                    frame_timeout: Duration::from_millis(100),
                    pacing_bps: Some(1_000),
                    chunk_bytes: 1024,
                }
            } else {
                PacedUniSendConfig {
                    frame_timeout: Duration::from_secs(3),
                    ..Default::default()
                }
            };
            let result = send_media_uni_frame_tracked(
                &tx,
                &header,
                &payload,
                config,
                Some(&mut cancelled),
                &mut stats,
            )
            .await;
            assert_eq!(stats.last.stage, stage, "{result:?}");
            Some(result)
        };

        assert!(matches!(
            (stage, &outcome),
            (
                TraceStage::Complete,
                Some(Ok(TrackedUniSendOutcome::Sent { .. }))
            ) | (
                TraceStage::Superseded,
                Some(Ok(TrackedUniSendOutcome::Cancelled))
            ) | (
                TraceStage::WriteTimeout,
                Some(Ok(TrackedUniSendOutcome::DroppedTimeout))
            ) | (TraceStage::Expired, None)
                | (TraceStage::OpenFailed, Some(Err(_)))
        ));

        let observed = Arc::new(OnClear(pressure.clone(), AtomicU64::new(0)));
        if stage != TraceStage::Superseded {
            let waker = Waker::from(observed.clone());
            assert!(std::pin::Pin::new(&mut cancelled)
                .poll(&mut Context::from_waker(&waker))
                .is_pending());
        }
        let (end, send_us, g) =
            finish_send(&gate, epoch, seq, delay, key, outcome.is_some(), start);
        assert_eq!(send_us, (end - start).as_micros() as u64);
        assert!(gate.try_lock().is_err());
        assert!(g.active_send_cancel.is_none());
        assert!(!g.paced_media);
        let sample = pressure.snapshot();
        assert!(sample.video_active);
        assert_eq!(sample.queue_delay_us, delay);
        assert_eq!(sample.in_flight_bytes, g.tracker.in_flight_bytes());
        assert_eq!(sample.keyframe_in_flight, key);
        if stage != TraceStage::Superseded {
            assert_eq!(observed.1.load(Ordering::SeqCst), delay);
        }
    }
}

async fn run(case: &Case) -> Seen {
    let host = loopback_endpoint("127.0.0.1:0").await;
    let client = loopback_endpoint("[::1]:0").await;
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
    let provider = Encoder {
        content: case.content,
        sparse: case.sparse,
        scenes: case.scenes,
        source: case.source,
        client_pauses: !case.pauses.is_empty(),
    };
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
            (true, true, false, false),
        )
        .unwrap(),
    );
    let start = Instant::now();
    if case.competing {
        *link.competing.lock().unwrap() = Some(start + Duration::from_secs(12));
    }
    let seen = Arc::new(Mutex::new(Seen::default()));

    let audio_tx = tx.clone();
    let sent = seen.clone();
    let audio_send = tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(5));
        loop {
            timer.tick().await;
            let mut packet = vec![0; AUDIO_BYTES + 16];
            let at = start.elapsed().as_micros() as u64;
            packet[..8].copy_from_slice(&at.to_le_bytes());
            if audio_tx.send_datagram(packet.into()).is_err() {
                break;
            }
            sent.lock()
                .unwrap()
                .audio_sent
                .push(Duration::from_micros(at));
        }
    });
    let (audio_rx, audio_seen) = (rx.clone(), seen.clone());
    let audio_read = tokio::spawn(async move {
        while let Ok(p) = audio_rx.read_datagram().await {
            let now = start.elapsed();
            let at = Duration::from_micros(u64::from_le_bytes(p[..8].try_into().unwrap()));
            audio_seen
                .lock()
                .unwrap()
                .audio
                .push((at, now.saturating_sub(at)));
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
                    if h.is_idr() || h.uses_ltr() {
                        {
                            let mut seen = sink.lock().unwrap();
                            if h.is_idr() {
                                seen.decoded_mark = None;
                                seen.keys += 1;
                            } else {
                                seen.ltr += 1;
                            }
                        }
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
                    early.insert(id, (h.capture_ts_us, payload.len(), h.marks_ltr()));
                    while let Some(next) = last.map(|(e, s)| (e, s.wrapping_add(1))) {
                        let Some((at, bytes, mark)) = early.remove(&next) else { break };
                        if mark {
                            sink.lock().unwrap().decoded_mark = Some(next);
                        }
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

    let (held, stalls) = (link.held.clone(), case.stalls);
    let pauses = tokio::spawn(async move {
        for &(at, ms) in stalls {
            tokio::time::sleep_until((start + Duration::from_millis(at)).into()).await;
            *held.lock().unwrap() = Some(Instant::now() + Duration::from_millis(ms));
        }
    });
    let (live, repairs) = (video.clone(), case.repairs);
    let forced = tokio::spawn(async move {
        for &at in repairs {
            tokio::time::sleep_until((start + Duration::from_millis(at)).into()).await;
            let epoch = live.gate.lock().unwrap().epoch;
            live.resync(&RequestIdr {
                epoch: Some(epoch),
                decoded_ltr: None,
                stream_id: 0,
                reason: String::new(),
            });
        }
    });
    // Suspending the client also stops QUIC ACKs. Queue packets until the
    // client runs again, then request repair, in that order. The large buffer
    // here models a paused reader, without injecting a second loss event.
    let (live, pending, script, samples) =
        (video.clone(), link.held.clone(), case.pauses, seen.clone());
    let client_pauses = tokio::spawn(async move {
        for &(at, duration, request, ltr) in script {
            tokio::time::sleep_until((start + Duration::from_millis(at)).into()).await;
            let mark = samples.lock().unwrap().decoded_mark;
            *pending.lock().unwrap() = Some(Instant::now() + Duration::from_millis(duration));
            tokio::time::sleep_until(
                (start + Duration::from_millis(request.max(at + duration))).into(),
            )
            .await;
            let epoch = live.gate.lock().unwrap().epoch;
            let decoded_ltr = mark.filter(|m| ltr && m.0 == epoch).map(|m| m.1);
            live.resync(&RequestIdr {
                epoch: Some(epoch),
                decoded_ltr,
                stream_id: 0,
                reason: String::new(),
            });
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
        if let Some(w) = video.health(true).window {
            let mut stats = seen.lock().unwrap();
            stats.encoded += w.encoded;
            stats.expired += w.expired + w.timeouts;
        }
        let rate = video.gate.lock().unwrap().rate.effective();
        seen.lock().unwrap().rates.push((start.elapsed(), rate));
        if let Some(&&(at, mbps)) = steps.peek() {
            if start.elapsed() >= Duration::from_secs(at) {
                link.bps.store(mbps * 1_000_000, Ordering::Relaxed);
                steps.next();
            }
        }
    }
    {
        let g = video.gate.lock().unwrap();
        let mut stats = seen.lock().unwrap();
        stats.encoded += g.stats.encoded;
        stats.expired += g.stats.expired + g.stats.timeouts;
        stats.queue = link
            .queue
            .lock()
            .unwrap()
            .iter()
            .filter_map(|&(at, wait)| Some((at.checked_duration_since(start)?, wait)))
            .collect();
        stats.overflows = link
            .overflows
            .lock()
            .unwrap()
            .iter()
            .filter_map(|at| at.checked_duration_since(start))
            .collect();
    }
    video.stop();
    pauses.abort();
    forced.abort();
    client_pauses.abort();
    audio_send.abort();
    audio_read.abort();
    reader.abort();
    link.stop.store(true, Ordering::Relaxed);
    // Whole-connection counters include the last second and in-flight data.
    let (sender, receiver) = (tx.stats(), rx.stats());
    println!(
        "quic_datagrams_tx={} quic_datagrams_rx={} quic_packets_lost={}",
        sender.frame_tx.datagram, receiver.frame_rx.datagram, sender.lost_packets
    );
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
    // Use the same send-time window for both counts. Delayed packets can
    // cross the boundary in either direction, especially during a stall.
    let sent = seen.audio_sent.iter().filter(|t| within(t)).count();
    assert!(
        sent > 0 && !frames.is_empty(),
        "missing audio or video in {from:?}..{to:?}"
    );
    let mut audio: Vec<_> = seen
        .audio
        .iter()
        .filter(|a| within(&a.0))
        .map(|a| a.1.as_millis())
        .collect();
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
        audio_lost: 100. * (sent - audio.len()) as f64 / sent as f64,
        audio_p99: at(&audio, 99),
        audio_max: audio.last().copied().unwrap_or(0),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes minutes, see the module comment"]
async fn link_matrix() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("LINK_LOG").unwrap_or("video_feedback=info".into()))
        .without_time()
        .with_ansi(false)
        .try_init();
    const DESKTOP: Content = |t| if t.as_secs() % 20 < 14 { 100_000 } else { u64::MAX };
    const CAPPED: Content = |_| 10_000_000;
    // Without filler data a game at 4K60 uses only what its picture needs.
    const AMF: Content = |t| {
        if t.as_secs() < 10 {
            80_000_000
        } else {
            45_000_000
        }
    };
    // B05 and B09: preserve intervals between ACK gaps and actual repair
    // requests. Move the first pause to 12 s to shorten the warm-up.
    const PIC1: &[(u64, u64, u64, bool)] = &[
        (12_000, 262, 12_390, true),
        (13_985, 364, 14_410, true),
        (15_992, 468, 16_477, false),
        (17_990, 361, 18_371, true),
        (20_000, 460, 20_483, false),
    ];
    const PIC2: &[(u64, u64, u64, bool)] = &[
        (12_000, 256, 12_286, false),
        (14_005, 358, 14_379, false),
        (16_017, 472, 16_486, true),
        (18_004, 361, 18_379, false),
        (20_003, 453, 20_485, false),
    ];
    let cases = [
        Case {
            name: "12 game",
            mbps: 12,
            ..CASE
        },
        Case {
            name: "12 media",
            mbps: 12,
            game: false,
            ..CASE
        },
        Case {
            name: "50 game",
            mbps: 50,
            ..CASE
        },
        Case {
            name: "50 media",
            mbps: 50,
            game: false,
            ..CASE
        },
        Case {
            name: "50 game 40ms",
            mbps: 50,
            rtt: 40,
            ..CASE
        },
        Case {
            name: "200 game",
            mbps: 200,
            ..CASE
        },
        Case {
            name: "200 media",
            mbps: 200,
            game: false,
            ..CASE
        },
        Case {
            name: "200 game 40ms",
            mbps: 200,
            rtt: 40,
            ..CASE
        },
        Case {
            name: "1000 game",
            ..CASE
        },
        Case {
            name: "1000 media",
            game: false,
            ..CASE
        },
        Case {
            name: "1000 limit 80",
            limit: Some(80),
            ..CASE
        },
        Case {
            name: "1000 idle/busy",
            content: DESKTOP,
            seconds: 40,
            ..CASE
        },
        Case {
            name: "1000 demand 10",
            content: CAPPED,
            ..CASE
        },
        Case {
            name: "200>30>200",
            mbps: 200,
            steps: &[(12, 30), (22, 200)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "200 loss 0.5%",
            mbps: 200,
            loss: 5000,
            ..CASE
        },
        Case {
            name: "1000 fps 144>60",
            source: 144.,
            seconds: 20,
            ..CASE
        },
        Case {
            name: "1000 fps 144>120",
            source: 144.,
            fps: 120,
            seconds: 20,
            ..CASE
        },
        Case {
            name: "1000 fps 60>120",
            fps: 120,
            seconds: 20,
            ..CASE
        },
        Case {
            name: "1000 fps 144>60>120",
            source: 144.,
            refps: Some((10, 120)),
            seconds: 20,
            ..CASE
        },
        Case {
            name: "12 fps 144>120 game",
            mbps: 12,
            source: 144.,
            fps: 120,
            ..CASE
        },
        Case {
            name: "12 fps 144>120 media",
            mbps: 12,
            source: 144.,
            fps: 120,
            game: false,
            ..CASE
        },
        Case {
            name: "50 small buffer",
            mbps: 50,
            buffer: 20,
            ..CASE
        },
        Case {
            name: "1000 amf",
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            ..CASE
        },
        Case {
            name: "1000 amf stall 35",
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_000, 35)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "1000 amf stall 90",
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_000, 90)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "1000 amf stall 120",
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_000, 120)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "1000 stall 90",
            stalls: &[(15_000, 90)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "1000 amf jitter",
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_000, 35), (15_400, 35), (15_800, 35), (16_200, 35)],
            seconds: 40,
            ..CASE
        },
        // Falls seen on real streams. Two of them came with forced repairs.
        Case {
            name: "amf fall",
            rtt: 1,
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_010, 75)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "amf fall repairs 70",
            rtt: 1,
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_010, 70), (22_000, 70)],
            repairs: &[15_000, 22_000],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "amf fall repairs 110",
            rtt: 1,
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_010, 110), (22_000, 110)],
            repairs: &[15_000, 22_000],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "amf limit 80",
            limit: Some(80),
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            stalls: &[(15_000, 90)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "amf 1000>30>1000",
            content: AMF,
            sparse: true,
            scenes: Some(354_000),
            steps: &[(12, 30), (22, 1000)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "amf pic1",
            rtt: 1,
            sparse: true,
            buffer: 600,
            pauses: PIC1,
            ..CASE
        },
        Case {
            name: "amf pic2",
            rtt: 1,
            sparse: true,
            buffer: 600,
            pauses: PIC2,
            ..CASE
        },
        Case {
            name: "mft pic2",
            rtt: 1,
            buffer: 600,
            pauses: PIC2,
            ..CASE
        },
        Case {
            name: "amf stall 45",
            rtt: 1,
            sparse: true,
            stalls: &[(12_000, 45)],
            ..CASE
        },
        Case {
            name: "amf stall 250",
            rtt: 1,
            sparse: true,
            buffer: 600,
            stalls: &[(12_000, 250)],
            ..CASE
        },
        Case {
            name: "amf stall 450",
            rtt: 1,
            sparse: true,
            buffer: 600,
            stalls: &[(12_000, 450)],
            ..CASE
        },
        Case {
            name: "amf 200>12>200",
            mbps: 200,
            sparse: true,
            steps: &[(12, 12), (22, 200)],
            seconds: 40,
            ..CASE
        },
        Case {
            name: "wifi jitter loss",
            mbps: 200,
            rtt: 12,
            loss: 5000,
            stalls: &[(12_000, 35), (12_400, 35), (12_800, 35), (13_200, 35)],
            ..CASE
        },
        Case {
            name: "shared 200",
            mbps: 200,
            competing: true,
            seconds: 40,
            ..CASE
        },
        Case {
            name: "amf demand 10",
            sparse: true,
            content: CAPPED,
            ..CASE
        },
    ];
    let only = std::env::var("LINK_CASE").unwrap_or_default();
    println!("| case | window s | target | delivered Mbps | fps | delay p50/p99 ms | interval p5/p95 ms | longest gap ms | repairs | audio lost % | audio delay p99/max ms |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    let matches = |name: &str| match only.strip_prefix('=') {
        Some(exact) => name == exact,
        None => name.contains(&only),
    };
    assert!(
        cases.iter().any(|c| matches(c.name)),
        "unknown link case {only:?}"
    );
    for case in cases.iter().filter(|c| matches(c.name)) {
        let seen = run(case).await;
        if !case.pauses.is_empty() {
            println!(
                "decoded repairs: {} LTR, {} keys including startup",
                seen.ltr, seen.keys
            );
        }
        let mut queue: Vec<_> = seen
            .queue
            .iter()
            .map(|(_, wait)| wait.as_micros())
            .collect();
        queue.sort_unstable();
        let p95 = queue[queue.len() * 95 / 100];
        let lost = seen.encoded.saturating_sub(seen.frames.len() as u32);
        let end = Duration::from_secs(case.seconds - 1);
        let sent = seen.audio_sent.iter().filter(|&&at| at < end).count();
        let received = seen.audio.iter().filter(|(at, _)| *at < end).count();
        println!(
            "totals p95_us={p95} missing={lost} expired={} audio_lost={} audio_sent={sent}",
            seen.expired,
            sent - received
        );
        // QUIC datagrams are encrypted at the proxy. Correlate times, without
        // assuming that each dropped UDP packet contained audio.
        let mut arrivals = std::collections::HashMap::new();
        for &(at, _) in &seen.audio {
            *arrivals.entry(at).or_insert(0usize) += 1;
        }
        let mut missing = Vec::new();
        for &at in seen.audio_sent.iter().filter(|&&at| at < end) {
            match arrivals.get_mut(&at) {
                Some(n) if *n > 0 => *n -= 1,
                _ => missing.push(at.as_millis()),
            }
        }
        println!("audio_missing_ms={missing:?}");
        let mut overflow = std::collections::BTreeMap::new();
        for at in &seen.overflows {
            *overflow.entry(at.as_millis()).or_insert(0usize) += 1;
        }
        println!("tail_drops_by_ms={overflow:?}");
        // Compare queue delay one controller window either side of a rise.
        // This is an association, not a counterfactual estimate.
        for pair in seen.rates.windows(2) {
            let (at, rate) = pair[1];
            if rate <= pair[0].1 {
                continue;
            }
            let peak = |start: Duration| {
                seen.queue
                    .iter()
                    .filter(|(t, _)| (start..start + rate::WINDOW).contains(t))
                    .map(|(_, delay)| delay.as_micros())
                    .max()
                    .unwrap_or(0)
            };
            println!(
                "rise ms={} before_us={} after_us={}",
                at.as_millis(),
                peak(at.saturating_sub(rate::WINDOW)),
                peak(at)
            );
        }
        let half = case.seconds / 2;
        let mut windows = vec![(1, half), (half, case.seconds - 1)];
        if let Some((at, _)) = case.refps {
            windows = vec![(1, at), (at, case.seconds - 1)];
        }
        if !case.steps.is_empty() || case.competing {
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
        if !only.is_empty() || !case.stalls.is_empty() || !case.steps.is_empty() {
            let mut previous = 0;
            for &(at, rate) in &seen.rates {
                if rate != previous {
                    println!("{} at {} ms: {} bps", case.name, at.as_millis(), rate);
                    previous = rate;
                }
            }
        }
    }
}
