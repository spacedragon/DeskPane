//! The unmodified Host session, pairing and connection code with a simulated
//! desktop, a temporary identity and synthetic media. It binds to loopback only,
//! brings its own relay and neither captures nor injects anything.
//!
//! Prints one JSON object when ready and one per command read from stdin.
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use deskpane_host::{
    audio_stream::{AudioStreamProducerHandle, AudioStreamProvider},
    config::HostStore,
    desktop::mock::MockDesktopBackend,
    iroh_server::IrohServer,
    session::HostRuntime,
    video_stream::{VideoSink, VideoStreamProducerHandle, VideoStreamProvider},
};
use deskpane_media_win::{
    audio::{pipeline::AudioPipelineEvent, AudioCaptureConfig, EncodedAudioFrame},
    pipeline::AcquireSample,
    EncodedVideoFrame, EncoderTier, StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::{session_key::SessionKey, DisplayInfo, VideoCodec};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

mod media;
mod visits;

fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as u64
}

/// What a test can change or read while a picture is streaming.
#[derive(Default)]
struct Stage {
    codecs: Vec<(VideoCodec, Arc<Vec<media::Unit>>)>,
    size: (u32, u32),
    tone: Vec<Vec<u8>>,
    /// The desktop does not change, so no frames are sent.
    still: AtomicBool,
    /// Whether anyone asked for the tone and has not stopped it.
    sounding: AtomicBool,
    /// Counts up with every simulated switch of the input desktop.
    desktop: AtomicU32,
    restart: AtomicBool,
    corrupt: AtomicBool,
    /// Capture time and number of the pictures handed to the Host.
    sent: Mutex<VecDeque<(u64, usize)>>,
    keys_asked: AtomicU32,
    starts: Mutex<Vec<Value>>,
}

fn capture_desktop(input: Option<u64>, previous: &mut u32, switches: u32) -> u64 {
    // Windows checks every input token against the actual input desktop.
    // Simulate a boundary for one sample, then bind back to that desktop.
    match input {
        Some(id) if std::mem::replace(previous, switches) != switches => !id,
        Some(id) => id,
        None => u64::from(switches) + 1,
    }
}

#[test]
fn capture_matches_the_input_desktop_before_and_after_a_simulated_switch() {
    let mut previous = 0;
    assert_eq!(capture_desktop(Some(72), &mut previous, 0), 72);
    assert_ne!(capture_desktop(Some(72), &mut previous, 1), 72);
    assert_eq!(capture_desktop(Some(72), &mut previous, 1), 72);
    assert_eq!(capture_desktop(Some(91), &mut previous, 1), 91);
}

struct Scene(Arc<Stage>);

struct Handle {
    stop: Arc<AtomicBool>,
    key: Arc<AtomicBool>,
}

impl Handle {
    fn new() -> Self {
        Self { stop: Arc::default(), key: Arc::default() }
    }
}

impl VideoStreamProducerHandle for Handle {
    fn request_idr(&self) {
        self.key.store(true, SeqCst);
    }
    fn stop(&self) {
        self.stop.store(true, SeqCst);
    }
}

impl AudioStreamProducerHandle for Handle {
    fn stop(&self) {
        self.stop.store(true, SeqCst);
    }
}

