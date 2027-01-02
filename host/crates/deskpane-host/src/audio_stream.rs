use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicBool, AtomicU16, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use deskpane_iroh::{
    send_media_datagram, DatagramMediaSendOutcome, DatagramMediaSendStats,
};
use deskpane_media_win::{AudioCaptureConfig, AudioPipelineEvent};
use deskpane_protocol::{
    AudioCaptureMode, AudioStreamState, AudioStreamStatus, MediaDatagramHeader, StartAudioStream,
};
use tokio::sync::mpsc;

/// Control handle for a running host audio capture/encode producer.
pub trait AudioStreamProducerHandle: Send + Sync {
    fn stop(&self);
}

/// Pluggable host audio stream provider.
///
/// On Windows, `WindowsAudioStreamProvider` runs WASAPI Loopback -> 5 ms Opus (`mousiki`) on a
/// dedicated `COINIT_MULTITHREADED` thread. Cross-platform tests can install a synthetic provider
/// to verify end-to-end `iroh` QUIC Datagram delivery.
pub trait AudioStreamProvider: Send + Sync {
    fn start_stream(
        &self,
        config: AudioCaptureConfig,
        event_tx: mpsc::Sender<AudioPipelineEvent>,
    ) -> Result<Box<dyn AudioStreamProducerHandle>, String>;

    /// Maximum time `ActiveAudioStream` should wait for `AudioPipelineEvent::Started`
    /// before treating a silent registration as stalled.
    ///
    /// Providers that intentionally wait for a hot-plugged first output device
    /// (such as Windows WASAPI endpoint discovery) return `None` so a late device
    /// can restore audio in place while explicit cancellation still stops the
    /// discovery thread cleanly.
    fn startup_timeout(&self) -> Option<Duration> {
        Some(AUDIO_STARTUP_TIMEOUT)
    }
}

#[cfg(windows)]
struct WindowsAudioProducerHandle {
    inner: std::sync::Mutex<Option<deskpane_media_win::AudioPipelineHandle>>,
}

#[cfg(windows)]
impl AudioStreamProducerHandle for WindowsAudioProducerHandle {
    fn stop(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut handle) = guard.take() {
                handle.stop();
            }
        }
    }
}

#[cfg(windows)]
pub struct WindowsAudioStreamProvider(
    pub fn() -> Result<deskpane_media_win::audio::pipeline::EndpointSource, String>,
);

#[cfg(windows)]
impl AudioStreamProvider for WindowsAudioStreamProvider {
    fn start_stream(
        &self,
        config: AudioCaptureConfig,
        event_tx: mpsc::Sender<AudioPipelineEvent>,
    ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
        let handle = deskpane_media_win::spawn_audio_stream_pipeline(
            config,
            (self.0)()?,
            move |ev| match ev {
                AudioPipelineEvent::Frame(_) => match event_tx.try_send(ev) {
                    Ok(()) => true,
                    Err(mpsc::error::TrySendError::Full(_)) => true,
                    Err(mpsc::error::TrySendError::Closed(_)) => false,
                },
                other => event_tx.blocking_send(other).is_ok(),
            },
        )?;
        Ok(Box::new(WindowsAudioProducerHandle {
            inner: std::sync::Mutex::new(Some(handle)),
        }))
    }

    fn startup_timeout(&self) -> Option<Duration> {
        // Windows WASAPI loopback polls until a usable render endpoint appears
        // and recovers automatically when the first device connects later.
        None
    }
}

