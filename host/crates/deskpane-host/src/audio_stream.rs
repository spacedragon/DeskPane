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

/// Active session audio stream with RAII cleanup of WASAPI capture thread and QUIC datagram sender.
pub struct ActiveAudioStream {
    pub stream_id: u16,
    /// Registration generation reported with the Running status; zero
    /// until a provider reports one. Terminal events for another
    /// generation must not tear this stream down.
    pub(crate) generation: u64,
    pub(crate) pcm: bool,
    producer: Box<dyn AudioStreamProducerHandle>,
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
        let producer = provider.start_stream(capture_cfg, event_tx)?;

        let stopped = Arc::new(AtomicBool::new(false));
        let task_stopped = stopped.clone();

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

            'stream: while let Some(ev) = event_rx.recv().await {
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
                        break;
                    }
                    AudioPipelineEvent::Stopped { stream_id } => {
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
                        break;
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
}