impl VideoStreamProvider for Scene {
    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        let stage = self.0.clone();
        let (codec, units) = config
            .codec_prefs
            .iter()
            .find_map(|want| stage.codecs.iter().find(|(have, _)| have == want))
            .cloned()
            .ok_or("no codec in common")?;
        stage.starts.lock().unwrap().push(json!({
            "codecs": config.codec_prefs, "max_fps": config.max_fps, "target": config.target,
        }));
        let handle = Handle::new();
        let (stop, key) = (handle.stop.clone(), handle.key.clone());
        tokio::spawn(async move {
            let (width, height) = stage.size;
            let fps = config.max_fps.min(60);
            let started = || sink.push(StreamPipelineEvent::Started {
                cursor_mode: config.cursor_mode,
                stream_id: config.stream_id,
                codec,
                tier: EncoderTier::Nvenc,
                width,
                height,
                fps,
            });
            started();
            let mut tick = tokio::time::interval(Duration::from_secs(1) / fps);
            let mut previous = stage.desktop.load(SeqCst);
            let (mut index, mut shown) = (0usize, false);
            while !stop.load(SeqCst) {
                tick.tick().await;
                if stage.restart.load(SeqCst) {
                    sink.push(StreamPipelineEvent::MediaRestart {
                        stream_id: config.stream_id,
                        reason: "simulated video restart".into(),
                    });
                    // Keep the gap open until the test observes the physical
                    // release. A busy CI runner must not race a fixed timer.
                    while stage.restart.load(SeqCst) {
                        if stop.load(SeqCst) {
                            return;
                        }
                        tick.tick().await;
                    }
                    tick.reset();
                    started();
                    key.store(true, SeqCst);
                }
                let mut asked = key.swap(false, SeqCst);
                let (mut held, mut full) = (false, false);
                if let Some(recovery) = &config.recovery {
                    asked |= std::mem::take(&mut *recovery.pending.lock().unwrap()) != Default::default();
                    // Real encoders also wait until a key frame has arrived,
                    // and while the path holds all the frames it may.
                    held = recovery.hold.load(SeqCst) && !asked;
                    full = recovery.backpressure.load(SeqCst) && !asked;
                }
                if asked {
                    stage.keys_asked.fetch_add(1, SeqCst);
                    index = index.next_multiple_of(120) % units.len();
                }
                let idle = held || full || stage.still.load(SeqCst) && shown && !asked;
                #[cfg(windows)]
                let input = Some(deskpane_media_win::capture::dxgi::current_desktop_id()
                    .expect("cannot identify the Windows input desktop"));
                #[cfg(not(windows))]
                let input = None;
                let captured = sink.push(StreamPipelineEvent::Capture {
                    acquire: AcquireSample { ordinary: Some(true), fps, hold_skip: held, pressure_skip: full, ..Default::default() },
                    polled_at: Instant::now(),
                    desktop_id: capture_desktop(input, &mut previous, stage.desktop.load(SeqCst)),
                    idle,
                    reused: false,
                    wait_us: 0,
                    convert_us: 0,
                    encode_us: 0,
                    target_bps: 0,
                    rate: (false, None),
                });
                if idle && captured {
                    continue;
                }
                let unit = &units[index];
                let capture_ts_us = now_us();
                let mut data = unit.data.clone();
                if stage.corrupt.swap(false, SeqCst) {
                    let half = data.len() / 2;
                    data[half..].fill(0xff);
                }
                {
                    let mut sent = stage.sent.lock().unwrap();
                    sent.push_back((capture_ts_us, index));
                    if sent.len() > 8192 {
                        sent.pop_front();
                    }
                }
                if !sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                    recovery: Default::default(),
                    codec,
                    is_idr: unit.key,
                    capture_ts_us,
                    width,
                    height,
                    annex_b: data,
                })) {
                    break;
                }
                shown = true;
                index = (index + 1) % units.len();
            }
        });
        Ok(Box::new(handle))
    }
}

impl AudioStreamProvider for Scene {
    fn start_stream(
        &self,
        config: AudioCaptureConfig,
        events: tokio::sync::mpsc::Sender<AudioPipelineEvent>,
    ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
        let stage = self.0.clone();
        let handle = Handle::new();
        let stop = handle.stop.clone();
        tokio::spawn(async move {
            let started = AudioPipelineEvent::Started {
                stream_id: config.stream_id,
                codec: config.codec,
                sample_rate: 48_000,
                channels: 2,
                frame_duration_ms: 5,
                bitrate_bps: 128_000,
                device_name: "Synthetic tone".into(),
                generation: 0,
            };
            stage.sounding.store(true, SeqCst);
            let mut open = events.send(started).await.is_ok();
            let mut tick = tokio::time::interval(Duration::from_millis(5));
            for payload in stage.tone.iter().cycle() {
                tick.tick().await;
                if !open || stop.load(SeqCst) {
                    break;
                }
                let frame = EncodedAudioFrame {
                    stream_id: config.stream_id,
                    codec: config.codec,
                    capture_ts_us: now_us(),
                    sample_rate: 48_000,
                    channels: 2,
                    frame_samples_per_channel: 240,
                    payload: payload.clone(),
                    input_peak_linear: 0.1,
                };
                open = events.send(AudioPipelineEvent::Frame(frame)).await.is_ok();
            }
            stage.sounding.store(false, SeqCst);
        });
        Ok(Box::new(handle))
    }
}

fn display(id: &str, x: i32, (width, height): (u32, u32)) -> DisplayInfo {
    DisplayInfo {
        id: id.into(),
        name: format!("Test {id}"),
        x,
        y: 0,
        width,
        height,
        dpi_scale: 1.0,
        is_primary: x == 0,
    }
}

async fn relay(port: u16) -> iroh_relay::server::Server {
    let mut relay = iroh_relay::server::RelayConfig::new(([127, 0, 0, 1], port));
    relay.key_cache_capacity = Some(128);
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(relay);
    iroh_relay::server::Server::spawn(config).await.expect("the relay port is free")
}

/// `web-test-host MEDIA_DIR WIDTHxHEIGHT RELAY_PORT [codec …]`
fn main() {
    // Before any thread starts. Keeps every socket of this process on loopback.
    std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1");
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    tokio::runtime::Runtime::new().unwrap().block_on(run());
}