pub fn default_audio_stream_provider() -> Option<Arc<dyn AudioStreamProvider>> {
    #[cfg(windows)]
    {
        // Standalone CLI runs as the user. The managed SYSTEM agent installs
        // its own authenticated endpoint source before starting any servers.
        Some(Arc::new(WindowsAudioStreamProvider(|| {
            let mut next = Instant::now();
            let mut id = None;
            Ok(Box::new(move || {
                if Instant::now() >= next {
                    id = deskpane_media_win::audio::wasapi::default_render_id().map(Arc::from);
                    next = Instant::now() + Duration::from_millis(500);
                }
                id.clone()
            }))
        })))
    }
    #[cfg(target_os = "macos")]
    {
        Some(crate::macos::audio_provider())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// Upper bound on waiting for a provider to report `AudioPipelineEvent::Started`
/// after `start_stream` succeeds. Individual backends (such as macOS capture) may
/// enforce a shorter native deadline; this guarantees no registration remains in
/// `Starting` indefinitely if callbacks stop arriving.
const AUDIO_STARTUP_TIMEOUT: Duration = Duration::from_secs(8);

/// Active session audio stream with RAII cleanup of WASAPI capture thread and QUIC datagram sender.
pub struct ActiveAudioStream {
    pub stream_id: u16,
    /// Registration generation reported with the Running status; zero
    /// until a provider reports one. Terminal events for another
    /// generation must not tear this stream down.
    pub(crate) generation: u64,
    pub(crate) pcm: bool,
    producer: Arc<dyn AudioStreamProducerHandle>,
    sender_task: tokio::task::JoinHandle<()>,
    stopped: Arc<AtomicBool>,
}

/// PCM goes only to the address that was verified when it was requested, and only
/// while both the route monitor and QUIC still name it. Sending resumes by itself
/// when a short detour ends.
fn pcm_allowed(
    approved: Option<SocketAddr>,
    monitored: Option<SocketAddr>,
    current: Option<SocketAddr>,
) -> bool {
    approved.is_some() && monitored == approved && current == approved
}

/// Sound that the path does not take yet. The QUIC send buffer would hold
/// seconds of Opus, and all of it would be heard late. Players skip what is
/// late, so the newest is worth keeping.
struct Backlog<T> {
    frames: VecDeque<T>,
    frame_ms: usize,
    skipped: u64,
}

impl<T> Backlog<T> {
    /// What waits here at most, and in the send buffer before it.
    const KEPT_MS: usize = 80;
    const AHEAD_MS: usize = 20;

    fn new(frame_ms: u16) -> Self {
        Self { frames: VecDeque::new(), frame_ms: usize::from(frame_ms.max(1)), skipped: 0 }
    }

    fn push(&mut self, frame: T) {
        self.frames.push_back(frame);
        while self.frames.len() * self.frame_ms > Self::KEPT_MS {
            self.frames.pop_front();
            self.skipped += 1;
        }
    }

    /// The next frame, if the send buffer with `queued` bytes is short enough.
    fn next(&mut self, queued: usize, size: impl Fn(&T) -> usize) -> Option<T> {
        // Silence takes only a few bytes and says little about the buffer.
        let packet = size(self.frames.front()?).max(96);
        if queued * self.frame_ms > Self::AHEAD_MS * packet {
            return None;
        }
        self.frames.pop_front()
    }
}

impl ActiveAudioStream {
    pub(crate) fn completion(&self) -> tokio::task::AbortHandle {
        self.sender_task.abort_handle()
    }

    /// `approved` is the verified LAN address. It must not be looked up again here,
    /// because the path can change between the check and the start.
    pub fn start(
        provider: &dyn AudioStreamProvider,
        req: &StartAudioStream,
        path: impl Into<crate::video_stream::MediaPath>,
        status_tx: mpsc::UnboundedSender<AudioStreamStatus>,
        approved: Option<SocketAddr>,
        route: tokio::sync::watch::Receiver<Option<SocketAddr>>,
    ) -> Result<Self, String> {
        Self::start_with_sequence(provider, req, path, status_tx, approved, route, Arc::default())
    }

    /// A window keeps its wire stream ID across capture restarts. Its receiver
    /// also keeps the reorder queue, so the sequence belongs to the session.
    pub(crate) fn start_with_sequence(
        provider: &dyn AudioStreamProvider,
        req: &StartAudioStream,
        path: impl Into<crate::video_stream::MediaPath>,
        status_tx: mpsc::UnboundedSender<AudioStreamStatus>,
        approved: Option<SocketAddr>,
        route: tokio::sync::watch::Receiver<Option<SocketAddr>>,
        sequence: Arc<AtomicU16>,
    ) -> Result<Self, String> {
        Self::start_with_sequence_and_timeout(
            provider,
            req,
            path,
            status_tx,
            approved,
            route,
            sequence,
            provider.startup_timeout(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_with_sequence_and_timeout(
        provider: &dyn AudioStreamProvider,
        req: &StartAudioStream,
        path: impl Into<crate::video_stream::MediaPath>,
        status_tx: mpsc::UnboundedSender<AudioStreamStatus>,
        approved: Option<SocketAddr>,
        route: tokio::sync::watch::Receiver<Option<SocketAddr>>,
        sequence: Arc<AtomicU16>,
        startup_timeout: Option<Duration>,
    ) -> Result<Self, String> {
        match req.capture_mode {
            AudioCaptureMode::SystemAll => {}
            AudioCaptureMode::ProcessLoopback { pid } if pid != 0 => {}
            _ => {
                return Err(format!(
                    "AudioCaptureMode::{:?} is unsupported",
                    req.capture_mode
                ));
            }
        }

        let crate::video_stream::MediaPath { conn, direct } = path.into();
        let process_audio = matches!(req.capture_mode, AudioCaptureMode::ProcessLoopback { .. });
        let stream_id = req.stream_id;
        let sample_rate = if req.sample_rate == 0 {
            48_000
        } else {
            req.sample_rate
        };
        let channels = if req.channels == 0 { 2 } else { req.channels };
        let frame_duration_ms = if req.frame_duration_ms == 0 {
            5
        } else {
            req.frame_duration_ms
        };
        let bitrate_bps = if req.bitrate_bps == 0 {
            128_000
        } else {
            req.bitrate_bps.clamp(32_000, 320_000)
        };

        // Bind this start to a unique instance at acceptance time, so
        // statuses from a previous start on the same stream ID can be
        // told apart from this one before any Running status arrives.
        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let instance = NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed) + 1;
        let pcm = req.codec == deskpane_protocol::AudioCodec::PcmS16le;
        let bitrate_bps = if pcm { 1_536_000 } else { bitrate_bps };
        let capture_cfg = AudioCaptureConfig {
            codec: req.codec,
            stream_id,
            capture_mode: req.capture_mode.clone(),
            sample_rate,
            channels,
            frame_duration_ms,
            bitrate_bps,
        };

        // Bounded queue of 16 x 5ms frames (80 ms safety headroom without unbounded latency).
        let (event_tx, mut event_rx) = mpsc::channel::<AudioPipelineEvent>(16);
        let producer: Arc<dyn AudioStreamProducerHandle> =
            Arc::from(provider.start_stream(capture_cfg, event_tx)?);

        let stopped = Arc::new(AtomicBool::new(false));
        let task_stopped = stopped.clone();
        let task_producer = producer.clone();

        let sender_task = tokio::spawn(async move {
            let mut waiting = Backlog::new(frame_duration_ms);
            let mut stats = DatagramMediaSendStats::default();
            let mut unsupported_logged = false;
            let mut mtu_logged = false;
            let mut window_start = Instant::now();
            let mut window_packets = 0u64;
            let mut window_bytes = 0u64;
            let mut window_peak = 0.0f32;
            let mut reserved_seq = None;
            // Fixed per-registration startup deadline when the provider bounds
            // its startup handshake. Non-Started events (such as early frames)
            // never renew or extend this deadline.
            let startup_deadline = startup_timeout.map(|timeout| tokio::time::Instant::now() + timeout);
            let mut started = false;

            'stream: loop {
                let ev = if !started {
                    tokio::select! {
                        biased;
                        ev = event_rx.recv() => match ev {
                            Some(ev) => ev,
                            None => {
                                if !task_stopped.swap(true, Ordering::AcqRel) {
                                    tracing::warn!(stream_id, generation = instance, "audio stream closed before starting");
                                    task_producer.stop();
                                    let _ = status_tx.send(AudioStreamStatus {
                                        generation: instance,
                                        first_seq: None,
                                        stream_id,
                                        state: AudioStreamState::Error,
                                        codec: None,
                                        sample_rate: None,
                                        channels: None,
                                        frame_duration_ms: None,
                                        bitrate_bps: None,
                                        device_name: None,
                                        reason: None,
                                    });
                                }
                                break 'stream;
                            }
                        },
                        _ = async {
                            match startup_deadline {
                                Some(deadline) => tokio::time::sleep_until(deadline).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            if !task_stopped.swap(true, Ordering::AcqRel) {
                                tracing::warn!(stream_id, generation = instance, "audio stream startup timed out");
                                task_producer.stop();
                                let _ = status_tx.send(AudioStreamStatus {
                                    generation: instance,
                                    first_seq: None,
                                    stream_id,
                                    state: AudioStreamState::Error,
                                    codec: None,
                                    sample_rate: None,
                                    channels: None,
                                    frame_duration_ms: None,
                                    bitrate_bps: None,
                                    device_name: None,
                                    reason: None,
                                });
                            }
                            break 'stream;
                        }
                    }
                } else {
                    match event_rx.recv().await {
                        Some(ev) => ev,
                        None => break 'stream,
                    }
                };
                if task_stopped.load(Ordering::Acquire) {
                    break 'stream;
                }
                match ev {
                    AudioPipelineEvent::Started {
                        stream_id,
                        codec,
                        sample_rate,
                        channels,
                        frame_duration_ms,
                        bitrate_bps,
                        device_name,
                        generation: _generation,
                    } => {
                        started = true;
                        // Reserve the first packet before publishing the boundary.
                        // Control and media can arrive in either order.
                        reserved_seq = process_audio.then(|| sequence.fetch_add(1, Ordering::Relaxed).wrapping_add(1));
                        let _ = status_tx.send(AudioStreamStatus {
                            generation: instance,
                            first_seq: reserved_seq,
                            stream_id,
                            state: AudioStreamState::Running,
                            codec: Some(codec),
                            sample_rate: Some(sample_rate),
                            channels: Some(channels),
                            frame_duration_ms: Some(frame_duration_ms),
                            bitrate_bps: Some(bitrate_bps),
                            device_name: Some(device_name),
                            reason: None,
                        });
                    }
                    AudioPipelineEvent::Frame(frame) => {
                        if let Some(tx) = &direct {
                            if pcm || tx.send(crate::webrtc::Sample::Audio {
                                samples: u64::from(frame.frame_samples_per_channel),
                                data: frame.payload,
                            }).await.is_err() { break; }
                            continue;
                        }
                        let frame_seq = reserved_seq.take().unwrap_or_else(|| {
                            sequence.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
                        });
                        if pcm
                            && !pcm_allowed(
                                approved,
                                *route.borrow(),
                                deskpane_iroh::pcm::candidate(&conn),
                            )
                        {
                            waiting.frames.clear();
                            continue;
                        }
                        let header = MediaDatagramHeader::audio_datagram(
                            frame.codec,
                            stream_id,
                            frame_seq,
                            (frame.capture_ts_us & 0xFFFF_FFFF) as u32,
                            frame.payload.len(),
                        );

                        waiting.push((header, frame));
                        while let Some((header, frame)) = waiting.next(
                            deskpane_iroh::queued_datagram_bytes(&conn),
                            |(_, frame)| deskpane_protocol::MEDIA_HEADER_LEN + frame.payload.len(),
                        ) {
                            if task_stopped.load(Ordering::Acquire) {
                                break 'stream;
                            }
                            match send_media_datagram(&conn, &header, &frame.payload, &mut stats) {
                                Ok(DatagramMediaSendOutcome::Sent) => {
                                    window_packets = window_packets.saturating_add(1);
                                    window_bytes = window_bytes
                                        .saturating_add(frame.payload.len() as u64);
                                    if frame.input_peak_linear > window_peak {
                                        window_peak = frame.input_peak_linear;
                                    }
                                    let elapsed = window_start.elapsed();
                                    if elapsed >= Duration::from_secs(5) {
                                        let secs = elapsed.as_secs_f64().max(0.001);
                                        let pkt_per_sec = window_packets as f64 / secs;
                                        let kbps = (window_bytes as f64 * 8.0) / (secs * 1_000.0);
                                        let peak_dbfs = if window_peak > 1.5848932e-5 {
                                            20.0 * (window_peak as f64).log10()
                                        } else {
                                            -96.0
                                        };
                                        tracing::info!(
                                            stream_id,
                                            total_packets = stats.packets_sent,
                                            pkt_per_sec = format_args!("{pkt_per_sec:.1}"),
                                            bitrate_kbps = format_args!("{kbps:.1}"),
                                            peak_dbfs = format_args!("{peak_dbfs:.1}"),
                                            dropped_mtu = stats.packets_dropped_mtu,
                                            unsupported = stats.packets_unsupported,
                                            skipped = waiting.skipped,
                                            "host audio datagram stats"
                                        );
                                        window_start = Instant::now();
                                        window_packets = 0;
                                        window_bytes = 0;
                                        window_peak = 0.0;
                                    }
                                }
                                Ok(DatagramMediaSendOutcome::DroppedTooLarge {
                                    packet_len,
                                    max_datagram_size,
                                }) => {
                                    if !mtu_logged {
                                        mtu_logged = true;
                                        tracing::warn!(
                                            stream_id,
                                            packet_len,
                                            max_datagram_size,
                                            "audio datagram exceeded QUIC MTU"
                                        );
                                    }
                                }
                                Ok(DatagramMediaSendOutcome::Unsupported) => {
                                    if !unsupported_logged {
                                        unsupported_logged = true;
                                        tracing::warn!(
                                            stream_id,
                                            "peer QUIC connection does not support unreliable datagrams"
                                        );
                                    }
                                }
                                Err(e) => {
                                    tracing::debug!(stream_id, "audio datagram send stopped: {e}");
                                    break 'stream;
                                }
                            }
                        }
                    }
                    AudioPipelineEvent::Error { stream_id, message, generation: _ } => {
                        tracing::warn!(stream_id, "audio stream failed: {message}");
                        if !task_stopped.swap(true, Ordering::AcqRel) {
                            task_producer.stop();
                            let _ = status_tx.send(AudioStreamStatus {
                                generation: instance,
                                first_seq: None,
                                stream_id,
                                state: AudioStreamState::Error,
                                codec: None,
                                sample_rate: None,
                                channels: None,
                                frame_duration_ms: None,
                                bitrate_bps: None,
                                device_name: None,
                                reason: None,
                            });
                        }
                        break 'stream;
                    }
                    AudioPipelineEvent::Stopped { stream_id } => {
                        if !task_stopped.swap(true, Ordering::AcqRel) {
                            task_producer.stop();
                            let _ = status_tx.send(AudioStreamStatus {
                                generation: instance,
                                first_seq: None,
                                stream_id,
                                state: AudioStreamState::Stopped,
                                codec: None,
                                sample_rate: None,
                                channels: None,
                                frame_duration_ms: None,
                                bitrate_bps: None,
                                device_name: None,
                                reason: None,
                            });
                        }
                        break 'stream;
                    }
                }
            }

            tracing::info!(
                stream_id,
                packets_sent = stats.packets_sent,
                bytes_sent = stats.bytes_sent,
                dropped_mtu = stats.packets_dropped_mtu,
                unsupported = stats.packets_unsupported,
                failed = stats.packets_failed,
                skipped = waiting.skipped,
                "audio datagram sender finished"
            );
        });

        Ok(Self {
            stream_id,
            generation: instance,
            pcm,
            producer,
            sender_task,
            stopped,
        })
    }

    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.sender_task.abort();
            self.producer.stop();
        }
    }
}

impl Drop for ActiveAudioStream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_iroh::{
        iroh::endpoint::presets, media_transport_config, pcm, read_media_datagram, Endpoint,
        RelayMode, ALPN_V2,
    };
    use deskpane_media_win::EncodedAudioFrame;
    use deskpane_protocol::AudioCodec;
    use tokio::time::timeout;

    struct Ticking;
    impl AudioStreamProducerHandle for Ticking {
        fn stop(&self) {}
    }
    impl AudioStreamProvider for Ticking {
        fn start_stream(
            &self,
            config: AudioCaptureConfig,
            tx: mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            tokio::spawn(async move {
                let _ = tx
                    .send(AudioPipelineEvent::Started {
                        stream_id: config.stream_id,
                        codec: config.codec,
                        sample_rate: config.sample_rate,
                        channels: config.channels,
                        frame_duration_ms: config.frame_duration_ms,
                        bitrate_bps: config.bitrate_bps,
                        device_name: "Ticking".into(),
                        generation: 0,
                    })
                    .await;
                let frame = EncodedAudioFrame {
                    stream_id: config.stream_id,
                    codec: config.codec,
                    capture_ts_us: 5000,
                    sample_rate: 48_000,
                    channels: 2,
                    frame_samples_per_channel: 240,
                    payload: vec![0; 960],
                    input_peak_linear: 0.0,
                };
                while tx.send(AudioPipelineEvent::Frame(frame.clone())).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            Ok(Box::new(Ticking))
        }
    }

    #[test]
    fn a_blocked_path_keeps_only_the_newest_sound() {
        // Opus at 128 kbps and PCM, each in packets of 5 ms.
        for size in [96, 976] {
            let mut waiting = Backlog::new(5);
            // A free path takes everything at once.
            for seq in 0..100 {
                waiting.push(seq);
                assert_eq!(waiting.next(32, |_| size), Some(seq));
            }
            assert_eq!(waiting.next(0, |_| size), None);
            // After half a second without room, 80 ms are left, in order.
            for seq in 0..100 {
                waiting.push(seq);
                assert_eq!(waiting.next(size * 5, |_| size), None);
            }
            assert_eq!(waiting.skipped, 84);
            let rest: Vec<_> = std::iter::from_fn(|| waiting.next(size * 4, |_| size)).collect();
            assert_eq!(rest, (84..100).collect::<Vec<_>>());
        }
        let mut long = Backlog::new(20);
        (0..10).for_each(|seq| long.push(seq));
        assert_eq!((long.frames.len(), long.next(96, |_| 3)), (4, Some(6)));
    }

    #[test]
    fn a_detour_pauses_pcm_without_losing_the_approval() {
        let lan = Some("192.168.2.2:7".parse().unwrap());
        let other = Some("192.168.2.3:7".parse().unwrap());
        // A, then relay before the monitor samples again, then A.
        assert!(pcm_allowed(lan, lan, lan));
        assert!(!pcm_allowed(lan, lan, None));
        assert!(pcm_allowed(lan, lan, lan));
        assert!(!pcm_allowed(lan, None, lan));
        assert!(!pcm_allowed(lan, other, other));
        assert!(!pcm_allowed(None, None, None));
    }

    #[tokio::test]
    async fn pcm_started_during_a_detour_plays_once_the_route_returns() {
        // One address per endpoint. With several, QUIC may move to a faster one just
        // after the handshake. PCM then rightly stays off until the session verifies
        // the new address, which this test does not do.
        let endpoint = || {
            Endpoint::builder(presets::Minimal)
                .transport_config(media_transport_config())
                .alpns(vec![ALPN_V2.to_vec()])
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
                .unwrap()
        };
        let (a, b) = (
            endpoint().bind().await.unwrap(),
            endpoint().bind().await.unwrap(),
        );
        let (tx, rx) = tokio::join!(a.connect(b.addr(), ALPN_V2), async {
            b.accept().await.unwrap().await.unwrap()
        });
        let tx = tx.unwrap();
        let approved = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(address) = pcm::candidate(&tx) {
                    break address;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let (route, monitored) = tokio::sync::watch::channel(None);
        let (status, _status) = mpsc::unbounded_channel();
        let request = StartAudioStream {
            codec: AudioCodec::PcmS16le,
            stream_id: 1,
            ..StartAudioStream::default_low_latency()
        };
        let stream = ActiveAudioStream::start(
            &Ticking,
            &request,
            tx.clone(),
            status,
            Some(approved),
            monitored,
        )
        .unwrap();
        assert!(
            timeout(Duration::from_millis(100), read_media_datagram(&rx))
                .await
                .is_err(),
            "nothing is sent on an unconfirmed route"
        );
        route.send_replace(Some(approved));
        let (header, payload) = timeout(Duration::from_secs(2), read_media_datagram(&rx))
            .await
            .unwrap()
            .unwrap();
        assert!(header.valid_audio(payload.len()));
        assert_eq!(header.audio_codec(), Some(AudioCodec::PcmS16le));
        assert_eq!(header.stream_id, 1);
        assert!(header.frame_seq > 1, "earlier frames were held back");
        stream.stop();
        a.close().await;
        b.close().await;
    }

    async fn loopback_conn() -> (Endpoint, Endpoint, deskpane_iroh::Connection, deskpane_iroh::Connection) {
        let endpoint = || {
            Endpoint::builder(presets::Minimal)
                .transport_config(media_transport_config())
                .alpns(vec![ALPN_V2.to_vec()])
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
                .unwrap()
        };
        let (a, b) = (
            endpoint().bind().await.unwrap(),
            endpoint().bind().await.unwrap(),
        );
        let (tx, rx) = tokio::join!(a.connect(b.addr(), ALPN_V2), async {
            b.accept().await.unwrap().await.unwrap()
        });
        (a, b, tx.unwrap(), rx)
    }

    struct ControlledAudioProvider {
        tx_slot: std::sync::Mutex<Option<mpsc::Sender<AudioPipelineEvent>>>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
        drop_tx: bool,
    }

    struct CountingHandle(Arc<std::sync::atomic::AtomicUsize>);
    impl AudioStreamProducerHandle for CountingHandle {
        fn stop(&self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    impl AudioStreamProvider for ControlledAudioProvider {
        fn start_stream(
            &self,
            _config: AudioCaptureConfig,
            event_tx: mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            if !self.drop_tx {
                *self.tx_slot.lock().unwrap() = Some(event_tx);
            }
            Ok(Box::new(CountingHandle(self.stops.clone())))
        }
    }

    #[tokio::test]
    async fn stalled_audio_startup_times_out_once_and_cleans_up_registration() {
        let (a, b, conn, _peer) = loopback_conn().await;
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = ControlledAudioProvider {
            tx_slot: std::sync::Mutex::new(None),
            stops: stops.clone(),
            drop_tx: false,
        };
        let (_route, monitored) = tokio::sync::watch::channel(None);
        let (status_tx, mut status_rx) = mpsc::unbounded_channel();
        let _keep_tx = status_tx.clone();
        let req = StartAudioStream {
            stream_id: 7,
            ..StartAudioStream::default_low_latency()
        };
        let stream = ActiveAudioStream::start_with_sequence_and_timeout(
            &provider,
            &req,
            conn,
            status_tx,
            None,
            monitored,
            Arc::default(),
            Duration::from_millis(60).into(),
        )
        .unwrap();
        let gen = stream.generation;
        // Continuous non-Started events (frames) before Started must not renew the deadline.
        let held_tx = provider.tx_slot.lock().unwrap().clone().unwrap();
        let frame = EncodedAudioFrame {
            stream_id: 7,
            codec: AudioCodec::Opus,
            capture_ts_us: 1000,
            sample_rate: 48_000,
            channels: 2,
            frame_samples_per_channel: 240,
            payload: vec![1, 2, 3],
            input_peak_linear: 0.1,
        };
        for _ in 0..4 {
            let _ = held_tx.try_send(AudioPipelineEvent::Frame(frame.clone()));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let status = timeout(Duration::from_millis(400), status_rx.recv())
            .await
            .expect("startup timed out")
            .expect("status emitted");
        assert_eq!(status.stream_id, 7);
        assert_eq!(status.generation, gen);
        assert_eq!(status.state, AudioStreamState::Error);
        assert_eq!(stops.load(Ordering::Acquire), 1, "producer stopped once on timeout");

        // Late callbacks after timeout must not emit a second status or stop again.
        let _ = held_tx.try_send(AudioPipelineEvent::Started {
            stream_id: 7,
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
            frame_duration_ms: 5,
            bitrate_bps: 128_000,
            device_name: "Late".into(),
            generation: 0,
        });
        let _ = held_tx.try_send(AudioPipelineEvent::Error {
            stream_id: 7,
            message: "late-error".into(),
            generation: 0,
        });
        stream.stop();
        assert_eq!(stops.load(Ordering::Acquire), 1);
        assert!(
            timeout(Duration::from_millis(80), status_rx.recv()).await.is_err(),
            "stalled startup settles exactly once"
        );
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn audio_channel_closing_before_start_settles_once_with_error() {
        let (a, b, conn, _peer) = loopback_conn().await;
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = ControlledAudioProvider {
            tx_slot: std::sync::Mutex::new(None),
            stops: stops.clone(),
            drop_tx: true,
        };
        let (_route, monitored) = tokio::sync::watch::channel(None);
        let (status_tx, mut status_rx) = mpsc::unbounded_channel();
        let req = StartAudioStream {
            stream_id: 8,
            ..StartAudioStream::default_low_latency()
        };
        let stream = ActiveAudioStream::start_with_sequence_and_timeout(
            &provider,
            &req,
            conn,
            status_tx,
            None,
            monitored,
            Arc::default(),
            Duration::from_secs(5).into(),
        )
        .unwrap();
        let status = timeout(Duration::from_millis(300), status_rx.recv())
            .await
            .expect("aborted startup settles promptly")
            .expect("status emitted");
        assert_eq!(status.stream_id, 8);
        assert_eq!(status.generation, stream.generation);
        assert_eq!(status.state, AudioStreamState::Error);
        assert_eq!(stops.load(Ordering::Acquire), 1);
        stream.stop();
        assert_eq!(stops.load(Ordering::Acquire), 1);
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn audio_startup_timeout_and_late_callbacks_do_not_affect_replacement() {
        let (a, b, conn, _peer) = loopback_conn().await;
        let stops1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider1 = ControlledAudioProvider {
            tx_slot: std::sync::Mutex::new(None),
            stops: stops1.clone(),
            drop_tx: false,
        };
        let stops2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider2 = ControlledAudioProvider {
            tx_slot: std::sync::Mutex::new(None),
            stops: stops2.clone(),
            drop_tx: false,
        };
        let (_route, monitored) = tokio::sync::watch::channel(None);
        let (status_tx, mut status_rx) = mpsc::unbounded_channel();
        let req = StartAudioStream {
            stream_id: 9,
            ..StartAudioStream::default_low_latency()
        };

        // Registration 1 stalls and times out.
        let first = ActiveAudioStream::start_with_sequence_and_timeout(
            &provider1,
            &req,
            conn.clone(),
            status_tx.clone(),
            None,
            monitored.clone(),
            Arc::default(),
            Duration::from_millis(50).into(),
        )
        .unwrap();
        let gen1 = first.generation;
        let tx1 = provider1.tx_slot.lock().unwrap().take().unwrap();
        let first_status = timeout(Duration::from_millis(400), status_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((first_status.generation, first_status.state), (gen1, AudioStreamState::Error));
        assert_eq!(stops1.load(Ordering::Acquire), 1);

        // Replacement registration 2 reuses the same stream_id.
        let second = ActiveAudioStream::start_with_sequence_and_timeout(
            &provider2,
            &req,
            conn,
            status_tx,
            None,
            monitored,
            Arc::default(),
            Duration::from_millis(80).into(),
        )
        .unwrap();
        let gen2 = second.generation;
        assert_ne!(gen1, gen2);
        let tx2 = provider2.tx_slot.lock().unwrap().take().unwrap();

        // Late events on registration 1 cannot disturb registration 2.
        let _ = tx1.try_send(AudioPipelineEvent::Started {
            stream_id: 9,
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
            frame_duration_ms: 5,
            bitrate_bps: 128_000,
            device_name: "Stale".into(),
            generation: 0,
        });
        let _ = tx1.try_send(AudioPipelineEvent::Error {
            stream_id: 9,
            message: "stale".into(),
            generation: 0,
        });
        drop(first);

        // Registration 2 reports Started before its deadline and stays running past it.
        tx2.send(AudioPipelineEvent::Started {
            stream_id: 9,
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
            frame_duration_ms: 5,
            bitrate_bps: 128_000,
            device_name: "Replacement".into(),
            generation: 0,
        })
        .await
        .unwrap();
        let second_status = timeout(Duration::from_millis(300), status_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((second_status.generation, second_status.state), (gen2, AudioStreamState::Running));
        assert_eq!(stops2.load(Ordering::Acquire), 0);

        // Past registration 2's original startup deadline, no timeout error fires.
        assert!(
            timeout(Duration::from_millis(120), status_rx.recv()).await.is_err(),
            "running replacement must not time out"
        );
        assert_eq!(stops2.load(Ordering::Acquire), 0);
        second.stop();
        assert_eq!(stops2.load(Ordering::Acquire), 1);
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn stopping_stalled_audio_before_deadline_suppresses_timeout_error() {
        let (a, b, conn, _peer) = loopback_conn().await;
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = ControlledAudioProvider {
            tx_slot: std::sync::Mutex::new(None),
            stops: stops.clone(),
            drop_tx: false,
        };
        let (_route, monitored) = tokio::sync::watch::channel(None);
        let (status_tx, mut status_rx) = mpsc::unbounded_channel();
        let _keep_tx = status_tx.clone();
        let req = StartAudioStream {
            stream_id: 10,
            ..StartAudioStream::default_low_latency()
        };
        let stream = ActiveAudioStream::start_with_sequence_and_timeout(
            &provider,
            &req,
            conn,
            status_tx,
            None,
            monitored,
            Arc::default(),
            Duration::from_millis(50).into(),
        )
        .unwrap();
        stream.stop();
        assert_eq!(stops.load(Ordering::Acquire), 1);
        assert!(
            timeout(Duration::from_millis(100), status_rx.recv()).await.is_err(),
            "stopped stream must not emit a timeout error"
        );
        a.close().await;
        b.close().await;
    }

    struct DiscoveryAudioProvider {
        device_ready: Arc<AtomicBool>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
        exited: Arc<AtomicBool>,
    }

    struct DiscoveryHandle {
        stop_flag: Arc<AtomicBool>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AudioStreamProducerHandle for DiscoveryHandle {
        fn stop(&self) {
            self.stop_flag.store(true, Ordering::Release);
            self.stops.fetch_add(1, Ordering::AcqRel);
        }
    }

    impl AudioStreamProvider for DiscoveryAudioProvider {
        fn start_stream(
            &self,
            config: AudioCaptureConfig,
            event_tx: mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let worker_stop = stop_flag.clone();
            let device_ready = self.device_ready.clone();
            let exited = self.exited.clone();
            tokio::spawn(async move {
                while !worker_stop.load(Ordering::Acquire) {
                    if device_ready.load(Ordering::Acquire) {
                        if event_tx
                            .send(AudioPipelineEvent::Started {
                                stream_id: config.stream_id,
                                codec: config.codec,
                                sample_rate: config.sample_rate,
                                channels: config.channels,
                                frame_duration_ms: config.frame_duration_ms,
                                bitrate_bps: config.bitrate_bps,
                                device_name: "Late First Device".into(),
                                generation: 0,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                        let frame = EncodedAudioFrame {
                            stream_id: config.stream_id,
                            codec: config.codec,
                            capture_ts_us: 5000,
                            sample_rate: config.sample_rate,
                            channels: config.channels,
                            frame_samples_per_channel: 240,
                            payload: vec![7; 64],
                            input_peak_linear: 0.25,
                        };
                        while !worker_stop.load(Ordering::Acquire) {
                            if event_tx.send(AudioPipelineEvent::Frame(frame.clone())).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                exited.store(true, Ordering::Release);
            });
            Ok(Box::new(DiscoveryHandle {
                stop_flag,
                stops: self.stops.clone(),
            }))
        }

        fn startup_timeout(&self) -> Option<Duration> {
            None
        }
    }

    #[tokio::test]
    async fn device_discovery_provider_recovers_late_first_device_and_cancels_cleanly() {
        #[cfg(windows)]
        {
            let win = WindowsAudioStreamProvider(|| Ok(Box::new(|| None)));
            assert_eq!(win.startup_timeout(), None);
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(crate::macos::audio_provider().startup_timeout(), Some(AUDIO_STARTUP_TIMEOUT));
        }

        let (a, b, conn, peer) = loopback_conn().await;
        let (_route, monitored) = tokio::sync::watch::channel(None);
        let (status_tx, mut status_rx) = mpsc::unbounded_channel();
        let _keep_tx = status_tx.clone();
        let req = StartAudioStream {
            stream_id: 12,
            ..StartAudioStream::default_low_latency()
        };

        // 1. Late first device arrives after waiting with no output device; sender + provider recover in place.
        let ready1 = Arc::new(AtomicBool::new(false));
        let stops1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let exited1 = Arc::new(AtomicBool::new(false));
        let provider1 = DiscoveryAudioProvider {
            device_ready: ready1.clone(),
            stops: stops1.clone(),
            exited: exited1.clone(),
        };
        let stream1 = ActiveAudioStream::start(
            &provider1,
            &req,
            conn.clone(),
            status_tx.clone(),
            None,
            monitored.clone(),
        )
        .unwrap();
        assert!(
            timeout(Duration::from_millis(120), status_rx.recv()).await.is_err(),
            "device discovery stays alive while waiting for first device"
        );
        assert_eq!(stops1.load(Ordering::Acquire), 0);

        ready1.store(true, Ordering::Release);
        let running = timeout(Duration::from_millis(400), status_rx.recv())
            .await
            .expect("late first device transitions stream to Running")
            .unwrap();
        assert_eq!((running.stream_id, running.generation, running.state), (12, stream1.generation, AudioStreamState::Running));

        let (header, payload) = timeout(Duration::from_secs(2), read_media_datagram(&peer))
            .await
            .unwrap()
            .unwrap();
        assert!(header.valid_audio(payload.len()));
        assert_eq!(header.stream_id, 12);

        stream1.stop();
        assert_eq!(stops1.load(Ordering::Acquire), 1);
        timeout(Duration::from_millis(300), async {
            while !exited1.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("discovery worker stopped cleanly");

        // 2. Cancelling while still waiting for the first device stops discovery with no error status.
        let ready2 = Arc::new(AtomicBool::new(false));
        let stops2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let exited2 = Arc::new(AtomicBool::new(false));
        let provider2 = DiscoveryAudioProvider {
            device_ready: ready2,
            stops: stops2.clone(),
            exited: exited2.clone(),
        };
        let stream2 = ActiveAudioStream::start(
            &provider2,
            &req,
            conn,
            status_tx,
            None,
            monitored,
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        stream2.stop();
        assert_eq!(stops2.load(Ordering::Acquire), 1);
        timeout(Duration::from_millis(300), async {
            while !exited2.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancelled discovery worker exited cleanly");
        assert!(
            timeout(Duration::from_millis(80), status_rx.recv()).await.is_err(),
            "cancellation while waiting for first device emits no error"
        );

        a.close().await;
        b.close().await;
    }
}