async fn run() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: web-test-host MEDIA_DIR WIDTHxHEIGHT RELAY_PORT [h264|hevc …] [silent]";
    let media = PathBuf::from(args.next().expect(usage));
    let size = args.next().expect(usage);
    let (w, h) = size.split_once('x').expect(usage);
    let size = (w.parse().expect(usage), h.parse().expect(usage));
    let port = args.next().and_then(|p| p.parse().ok()).expect(usage);
    let (silent, codecs): (Vec<_>, Vec<_>) = args.partition(|arg| arg == "silent");
    let mut codecs: Vec<_> = codecs
        .into_iter()
        .map(|c| if c == "hevc" { VideoCodec::Hevc } else { VideoCodec::H264 })
        .collect();
    if codecs.is_empty() {
        codecs.push(VideoCodec::H264);
    }
    std::fs::create_dir_all(&media).unwrap();
    let stage = Arc::new(Stage {
        codecs: codecs
            .into_iter()
            .map(|c| (c, Arc::new(media::video(&media, c, size.0, size.1))))
            .collect(),
        size,
        tone: media::tone(&media),
        ..Stage::default()
    });

    let relay = relay(port).await;
    let url = format!("http://{}/", relay.http_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("iroh.json"), json!({ "relay_url": url, "directory_url": "off" }).to_string()).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.host_name = "Test Host".into();
    state.control_enabled = true;
    let mut peer = visits::Peer::new();
    if std::env::var_os("WEB_TEST_PEER").is_some() { state.paired_clients.push(peer.pairing()); }
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::with_displays(vec![
        display("DISPLAY1", 0, size),
        display("DISPLAY2", size.0 as i32, size),
    ]));
    let start = |store, state| {
        let desktop = desktop.clone();
        let stage = stage.clone();
        let audio = silent.is_empty();
        async move {
            let mut runtime = HostRuntime::new(store, state, desktop.clone(), None);
            runtime.video_stream_provider = Some(Arc::new(Scene(stage.clone())));
            runtime.audio_stream_provider = None;
            if audio {
                runtime.audio_stream_provider = Some(Arc::new(Scene(stage.clone())));
            }
            let runtime = Arc::new(runtime);
            let server = IrohServer::start_with_default_port(runtime.clone(), 0).await.unwrap().unwrap();
            // Loopback does not wait for the relay by itself.
            while server.status().relay_url.is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            (runtime, server)
        }
    };
    let (mut runtime, mut server) = start(store, state).await;
    println!("{}", json!({ "relay": url }));

    let mut reported = 0;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let (command, argument) = line.split_once(' ').unwrap_or((&line, ""));
        let reply = match command {
            "key" => match runtime.offer_session().await {
                // A test can put a slow line in front of the relay.
                Some(secret) if !argument.is_empty() => {
                    let key = server.session_key(secret).unwrap();
                    let mut key = SessionKey::parse(&key).unwrap();
                    key.relay = format!("http://127.0.0.1:{argument}/");
                    json!(key.to_text())
                }
                Some(secret) => json!(server.session_key(secret)),
                None => Value::Null,
            },
            "withdraw" => json!(runtime.withdraw_session_key()),
            "inputs" => {
                // Clearing the record could drop one that arrives meanwhile.
                let all = desktop.recorded_inputs();
                let new: Vec<_> = all[reported..].iter().map(|i| format!("{i:?}")).collect();
                reported = all.len();
                json!(new)
            }
            "sessions" => json!(runtime
                .state
                .lock()
                .await
                .temporary
                .iter()
                .map(|c| json!([c.client_id, c.client_name]))
                .collect::<Vec<_>>()),
            "end" => json!(runtime.end_session(None).await),
            "revoke-browser" => {
                let id = runtime.active_session_client_id.lock().await.clone().unwrap();
                json!(runtime.revoke_client(&id).await.unwrap())
            }
            "restart-host" => {
                server.shutdown().await;
                let store = HostStore::new(dir.path()).unwrap();
                let state = store.load_state().unwrap();
                (runtime, server) = start(store, state).await;
                Value::Null
            }
            "saved" => json!(std::fs::read_to_string(dir.path().join("host_state.json")).unwrap()),
            "control" => json!(runtime.set_control_enabled(argument == "on").await.is_ok()),
            "active" => json!(*runtime.active_session_client_id.lock().await),
            "sounding" => json!(stage.sounding.load(SeqCst)),
            "still" => {
                stage.still.store(argument == "on", SeqCst);
                Value::Null
            }
            "corrupt" => {
                stage.corrupt.store(true, SeqCst);
                Value::Null
            }
            "switch" => json!(stage.desktop.fetch_add(1, SeqCst)),
            "restart" => {
                stage.restart.store(argument == "on", SeqCst);
                Value::Null
            }
            "sent" => json!(*stage.sent.lock().unwrap()),
            "keys" => json!(stage.keys_asked.load(SeqCst)),
            "starts" => json!(*stage.starts.lock().unwrap()),
            "fixture" | "record" | "code" | "take" | "release" => peer.command(command, argument, &runtime, &server, dir.path()).await,
            "quit" => break,
            _ => json!({ "error": "unknown command" }),
        };
        println!("{}", json!({ command: reply }));
    }
    server.shutdown().await;
    let _ = relay.shutdown().await;
}
