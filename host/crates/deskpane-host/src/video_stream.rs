#[cfg(test)]
mod desktop_tests;
#[cfg(test)]
mod link_tests;
#[cfg(test)]
mod logging_tests;
mod rate;
#[cfg(all(test, target_os = "linux"))]
mod software_chain_tests;
use deskpane_media_win::{
    encode::Recovery,
    pipeline::{key_limit, monotonic_us, RecoveryControl, MAX_FPS, MIN_FPS},
    EncodedVideoFrame,
};

#[derive(Clone, Copy)]
struct Repair {
    plan: Recovery, // Normal only while waiting for the client's slot confirmation.
    started: Instant,
    seq: Option<u16>,
    delivered: bool,
    local_retries: u8,
    local_game_cut: bool,
}

use deskpane_iroh::trace::TraceRing;
use deskpane_protocol::{
    messages::{RecoveryCause, RecoveryTrigger, TraceStage, VideoTrace},
    HostWindow, VideoHealth, VideoPolicy, VideoPresented,
};
use std::sync::{atomic::AtomicU32, Mutex, MutexGuard};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};
use std::time::{Duration, Instant};

use deskpane_iroh::{
    iroh::endpoint::PathId, selected_path_rtt, send_media_uni_frame_tracked, Connection, DeliveryEvent,
    InFlightVideoTracker, PacedUniSendConfig, TrackedUniSendOutcome, UniMediaSendStats,
};
use deskpane_media_win::{
    pipeline::{CaptureGeneration, WindowCapture}, ColorMatrix, StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::{
    CaptureTarget, MediaDatagramHeader, StartStream, VideoChroma, VideoStreamState,
    VideoStreamStatus,
};
use tokio::sync::mpsc;

/// Control handle for a running capture/encode producer (real Windows DXGI+NVENC/MFT or test provider).
pub trait VideoStreamProducerHandle: Send + Sync {
    #[cfg(test)]
    fn sender_lifetime(&self) -> Option<Box<dyn Send>> { None }
    fn request_idr(&self);
    fn set_fps(&self, _fps: Option<u16>) {}
    fn set_cursor_mode(&self, _mode: deskpane_protocol::StreamCursorMode) {}
    fn stop(&self);
}

/// Pluggable host video stream provider.
///
/// On Windows, `WindowsVideoStreamProvider` runs the real DXGI -> D3D11 NV12 `420f` -> NVENC/MFT
/// pipeline on a dedicated windowless `COINIT_MULTITHREADED` thread. Tests on any OS can install
/// a synthetic provider to verify end-to-end `iroh` QUIC Uni-Stream delivery and IDR recovery.
pub trait VideoStreamProvider: Send + Sync {
    /// Whether this backend services HEVC reference recovery. Hosts that
    /// only encode H.264 must say no, so negotiation never routes a
    /// keyframe request to a recovery controller nobody consumes.
    fn supports_hevc_recovery(&self) -> bool {
        true
    }

    /// Highest capture rate this backend can sample at.
    fn max_fps(&self) -> u32 {
        MAX_FPS
    }

    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        event_tx: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String>;

    /// Whether this backend can suppress the Host cursor in captured
    /// frames for `StreamCursorMode::LocalSynced` (DXGI overlay off, WGC
    /// cursor capture off). Backends that always embed the cursor, such as
    /// the Linux portal, must keep returning false so Hosts do not
    /// advertise a capability they cannot honor.
    fn supports_local_synced_cursor(&self) -> bool {
        false
    }

    /// Window and display capture may use different backends.
    fn supports_window_cursor_suppression(&self) -> bool {
        self.supports_local_synced_cursor()
    }
}

#[cfg(windows)]
struct WindowsProducerHandle {
    inner: std::sync::Mutex<Option<deskpane_media_win::StreamPipelineHandle>>,
}

#[cfg(windows)]
impl VideoStreamProducerHandle for WindowsProducerHandle {
    fn request_idr(&self) {
        if let Ok(guard) = self.inner.lock() {
            if let Some(handle) = guard.as_ref() {
                handle.request_idr();
            }
        }
    }

    fn set_cursor_mode(&self, mode: deskpane_protocol::StreamCursorMode) {
        if let Ok(guard) = self.inner.lock() {
            if let Some(handle) = guard.as_ref() {
                handle.set_cursor_mode(mode);
            }
        }
    }

    fn stop(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut handle) = guard.take() {
                handle.stop();
            }
        }
    }
}

#[cfg(windows)]
pub struct WindowsVideoStreamProvider;

#[cfg(windows)]
impl VideoStreamProvider for WindowsVideoStreamProvider {
    fn supports_local_synced_cursor(&self) -> bool {
        // DXGI omits the Plan1 overlay.
        true
    }

    fn supports_window_cursor_suppression(&self) -> bool {
        deskpane_media_win::capture::wgc::WgcCaptureBackend::supports_cursor_suppression()
    }

    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        event_tx: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        let handle =
            deskpane_media_win::spawn_display_stream_pipeline(config, move |ev| event_tx.push(ev))?;
        Ok(Box::new(WindowsProducerHandle {
            inner: std::sync::Mutex::new(Some(handle)),
        }))
    }
}

pub fn default_video_stream_provider() -> Option<Arc<dyn VideoStreamProvider>> {
    #[cfg(windows)]
    {
        Some(Arc::new(WindowsVideoStreamProvider))
    }
    #[cfg(target_os = "macos")]
    {
        Some(crate::macos::video_provider())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

fn new_epoch() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed).wrapping_sub(1) % 0xff_ffff + 1
}

const LEASE: Duration = Duration::from_secs(1);
/// Where a stream starts before anything is known about path or picture.
const START_BPS: u32 = 45_000_000;
const KEY_SEND_MS: u64 = 410;
const MAX_FLIGHT: Duration = Duration::from_millis(200);
/// Longest wait behind an overdue frame. The encoder pauses meanwhile.
const YIELD: Duration = Duration::from_millis(150);
pub(crate) const LEGACY_KEY_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DELTA: u64 = 1024 * 1024;

/// Timers, thread wake-ups and Wi-Fi jitter do not shrink with the frame
/// period. Above 60 fps every time allowance keeps its 60 fps value.
fn slack(period: Duration) -> Duration {
    period.max(Duration::from_micros(16_666))
}

/// The rate a stream starts at: the request's cap, tightened by a policy cap.
fn initial_max_fps(requested: u32, policy: &deskpane_protocol::VideoPolicy) -> u32 {
    policy.max_fps.map_or(requested, |cap| requested.min(u32::from(cap)))
}

fn frame_period(fps: u32) -> Duration {
    Duration::from_micros(1_000_000 / u64::from(fps.max(1)))
}

/// How much longer than usual frames are on their way because of the path itself,
/// such as a relay on another continent. `base_ms` is the shortest round trip
/// seen, so a queue that builds up later never earns more room.
fn distance(base_ms: u64) -> Duration {
    Duration::from_millis(base_ms.min(1000).saturating_sub(150))
}

/// A long path takes seconds to open its congestion window, and frames beyond
/// it only wait here until they are too old. Two windows keep it growing. One
/// `frame` always fits an empty path, or nothing would ever open the window.
fn open_window(bytes: u64, base_ms: u64, cwnd: u64, frame: u64) -> u64 {
    if distance(base_ms).is_zero() { bytes } else { bytes.min(cwnd.saturating_mul(2).max(frame)) }
}

fn flight_limits(
    target: u32,
    rtt: Duration,
    base_ms: u64,
    period: Duration,
    key: bool,
) -> (u64, usize) {
    // Round trips vary more on a long path. A quarter more covers that.
    let far = distance(base_ms) * 5 / 4;
    let max = MAX_FLIGHT + far;
    let horizon = (rtt + slack(period) * 3 + distance(base_ms) / 4).min(max);
    let most = max.as_micros() / period.as_micros();
    let frames = (horizon.as_micros() / period.as_micros()).clamp(4, most.max(4)) as usize;
    // 1 MiB holds 100 ms up to 84 Mbps. Beyond that keep the same time, so a
    // sudden drop of the path leaves no more than that in the network. Even
    // at the highest rate this stays below the 4 MiB QUIC send window.
    let cap = MAX_DELTA.max(u64::from(target) / 80);
    // A long path holds more without any queue, still below that window.
    let cap = cap.max((cap + u64::from(target) * far.as_millis() as u64 / 8000).min(3 * 1024 * 1024));
    let bytes = (u64::from(target) * horizon.as_millis() as u64 / 8000).clamp(256 * 1024, cap);
    // A random-access unit may exceed the whole delta budget. It borrows
    // the larger allowance only for itself, including its fixed header.
    (
        if key {
            (key_limit(target) + deskpane_protocol::MEDIA_HEADER_LEN) as u64
        } else {
            bytes
        },
        frames,
    )
}
// At maximum QP the software HEVC MFT can still emit ~278 KB deltas.
// Permit exactly one such sample when the normal flight window is empty,
// bounded by the existing 105 ms fallback or 40 ms normal send time.
// The latter covers transient QP adjustment on a fast LAN.
const DELTA_PACE_CAP: u64 = 24_000_000;
const DELTA_SEND_MS: u64 = 105;
// A periodic software key shares the live epoch, where the client allows a
// whole frame 200 ms. The bitrate target alone can pace it past that budget
// and hold back every delta. The usual pacing cap still applies.
const CHAIN_KEY_SEND_MS: u64 = 66;
// How long a frame of an external encoder may wait for room in flight. This
// includes periodic keys, whose loss would restart the encoder. Meanwhile
// capture credit holds back new pictures, so a latency spike adds no backlog.
const CHAIN_WAIT: Duration = Duration::from_millis(650);
fn delta_window(cap: u64, bytes: u64, software: bool, pace: u32) -> u64 {
    let single = (DELTA_PACE_CAP * DELTA_SEND_MS).max(u64::from(pace) * 40) / 8000;
    if software && bytes <= single {
        cap.max(bytes)
    } else {
        cap
    }
}

// A borrowed window has exactly enough room for this frame and no
// outstanding payload. The normal admission loop still enforces expiry.
fn single_delta_window(normal: u64, bytes: u64, single: u64) -> u64 {
    if bytes <= single { normal.max(bytes) } else { normal }
}

/// A new scene, or a frame encoded before the rate fell, may be larger than the
/// whole window. It may go alone if it fits into the deadline for large frames.
fn lone_delta_window(cap: u64, bytes: u64, pace: u32) -> u64 {
    single_delta_window(cap, bytes, u64::from(pace) * DELTA_SEND_MS / 8000)
}

fn delta_deadline(period: Duration) -> Duration {
    (slack(period) * 4).clamp(Duration::from_millis(50), Duration::from_millis(140))
}

/// The sender may fall behind by two frame periods at 60 fps.
fn queue_slots(fps: u32) -> usize {
    fps.div_ceil(30).max(2) as usize
}

// A single write blocks the sender. Reserve one frame interval for
// scheduling before the next producer would overflow the bounded queue.
fn burst_queue_bytes(fps: u32, pace: u32, reserve: Duration) -> u64 {
    let period = frame_period(fps).min(frame_period(60));
    let usable = (period * queue_slots(fps) as u32).saturating_sub(reserve);
    u64::from(pace) * usable.as_micros() as u64 / 8_000_000
}

type StatusSender = mpsc::UnboundedSender<(u32, VideoStreamStatus)>;
pub type WindowStatusSender = mpsc::UnboundedSender<(u32, u64, VideoStreamStatus)>;

// A large random-access frame paced at 1.05x45 Mbps already consumes
// ~195 ms before transport overhead. Avoid falling over that cliff on a
// momentary RTT rise, without increasing the peak above normal delta pacing.
fn pacing_factor(key: bool, target: u32, rtt: Duration, base_ms: u64) -> u64 {
    if key && target < 40_000_000 {
        return 105;
    }
    if rtt < Duration::from_millis(12) && target >= 20_000_000 {
        return 240;
    }
    if !key || (base_ms < 12 && rtt < Duration::from_millis(24)) {
        return 160;
    }
    105
}

// A quality-first delta may require several refresh periods even without
// network congestion. Give it the existing bounded large-delta deadline
// and stop admitting inputs while writing it. Keys retain their own budget.
fn delta_send_budget(
    normal: Duration,
    period: Duration,
    bytes: u64,
    pace: u32,
    media: bool,
) -> (Duration, bool) {
    let paced = media && bytes * 8_000_000 / u64::from(pace) > period.as_micros() as u64;
    if paced || bytes * 8000 / u64::from(pace) > 40 {
        (Duration::from_millis(135), paced)
    } else {
        (normal, false)
    }
}

// Sequence numbers wrap. `a` was encoded after `b`.
fn after(a: u16, b: u16) -> bool {
    (1..0x8000).contains(&a.wrapping_sub(b))
}

#[derive(Clone, Copy)]
struct Route {
    id: PathId,
    rtt: Duration,
    sent: u64,
    lost: u64,
    cwnd: u64,
}

fn selected_route(conn: &Connection) -> Option<Route> {
    let paths = conn.paths();
    let path = paths.iter().find(|p| p.is_selected())?;
    let stats = path.stats();
    Some(Route {
        id: path.id(),
        rtt: conn.rtt(path.id())?,
        sent: stats.sent_packets,
        lost: stats.lost_packets,
        cwnd: stats.cwnd,
    })
}

struct Gate {
    // Congestion window of the selected path in bytes.
    cwnd: u64,
    software: bool,
    // An external encoder without repair feedback. Its chain can be cut, but
    // never repaired, so resetting an unfinished key only costs another one.
    chain: bool,
    // Newest accepted key that the client is not yet known to have.
    key: Option<u16>,
    // Newest key of this epoch that was written completely. Frames before it
    // no longer matter, whether or not the key is acknowledged yet.
    written: Option<u16>,
    // Delta missing from the chain. Skip its dependants up to the next key.
    lost: Option<u16>,
    // The client saw that loss. Start a new epoch once `key` has arrived.
    fence: bool,
    compact_hevc: bool,
    previous_output: Option<(u32, u64, u32, u32)>,
    changed_permille: Option<u16>,
    pcm: bool,
    route: Option<PathId>,
    last_rtt: Option<Duration>,
    planned_ms: std::collections::VecDeque<(u16, u64, bool, Instant)>,
    /// When the receipts of unconfirmed frames are overdue, oldest first.
    due: std::collections::VecDeque<(u16, Instant)>,
    trace: TraceRing,
    rate: rate::Rate,
    policy: VideoPolicy,
    tracker: InFlightVideoTracker,
    paced_media: bool,
    /// While one ordinary write is pacing, reserve at most its immediate successor.
    reservation: Option<u16>,
    last_slow_dequeue: Option<Instant>,
    active_send_cancel: Option<tokio::sync::oneshot::Sender<()>>,
    epoch: u32,
    seq: u16,
    awaiting_key: bool,
    recovery: Option<Arc<RecoveryControl>>,
    repair: Option<Repair>,
    retry_at: Option<Instant>,
    failures: u8,
    mark: Option<(u16, u64, Instant)>,
    ticket: u32,
    sent: std::collections::VecDeque<u16>,
    presented: Option<(u16, Instant)>,
    /// When the current unacknowledged media restart began. Kept
    /// across further unacknowledged restarts and cleared only by
    /// a valid presentation acknowledgement.
    restart_started: Option<Instant>,
    /// Set when a valid acknowledgement arrives after the grace
    /// deadline has passed. The pending release must not be
    /// erased by that late confirmation.
    grace_lapsed: bool,
    presented_index: Option<usize>,
    preview_presented: bool,
    preview_generation: u64,
    scene_frames: crate::scene::Frames,
    capture_alive: Instant,
    desktop_id: Option<u64>,
    // One identity per binding. Only desktop probes take this lock, always
    // outside the gate, so a successful check cannot overtake a revocation.
    desktop_probe: Arc<Mutex<()>>,
    input_epoch: Option<u32>,
    ordinary: Option<bool>,
    confirmed: bool,
    /// Driven by input accepted with `input_epoch`. Ends together with it.
    gamepad: Weak<crate::gamepad::Link>,
    format: Option<VideoStreamStatus>,
    tier: Option<deskpane_media_win::EncoderTier>,
    chroma: VideoChroma,
    chroma_reason: Option<String>,
    status_notify: Option<(u32, StatusSender)>,
    window_generation: u64,
    window_capture: Option<WindowCapture>,
    window_started: bool,
    window_ready: bool,
    window_status_tx: Option<(u32, WindowStatusSender)>,
    last_diagnostics: Option<deskpane_protocol::VideoEncoderDiagnostics>,
    last_request: Option<Instant>,
    composite_rect: Option<Arc<Mutex<Option<deskpane_protocol::RemoteWindowRect>>>>,
    stats: HostWindow,
    stream_start: Instant,
    startup: deskpane_protocol::VideoStartup,
    burst: std::collections::VecDeque<(Instant, u32)>,
    burst_bytes: u64,
    start: Instant,
    video_pressure: Option<crate::file_transfer::VideoQueuePressure>,
}

impl Gate {
    fn new(fps: u32) -> Self {
        Self {
            cwnd: u64::MAX,
            software: false,
            chain: false,
            key: None,
            written: None,
            lost: None,
            fence: false,
            compact_hevc: false,
            previous_output: None,
            changed_permille: None,
            pcm: false,
            route: None,
            last_rtt: None,
            planned_ms: Default::default(),
            due: Default::default(),
            trace: TraceRing::default(),
            rate: rate::Rate::new(START_BPS, 20),
            policy: VideoPolicy::default(),
            tracker: InFlightVideoTracker::new(),
            paced_media: false,
            reservation: None,
            last_slow_dequeue: None,
            active_send_cancel: None,
            epoch: new_epoch(),
            seq: 0,
            awaiting_key: true,
            recovery: None,
            repair: None,
            retry_at: None,
            failures: 0,
            mark: None,
            ticket: 0,
            sent: Default::default(),
            presented: None,
            restart_started: None,
            grace_lapsed: false,
            presented_index: None,
            preview_presented: false,
            preview_generation: 0,
            scene_frames: Default::default(),
            capture_alive: Instant::now(),
            desktop_id: None,
            desktop_probe: Arc::default(),
            input_epoch: None,
            ordinary: None,
            confirmed: false,
            gamepad: Weak::new(),
            format: None,
            tier: None,
            chroma: VideoChroma::Yuv420,
            chroma_reason: None,
            status_notify: None,
            window_generation: 1,
            window_capture: None,
            window_started: false,
            window_ready: false,
            window_status_tx: None,
            last_diagnostics: None,
            last_request: None,
            composite_rect: None,
            start: Instant::now(),
            stream_start: Instant::now(),
            startup: Default::default(),
            burst: Default::default(),
            burst_bytes: 0,
            stats: HostWindow {
                target_fps: fps,
                ..Default::default()
            },
            video_pressure: None,
        }
    }

    fn select_route(&mut self, route: Route) {
        self.last_rtt = Some(route.rtt);
        self.cwnd = route.cwnd;
        if self.route.replace(route.id).is_some_and(|old| old != route.id) {
            if let Some(r) = &mut self.repair {
                r.local_game_cut = false;
            }
            self.planned_ms.clear();
            self.due.clear();
            self.rate.new_path(route.rtt.as_millis() as u64, route.sent, route.lost);
            self.publish_rate();
        }
    }

    fn effective_chroma_reason(&self) -> Option<String> {
        if self.chroma == VideoChroma::Yuv444 || !self.policy.office_chroma_444 {
            None
        } else if self.policy.game {
            Some("deskpane:chroma_game_mode".into())
        } else {
            self.chroma_reason.clone()
        }
    }

    fn sync_format_chroma(&mut self, emit: bool) {
        let chroma = self.chroma;
        let reason = self.effective_chroma_reason();
        if let Some(format) = &mut self.format {
            let changed = format.chroma != Some(chroma) || format.chroma_reason != reason;
            format.chroma = Some(chroma);
            format.chroma_reason = reason;
            if emit && changed {
                if let Some((token, tx)) = &self.status_notify {
                    let _ = tx.send((*token, format.clone()));
                }
            }
        }
    }

    fn recommended_start_bps(
        &self,
        codec: deskpane_protocol::VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
    ) -> u32 {
        self.policy.auto_start_bps().unwrap_or_else(|| {
            deskpane_protocol::recommended_bitrate_bps(
                deskpane_protocol::RecommendedBitrateInput::new(
                    width,
                    height,
                    fps,
                    codec,
                    false,
                    self.chroma,
                ),
            )
        })
    }

    fn set_policy(&mut self, policy: VideoPolicy) {
        if policy.valid() && policy != self.policy {
            let prev_start = self.policy.auto_start_bps();
            self.policy = policy;
            self.refresh_limit();
            // Only apply a new Auto starting bitrate when the user explicitly
            // changed `start_mbps` on a running stream. Never overwrite the
            // measured path estimate when FPS, chroma, resolution, or mode changes.
            let next_start = self.policy.auto_start_bps();
            if self.rate.is_opened() && self.policy.max_mbps.is_none() && next_start != prev_start {
                if let Some(bps) = next_start {
                    self.rate.set_start_hint(bps);
                    self.publish_rate();
                }
            }
            self.sync_format_chroma(true);
        }
    }

    fn refresh_limit(&mut self) {
        let mut limit = self.policy.video_budget_bps();
        if let Some(mbps) = self.policy.max_mbps.filter(|_| self.pcm) {
            let raw = u32::from(mbps.min(VideoPolicy::MAX)) * 1_000_000;
            limit = limit.min(raw.saturating_sub(rate::PCM_BPS));
        }
        self.rate.set_limit(limit);
        self.publish_rate();
    }

    /// The path may have become too slow for frames of this size: an earlier
    /// one is overdue, and both together exceed what `LARGE` may have in
    /// flight. Sending now could not show the frame earlier. It would only
    /// put it in front of input and audio.
    fn yields(&self, now: Instant, bytes: u64, rtt: Duration, period: Duration) -> bool {
        let Some(&(_, due)) = self.due.front() else { return false };
        let frames = self.tracker.in_flight_frames();
        if self.recovery.is_none() || due > now || frames == 0 {
            return false;
        }
        let total = self.tracker.in_flight_bytes().saturating_add(bytes);
        let target = self.rate.effective();
        // Older receivers may delay a final QUIC ACK by the default 25 ms.
        // Permit one following frame inside the real flight window. The
        // normal fits check below still enforces both limits on every write.
        if frames == 1 && self.repair.is_none() && self.rate.can_follow(now, rtt)
            && now.duration_since(due) < Duration::from_millis(25)
            && total <= flight_limits(target, rtt, self.rate.base_ms, period, false).0
        {
            return false;
        }
        total > flight_limits(target.min(rate::LARGE), rtt, self.rate.base_ms, period, false).0
    }

    // The producer changed the frame rate of a running stream.
    fn follow_fps(&mut self, fps: u32) {
        if fps == 0 || fps == self.stats.target_fps {
            return;
        }
        self.stats.target_fps = fps;
        let (Some(format), Some(tier)) = (&mut self.format, self.tier) else { return };
        format.fps = Some(fps);
        if let (Some(codec), Some(width), Some(height)) = (format.codec, format.width, format.height)
        {
            let matrix = ColorMatrix::for_client_capabilities(true);
            let enc_format =
                deskpane_media_win::EncoderConfig::for_display(codec, width, height, fps, matrix);
            let start = self.recommended_start_bps(codec, width, height, fps);
            self.rate.set_format(start, enc_format.max_bitrate_bps(tier));
        }
    }

    // One reference may travel alone if recent receipts support sending
    // it before expiry. Never enlarge the shared window or the average budget.
    fn single_game_delta(&self, now: Instant, rtt: Duration) -> u64 {
        self.game_window(now, rtt).0
    }

    fn game_window(&self, now: Instant, rtt: Duration) -> (u64, u32) {
        if !self.policy.game || !self.compact_hevc || self.repair.is_some()
            || rtt >= Duration::from_millis(12)
            || !self.presented.is_some_and(|(_, at)| now.saturating_duration_since(at) < rate::WINDOW)
        {
            return (0, 0);
        }
        let target = self.rate.effective();
        let pace = u64::from(target) * pacing_factor(false, target, rtt, self.rate.base_ms) / 100;
        let period = frame_period(self.stats.target_fps);
        let max = flight_limits(target, MAX_FLIGHT, 0, period, false).0;
        // Reserve up to one refresh for queueing and timing jitter. Never
        // grant more time to a low-refresh source than to a 60 Hz source.
        let period = period.min(frame_period(60));
        let reserve = (rtt * 2).min(slack(period));
        let time = (delta_deadline(period) - reserve).as_micros() as u64;
        let recent = self.rate.burst_bps(now);
        let ordinary = (recent.min(pace) * time / 8_000_000).min(max);
        if self.policy.max_mbps.is_some() || recent < u64::from(target) * 3 / 4 {
            return (ordinary, 0);
        }
        let measured = self.rate.bursts.pace(now).min(self.rate.pace_limit(now));
        // One independent loan, never a second outstanding frame. Keep
        // headroom in the four MiB QUIC send window and for average debt.
        let cap = (u64::from(target) / 40).min(4_000_000);
        let extra = (u64::from(measured) * time / 8_000_000)
            .min(burst_queue_bytes(self.stats.target_fps, measured, reserve))
            .min(cap);
        (ordinary.max(extra), measured)
    }

    fn publish_rate(&self) {
        if let Some(ctrl) = &self.recovery {
            ctrl.media.store(!self.policy.game, Ordering::Release);
            ctrl.want_chroma_444.store(
                self.policy.office_chroma_444 && !self.policy.game,
                Ordering::Release,
            );
            ctrl.target_bps.store(self.rate.effective(), Ordering::Release);
            ctrl.target_fps.store(self.policy.max_fps.map_or(0, u32::from), Ordering::Release);
            let period = frame_period(self.stats.target_fps);
            let limit = if self.policy.game && self.compact_hevc {
                let (max, _) = flight_limits(self.rate.effective(), MAX_FLIGHT, 0, period, false);
                let single = self.single_game_delta(Instant::now(), self.last_rtt.unwrap_or(MAX_FLIGHT));
                max.min(MAX_DELTA).max(single) as u32 - deskpane_protocol::MEDIA_HEADER_LEN as u32
            } else {
                0
            };
            ctrl.game_delta_limit.store(limit, Ordering::Release);
            let (bytes, frames) = flight_limits(
                self.rate.effective(),
                Duration::from_millis(self.rate.base_ms),
                self.rate.base_ms,
                period,
                false,
            );
            let estimate =
                u64::from(self.rate.effective()) / 8 / u64::from(self.stats.target_fps.max(1));
            let bytes = open_window(bytes, self.rate.base_ms, self.cwnd, estimate);
            let blocked = (self.paced_media && self.reservation != Some(self.seq))
                || self.tracker.in_flight_bytes() + estimate > bytes
                || self.tracker.in_flight_frames() >= frames;
            ctrl.backpressure.store(blocked, Ordering::Release);
        }
    }

    fn can_reserve(&self, seq: u16, bytes: u64, rtt: Duration) -> bool {
        let target = self.rate.effective();
        let period = frame_period(self.stats.target_fps);
        let estimate = u64::from(target) / 8 / u64::from(self.stats.target_fps.max(1));
        self.seq == seq && self.repair.is_none() && self.tracker.in_flight_frames() == 0
            && self.rate.can_follow(Instant::now(), rtt)
            && bytes + estimate <= flight_limits(target, rtt, self.rate.base_ms, period, false).0
    }

    fn set_paced_media(&mut self, active: bool) {
        if !active {
            self.reservation = None;
        }
        if self.paced_media != active {
            self.paced_media = active;
            self.publish_rate();
        }
    }

    // One late poll on an otherwise empty quality-first stream is not
    // enough evidence to lower the path estimate. Still charge the entire
    // wait to this frame. Backlog, repeated delays and delivery pressure
    // keep their normal response.
    fn queue_pressure(&mut self, at: Instant, period: Duration, backlog: bool) -> bool {
        let now = Instant::now();
        let wait = now.duration_since(at);
        let period = slack(period);
        if wait <= period * 2 {
            return false;
        }
        let previous = self.last_slow_dequeue.replace(now);
        self.policy.game
            || self.recovery.is_none()
            || wait >= period * 3
            || backlog
            || self.tracker.in_flight_frames() != 0
            || previous.is_some_and(|t| now.duration_since(t) < rate::WINDOW)
    }

    fn congestion(&mut self, cause: &str) {
        if let Some(pressure) = &self.video_pressure {
            pressure.record_video_congestion();
        }
        if let Some(r) = &mut self.repair {
            r.local_game_cut = false;
        }
        let previous = self.rate.effective();
        // A full producer queue drops a local frame. It does not confirm
        // the estimate made while waiting for a network receipt.
        if matches!(cause, "queue" | "full") {
            self.rate.queued(Instant::now());
        } else {
            self.rate.pressure(Instant::now());
        }
        tracing::debug!(
            target: "video_feedback", ms=self.stream_start.elapsed().as_millis() as u64,
            cause, previous, next=self.rate.effective(), seq=self.seq,
            "pressure"
        );
        self.publish_rate();
    }

    fn observe_delta(&mut self, bytes: usize, ts: u64, marked: bool, cut: bool) {
        if !self.policy.game || !self.compact_hevc {
            self.previous_output = None;
            return;
        }
        let encoder_bps = self.stats.encoder_bps;
        let previous = self.previous_output.replace((self.epoch, ts, bytes as u32, encoder_bps))
            .filter(|v| v.0 == self.epoch);
        let target = self.rate.effective();
        let rtt = self.last_rtt.unwrap_or(MAX_FLIGHT);
        let window = flight_limits(target, rtt, self.rate.base_ms, frame_period(self.stats.target_fps), false).0;
        let wire = (bytes + deskpane_protocol::MEDIA_HEADER_LEN) as u64;
        if !cut && wire <= window.min(MAX_DELTA) {
            return;
        }
        let now = Instant::now();
        let single = self.single_game_delta(now, rtt);
        tracing::info!(
            target: "video_feedback", epoch=self.epoch, seq=self.seq, bytes, marked, cut,
            previous_bytes=?previous.map(|v| v.2), encoder_bps, target,
            capture_gap_us=?previous.map(|v| (ts as i64).saturating_sub(v.1 as i64)),
            changed_permille=?self.changed_permille, window, single,
            receipt_bps=self.rate.burst_bps(now), in_flight=self.tracker.in_flight_bytes(),
            "game delta spike"
        );
        let spike = self.stats.delta_spike.get_or_insert_default();
        spike.count += 1;
        spike.cuts += u32::from(cut);
        if spike.bytes >= bytes as u32 {
            return;
        }
        *spike = deskpane_protocol::messages::DeltaSpike {
            epoch: self.epoch,
            seq: self.seq,
            bytes: bytes as u32,
            previous_bytes: previous.map(|v| v.2),
            capture_gap_us: previous.map(|v| (ts as i64).saturating_sub(v.1 as i64)),
            marked_ltr: marked,
            changed_permille: self.changed_permille,
            encoder_bps,
            previous_encoder_bps: previous.map(|v| v.3),
            target_bps: target,
            rtt_us: self.last_rtt.map(|t| t.as_micros() as u64),
            receipt_bps: self.rate.burst_bps(now),
            in_flight_bytes: self.tracker.in_flight_bytes(),
            window_bytes: window,
            single_bytes: single,
            preflight_cut: cut,
            ..*spike
        };
    }

    // Keep the initiating event even when a retry also fails. No per-frame
    // logging, extra messages, or transport queries on the producer thread.
    fn trigger(&mut self, cause: RecoveryCause, seq: u16, bytes: usize, limit: usize) {
        if let Some(first) = &mut self.stats.recovery_trigger {
            first.additional = first.additional.saturating_add(1);
            return;
        }
        let target_bps = self.rate.effective();
        let period = frame_period(self.stats.target_fps);
        self.stats.recovery_trigger = Some(RecoveryTrigger {
            cause,
            epoch: self.epoch,
            seq,
            bytes: bytes as u32,
            limit: limit as u32,
            target_bps,
            in_flight_bytes: self.tracker.in_flight_bytes(),
            delta_window_bytes: self
                .last_rtt
                .map(|rtt| flight_limits(target_bps, rtt, self.rate.base_ms, period, false).0),
            additional: 0,
        });
    }

    fn incident(&mut self, stage: TraceStage, bytes: usize) {
        self.trace.record(
            VideoTrace {
                epoch: Some(self.epoch),
                seq: Some(self.seq),
                stage,
                bytes: bytes as u32,
                ..Default::default()
            },
            None,
        );
    }

    fn resume(&mut self) {
        self.repair = None;
        self.retry_at = None;
        if let Some(r) = &self.recovery {
            *r.pending.lock().unwrap() = Recovery::Normal;
            r.hold.store(false, Ordering::Release);
        }
    }

    fn arm(&mut self, plan: Recovery) {
        if !matches!(plan, Recovery::Ltr(_) | Recovery::Normal) {
            self.invalidate();
        } else {
            self.cancel_write();
            let _ = self.tracker.cancel_non_key();
            self.due.clear();
        }
        let Some(control) = &self.recovery else {
            return;
        };
        self.ticket = self.ticket.wrapping_add(1);
        self.awaiting_key = true;
        self.repair = Some(Repair {
            plan,
            started: Instant::now(),
            seq: None,
            delivered: false,
            local_retries: 0,
            local_game_cut: false,
        });
        let mut pending = control.pending.lock().unwrap();
        control.hold.store(true, Ordering::Release);
        *pending = plan;
    }

    // After a failed repair, the last rate estimate can still reflect the
    // fast path. Budget the replacement at the controller floor for the
    // existing key send window. The software H.264 MFT may exceed the
    // budget despite MinQP, then shrink successive forced IDRs.
    // Ask for a fresh independent sample while the same repair holds deltas.
    // Always release the last candidate to the normal send/size checks.
    fn retry_large_idr(&mut self, frame: &EncodedVideoFrame) -> bool {
        let (Some(r), Some(ctrl)) = (&mut self.repair, &self.recovery) else {
            return false;
        };
        if !self.software
            || frame.codec != deskpane_protocol::VideoCodec::H264
            || self.failures < 2
            || r.plan != Recovery::Compact
            || r.seq.is_some()
            || !frame.is_idr
            || frame.annex_b.len() as u64 <= u64::from(rate::FLOOR) * KEY_SEND_MS / 8000
            || r.local_retries >= 5
            || r.started.elapsed() >= Duration::from_millis(320)
        {
            return false;
        }
        r.local_retries += 1;
        *ctrl.pending.lock().unwrap() = Recovery::Compact;
        true
    }

    fn cancel_write(&mut self) {
        if let Some(cancel) = self.active_send_cancel.take() {
            let _ = cancel.send(());
        }
    }

    // Fence a broken reference chain immediately, but allocate the next
    // epoch only when we can actually encode its replacement.
    fn failure(&mut self) {
        if self.recovery.is_none() {
            self.invalidate();
        } else if self.retry_at.is_none() {
            if self.failures == 0 && self.repair.is_none() && self.reference().is_some() {
                self.arm(Recovery::Normal);
                return;
            } else if self.failures == 0 {
                self.arm(Recovery::Compact);
            } else {
                self.cancel_write();
                self.tracker.cancel_all();
                self.due.clear();
                self.ticket = self.ticket.wrapping_add(1);
                self.awaiting_key = true;
                self.repair = None;
                self.mark = None;
                let delay = Duration::from_millis(250 << (self.failures - 1).min(3));
                self.retry_at = Some(Instant::now() + delay);
                let ctrl = self.recovery.as_ref().unwrap();
                let mut pending = ctrl.pending.lock().unwrap();
                ctrl.hold.store(true, Ordering::Release);
                *pending = Recovery::Normal;
            }
            self.failures = self.failures.saturating_add(1);
        }
    }

    // Returns false if the key itself failed or nothing needs protection. A
    // late report about a frame before the newest written key needs no action.
    // The caller then starts over in a new epoch, as for any other encoder.
    fn cut(&mut self, seq: u16, seen: bool) -> bool {
        if self.chain && self.written.is_some_and(|key| after(key, seq)) {
            return true;
        }
        let Some(key) = self.key.filter(|&key| self.chain && key != seq) else {
            return false;
        };
        self.lost = Some(seq);
        // A key encoded after the loss already replaces the broken chain.
        if after(seq, key) {
            self.awaiting_key = true;
            self.fence |= seen;
        }
        true
    }

    fn key_arrived(&mut self, seq: u16) {
        if self.key.is_some_and(|key| !after(key, seq)) {
            self.key = None;
            if self.fence {
                self.invalidate();
            }
        }
    }

    fn delivery(&mut self, event: DeliveryEvent) {
        // There is room again, also when nothing below concerns this frame.
        self.publish_rate();
        let (epoch, seq, fault) = match event {
            DeliveryEvent::Acked { epoch, seq, .. } => (epoch, seq, None),
            DeliveryEvent::Expired { epoch, seq, bytes, .. } =>
                (epoch, seq, Some((RecoveryCause::DeliveryExpired, bytes))),
            DeliveryEvent::PeerStopped { epoch, seq, bytes, .. } =>
                (epoch, seq, Some((RecoveryCause::PeerStopped, bytes))),
        };
        if epoch == self.epoch {
            self.due.retain(|d| d.0 != seq);
        }
        if epoch != self.epoch || !self.sent.contains(&seq) || self.retry_at.is_some() {
            return;
        }
        if matches!(event, DeliveryEvent::Acked { is_idr: true, .. }) {
            self.key_arrived(seq);
        }
        if let Some(r) = &mut self.repair {
            if r.seq != Some(seq) {
                return;
            }
            r.delivered = fault.is_none();
            // Only a locally discarded delta on a proven path can take this
            // shortcut. Receipt of the independent key lets the encoder run
            // while the display catches up. Never synthesize VideoPresented.
            if r.local_game_cut && r.plan == Recovery::Compact && r.local_retries == 0
                && self.policy.game && self.compact_hevc && !self.paced_media
                && self.failures == 0 && r.started.elapsed() < rate::WINDOW
                && matches!(event, DeliveryEvent::Acked {
                    is_idr: true, bytes, delivery_ms, quic_rtt_ms: 0..=11, ..
                } if bytes <= 350_000 + deskpane_protocol::MEDIA_HEADER_LEN
                    && Duration::from_millis(delivery_ms) <= frame_period(self.stats.target_fps))
            {
                tracing::debug!(target: "video_feedback", epoch, seq, "local compact key received");
                self.publish_rate();
                self.resume();
            }
        }
        if let DeliveryEvent::Acked {
            bytes,
            delivery_ms,
            quic_rtt_ms,
            is_idr: false,
            ..
        } = event
        {
            let Some(&(_, planned, train, queued_at)) = self.planned_ms.iter().rev().find(|p| p.0 == seq)
            else {
                // The frame left on an earlier route or encoder generation.
                return;
            };
            let delivery_ms = match self.presented {
                Some((shown, at)) if !after(seq, shown) => {
                    delivery_ms.min(at.saturating_duration_since(queued_at).as_millis() as u64)
                }
                _ => delivery_ms,
            };
            self.rate.bursts.received(Instant::now(), seq, bytes, delivery_ms, self.rate.base_ms);
            if train {
                self.rate.train_ack(seq, bytes, delivery_ms);
            }
            if let Some((shown, _)) = self.presented {
                self.rate.presented(shown);
            }
            let previous = self.rate.effective();
            self.rate.ack(
                Instant::now(),
                bytes,
                (delivery_ms.saturating_sub(planned), planned),
                quic_rtt_ms,
                self.software,
            );
            if self.rate.effective() != previous {
                tracing::debug!(
                    target: "video_feedback", ms=self.stream_start.elapsed().as_millis() as u64,
                    previous, next=self.rate.effective(), seq, delivery_ms,
                    planned, quic_rtt_ms, "ack"
                );
            }
            self.publish_rate();
        }
        if let Some((cause, bytes)) = fault.filter(|_| {
            self.presented.is_none_or(|(n, _)| n.wrapping_sub(seq) >= 0x8000)
        }) {
            self.trigger(cause, seq, bytes.saturating_sub(deskpane_protocol::MEDIA_HEADER_LEN), 0);
            self.congestion("delivery");
            if !self.cut(seq, true) {
                self.failure();
            }
        }
    }

    fn maintain(&mut self) {
        if self.format.is_none() || self.capture_alive.elapsed() >= LEASE {
            return;
        }
        if let Some(due) = self.retry_at {
            if Instant::now() >= due {
                self.arm(Recovery::Compact);
            }
            return;
        }
        let Some(r) = self.repair else { return };
        // A QUIC ACK proves receipt, never presentation or input permission.
        // Resume encoding without another IDR if only the display is silent.
        // Actual decoder loss still comes through the client watchdog.
        if r.delivered && r.started.elapsed() >= LEASE {
            self.resume();
            return;
        }
        let limit = match (r.plan, r.seq) {
            (Recovery::Normal, _) => Duration::from_millis(250),
            (_, None) => Duration::from_millis(500),
            (_, Some(_)) => Duration::from_secs(2),
        };
        if r.started.elapsed() >= limit {
            self.trigger(RecoveryCause::NoReceipt, r.seq.unwrap_or(self.seq), 0, 0);
            self.incident(TraceStage::NoReceipt, 0);
            self.stats.recovery_timeouts += 1;
            self.failure();
        }
    }

    fn reference(&self) -> Option<(u16, u64)> {
        let (seq, reference_id, at) = self.mark?;
        (at.elapsed() < Duration::from_secs(2)
            && self.sent.contains(&seq)
            && self.seq.wrapping_sub(seq) < 7)
            .then_some((seq, reference_id))
    }

    fn request_repair(&mut self, epoch: Option<u32>, mark: Option<u16>) {
        if epoch != Some(self.epoch) || self.format.is_none() || self.retry_at.is_some() {
            return;
        }
        if let Some(repair) = self.repair {
            if repair.plan != Recovery::Normal {
                // A decoder error is a hard negative acknowledgment for LTR.
                if mark.is_none() && matches!(repair.plan, Recovery::Ltr(_)) && repair.seq.is_some()
                {
                    self.trigger(RecoveryCause::Requested, self.seq, 0, 0);
                    self.failure();
                }
                return;
            }
        }
        self.trigger(RecoveryCause::Requested, self.seq, 0, 0);
        let plan = self
            .reference()
            .filter(|(seq, _)| Some(*seq) == mark)
            .map_or(Recovery::Compact, |(_, id)| Recovery::Ltr(id));
        if plan == Recovery::Compact && self.failures > 0 && self.repair.is_none() {
            self.failure();
        } else {
            self.arm(plan);
            self.failures = self.failures.saturating_add(1);
        }
    }

    // Losing the picture or the Host's permission cancels in-flight
    // readbacks. Do not disturb the video encoder or its feedback history.
    fn pause_preview(&mut self) {
        self.preview_presented = false;
        self.preview_generation = self.preview_generation.wrapping_add(1);
        if let Some(control) = &self.recovery {
            control.preview.clear();
        }
    }

    fn report_cursor_mode(&mut self, mode: deskpane_protocol::StreamCursorMode) {
        // Only a sent keyframe can open input. Update a pending format
        // in place, or repeat Running with the already displayed epoch.
        let Some(format) = self.format.as_mut() else { return };
        format.cursor_mode = Some(mode);
        let mut status = format.clone();
        if let Some((token, tx)) = &self.window_status_tx {
            if self.window_ready {
                status.window_epoch = Some(self.epoch);
                let _ = tx.send((*token, self.window_generation, status));
            }
        } else if !self.sent.is_empty() {
            if let Some((token, tx)) = &self.status_notify {
                let _ = tx.send((*token, status));
            }
        }
    }

    fn complete_window_send(&mut self, stream_id: u16, epoch: u32, generation: u64, idr: bool, sent: bool) {
        if self.epoch != epoch || self.window_generation != generation {
            return;
        }
        let Some((token, tx)) = self.window_status_tx.clone() else { return };
        // Publish under the same lock that invalidates delivery. A late completion
        // cannot reorder Running behind the next failure or reopen an old run.
        if !sent {
            self.invalidate();
            let _ = tx.send((token, self.window_generation,
                status(stream_id, VideoStreamState::Starting, Some("deskpane:app_capture_failed".into()))));
        } else if idr && !self.window_ready {
            if let Some(mut format) = self.format.clone() {
                format.window_epoch = Some(epoch);
                self.window_ready = tx.send((token, generation, format)).is_ok();
            }
        }
    }

    fn invalidate(&mut self) {
        self.pause_preview();
        self.resume();
        // Presented frames are retired here, but no restart grace is
        // anchored: ordinary invalidations (delivery expiry, peer
        // stop, broken chains) keep the normal lease expiry. Only an
        // explicit same-desktop restart anchors `restart_started` at
        // its call site, and only a valid presentation acknowledgement
        // clears it.
        self.key = None;
        self.written = None;
        self.lost = None;
        self.fence = false;
        self.mark = None;
        self.epoch = new_epoch();
        self.window_generation = self.window_generation.wrapping_add(1).max(1);
        if let Some(capture) = &self.window_capture {
            capture.reset(capture.snapshot().is_some());
            self.window_started = false;
            self.window_ready = false;
            if let Some(rect) = &self.composite_rect {
                *rect.lock().unwrap() = None;
            }
        }
        self.cancel_write();
        let _ = self.tracker.cancel_except_epoch(self.epoch);
        self.awaiting_key = true;
        self.presented = None;
        self.sent.clear();
        self.presented_index = None;
        self.planned_ms.clear();
        self.rate.reset(Instant::now());
        self.due.clear();
    }

    // The first presentation binds this session to this input desktop. Only
    // a real boundary retires the token. Media generation changes do not.
    fn bind(&mut self, desktop: Option<u64>) {
        if self.desktop_id != desktop {
            if self.desktop_id.is_some() {
                self.invalidate();
            }
            // Here and not in the session, which looks only now and then.
            if let Some(link) = std::mem::take(&mut self.gamepad).upgrade() {
                link.close();
            }
            self.failures = 0;
            self.desktop_id = desktop;
            self.desktop_probe = Arc::default();
            self.input_epoch = desktop.map(|_| new_epoch());
            self.ordinary = None;
            self.confirmed = false;
        }
    }

    /// Retires every input token given out so far. Input needs the new one and
    /// a fresh presentation, as after a desktop switch.
    fn retire_input(&mut self) {
        match self.desktop_id {
            None => self.invalidate(),
            desktop => {
                self.bind(None);
                self.bind(desktop);
            }
        }
    }

    fn reported_ordinary(&self) -> Option<bool> {
        // Never let a legacy client extract a clear picture.
        self.ordinary.filter(|ordinary| !ordinary)
    }

    fn accepts_input(&self, epoch: Option<u32>, independent: bool) -> bool {
        // A presentation acknowledged after the grace deadline must not
        // reopen non-independent input until the session has released
        // the holds that deadline expired. The latch is set and cleared
        // only under this lock, so a fresh `presented` alone never
        // re-admits input. Independent input is bound to the desktop
        // token, not the media generation, so a media interruption
        // alone does not expire it; a desktop switch or token loss
        // still does.
        if !independent && self.grace_lapsed {
            return false;
        }
        if independent {
            self.confirmed && epoch.is_some() && epoch == self.input_epoch
        } else {
            self.permits(epoch)
        }
    }

    fn record_sent(&mut self, seq: u16) {
        if self.sent.len() == 256 {
            self.sent.pop_front();
            self.presented_index = self.presented_index.and_then(|i| i.checked_sub(1));
        }
        self.sent.push_back(seq);
    }

    fn ack(&mut self, ack: VideoPresented) {
        if self.epoch != ack.epoch {
            return;
        }
        // Once the previous presentation ages out, every retained send is
        // newer, even if its wire sequence has advanced half a cycle or more.
        let Some(index) = self.sent.iter().rposition(|&seq| seq == ack.seq) else { return };
        if self.presented_index.is_some_and(|prev| {
            index < prev || (index == prev && index + 1 != self.sent.len())
        }) {
            return;
        }
        self.presented_index = Some(index);
        if self.retry_at.is_none() && self.repair.is_none_or(|r| r.seq == Some(ack.seq)) {
            self.failures = 0;
        }
        if self.repair.is_some_and(|r| r.seq == Some(ack.seq)) {
            self.resume();
        }
        self.confirmed = self.desktop_id.is_some();
        // A validated presentation proves delivery before a delayed
        // transport ACK. Never refund bytes or cancel the actual stream.
        self.due.retain(|&(seq, _)| after(seq, ack.seq));
        self.rate.presented(ack.seq);
        self.presented = Some((ack.seq, Instant::now()));
        if self.grace_lapsed {
            // Already latched by an earlier late acknowledgement. Keep
            // the latch (and the original deadline) until the session
            // releases the expired holds; a second acknowledgement must
            // not erase the obligation.
        } else if let Some(since) = self.restart_started {
            if since.elapsed() >= Duration::from_secs(2) {
                // The deadline passed before this acknowledgement;
                // latch it so the pending release survives.
                self.grace_lapsed = true;
            } else {
                self.restart_started = None;
            }
        }
        self.preview_presented = true;
        self.key_arrived(ack.seq);
    }

    fn permits(&self, epoch: Option<u32>) -> bool {
        epoch == Some(self.epoch)
            && self.capture_alive.elapsed() < LEASE
            && self.presented.is_some_and(|(_, at)| at.elapsed() < LEASE)
    }

    // Trailing 100 ms of submitted video payload. Adjacent reporting windows
    // may overlap by at most 100 ms. Keep the accounting bounded even for
    // malformed producers that exceed the negotiated frame rate.
    fn sent_bytes(&mut self, at: Instant, seq: u16, bytes: u32) {
        while let Some(&(old, n)) = self.burst.front() {
            if self.burst.len() < 128
                && at.saturating_duration_since(old) < Duration::from_millis(100)
            {
                break;
            }
            self.burst.pop_front();
            self.burst_bytes -= u64::from(n);
        }
        self.burst.push_back((at, bytes));
        self.burst_bytes += u64::from(bytes);
        let w = &mut self.stats;
        w.bytes += u64::from(bytes);
        w.sent += 1;
        w.peak_100ms_bytes = w.peak_100ms_bytes.max(self.burst_bytes);
        if bytes > w.peak_bytes {
            w.peak_epoch = self.epoch;
            w.peak_seq = seq;
            w.peak_bytes = bytes;
        }
    }

    fn window(&mut self) -> Option<HostWindow> {
        let elapsed = self.start.elapsed();
        if elapsed < LEASE {
            return None;
        }
        self.start = Instant::now();
        let keep = HostWindow {
            target_bps: self.stats.target_bps,
            target_fps: self.stats.target_fps,
            rate_set: self.stats.rate_set,
            rate_readback: self.stats.rate_readback,
            ..Default::default()
        };
        self.stats.duration_ms = elapsed.as_millis() as u64;
        if self.recovery.is_some() || self.chain {
            self.stats.policy = Some(self.policy);
        }
        if self.recovery.is_some() {
            self.stats.target_bps = self.rate.effective();
        }
        self.stats.startup = Some(self.startup);
        Some(std::mem::replace(&mut self.stats, keep))
    }
}

fn lock_gate<'a>(gate: &'a Mutex<Gate>, site: &'static str) -> MutexGuard<'a, Gate> {
    let begin = tracing::enabled!(target: "video_timing", tracing::Level::TRACE).then(monotonic_us);
    let g = gate.lock().unwrap();
    if let Some(begin_us) = begin {
        let end_us = monotonic_us();
        if end_us - begin_us >= 1_000 {
            tracing::trace!(target: "video_timing", site, begin_us, end_us, epoch = g.epoch,
                seq = g.seq, "gate_wait");
        }
    }
    g
}

// Freeze the write interval before tracing or waiting for the gate. The file
// pacer needs queue delay, even when admission expired without a QUIC write.
fn finish_send(
    gate: &Mutex<Gate>,
    epoch: u32,
    seq: u16,
    queue_us: u64,
    is_key: bool,
    attempted: bool,
    start: Instant,
) -> (Instant, u64, MutexGuard<'_, Gate>) {
    let end = Instant::now();
    let send_us = end.duration_since(start).as_micros() as u64;
    tracing::trace!(target: "video_timing", epoch, seq, mono_us = monotonic_us(),
        attempted, send_us, "send_return");
    let mut g = lock_gate(gate, "send_return");
    if let Some(pressure) = &g.video_pressure {
        pressure.record_video_sample(queue_us, g.tracker.in_flight_bytes(), is_key);
    }
    g.active_send_cancel = None;
    g.set_paced_media(false);
    (end, send_us, g)
}

#[cfg(windows)]
const DESKTOP_MATCHES: Option<fn(u64) -> bool> =
    Some(|id| deskpane_media_win::capture::dxgi::current_desktop_id() == Ok(id));
#[cfg(not(windows))]
const DESKTOP_MATCHES: Option<fn(u64) -> bool> = None;

// A desktop query may block indefinitely. Never apply its result to a
// replacement binding, even if the same desktop has since been rebound.
fn refresh_desktop<'a>(
    gate: &'a Mutex<Gate>,
    g: MutexGuard<'a, Gate>,
    site: &'static str,
    query: Option<impl FnOnce(u64) -> bool>,
) -> (MutexGuard<'a, Gate>, bool) {
    let (Some(id), Some(query)) = (g.desktop_id, query) else {
        return (g, true);
    };
    let probe = g.desktop_probe.clone();
    drop(g);
    let waiting =
        tracing::enabled!(target: "video_timing", tracing::Level::TRACE).then(monotonic_us);
    let _serial = probe.lock().unwrap();
    let begin = waiting.map(|_| monotonic_us());
    let matches = query(id);
    if let (Some(wait_start_us), Some(begin_us)) = (waiting, begin) {
        tracing::trace!(target: "video_timing", site, wait_start_us, begin_us, end_us = monotonic_us(),
            matches, "desktop_query");
    }
    let mut g = lock_gate(gate, site);
    if !Arc::ptr_eq(&g.desktop_probe, &probe) {
        return (g, false);
    }
    if !matches {
        g.bind(None);
    }
    (g, matches)
}

fn checked_input(
    gate: &Mutex<Gate>,
    epoch: Option<u32>,
    independent: bool,
    query: Option<impl FnOnce(u64) -> bool>,
) -> Option<MutexGuard<'_, Gate>> {
    let g = lock_gate(gate, "input");
    let eligible = g.accepts_input(epoch, independent);
    let (g, current) = refresh_desktop(gate, g, "input", query);
    (eligible && current && g.accepts_input(epoch, independent)).then_some(g)
}

// A protected image or permission loss can fence a preview without
// changing the input token. Keep that fence across both desktop probes.
fn preview_generation(
    gate: &Mutex<Gate>,
    health: &VideoHealth,
    query: Option<impl FnOnce(u64) -> bool>,
) -> Option<u64> {
    let g = lock_gate(gate, "preview");
    let generation = g.preview_generation;
    let (g, current) = refresh_desktop(gate, g, "preview", query);
    (current
        && generation == g.preview_generation
        && g.preview_presented
        && g.permits(Some(health.epoch))
        && g.input_epoch.is_some()
        && g.input_epoch == health.input_epoch
        && g.repair.is_none_or(|r| r.plan == Recovery::Anchor)
        && !g.awaiting_key
        && g.ordinary == Some(true)
        && health.ordinary.is_none()
        && health.latest.is_some()
        && !health.repair)
        .then_some(generation)
}

/// The exact input token that a gamepad snapshot was accepted with.
#[derive(Clone)]
pub(crate) struct Permit {
    gate: Arc<Mutex<Gate>>,
    epoch: Option<u32>,
    independent: bool,
}

impl Permit {
    pub(crate) fn valid(&self) -> bool {
        checked_input(&self.gate, self.epoch, self.independent, DESKTOP_MATCHES).is_some()
    }

    /// Closes the link as soon as the token ends. Returns whether it is valid.
    pub(crate) fn bind(&self, link: &Arc<crate::gamepad::Link>) -> bool {
        let Some(mut g) = checked_input(&self.gate, self.epoch, self.independent, DESKTOP_MATCHES)
        else {
            return false;
        };
        g.gamepad = Arc::downgrade(link);
        true
    }

    #[cfg(test)]
    pub(crate) fn confirmed() -> Self {
        let mut g = Gate::new(60);
        g.input_epoch = Some(new_epoch());
        g.confirmed = true;
        Self {
            epoch: g.input_epoch,
            gate: Arc::new(Mutex::new(g)),
            independent: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn switch_desktop(&self, id: u64) {
        self.gate.lock().unwrap().bind(Some(id));
    }
}

type OnRelease = Arc<dyn Fn() + Send + Sync>;

/// Tells an external producer that one frame has left the bounded queue,
/// whether it was sent, skipped or discarded with the stream.
struct Release(OnRelease);
impl Drop for Release {
    fn drop(&mut self) {
        (self.0)();
    }
}

struct Queued {
    embedded_cursor: bool,
    _release: Option<Release>,
    generation: Option<CaptureGeneration>,
    ticket: u32,
    frame: EncodedVideoFrame,
    at: Instant,
    seq: u16,
    epoch: u32,
    window_generation: u64,
}

// The transport future resets any unfinished QUIC stream when dropped.
// Check revocation first even when capacity and cancellation race.
async fn send_while_current<T>(
    generation: Option<&CaptureGeneration>,
    write: impl std::future::Future<Output = T>,
) -> Option<T> {
    if let Some(generation) = generation {
        tokio::select! {
            biased;
            _ = generation.retired() => None,
            outcome = write => Some(outcome),
        }
    } else {
        Some(write.await)
    }
}

/// Control and capture liveness never wait behind a frame or QUIC write.
pub struct VideoSink {
    frames: mpsc::Sender<Queued>,
    status: StatusSender,
    token: u32,
    gate: Arc<Mutex<Gate>>,
    release: Option<OnRelease>,
}

/// Rate-limit repeated `WindowUnavailable` warnings by reason. The pipeline
/// can re-emit the same failure every few hundred milliseconds; the first
/// occurrence and every change still log, identical repeats are suppressed
/// for the cooldown, and the history is bounded.
fn window_unavailable_should_log(
    last: &mut std::collections::HashMap<String, std::time::Instant>,
    reason: &str,
    now: std::time::Instant,
    cooldown: std::time::Duration,
) -> bool {
    match last.get(reason) {
        Some(seen) if now.duration_since(*seen) < cooldown => false,
        _ => {
            if last.len() >= 64 {
                last.retain(|_, seen| now.duration_since(*seen) < cooldown);
                if last.len() >= 64 {
                    last.clear();
                }
            }
            last.insert(reason.to_string(), now);
            true
        }
    }
}

fn should_log_window_unavailable(reason: &str, now: std::time::Instant) -> bool {
    static LAST: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    window_unavailable_should_log(
        &mut LAST
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap(),
        reason,
        now,
        std::time::Duration::from_secs(5),
    )
}

fn status(stream_id: u16, state: VideoStreamState, reason: Option<String>) -> VideoStreamStatus {
    VideoStreamStatus {
        media_restart: false,
        window_epoch: None,
        stream_id,
        state,
        reason,
        codec: None,
        encoder_name: None,
        width: None,
        height: None,
        fps: None,
        chroma: None,
        chroma_reason: None,
        encoder_diagnostics: None,
        cursor_mode: None,
    }
}

impl VideoSink {
    #[cfg(target_os = "linux")]
    pub(crate) fn portal_fps(&self, start: u32) -> u32 {
        let fps = self.gate.lock().unwrap().policy.max_fps;
        fps.map_or(start, u32::from).clamp(MIN_FPS, MAX_FPS)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn portal_start_bps(&self, (width, height): (u32, u32), fps: u32) -> u32 {
        let g = self.gate.lock().unwrap();
        g.recommended_start_bps(deskpane_protocol::VideoCodec::H264, width, height, fps)
            .min(g.policy.video_budget_bps())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn portal_presented(&self) -> bool {
        self.gate.lock().unwrap().presented.is_some()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn portal_coding_boundary(&self) {
        // Only the coded surface changed. Keep the confirmed input desktop.
        self.gate.lock().unwrap().invalidate();
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn portal_boundary(&self) {
        let mut g = self.gate.lock().unwrap();
        g.retire_input();
        g.stats.source_updates = Some(0);
    }

    // PipeWire can be alive without producing an encoded picture. Do not
    // turn a capture heartbeat into a frame or a scene change.
    #[cfg(target_os = "linux")]
    pub(crate) fn portal_updates(&self, updates: u32, fps: u32) -> u32 {
        let mut g = self.gate.lock().unwrap();
        g.capture_alive = Instant::now();
        g.follow_fps(fps);
        let count = g.stats.source_updates.get_or_insert(0);
        *count = count.saturating_add(updates);
        g.rate.effective()
    }

    /// Called exactly once per pushed frame. It may run under the stream
    /// lock, so it must neither block nor push.
    pub fn on_release(&mut self, f: impl Fn() + Send + Sync + 'static) {
        self.release = Some(Arc::new(f));
    }

    /// Snapshot before acquiring a surface. Never sample this at encoder output.
    pub fn window_capture_generation(&self) -> Option<CaptureGeneration> {
        self.gate.lock().unwrap().window_capture.as_ref()?.snapshot()
    }

    pub fn push(&self, event: StreamPipelineEvent) -> bool {
        let (generation, frame_mode) = match &event {
            StreamPipelineEvent::CapturedFrame(_, generation) => (Some(generation.clone()), None),
            StreamPipelineEvent::CursorFrame(_, generation, mode) => (Some(generation.clone()), *mode),
            _ => (None, None),
        };
        let release = (generation.is_some() || matches!(event, StreamPipelineEvent::Frame(_)))
            .then(|| self.release.clone().map(Release))
            .flatten();
        if self.frames.is_closed() {
            return false;
        }
        let site = match &event {
            StreamPipelineEvent::Capture { .. } => "capture",
            StreamPipelineEvent::Frame(_) | StreamPipelineEvent::CapturedFrame(..)
            | StreamPipelineEvent::CursorFrame(..) => "frame",
            _ => "pipeline",
        };
        let mut g = lock_gate(&self.gate, site);
        let win_notify = g.window_status_tx.clone();
        let (update, win_gen) = match event {
            StreamPipelineEvent::CursorMode(mode) => {
                g.report_cursor_mode(mode);
                return true;
            }
            StreamPipelineEvent::Started {
                stream_id,
                codec,
                tier,
                width,
                height,
                fps,
                cursor_mode,
            } => {
                if let Some((token, tx)) = &win_notify {
                    if g.window_started {
                        g.invalidate();
                        let _ = tx.send((*token, g.window_generation,
                            status(stream_id, VideoStreamState::Starting, None)));
                    } else {
                        g.window_started = true;
                    }
                }
                let format = deskpane_media_win::EncoderConfig::for_display(
                    codec,
                    width,
                    height,
                    fps,
                    ColorMatrix::for_client_capabilities(true),
                );
                g.planned_ms.clear();
                g.rate.reset(Instant::now());
                g.due.clear();
                g.software = tier == deskpane_media_win::EncoderTier::MediaFoundationSw;
                #[cfg(target_os = "linux")]
                if matches!(tier, deskpane_media_win::EncoderTier::X264
                    | deskpane_media_win::EncoderTier::OpenH264
                    | deskpane_media_win::EncoderTier::Vaapi)
                {
                    g.software = tier != deskpane_media_win::EncoderTier::Vaapi;
                    g.chain = true;
                }
                g.compact_hevc = matches!(
                    tier,
                    deskpane_media_win::EncoderTier::MediaFoundationHw
                        | deskpane_media_win::EncoderTier::Amf
                ) && codec == deskpane_protocol::VideoCodec::Hevc;
                // Preserve observed pressure through encoder resets.
                let start = g.recommended_start_bps(codec, width, height, fps);
                g.rate.set_format(start, format.max_bitrate_bps(tier));
                g.tier = Some(tier);
                g.stats.target_fps = fps;
                g.publish_rate();
                let chroma = g.chroma;
                let chroma_reason = g.effective_chroma_reason();
                g.format = Some(VideoStreamStatus {
                    media_restart: false,
                    window_epoch: None,
                    stream_id,
                    state: VideoStreamState::Running,
                    codec: Some(codec),
                    encoder_name: Some(tier.name().into()),
                    width: Some(width),
                    height: Some(height),
                    fps: Some(fps),
                    reason: None,
                    encoder_diagnostics: g.last_diagnostics.clone(),
                    chroma: Some(chroma),
                    chroma_reason,
                    cursor_mode: Some(cursor_mode),
                });
                return true;
            }
            StreamPipelineEvent::Chroma {
                stream_id: _,
                chroma,
                reason,
            } => {
                let switched = g.format.is_some() && g.chroma != chroma;
                g.chroma = chroma;
                g.chroma_reason = reason;
                if switched {
                    g.invalidate();
                }
                g.sync_format_chroma(!switched);
                return true;
            }
            StreamPipelineEvent::EncoderDiagnostics {
                stream_id: _,
                diagnostics,
            } => {
                if let Some(fmt) = g.format.as_mut() {
                    fmt.encoder_diagnostics = Some(diagnostics.clone());
                }
                g.last_diagnostics = Some(diagnostics);
                return true;
            }
            StreamPipelineEvent::Capture {
                acquire,
                polled_at,
                desktop_id,
                idle,
                reused,
                wait_us,
                convert_us,
                encode_us,
                target_bps,
                rate,
            } => {
                use deskpane_media_win::pipeline::SnapshotResult;
                let since_start = polled_at.saturating_duration_since(g.stream_start);
                let s = &mut g.startup;
                if s.first_image_ms.is_none() {
                    s.first_poll_ms
                        .get_or_insert(since_start.as_millis() as u64);
                    s.wait_timeouts += u32::from(acquire.wait_timeout);
                    s.pointer_only += u32::from(acquire.pointer_only);
                    s.missing_texture += u32::from(acquire.missing_texture);
                    match acquire.snapshot {
                        SnapshotResult::Unavailable => s.snapshot_unavailable += 1,
                        SnapshotResult::Blank => s.snapshot_blank += 1,
                        SnapshotResult::Copied => s.snapshot_copied += 1,
                        _ => {}
                    }
                    if !idle {
                        s.first_image_ms =
                            Some((since_start + Duration::from_micros(wait_us)).as_millis() as u64);
                    }
                }
                g.bind(Some(desktop_id));
                if acquire.missing_texture {
                    // Retire dependent frames and outstanding repairs without
                    // changing the input binding on this confirmed desktop.
                    // This is an unconfirmed gap like a media restart:
                    // anchor the bounded grace period so held input is
                    // not kept indefinitely without a restart notice.
                    g.invalidate();
                    g.restart_started.get_or_insert_with(Instant::now);
                }
                g.follow_fps(acquire.fps);
                // Windows reports admission decisions with its capture cadence.
                if acquire.fps != 0 && !idle && !acquire.hold_skip && !acquire.budget_skip {
                    g.rate.admission(Instant::now(), acquire.pressure_skip);
                }
                // Do not authorize previews on older clients. Windows can show
                // the lock cover on Default. Linux reports screensaver state
                // separately from video. Neither proves this frame is safe.
                g.ordinary = acquire.ordinary;
                if acquire.ordinary != Some(true) || acquire.protected {
                    g.pause_preview();
                }
                g.publish_rate();
                g.capture_alive = Instant::now();
                // Scenes are told by all updates, not only by the sampled ones.
                if (acquire.surplus || !idle && !acquire.waited) && !reused && !acquire.pointer_only
                {
                    g.scene_frames.count(acquire.foreground);
                }
                g.changed_permille = acquire.foreground.and_then(|(changed, total)| {
                    (u64::from(changed) * 1000).checked_div(u64::from(total))
                        .map(|n| n.min(1000) as u16)
                });
                g.rate.set_asked(target_bps);
                let w = &mut g.stats;
                if let Some(updates) = acquire.source_updates {
                    w.source_updates = Some(w.source_updates.unwrap_or(0).saturating_add(updates));
                }
                w.pointer_updates += u32::from(acquire.pointer_only && !idle);
                w.hold_skips += u32::from(acquire.hold_skip);
                w.pressure_skips += u32::from(acquire.pressure_skip);
                w.budget_skips += u32::from(acquire.budget_skip);
                w.encoder_restarts += u32::from(acquire.encoder_restarted);
                w.encoder_bps = target_bps;
                w.captured += u32::from(!idle);
                w.idle += u32::from(idle);
                w.reused += u32::from(reused);
                w.capture_max_us = w.capture_max_us.max(wait_us);
                w.convert_max_us = w.convert_max_us.max(convert_us);
                w.encode_max_us = w.encode_max_us.max(encode_us);
                w.target_bps = target_bps;
                w.game_buffer = acquire.game_buffer;
                (w.rate_set, w.rate_readback) = rate;
                return true;
            }
            StreamPipelineEvent::OversizeDelta { bytes, limit, capture_ts_us, marked_ltr } => {
                g.capture_alive = Instant::now();
                g.stats.encoded += 1;
                g.stats.skipped += 1;
                g.seq = g.seq.wrapping_add(1);
                g.observe_delta(bytes, capture_ts_us, marked_ltr, true);
                g.incident(TraceStage::Oversize, bytes);
                // Nothing entered QUIC. A local size violation neither
                // measures path congestion nor permits another dependent P.
                // An asynchronous delta after an already queued key invalidates
                // that chain too. Keep any still-unencoded repair or backoff.
                if g.retry_at.is_none() && g.repair.is_none_or(|r| r.seq.is_some()) {
                    let seq = g.seq;
                    g.trigger(RecoveryCause::OversizeDelta, seq, bytes, limit);
                    // Snapshot the old path before arm clears the receipt history.
                    let healthy = !g.awaiting_key && g.failures == 0 && !g.chain
                        && g.tracker.in_flight_frames() == 0 && !g.paced_media
                        && g.single_game_delta(Instant::now(), g.last_rtt.unwrap_or(MAX_FLIGHT)) > 0;
                    g.arm(Recovery::Compact);
                    if let Some(r) = &mut g.repair {
                        r.local_game_cut = healthy;
                    }
                }
                return true;
            }
            StreamPipelineEvent::Frame(frame) | StreamPipelineEvent::CapturedFrame(frame, _)
            | StreamPipelineEvent::CursorFrame(frame, _, _) => {
                if generation.as_ref().is_some_and(|g| !g.current())
                    || g.window_capture.as_ref().is_some_and(|capture| {
                        !generation.as_ref().zip(capture.snapshot()).is_some_and(
                            |(sample, live)| sample.same_run(&live),
                        ) || g.format.is_none()
                    })
                {
                    g.stats.skipped += 1;
                    return true;
                }
                if let Some(mode) = frame_mode {
                    if g.format.as_ref().and_then(|f| f.cursor_mode) != Some(mode) {
                        g.report_cursor_mode(mode);
                    }
                }
                g.capture_alive = Instant::now();
                let elapsed = g.stream_start.elapsed().as_millis() as u64;
                g.startup.first_encoded_ms.get_or_insert(elapsed);
                g.stats.encoded += 1;
                g.seq = g.seq.wrapping_add(1);
                if g.reservation.is_some() {
                    g.publish_rate();
                }
                if frame.is_idr || matches!(frame.recovery, Recovery::Ltr(_)) {
                    g.previous_output = None;
                } else {
                    g.observe_delta(frame.annex_b.len(), frame.capture_ts_us,
                        matches!(frame.recovery, Recovery::Mark(_)), false);
                }
                let ltr = matches!(frame.recovery, Recovery::Ltr(_))
                    && g.repair
                        .is_some_and(|r| r.plan == frame.recovery && r.seq.is_none());
                if frame.is_idr {
                    g.mark = None;
                }
                if let Recovery::Mark(reference_id) = frame.recovery {
                    g.mark = Some((g.seq, reference_id, Instant::now()));
                }
                if g.retry_at.is_some()
                    || g.fence
                    || (g.awaiting_key && !frame.is_idr && !ltr)
                    || g.repair
                        .is_some_and(|r| r.seq.is_some() || r.plan == Recovery::Normal)
                {
                    g.stats.skipped += 1;
                    return true;
                }
                if g.retry_large_idr(&frame) {
                    g.stats.skipped += 1;
                    return true;
                }
                // Hold only random access / repair frames. A following P frame
                // cannot overtake them or consume the two-slot queue. The
                // Windows producer keeps refreshing its single GPU surface.
                if g.repair.is_none() && frame.is_idr && g.recovery.is_some() {
                    let limit = key_limit(g.rate.effective());
                    if frame.annex_b.len() > limit {
                        let seq = g.seq;
                        g.trigger(RecoveryCause::OversizeIdr, seq, frame.annex_b.len(), limit);
                        g.incident(TraceStage::Oversize, frame.annex_b.len());
                        g.stats.skipped += 1;
                        g.failure();
                        return true;
                    }
                    if let Some(ctrl) = &g.recovery {
                        ctrl.hold.store(true, Ordering::Release);
                    }
                    g.repair = Some(Repair {
                        plan: Recovery::Anchor,
                        started: Instant::now(),
                        seq: None,
                        delivered: false,
                        local_retries: 0,
                        local_game_cut: false,
                    });
                }
                if let Some(mut r) = g.repair {
                    if frame.is_idr
                        && matches!(r.plan, Recovery::Ltr(_))
                        && frame.recovery == Recovery::Compact
                    {
                        // Slot expired between feedback and ProcessInput. Use
                        // the independently encoded fallback exactly once.
                        g.epoch = new_epoch();
                        g.tracker.cancel_all();
                        g.presented = None;
                        g.pause_preview();
                        g.sent.clear();
                        g.presented_index = None;
                        g.planned_ms.clear();
                        g.rate.reset(Instant::now());
                        g.due.clear();
                        r.plan = Recovery::Compact;
                        g.repair = Some(r);
                    }
                    let limit = key_limit(g.rate.effective());
                    if (ltr || r.plan == Recovery::Compact) && frame.annex_b.len() > limit {
                        let seq = g.seq;
                        g.trigger(RecoveryCause::OversizeRepair, seq, frame.annex_b.len(), limit);
                        g.incident(TraceStage::Oversize, frame.annex_b.len());
                        g.stats.skipped += 1;
                        g.failure();
                        return true;
                    }
                    if frame.is_idr && matches!(r.plan, Recovery::Ltr(_)) {
                        g.failure();
                        return true;
                    }
                    r.seq = Some(g.seq);
                    g.repair = Some(r);
                }
                let is_idr = frame.is_idr;
                tracing::trace!(target: "video_timing", epoch = g.epoch, seq = g.seq,
                    capture_ts_us = frame.capture_ts_us, mono_us = monotonic_us(), "enqueue");
                let queued = Queued {
                    // The last Running status is not evidence about an
                    // unmatched sample. Only this frame can confirm capture.
                    embedded_cursor: frame_mode.is_some_and(|mode| mode.draws_host_cursor()),
                    _release: release,
                    generation,
                    ticket: g.ticket,
                    frame,
                    seq: g.seq,
                    epoch: g.epoch,
                    window_generation: g.window_generation,
                    at: Instant::now(),
                };
                let queue = self.frames.max_capacity() - self.frames.capacity();
                let sent = if queue < queue_slots(g.stats.target_fps) {
                    self.frames.try_send(queued)
                } else {
                    Err(mpsc::error::TrySendError::Full(queued))
                };
                match sent {
                    Ok(()) => {
                        g.awaiting_key = false;
                        if g.chain && is_idr {
                            g.key = Some(g.seq);
                        }
                        return true;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return false,
                    Err(mpsc::error::TrySendError::Full(item)) => {
                        g.trigger(RecoveryCause::QueueFull, item.seq, item.frame.annex_b.len(), 0);
                        g.incident(TraceStage::QueueFull, item.frame.annex_b.len());
                        g.stats.queue_full += 1;
                        g.congestion("full");
                        if g.chain {
                            // Everything already accepted is still decodable.
                            // Drop only the new tail, up to the next key.
                            g.awaiting_key = true;
                            return true;
                        }
                        let stream_id = g.format.as_ref().map_or(0, |s| s.stream_id);
                        g.failure();
                        (
                            status(stream_id, VideoStreamState::Starting, None),
                            g.window_generation,
                        )
                    }
                }
            }
            StreamPipelineEvent::SecureDesktopProtected { stream_id, reason } => {
                if g.desktop_id.is_some() {
                    g.bind(None);
                } else {
                    g.invalidate();
                }
                g.format = None;
                let mut update = status(
                    stream_id,
                    VideoStreamState::SecureDesktopProtected,
                    Some(reason),
                );
                update.encoder_diagnostics = g.last_diagnostics.clone();
                let wg = g.window_generation;
                drop(refresh_desktop(&self.gate, g, "restart", DESKTOP_MATCHES));
                (update, wg)
            }
            StreamPipelineEvent::MediaRestart { stream_id, reason } => {
                // Same desktop, new media generation: keep the input
                // desktop and its token so held input survives the gap.
                g.invalidate();
                g.format = None;
                g.restart_started.get_or_insert_with(Instant::now);
                let mut update = status(stream_id, VideoStreamState::Starting, Some(reason));
                update.media_restart = true;
                update.encoder_diagnostics = g.last_diagnostics.clone();
                let wg = g.window_generation;
                drop(refresh_desktop(&self.gate, g, "restart", DESKTOP_MATCHES));
                (update, wg)
            }
            StreamPipelineEvent::CompositeRect { rect, .. } => {
                if let Some(slot) = &g.composite_rect {
                    *slot.lock().unwrap() = Some(rect);
                }
                return true;
            }
            StreamPipelineEvent::WindowUnavailable { stream_id, reason } => {
                // A single-window capture/encode failure is NOT the secure
                // desktop: report it as Error so clients do not show the
                // lock-screen/UAC banner, and keep the sanitized reason
                // (minimized / protected / capture_failed) intact.
                if should_log_window_unavailable(&reason, std::time::Instant::now()) {
                    tracing::warn!(stream_id, reason, "single-window stream unavailable");
                }
                if g.format.is_some() || g.window_started {
                    g.invalidate();
                }
                g.format = None;
                let mut update = status(stream_id, VideoStreamState::Error, Some(reason));
                update.encoder_diagnostics = g.last_diagnostics.clone();
                (update, g.window_generation)
            }
            StreamPipelineEvent::WindowClosed { stream_id, reason } => {
                g.invalidate();
                g.format = None;
                (
                    status(stream_id, VideoStreamState::Stopped, Some(reason)),
                    g.window_generation,
                )
            }
            StreamPipelineEvent::Error { stream_id, message } => {
                g.invalidate();
                g.format = None;
                tracing::warn!(stream_id, "video stream failed: {message}");
                let mut update = status(stream_id, VideoStreamState::Error, None);
                update.encoder_diagnostics = g.last_diagnostics.clone();
                (update, g.window_generation)
            }
            StreamPipelineEvent::Stopped { stream_id } => {
                if g.desktop_id.is_some() {
                    g.bind(None);
                } else {
                    g.invalidate();
                }
                g.format = None;
                (
                    status(stream_id, VideoStreamState::Stopped, None),
                    g.window_generation,
                )
            }
        };
        if let Some((tok, tx)) = win_notify {
            tx.send((tok, win_gen, update)).is_ok()
        } else {
            self.status.send((self.token, update)).is_ok()
        }
    }
}

pub struct ActiveVideoStream {
    pub stream_id: u16,
    /// The display being captured, which can differ from the selected one.
    pub display_id: String,
    pub token: u32,
    gate: Arc<Mutex<Gate>>,
    tracker: InFlightVideoTracker,
    producer: Box<dyn VideoStreamProducerHandle>,
    sender_task: tokio::task::JoinHandle<()>,
    stopped: AtomicBool,
}

/// A stream chooses its transport once. A fallback starts a new stream and
/// therefore a new presentation and input epoch.
pub struct MediaPath {
    pub(crate) conn: Connection,
    pub(crate) direct: Option<crate::webrtc::Sink>,
}

impl From<Connection> for MediaPath {
    fn from(conn: Connection) -> Self {
        Self { conn, direct: None }
    }
}

impl ActiveVideoStream {
    pub(crate) fn completion(&self) -> tokio::task::AbortHandle {
        self.sender_task.abort_handle()
    }

    pub fn window_generation(&self) -> u64 {
        lock_gate(&self.gate, "window_generation").window_generation
    }

    pub fn window_ready(&self, generation: u64) -> bool {
        let g = lock_gate(&self.gate, "window_ready");
        g.window_ready && g.window_generation == generation
    }

    pub(crate) fn set_cursor_mode(&self, mode: deskpane_protocol::StreamCursorMode) {
        self.producer.set_cursor_mode(mode);
    }

    pub(crate) fn accepts_window_input(&self, generation: u64, epoch: Option<u32>) -> bool {
        let g = lock_gate(&self.gate, "window_input");
        g.window_ready && g.window_generation == generation && epoch.is_none_or(|id| id == g.epoch)
    }

    /// Retire the old picture before acknowledging an actual change to
    /// the window size. The WGC producer observes the retired ticket and
    /// opens a new pool even if its coded dimensions round to the same size.
    pub(crate) fn window_resized(&self) -> u64 {
        let mut g = lock_gate(&self.gate, "window_resized");
        g.invalidate();
        g.format = None;
        let generation = g.window_generation;
        if let Some((token, tx)) = &g.window_status_tx {
            let _ = tx.send((*token, generation,
                status(self.stream_id, VideoStreamState::Starting, None)));
        }
        generation
    }

    /// Retire exactly once on loss. Do not request a key from the old static
    /// surface. A new capture run is allowed only on the return to Active.
    pub fn set_window_available(&self, active: bool) -> u64 {
        let mut g = lock_gate(&self.gate, "window_available");
        let capture = g.window_capture.clone().expect("window stream");
        let changed = capture.snapshot().is_some() != active;
        if changed && !active {
            capture.reset(false);
            g.invalidate();
        } else if changed {
            capture.reset(true);
        }
        let generation = g.window_generation;
        drop(g);
        if changed && active {
            self.producer.request_idr();
        }
        generation
    }

    pub fn start_window(
        provider: &dyn VideoStreamProvider,
        req: &StartStream,
        gpui_bt601_surface: bool,
        path: impl Into<MediaPath>,
        status_tx: WindowStatusSender,
        composite_rect: Option<Arc<Mutex<Option<deskpane_protocol::RemoteWindowRect>>>>,
    ) -> Result<Self, String> {
        let CaptureTarget::Window {
            hwnd,
            pid,
            include_popups,
        } = req.target
        else {
            return Err("start_window requires CaptureTarget::Window".into());
        };
        deskpane_protocol::validate_remote_app_stream_id(req.stream_id)?;

        let MediaPath { conn, direct } = path.into();
        let max_fps = if req.max_fps == 0 {
            60
        } else {
            req.max_fps.clamp(MIN_FPS, MAX_FPS)
        };
        let color_matrix = ColorMatrix::for_client_capabilities(gpui_bt601_surface);
        let stream_id = req.stream_id;
        let initial_policy = req.policy.unwrap_or_default();
        let capture = WindowCapture::default();
        let pipeline_cfg = StreamPipelineConfig {
            window_capture: Some(capture.clone()),
            recovery: None,
            stream_id,
            target: CaptureTarget::Window {
                hwnd,
                pid,
                include_popups,
            },
            codec_prefs: req.codec_prefs.clone(),
            max_fps,
            cursor_mode: req.cursor_mode,
            color_matrix,
            adaptive_encoding: false,
            adaptive_encoding_steps: false,
            chroma_444: false,
        };

        let (frames, mut rx) = mpsc::channel(queue_slots(MAX_FPS));
        let gate = Arc::new(Mutex::new(Gate::new(max_fps)));
        let token = gate.lock().unwrap().epoch;
        let tracker = {
            let mut g = gate.lock().unwrap();
            // Intentionally leave `g.status_notify = None` on single-window
            // streams so policy/chroma updates (`SetVideoPolicy` / `Chroma`)
            // can NEVER emit a premature `Running` notification before a
            // keyframe for the current epoch has actually been transmitted.
            g.window_capture = Some(capture);
            g.window_status_tx = Some((token, status_tx.clone()));
            g.composite_rect = composite_rect;
            if let Some(rtt) = selected_path_rtt(&conn).filter(|_| direct.is_none()) {
                g.rate = rate::Rate::new(START_BPS, rtt.as_millis() as u64);
            }
            g.set_policy(initial_policy);
            g.publish_rate();
            g.tracker.clone()
        };
        let (unused_status_tx, _unused_status_rx) = mpsc::unbounded_channel();
        let sink = VideoSink {
            frames,
            gate: gate.clone(),
            status: unused_status_tx,
            token,
            release: None,
        };
        let producer = provider.start_stream(pipeline_cfg, sink)?;
        let shared = gate.clone();
        let tracker_task = tracker.clone();
        let sender_task = tokio::spawn(async move {
            while let Some(Queued {
                embedded_cursor,
                _release,
                frame,
                seq,
                epoch,
                window_generation,
                generation,
                ..
            }) = rx.recv().await
            {
                let epoch_valid = {
                    let g = lock_gate(&shared, "window_epoch_check");
                    g.epoch == epoch && g.window_generation == window_generation
                };
                if !epoch_valid {
                    continue;
                }
                let mut header = MediaDatagramHeader::video_uni_frame(
                    stream_id,
                    seq,
                    (frame.capture_ts_us & 0xFFFF_FFFF) as u32,
                    frame.codec,
                    frame.annex_b.len(),
                    frame.is_idr,
                    gpui_bt601_surface,
                );
                header.set_video_epoch(epoch);
                if embedded_cursor {
                    header.set_embedded_cursor();
                }
                let priority = if frame.is_idr {
                    deskpane_iroh::VIDEO_KEYFRAME_STREAM_PRIORITY
                } else {
                    deskpane_iroh::VIDEO_STREAM_PRIORITY
                };
                let Some(capture) = generation else { continue };
                let sent = async {
                    let Ok(packet) = header.encode_packet(&frame.annex_b) else { return false };
                    let Some(Ok(mut uni)) = send_while_current(Some(&capture), conn.open_uni()).await
                    else { return false };
                    let _ = uni.set_priority(priority);
                    let written = send_while_current(Some(&capture),
                        tokio::io::AsyncWriteExt::write_all(&mut uni, &packet)).await;
                    if matches!(written, Some(Ok(()))) && capture.current() && uni.finish().is_ok() {
                        return true;
                    }
                    let _ = uni.reset(0u32.into());
                    false
                }.await;
                lock_gate(&shared, "window_send").complete_window_send(
                    stream_id, epoch, window_generation, frame.is_idr, sent,
                );
            }
            drop(tracker_task);
        });

        Ok(Self {
            stream_id,
            display_id: format!("window:{hwnd:x}"),
            token,
            gate,
            tracker,
            producer,
            sender_task,
            stopped: AtomicBool::new(false),
        })
    }

    pub fn start(
        provider: &dyn VideoStreamProvider,
        req: &StartStream,
        default_display_id: Option<&str>,
        gpui_bt601_surface: bool,
        path: impl Into<MediaPath>,
        status_tx: StatusSender,
        (visibility, recovery, adaptive_encoding, adaptive_encoding_steps): (bool, bool, bool, bool),
    ) -> Result<Self, String> {
        let MediaPath { conn, direct } = path.into();
        let display_id = match &req.target {
            CaptureTarget::Display { display_id } => {
                if display_id.trim().is_empty() {
                    default_display_id.unwrap_or("DISPLAY1").to_string()
                } else {
                    display_id.clone()
                }
            }
            CaptureTarget::Window { .. } => {
                return Err(
                    "CaptureTarget::Window is reserved for M4 and unsupported in M1".to_string(),
                );
            }
        };

        let max_fps = if req.max_fps == 0 {
            60
        } else {
            req.max_fps.clamp(MIN_FPS, MAX_FPS)
        };
        let color_matrix = ColorMatrix::for_client_capabilities(gpui_bt601_surface);
        let stream_id = req.stream_id;
        let control = recovery.then(|| Arc::new(RecoveryControl::default()));
        let initial_policy = req.policy.unwrap_or_default();
        // The policy cap applies from the first frame, not only after a
        // later policy change; the producer reports what it can reach.
        let max_fps = initial_max_fps(max_fps, &initial_policy);
        let pipeline_cfg = StreamPipelineConfig {
            window_capture: None,
            recovery: control.clone(),
            stream_id,
            target: CaptureTarget::Display {
                display_id: display_id.clone(),
            },
            codec_prefs: req.codec_prefs.clone(),
            max_fps,
            cursor_mode: req.cursor_mode,
            color_matrix,
            adaptive_encoding: adaptive_encoding && (recovery || cfg!(target_os = "linux")),
            adaptive_encoding_steps,
            chroma_444: initial_policy.office_chroma_444 && !initial_policy.game,
        };

        let (frames, mut rx) = mpsc::channel(queue_slots(MAX_FPS));
        let gate = Arc::new(Mutex::new(Gate::new(max_fps)));
        let token = gate.lock().unwrap().epoch;
        let tracker = {
            let mut g = gate.lock().unwrap();
            g.recovery = control;
            g.status_notify = Some((token, status_tx.clone()));
            if let Some(rtt) = selected_path_rtt(&conn).filter(|_| direct.is_none()) {
                g.rate = rate::Rate::new(START_BPS, rtt.as_millis() as u64);
            }
            g.set_policy(initial_policy);
            g.publish_rate();
            g.tracker.clone()
        };
        let sink = VideoSink {
            frames,
            gate: gate.clone(),
            status: status_tx.clone(),
            token,
            release: None,
        };
        let producer = provider.start_stream(pipeline_cfg, sink)?;
        let shared = gate.clone();
        let tracker_task = tracker.clone();
        let (delivery_tx, mut delivery_rx) = mpsc::unbounded_channel::<DeliveryEvent>();
        #[cfg(test)]
        let lifetime = producer.sender_lifetime();
        let sender_task = tokio::spawn(async move {
            #[cfg(test)]
            let _lifetime = lifetime;
            let mut stats = UniMediaSendStats::default();
            let mut key_written: Option<Instant> = None;
            // End of the time that this task spent on purpose: it paces large
            // frames, and yields to a stalled one. Frames that queue up
            // meanwhile say nothing about the path.
            let mut busy: Option<Instant> = None;
            let delivered = |event| {
                let route = selected_route(&conn);
                let mut g = lock_gate(&shared, "delivery");
                if let Some(route) = route {
                    g.select_route(route);
                    if g.rate.packets(Instant::now(), route.sent, route.lost) {
                        g.congestion("loss");
                    }
                }
                g.delivery(event);
            };
            loop {
                let next = tokio::select! {
                    Some(event) = delivery_rx.recv() => {
                        delivered(event);
                        continue;
                    }
                    item = rx.recv() => item,
                };
                let Some(Queued {
                    embedded_cursor,
                    _release,
                    generation,
                    ticket,
                    frame,
                    at,
                    seq,
                    epoch,
                    ..
                }) = next
                else {
                    break;
                };
                tracing::trace!(target: "video_timing", epoch, seq, mono_us = monotonic_us(),
                    "dequeue");
                let revoked = || generation.as_ref().is_some_and(|g| !g.current());
                if let Some(tx) = &direct {
                    let Ok(slot) = tx.reserve().await else { break };
                    let mut g = lock_gate(&shared, "rtc");
                    if g.epoch != epoch || g.ticket != ticket || revoked() { continue; }
                    if frame.codec != deskpane_protocol::VideoCodec::H264 { break; }
                    if frame.is_idr { g.written = Some(seq); }
                    if g.sent.is_empty() {
                        if let Some(info) = g.format.clone() { let _ = status_tx.send((token, info)); }
                    }
                    g.record_sent(seq);
                    g.sent_bytes(Instant::now(), seq, frame.annex_b.len() as u32);
                    g.stats.idrs += u32::from(frame.is_idr);
                    slot.send(crate::webrtc::Sample::Video {
                        generation, epoch, seq, key: frame.is_idr, data: frame.annex_b,
                    });
                    continue;
                }
                let is_key = frame.is_idr || matches!(frame.recovery, Recovery::Ltr(_));
                let route = selected_route(&conn);
                let rtt = route.map_or(Duration::from_millis(20), |r| r.rtt);
                let cwnd = route.map_or(u64::MAX, |r| r.cwnd);
                if let Some(route) = route {
                    lock_gate(&shared, "route").select_route(route);
                }
                let bytes = (frame.annex_b.len() + deskpane_protocol::MEDIA_HEADER_LEN) as u64;
                let waiting = Instant::now();
                let mut yielded = false;
                while !is_key && waiting.elapsed() < YIELD {
                    {
                        let mut g = lock_gate(&shared, "yield");
                        let period = frame_period(g.stats.target_fps);
                        if g.epoch != epoch
                            || g.ticket != ticket
                            || revoked()
                            || !g.yields(Instant::now(), bytes, rtt, period)
                        {
                            break;
                        }
                        // Short waits are normal. Only then hold new pictures.
                        yielded |= waiting.elapsed() >= Duration::from_millis(5);
                        g.set_paced_media(yielded);
                        let elapsed = waiting.elapsed();
                        if elapsed >= Duration::from_millis(40) {
                            let sent = tracker_task.in_flight_bytes();
                            g.rate.stalled(Instant::now(), sent, elapsed);
                        }
                    }
                    if let Ok(Some(event)) =
                        tokio::time::timeout(Duration::from_millis(2), delivery_rx.recv()).await
                    {
                        delivered(event);
                    }
                }
                let queued_us = at.elapsed().as_micros() as u64;
                let at = if yielded {
                    Instant::now()
                } else {
                    busy.map_or(at, |b| at.max(b))
                };
                if yielded {
                    busy = Some(at);
                }
                let (
                    target_bps,
                    software,
                    chain,
                    base_ms,
                    media,
                    at,
                    period,
                    fps,
                    pace_limit,
                    (single, measured),
                ) = {
                    let mut g = lock_gate(&shared, "prepare");
                    if yielded {
                        g.set_paced_media(false);
                    }
                    let period = frame_period(g.stats.target_fps);
                    if queued_us > g.stats.queue_max_us {
                        g.stats.queue_max_us = queued_us;
                        g.stats.queue_peak_seq = seq;
                    }
                    if g.epoch != epoch || g.ticket != ticket || revoked() {
                        g.stats.skipped += 1;
                        continue;
                    }
                    if is_key {
                        g.lost = g.lost.filter(|&lost| !after(seq, lost));
                    } else if g.lost.is_some() {
                        g.stats.skipped += 1;
                        continue;
                    }
                    // Waiting for the chain's own key is not staleness. The
                    // key has its own deadline, so the total stays bounded.
                    let at = if g.chain && !is_key {
                        key_written.map_or(at, |written| at.max(written))
                    } else {
                        at
                    };
                    if !is_key && g.queue_pressure(at, period, !rx.is_empty()) {
                        g.congestion("queue");
                    }
                    let target = if g.recovery.is_some() {
                        g.rate.effective()
                    } else if g.stats.target_bps == 0 {
                        START_BPS
                    } else {
                        g.stats.target_bps
                    };
                    (
                        target,
                        g.software,
                        g.chain,
                        g.rate.base_ms,
                        !g.policy.game,
                        at,
                        period,
                        g.stats.target_fps,
                        if is_key { u32::MAX } else { g.rate.pace_limit(Instant::now()) },
                        if recovery && !is_key { g.game_window(Instant::now(), rtt) } else { (0, 0) },
                    )
                };
                let budget = if is_key {
                    Duration::from_millis(480)
                } else {
                    delta_deadline(period)
                };

                let factor = pacing_factor(is_key, target_bps, rtt, base_ms);
                // Scaling the pace with the target keeps the time of a frame on
                // the wire, and lets each frame probe the path above the average.
                let pace = (u64::from(target_bps) * factor / 100).min(u64::from(pace_limit)).max(4_000_000) as u32;
                let pace = if bytes > MAX_DELTA && bytes <= single {
                    pace.max(measured.min(pace_limit))
                } else { pace };
                let (mut byte_cap, frame_cap) = flight_limits(target_bps, rtt, base_ms, period, is_key);
                if !is_key {
                    byte_cap = open_window(byte_cap, base_ms, cwnd, bytes);
                }
                if is_key && !recovery {
                    // Legacy producers have no compact repair contract.
                    byte_cap = LEGACY_KEY_BYTES;
                }
                if recovery && !is_key {
                    byte_cap = delta_window(byte_cap, bytes, software, pace);
                    byte_cap = single_delta_window(byte_cap, bytes, single);
                    byte_cap = lone_delta_window(byte_cap, bytes, pace);
                }
                let fits = || {
                    tracker_task.in_flight_bytes().saturating_add(bytes) <= byte_cap
                        && tracker_task.in_flight_frames() < frame_cap
                };
                let wait_limit = if chain {
                    // Room comes back only after a whole round trip.
                    CHAIN_WAIT + distance(base_ms)
                } else {
                    (slack(period) * 2).min(budget / 2)
                };
                while !fits() && bytes <= byte_cap && at.elapsed() < wait_limit {
                    let remain = wait_limit
                        .saturating_sub(at.elapsed())
                        .min(Duration::from_millis(4));
                    tracker_task.wait_for_capacity(remain).await;
                    let g = lock_gate(&shared, "capacity");
                    if g.epoch != epoch || g.ticket != ticket || revoked() {
                        break;
                    }
                }
                let queue_us = at.elapsed().as_micros() as u64;
                // The wait had its own limit. The write keeps the usual one.
                let at = if chain { Instant::now() } else { at };
                let mut header = MediaDatagramHeader::video_uni_frame(
                    stream_id,
                    seq,
                    frame.capture_ts_us as u32,
                    frame.codec,
                    frame.annex_b.len(),
                    frame.is_idr,
                    gpui_bt601_surface,
                );
                if visibility {
                    header.set_video_epoch(epoch);
                    if embedded_cursor {
                        header.set_embedded_cursor();
                    }
                    header.set_ltr(
                        matches!(frame.recovery, Recovery::Mark(_)),
                        matches!(frame.recovery, Recovery::Ltr(_)),
                    );
                }

                // A driver without dynamic bitrate may still emit a full-size
                // sample at reduced FPS. Send one within the reader deadline,
                // then pay the byte debt before admitting another input.
                let send_ms = match (is_key, chain) {
                    (true, true) => CHAIN_KEY_SEND_MS,
                    (true, false) => KEY_SEND_MS,
                    (false, _) => DELTA_SEND_MS,
                };
                let min_pace = (bytes * 8000 / send_ms) as u32;
                let pace = pace.max(min_pace.min(DELTA_PACE_CAP as u32));
                let (budget, mut paced_media) = if is_key {
                    (budget, false)
                } else {
                    delta_send_budget(budget, period, bytes, pace, recovery && media)
                };
                // The next pictures would overflow the queue behind this one.
                paced_media |=
                    !is_key && recovery && bytes > burst_queue_bytes(fps, pace, Duration::ZERO);

                let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
                let (probe, sample) = {
                    let mut g = lock_gate(&shared, "admission");
                    if g.epoch != epoch || g.ticket != ticket || revoked() {
                        g.stats.skipped += 1;
                        continue;
                    }
                    g.active_send_cancel = Some(cancel_tx);
                    if paced_media && !yielded && recovery && media && !is_key
                        && bytes <= burst_queue_bytes(fps, pace, Duration::ZERO)
                        && g.can_reserve(seq, bytes, rtt)
                    {
                        g.reservation = Some(seq);
                    }
                    g.set_paced_media(paced_media);
                    if recovery && !is_key && !yielded && !paced_media && g.repair.is_none()
                        && route.is_some_and(|r| Some(r.id) == g.route)
                        && g.presented.is_some_and(|(_, at)| at.elapsed() < rate::WINDOW)
                    {
                        let now = Instant::now();
                        let probe = g.rate.probe_pace(now, bytes, pace, rtt.as_millis() as u64);
                        let sample = if probe.is_none() && g.policy.game && g.compact_hevc
                            && g.policy.max_mbps.is_none() && rtt < Duration::from_millis(12)
                            && g.rate.burst_bps(now) >= u64::from(target_bps) * 3 / 4
                            && g.tracker.in_flight_frames() == 0 && rx.is_empty()
                        {
                            g.rate.bursts.sample(now, seq, bytes, pace)
                        } else { None };
                        (probe, sample)
                    } else {
                        (None, None)
                    }
                };
                let pace = probe.or(sample).unwrap_or(pace);
                // Up to 2.5 ms per step. Coarse timers could not keep up with
                // the pace of a fast path in smaller steps.
                let chunk_bytes = (pace as usize / 3200).clamp(4096, 64 * 1024);

                let start = Instant::now();
                let alone = tracker_task.in_flight_frames() == 0;
                let outcome = if !fits() || at.elapsed() >= budget {
                    None
                } else {
                    tracing::trace!(target: "video_timing", epoch, seq, mono_us = monotonic_us(),
                        queued_us, queue_us, yielded, pace, "send_admission");
                    let write = send_media_uni_frame_tracked(
                        &conn,
                        &header,
                        &frame.annex_b,
                        PacedUniSendConfig {
                            frame_timeout: budget.saturating_sub(at.elapsed()),
                            pacing_bps: Some(pace),
                            chunk_bytes,
                        },
                        Some(&mut cancel_rx),
                        &mut stats,
                    );
                    Some(send_while_current(generation.as_ref(), write).await.unwrap_or_else(|| {
                        // The write may have been cancelled before its first poll.
                        stats.last = VideoTrace {
                            stage: TraceStage::Superseded,
                            epoch: Some(epoch),
                            seq: Some(seq),
                            bytes: frame.annex_b.len() as u32,
                            ..Default::default()
                        };
                        Ok(TrackedUniSendOutcome::Cancelled)
                    }))
                };

                let (end, send_us, mut g) = finish_send(
                    &shared,
                    epoch,
                    seq,
                    queue_us,
                    is_key,
                    outcome.is_some(),
                    start,
                );
                if send_us > g.stats.send_max_us {
                    g.stats.send_max_us = send_us;
                    g.stats.send_peak_seq = seq;
                }
                let mut record = if outcome.is_none() {
                    VideoTrace {
                        stage: TraceStage::Expired,
                        epoch: Some(epoch),
                        seq: Some(seq),
                        bytes: frame.annex_b.len() as u32,
                        ..Default::default()
                    }
                } else {
                    stats.last
                };
                record.queue_us = queue_us;
                let stale = g.epoch != epoch || g.ticket != ticket || revoked();
                if stale && record.stage == TraceStage::Complete {
                    record.stage = TraceStage::Superseded;
                }
                if recovery {
                    if record.stage != TraceStage::Complete || queue_us > 20_000 {
                        tracing::debug!(
                            target: "video_feedback", ms=g.stream_start.elapsed().as_millis() as u64,
                            seq, stage=?record.stage, queue_us, send_us,
                            bytes, pace, reset=record.reset_sent, "send"
                        );
                    }
                    g.trace.record(record, Some(&conn));
                }
                match outcome {
                    Some(Ok(TrackedUniSendOutcome::Sent {
                        mut stream,
                        bytes,
                        sent_at: _,
                    })) => {
                        if stale {
                            let _ = stream.reset(deskpane_iroh::VarInt::from_u32(
                                deskpane_iroh::VIDEO_FRAME_EXPIRED_RESET_CODE,
                            ));
                            g.stats.skipped += 1;
                            continue;
                        }
                        if is_key {
                            key_written = Some(Instant::now());
                            g.written = Some(seq);
                        }
                        // Losing any frame of an external encoder costs a restart,
                        // and one wireless latency spike can exceed the delta
                        // limit without losing data. Byte and frame limits
                        // still bound what may be in flight.
                        // On a long path a loss costs far more than waiting, and
                        // two congestion windows need up to three round trips.
                        let max_age = if is_key || chain {
                            Duration::from_millis(650)
                                .max(rtt * 4)
                                .min(Duration::from_millis(1200))
                        } else {
                            Duration::from_millis(170)
                                .max(rtt * 2)
                                .min(Duration::from_millis(400))
                        } + distance(base_ms) * 3;
                        // Media deliberately spaces larger samples on every
                        // encoder tier. Their planned pacing is not congestion.
                        if !is_key {
                            // ACK age starts at enqueue. Discount only deliberate
                            // inter-chunk pacing, never opening, queueing or stalls.
                            let paced = frame.annex_b.len().saturating_sub(chunk_bytes);
                            let pacing =
                                Duration::from_micros(paced as u64 * 8_000_000 / u64::from(pace));
                            // Never credit a failed write or time beyond the actual send.
                            busy = Some((start + pacing).min(end));
                            let planned = pacing.as_millis() as u64;
                            if g.planned_ms.len() == 128 {
                                g.planned_ms.pop_front();
                            }
                            g.planned_ms.push_back((seq, planned, probe.is_some(), at));
                            let due = g.rate.due(start, planned);
                            if g.due.len() == 128 {
                                g.due.pop_front();
                            }
                            g.due.push_back((seq, due));
                        }
                        tracker_task.register(
                            stream,
                            epoch,
                            seq,
                            bytes,
                            is_key,
                            at,
                            max_age,
                            conn.clone(),
                            Some(delivery_tx.clone()),
                        );
                        g.publish_rate();
                    }
                    Some(Ok(TrackedUniSendOutcome::Cancelled)) => {
                        g.stats.skipped += 1;
                        continue;
                    }
                    other => {
                        let seen = other.is_some();
                        let (counter, cause) = match other {
                            None => (&mut g.stats.expired, RecoveryCause::SendExpired),
                            Some(Err(_)) => (&mut g.stats.send_failed, RecoveryCause::SendFailed),
                            _ => (&mut g.stats.timeouts, RecoveryCause::SendTimeout),
                        };
                        *counter += 1;
                        if stale {
                            continue;
                        }
                        g.trigger(cause, seq, frame.annex_b.len(), 0);
                        // A frame that never left says nothing about the path,
                        // unless it waited for earlier ones to arrive.
                        if seen || !alone {
                            g.congestion("send");
                        }
                        if g.cut(seq, seen) {
                            continue;
                        }
                        g.failure();
                        let _ = status_tx
                            .send((token, status(stream_id, VideoStreamState::Starting, None)));
                        continue;
                    }
                }
                if g.repair
                    .is_some_and(|r| r.seq == Some(seq) && r.plan != Recovery::Anchor)
                {
                    let w = &mut g.stats;
                    w.recovery_bytes = frame.annex_b.len() as u32;
                    w.recovery_seq = seq;
                    w.recovery_epoch = epoch;
                    match frame.recovery {
                        Recovery::Ltr(_) => w.recovery_ltr += 1,
                        Recovery::Compact if w.recovery_bytes <= 350_000 => w.recovery_small += 1,
                        _ => w.recovery_full += 1,
                    }
                }
                if g.sent.is_empty() || matches!(frame.recovery, Recovery::Ltr(_)) {
                    if let Some(info) = g.format.clone() {
                        let _ = status_tx.send((token, info));
                    }
                }
                let elapsed = g.stream_start.elapsed().as_millis() as u64;
                g.startup.first_sent_ms.get_or_insert(elapsed);
                if measured != 0 {
                    g.stats.game_burst_mbps = std::num::NonZeroU16::new((measured / 1_000_000) as u16);
                }
                if !is_key && !media && bytes > MAX_DELTA {
                    g.stats.game_spike_pace_mbps = std::num::NonZeroU16::new((pace / 1_000_000) as u16);
                }
                g.record_sent(seq);
                g.sent_bytes(Instant::now(), seq, frame.annex_b.len() as u32);
                g.stats.idrs += u32::from(frame.is_idr);
            }
            let _ = tracker_task.cancel_all();
        });

        Ok(Self {
            display_id,
            stream_id,
            token,
            gate,
            tracker,
            producer,
            sender_task,
            stopped: AtomicBool::new(false),
        })
    }

    pub fn request_idr(&self) {
        let mut g = self.gate.lock().unwrap();
        if g.last_request
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(250))
        {
            g.last_request = Some(Instant::now());
            drop(g);
            self.producer.request_idr();
        }
    }

    pub fn resync(&self, req: &deskpane_protocol::RequestIdr) -> bool {
        let mut g = self.gate.lock().unwrap();
        if req.reason == "rtc_pli" && req.epoch != Some(g.epoch) {
            return false;
        }
        if g.recovery.is_some() {
            if req.epoch == Some(g.epoch) {
                g.incident(TraceStage::Requested, 0);
            }
            g.request_repair(req.epoch, req.decoded_ltr);
            return false;
        }
        // A cut chain also awaits a key, but in an epoch the client may have
        // rejected. Until one complete frame was sent, a request can only
        // refer to an older epoch and must not cancel the replacement.
        let replacing = if g.chain {
            g.sent.is_empty()
        } else {
            g.awaiting_key
        };
        if replacing
            || g.last_request
                .is_some_and(|at| at.elapsed() < Duration::from_millis(250))
        {
            return false;
        }
        g.invalidate();
        drop(g);
        self.request_idr();
        true
    }

    pub fn scene_frames(&self) -> crate::scene::Frames {
        self.gate.lock().unwrap().scene_frames
    }

    /// Lets the capture attribute picture changes to this window.
    pub fn set_foreground(&self, window: Option<[i32; 4]>, dpi: u16) {
        let mut g = self.gate.lock().unwrap();
        g.scene_frames.set_dpi(dpi);
        if let Some(ctrl) = &g.recovery {
            ctrl.set_foreground(window);
        }
    }

    pub fn set_scene(&self, scene: deskpane_protocol::Scene) {
        let mut g=self.gate.lock().unwrap();
        let mut policy=g.policy;
        policy.game=scene==deskpane_protocol::Scene::Game;
        g.set_policy(policy);
    }

    pub(crate) fn set_pcm(&self, pcm: bool) {
        let mut g = self.gate.lock().unwrap();
        if g.pcm != pcm {
            g.pcm = pcm;
            g.refresh_limit();
        }
    }

    pub fn set_policy(&self, policy: VideoPolicy) {
        let mut gate = self.gate.lock().unwrap();
        let previous = gate.policy.max_fps;
        gate.set_policy(policy);
        if gate.policy.max_fps != previous {
            let fps = gate.policy.max_fps;
            drop(gate);
            self.producer.set_fps(fps);
        }
    }

    pub fn ack(&self, ack: VideoPresented) {
        self.gate.lock().unwrap().ack(ack);
    }

    /// For a changed display. The picture restarts from a key frame, so that
    /// a still desktop can confirm input again.
    pub(crate) fn retire_input(&self) {
        self.gate.lock().unwrap().retire_input();
        self.request_idr();
    }

    pub fn permits(&self, epoch: Option<u32>, independent: bool) -> bool {
        self.permit(epoch, independent).valid()
    }

    pub(crate) fn current_desktop(&self) -> Option<u64> {
        lock_gate(&self.gate, "current_desktop").desktop_id
    }

    /// One consistent snapshot for the session's periodic held-input
    /// decision: (current desktop, presented since last invalidation,
    /// input permitted, restart anchor, grace lapsed). The media
    /// generation used for the permission check is read inside this
    /// lock, never taken from an earlier health snapshot, so a
    /// concurrent restart cannot pair a stale generation with fresh
    /// presentation state. For independent sessions the caller passes
    /// its own recorded input token; the gate compares it with the
    /// token bound at this instant, which is what makes a desktop
    /// switch expire held input.
    pub(crate) fn tick_state(&self, independent: bool, session_token: Option<u32>) -> (Option<u64>, bool, bool, Option<Instant>, bool) {
        let g = lock_gate(&self.gate, "tick_state");
        let permits = if independent {
            g.accepts_input(session_token, true)
        } else {
            g.accepts_input(Some(g.epoch), false)
        };
        (g.desktop_id, g.presented.is_some(), permits, g.restart_started, g.grace_lapsed)
    }

    /// Whether a grace deadline has lapsed and the pending release of
    /// expired holds has not yet been cleared.
    pub(crate) fn grace_lapsed(&self) -> bool {
        lock_gate(&self.gate, "grace_lapsed").grace_lapsed
    }

    /// Clear a latched grace expiry after the session has released
    /// the held input, so the next restart gets a fresh deadline.
    /// Callers must only do this once no held input remains; clearing
    /// while a release is still pending would drop the retry.
    pub(crate) fn clear_grace(&self) {
        let mut g = lock_gate(&self.gate, "clear_grace");
        g.restart_started = None;
        g.grace_lapsed = false;
    }

    pub(crate) fn permit(&self, epoch: Option<u32>, independent: bool) -> Permit {
        Permit {
            gate: self.gate.clone(),
            epoch,
            independent,
        }
    }

    #[cfg(windows)]
    pub(crate) fn input_scope(
        &self,
        epoch: Option<u32>,
        independent: bool,
    ) -> Result<crate::desktop::windows::InputScope, String> {
        let g = checked_input(&self.gate, epoch, independent, DESKTOP_MATCHES)
            .ok_or("expired video")?;
        Ok(crate::desktop::windows::InputScope::new(g.desktop_id))
    }

    pub fn record_input(&self, elapsed: Duration) {
        let mut g = self.gate.lock().unwrap();
        g.stats.input_count += 1;
        g.stats.inject_max_us = g.stats.inject_max_us.max(elapsed.as_micros() as u64);
    }

    pub(crate) fn preview_control(&self) -> Option<Arc<RecoveryControl>> {
        self.gate.lock().unwrap().recovery.clone()
    }

    pub(crate) fn pause_preview(&self) {
        self.gate.lock().unwrap().pause_preview();
    }

    /// Check again when the message leaves the priority queue. Never attach
    /// a field to an earlier generation, or while video is held for repair.
    pub(crate) fn attach_preview(&self, health: &mut VideoHealth, allowed: bool) {
        let Some(control) = self.preview_control() else {return};
        let generation = if allowed {
            preview_generation(&self.gate, health, DESKTOP_MATCHES)
        } else {
            None
        };
        if let Some(field) = control.preview.report(generation.is_some()) {
            if generation.is_some()
                && preview_generation(&self.gate, health, DESKTOP_MATCHES) == generation
            {
                health.preview = Some(field);
            } else {
                control.preview.clear();
            }
        }
    }

    pub fn take_trace(&self) -> Option<Vec<VideoTrace>> {
        self.gate.lock().unwrap().trace.take()
    }

    /// Whether everything up to this frame was sent and acknowledged. The
    /// sender drops a delta that would wait too long for earlier ones.
    pub fn settled(&self, seq: u16) -> bool {
        let g = lock_gate(&self.gate, "settled");
        g.sent.back() == Some(&seq) && self.tracker.in_flight_frames() == 0
    }

    pub fn health(&self, independent: bool) -> VideoHealth {
        let g = lock_gate(&self.gate, "health");
        let (mut g, current) = refresh_desktop(&self.gate, g, "health", DESKTOP_MATCHES);
        g.maintain();
        let retry = g.retry_at.is_none()
            && g.repair.is_none()
            && g.awaiting_key
            && g.key.is_none()
            && g.format.is_some()
            && g.capture_alive.elapsed() < LEASE;
        let health = VideoHealth {
            repair: g.repair.is_some_and(|r| r.plan == Recovery::Normal),
            input_epoch: if independent && current {
                g.input_epoch
            } else {
                None
            },
            ordinary: if current { g.reported_ordinary() } else { None },
            preview: None,
            epoch: g.epoch,
            latest: g.sent.back().copied(),
            window: g.window(),
        };
        drop(g);
        if retry {
            self.request_idr();
        }
        health
    }

    pub fn set_video_pressure(&self, pressure: crate::file_transfer::VideoQueuePressure) {
        self.gate.lock().unwrap().video_pressure = Some(pressure);
    }

    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            if let Ok(mut g) = self.gate.lock() {
                if let Some(pressure) = &g.video_pressure {
                    pressure.set_video_inactive();
                }
                if g.desktop_id.is_some() {
                    g.bind(None);
                } else {
                    g.invalidate();
                }
            }
            let _ = self.tracker.cancel_all();
            self.sender_task.abort();
            self.producer.stop();
        }
    }
}

impl Drop for ActiveVideoStream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) struct ControlProbe {
    sink: VideoSink,
    gate: Arc<Mutex<Gate>>,
    // Dropping either receiver closes the channel, and `push` then returns
    // before it updates the gate.
    _frames: mpsc::Receiver<Queued>,
    _status: mpsc::UnboundedReceiver<(u32, VideoStreamStatus)>,
}

#[cfg(all(test, target_os = "macos"))]
impl ControlProbe {
    pub(crate) fn new() -> Self {
        let (frames, frames_rx) = mpsc::channel(16);
        let (status, status_rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        Self {
            sink: VideoSink {
                frames,
                status,
                token: 1,
                gate: gate.clone(),
                release: None,
            },
            gate,
            _frames: frames_rx,
            _status: status_rx,
        }
    }

    pub(crate) fn sink(&self) -> VideoSink {
        VideoSink {
            frames: self.sink.frames.clone(),
            status: self.sink.status.clone(),
            token: self.sink.token,
            gate: self.gate.clone(),
            release: None,
        }
    }

    pub(crate) fn input_epoch(&self) -> Option<u32> {
        self.gate.lock().unwrap().input_epoch
    }

    pub(crate) fn drain_status(&mut self) -> Vec<(u32, VideoStreamStatus)> {
        let mut drained = Vec::new();
        while let Ok(item) = self._status.try_recv() {
            drained.push(item);
        }
        drained
    }

    pub(crate) fn accepts(&self, epoch: Option<u32>) -> bool {
        self.gate.lock().unwrap().accepts_input(epoch, true)
    }

    pub(crate) fn media_epoch(&self) -> u32 {
        self.gate.lock().unwrap().epoch
    }

    pub(crate) fn seq(&self) -> u16 {
        self.gate.lock().unwrap().seq
    }

    pub(crate) fn confirm_latest(&self) {
        let mut gate = self.gate.lock().unwrap();
        let seq = gate.seq;
        if seq == 0 {
            return;
        }
        gate.sent.push_back(seq);
        let ack = VideoPresented { epoch: gate.epoch, seq };
        gate.ack(ack);
    }

    pub(crate) fn ack(&self, epoch: u32, seq: u16) {
        let mut gate = self.gate.lock().unwrap();
        gate.sent.push_back(seq);
        gate.ack(VideoPresented { epoch, seq });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Providers that do not explicitly opt in must report no cursor
    /// suppression, so Hosts never advertise `local_synced_cursor` for a
    /// backend (e.g. the Linux portal) that cannot honor it.
    struct UnsuppressibleProvider;

    impl VideoStreamProvider for UnsuppressibleProvider {
        fn start_stream(
            &self,
            _config: StreamPipelineConfig,
            _event_tx: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            Err("test provider".into())
        }
    }

    #[test]
    fn cursor_suppression_defaults_to_false() {
        assert!(!UnsuppressibleProvider.supports_local_synced_cursor());
        #[cfg(not(windows))]
        assert!(
            default_video_stream_provider()
                .is_none_or(|provider| !provider.supports_local_synced_cursor())
        );
    }

    #[test]
    fn pcm_and_manual_reserves_do_not_stack_on_a_path_change() {
        let mut g = Gate::new(60);
        g.pcm = true;
        g.rate.set_format(START_BPS, 160_000_000);
        g.rate.target = 160_000_000;
        g.set_policy(VideoPolicy { game: true, max_mbps: Some(100), ..Default::default() });
        assert_eq!(g.rate.effective(), 95_000_000);
        g.set_policy(VideoPolicy { game: true, max_mbps: Some(12), ..Default::default() });
        assert_eq!(g.rate.effective(), 12_000_000 - rate::PCM_BPS);
        let mut route = Route { id: PathId::ZERO, rtt: Duration::from_millis(3), sent: 1, lost: 0, cwnd: 12_000 };
        g.select_route(route);
        g.planned_ms.push_back((1, 2, true, Instant::now()));
        route.id = PathId::from(1u32);
        route.rtt = Duration::from_millis(90);
        g.select_route(route);
        assert!(g.planned_ms.is_empty());
        assert_eq!(g.rate.effective(), 8_000_000);
        assert_eq!(g.rate.base_ms, 90);
        assert_eq!(g.stats.target_fps, 60);
    }

    #[test]
    fn a_local_queue_overflow_during_a_stall_is_not_proof_of_a_slow_path() {
        let mut g = Gate::new(60);
        g.rate.set_format(START_BPS, 160_000_000);
        g.rate.target = 100_000_000;
        g.rate
            .stalled(Instant::now(), 140_000, Duration::from_millis(70));
        g.congestion("full");
        assert_eq!(g.rate.effective(), 60_000_000);
    }

    #[test]
    fn isolated_quality_poll_is_not_repeated_queue_pressure() {
        let period = Duration::from_micros(16_666);
        let late = || Instant::now() - Duration::from_micros(36_873);
        let media = || {
            let mut g = Gate::new(60);
            g.recovery = Some(Arc::new(RecoveryControl::default()));
            g.set_policy(VideoPolicy { game: false, max_mbps: Some(12), ..Default::default() });
            g
        };
        let mut g = media();
        assert!(!g.queue_pressure(late(), period, false));
        assert_eq!(g.rate.effective(), 11_400_000);
        assert!(g.queue_pressure(late(), period, false));
        assert!(media().queue_pressure(late(), period, true));
        assert!(media().queue_pressure(Instant::now() - period * 3, period, false));
        let mut game = media();
        game.set_policy(VideoPolicy { game: true, max_mbps: Some(12), ..Default::default() });
        assert!(game.queue_pressure(late(), period, false));
        let mut legacy = media();
        legacy.recovery = None;
        assert!(legacy.queue_pressure(late(), period, false));
    }

    #[test]
    fn only_a_valid_presentation_retires_the_corresponding_overdue_receipts() {
        let mut g = Gate::new(60);
        let t = Instant::now();
        for seq in [u16::MAX, 0, 1] {
            g.sent.push_back(seq);
            g.due.push_back((seq, t));
        }
        g.ack(VideoPresented { epoch: g.epoch.wrapping_add(1), seq: 0 });
        g.ack(VideoPresented { epoch: g.epoch, seq: 7 });
        assert_eq!(g.due.len(), 3);
        g.ack(VideoPresented { epoch: g.epoch, seq: 0 });
        assert_eq!(g.due.len(), 1);
        assert_eq!(g.due[0].0, 1);
    }

    #[test]
    fn one_ordinary_write_can_reserve_only_one_sample_in_the_actual_window() {
        let mut g = Gate::new(60);
        let ctrl = Arc::new(RecoveryControl::default());
        g.recovery = Some(ctrl.clone());
        g.rate = rate::Rate::new(75_000_000, 1);
        g.rate.admission(Instant::now(), false);
        g.stats.target_fps = 60;
        let low = Duration::from_millis(2);
        assert!(g.can_reserve(0, 250_000, low));
        assert!(!g.can_reserve(0, 400_000, low));
        assert!(!g.can_reserve(0, 250_000, Duration::from_millis(30)));
        g.reservation = Some(g.seq);
        g.set_paced_media(true);
        assert!(!ctrl.backpressure.load(Ordering::Acquire));
        g.seq += 1;
        g.publish_rate();
        assert!(ctrl.backpressure.load(Ordering::Acquire));
        g.set_paced_media(false);
        assert!(g.reservation.is_none());
        assert!(!g.can_reserve(0, 250_000, low));
    }

    #[test]
    fn paced_media_delta_extends_only_the_write_and_keeps_the_ceiling() {
        let period = Duration::from_micros(16_666);
        let normal = period * 4;
        let large = Duration::from_millis(135);
        for (bytes, pace, media, expected) in [
            (63_016, 18_240_000, true, (large, true)),
            (63_016, 18_240_000, false, (normal, false)),
            (63_016, 102_600_000, true, (normal, false)),
            (16_516, 18_240_000, true, (normal, false)),
            (110_000, 18_240_000, false, (large, false)),
        ] {
            assert_eq!(
                delta_send_budget(normal, period, bytes, pace, media),
                expected
            );
        }
        let ctrl = Arc::new(RecoveryControl::default());
        let mut g = Gate::new(60);
        g.recovery = Some(ctrl.clone());
        g.set_policy(VideoPolicy {
            game: false,
            max_mbps: Some(12), ..Default::default()
        });
        g.set_paced_media(true);
        g.publish_rate();
        assert!(ctrl.backpressure.load(Ordering::Acquire));
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 11_400_000);
        g.set_paced_media(false);
        assert!(!ctrl.backpressure.load(Ordering::Acquire));
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 11_400_000);
        g.congestion("test");
        g.set_policy(VideoPolicy {
            game: false,
            max_mbps: Some(45), ..Default::default()
        });
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 6_840_000);
    }

    #[test]
    fn game_burst_must_drain_before_the_queue_overflows() {
        // 668 and 4404 passed the old deadline. Both were followed by
        // a full queue three sequence numbers later.
        for (bytes, pace, rtt) in [(2_964_832, 369_000_000, 1233), (2_308_262, 342_000_000, 1007)] {
            let reserve = Duration::from_micros(rtt * 2);
            assert!(burst_queue_bytes(60, pace, reserve) < bytes);
            assert!(burst_queue_bytes(60, 1_000_000_000, reserve) > bytes);
        }
    }

    #[test]
    fn ordinary_delivery_fault_expires_immediately_without_restart_grace() {
        use crate::session::non_independent_tick_expired;
        for fault in ["expired", "peer_stopped"] {
            let mut g = Gate::new(60);
            g.recovery = None;
            g.desktop_id = Some(7);
            g.presented = Some((1, Instant::now()));
            g.sent.push_back(0x8001);
            let epoch = g.epoch;
            let t0 = Instant::now();
            // Ordinary delivery faults carry no restart notice, so
            // they must not earn the restart grace: presentation is
            // retired and the normal lease expires held input at
            // once. The decision is derived from the gate itself.
            match fault {
                "expired" => g.delivery(DeliveryEvent::Expired {
                    epoch, seq: 0x8001, bytes: 144_708, is_idr: true, elapsed_ms: 650,
                }),
                _ => g.delivery(DeliveryEvent::PeerStopped {
                    epoch, seq: 0x8001, bytes: 144_708, is_idr: true, code: 0, elapsed_ms: 650,
                }),
            }
            assert!(g.presented.is_none(), "{fault}");
            assert_eq!(g.restart_started, None, "{fault}");
            assert!(!g.grace_lapsed, "{fault}");
            assert!(non_independent_tick_expired(
                Some(7), g.desktop_id, g.presented.is_some(),
                g.permits(Some(epoch)), g.restart_started, g.grace_lapsed, t0,
            ), "{fault}");
        }
    }

    #[test]
    fn explicit_restart_grace_expires_held_input_and_a_late_ack_cannot_resurrect_it() {
        use crate::session::non_independent_tick_expired;
        let mut g = Gate::new(60);
        g.recovery = None;
        g.desktop_id = Some(7);
        g.presented = Some((1, Instant::now()));
        g.sent.push_back(0x8001);
        let epoch = g.epoch;
        let t0 = Instant::now();
        // An explicit same-desktop restart anchors the grace, as the
        // MediaRestart handler does.
        g.presented = None;
        g.restart_started = Some(t0);
        assert!(!non_independent_tick_expired(Some(7), Some(7), g.presented.is_some(), g.permits(Some(epoch)), g.restart_started, g.grace_lapsed, t0 + Duration::from_millis(1000)));
        assert!(non_independent_tick_expired(Some(7), Some(7), g.presented.is_some(), g.permits(Some(epoch)), g.restart_started, g.grace_lapsed, t0 + Duration::from_millis(2100)));
        // A valid acknowledgement arriving after the deadline latches
        // the lapse under the gate lock: presentation is fresh and
        // the raw lease would permit input, but the latch still
        // expires the holds and blocks new input.
        let late_anchor = Instant::now().checked_sub(Duration::from_millis(2100)).unwrap_or_else(Instant::now);
        g.restart_started = Some(late_anchor);
        g.epoch = epoch + 1;
        g.sent.push_back(2);
        g.ack(VideoPresented { epoch: g.epoch, seq: 2 });
        assert!(g.grace_lapsed);
        assert!(g.presented.is_some());
        assert!(g.permits(Some(g.epoch)));
        assert!(!g.accepts_input(Some(g.epoch), false));
        assert!(non_independent_tick_expired(Some(7), Some(7), g.presented.is_some(), g.accepts_input(Some(g.epoch), false), g.restart_started, g.grace_lapsed, t0 + Duration::from_millis(2200)));
        // A second late acknowledgement and a concurrent restart keep
        // the first deadline and the latch.
        g.sent.push_back(3);
        g.ack(VideoPresented { epoch: g.epoch, seq: 3 });
        assert!(g.grace_lapsed);
        g.invalidate();
        assert!(g.grace_lapsed);
        assert_eq!(g.restart_started, Some(late_anchor));
        assert!(!g.accepts_input(Some(g.epoch), false));
        assert!(non_independent_tick_expired(Some(7), g.desktop_id, g.presented.is_some(), g.accepts_input(Some(g.epoch), false), g.restart_started, g.grace_lapsed, t0 + Duration::from_millis(2300)));
        // Before the deadline, by contrast, a valid acknowledgement
        // clears the anchor and admits input again.
        let mut fresh = Gate::new(60);
        fresh.desktop_id = Some(7);
        fresh.restart_started = Some(Instant::now());
        fresh.sent.push_back(9);
        let fresh_epoch = fresh.epoch;
        fresh.ack(VideoPresented { epoch: fresh_epoch, seq: 9 });
        assert_eq!(fresh.restart_started, None);
        assert!(!fresh.grace_lapsed);
        assert!(fresh.accepts_input(Some(fresh_epoch), false));
    }

    #[test]
    fn independent_input_survives_a_late_ack_after_media_grace() {
        let mut g = Gate::new(60);
        g.bind(Some(7));
        let first = g.input_epoch;
        g.sent.push_back(1);
        g.ack(VideoPresented { epoch: g.epoch, seq: 1 });
        assert!(g.accepts_input(first, true));
        // A media restart whose acknowledgement arrives after the
        // grace deadline latches the lapse for non-independent
        // input, but the desktop token is unchanged, so independent
        // input keeps its holds and is still admitted.
        let late_anchor = Instant::now().checked_sub(Duration::from_millis(2100)).unwrap_or_else(Instant::now);
        g.restart_started = Some(late_anchor);
        g.sent.push_back(2);
        g.ack(VideoPresented { epoch: g.epoch, seq: 2 });
        assert!(g.grace_lapsed);
        assert!(g.accepts_input(first, true));
        assert!(!g.accepts_input(Some(g.epoch), false));
        // A concurrent restart keeps the first deadline and the
        // independent admission.
        g.invalidate();
        assert!(g.grace_lapsed);
        assert_eq!(g.restart_started, Some(late_anchor));
        assert!(g.accepts_input(first, true));
        // A desktop switch retires the token and blocks the old one.
        g.bind(Some(8));
        assert!(!g.accepts_input(first, true));
        assert!(!g.accepts_input(g.input_epoch, true));
        g.sent.push_back(3);
        g.ack(VideoPresented { epoch: g.epoch, seq: 3 });
        let second = g.input_epoch;
        assert!(g.accepts_input(second, true));
        // Revoking input needs a new token and a new presentation.
        g.retire_input();
        assert!(!g.accepts_input(second, true));
        assert!(!g.accepts_input(g.input_epoch, true));
    }

    #[test]
    fn restart_anchor_keeps_first_deadline_until_a_valid_ack() {
        let mut g = Gate::new(60);
        let t0 = Instant::now();
        g.restart_started = Some(t0);
        // A further unacknowledged restart does not renew it.
        g.restart_started.get_or_insert_with(Instant::now);
        assert_eq!(g.restart_started, Some(t0));
        // An acknowledgement for the wrong epoch is invalid.
        g.epoch = 42;
        g.sent.push_back(7);
        g.ack(VideoPresented { epoch: 41, seq: 7 });
        assert_eq!(g.restart_started, Some(t0));
        // A valid acknowledgement clears the anchor.
        g.ack(VideoPresented { epoch: 42, seq: 7 });
        assert_eq!(g.restart_started, None);
        assert!(g.presented.is_some());
    }

    #[test]
    fn invalidate_clears_presented_so_a_restart_gap_is_not_running() {
        let mut g = Gate::new(60);
        g.presented = Some((1, Instant::now()));
        g.format = Some(status(0, VideoStreamState::Running, None));
        assert!(g.presented.is_some() && g.format.is_some());
        g.invalidate();
        assert!(g.presented.is_none());
    }

    #[test]
    fn measured_game_burst_requires_fresh_receipts_and_earned_credit() {
        use deskpane_media_win::pipeline::{quality::Quality, EncodeBudget};
        let mut g = Gate::new(60);
        let start = Instant::now();
        g.compact_hevc = true;
        g.rate = rate::Rate::new(160_000_000, 2);
        let rtt = Duration::from_millis(2);
        for n in 0..4u16 {
            let t = start + Duration::from_millis(130 * u64::from(n));
            g.presented = Some((n, t));
            assert_eq!(g.rate.bursts.sample(t, n, 300_000, 384_000_000), Some(768_000_000));
            assert!(g.rate.bursts.sample(t, n+1, 300_000, 384_000_000).is_none());
            g.rate.bursts.received(t, n, 300_000, 5, 2);
            if n < 3 { assert_eq!(g.rate.bursts.pace(t), 0); }
        }
        let now = start + Duration::from_millis(400);
        for _ in 0..4 { g.rate.ack(now, 300_000, (5, 5), 2, false); }
        let (limit, pace) = g.game_window(now, rtt);
        assert_eq!(pace, 540_000_000);
        assert!((1_950_016..=1_980_000).contains(&limit));
        assert_eq!(g.game_window(now + Duration::from_secs(1), rtt), (0, 0));
        g.policy.max_mbps = Some(160);
        assert_eq!(g.game_window(now, rtt).1, 0);
        g.policy.max_mbps = None;
        g.rate.pressure(now);
        assert_eq!(g.game_window(now, rtt), (0, 0));

        let ctrl = RecoveryControl::default();
        // Exercise credit independently on a gigabit path that can still
        // drain the original 3.62 MB sample within two queue slots.
        let fast = burst_queue_bytes(60, 1_000_000_000, rtt * 2).min(4_000_000);
        assert!(fast >= 3_620_611);
        ctrl.game_delta_limit.store(fast as u32 - 16, Ordering::Release);
        let mut b = EncodeBudget::new(start, 60, 160_000_000);
        let mut q = Quality::new(144_000_000, start);
        let mut send = |b: &mut EncodeBudget, n, bytes| {
            b.stream_event(start + frame_period(60) * n, EncodedVideoFrame {
                codec: deskpane_protocol::VideoCodec::Hevc, recovery: Recovery::Normal,
                is_idr: false, width: 3840, height: 2160, capture_ts_us: 0,
                annex_b: vec![0; bytes],
            }, &ctrl, &mut q)
        };
        assert!(matches!(send(&mut b, 0, 3_620_595), StreamPipelineEvent::OversizeDelta { .. }));
        for n in 1..130 { let _ = send(&mut b, n, 300_000); }
        let mut idle = EncodeBudget::new(start, 60, 160_000_000);
        assert!(matches!(send(&mut idle, 130, 3_620_595), StreamPipelineEvent::OversizeDelta { .. }));
        assert!(matches!(send(&mut b, 130, 3_620_595), StreamPipelineEvent::Frame(_)));
        assert!(!b.blocked(start + frame_period(60) * 131));
        assert!(matches!(send(&mut b, 131, 3_620_595), StreamPipelineEvent::OversizeDelta { .. }));
    }

    #[test]
    fn measured_delta_1445_fits_the_existing_frame_deadline() {
        let mut g = Gate::new(60);
        g.compact_hevc = true;
        g.rate = rate::Rate::new(160_000_000, 2);
        g.set_policy(VideoPolicy { game: true, max_fps: Some(60), ..Default::default() });
        let now = Instant::now();
        g.presented = Some((1444, now));
        for _ in 0..4 {
            g.rate.ack(now, 266_689, (5, 4), 2, false);
        }
        assert_eq!(g.rate.burst_bps(now), 213_351_200);
        let cap = g.single_game_delta(now, Duration::from_micros(2053));
        assert!(cap >= 1_338_104 + deskpane_protocol::MEDIA_HEADER_LEN as u64, "{cap}");
        assert!(cap < 2_961_808);
        // A new path, slow feedback or loss must not inherit the allowance.
        g.rate.reset(now);
        assert_eq!(g.single_game_delta(now, Duration::from_micros(2053)), 0);
        for _ in 0..4 {
            g.rate.ack(now, 300_023, (8, 6), 2, false);
        }
        assert_eq!(g.rate.burst_bps(now), 160_012_266);
        assert!(g.single_game_delta(now, Duration::from_micros(2329)) < 2_961_808);
    }

    #[test]
    fn isolated_game_spike_keeps_reference_on_a_proven_fast_path() {
        use deskpane_media_win::pipeline::{quality::Quality, EncodeBudget};
        let now = Instant::now();
        let target = 160_000_000;
        let mut g = Gate::new(60);
        let ctrl = Arc::new(RecoveryControl::default());
        g.recovery = Some(ctrl.clone());
        g.awaiting_key = false;
        g.compact_hevc = true;
        g.rate = rate::Rate::new(target, 2);
        g.last_rtt = Some(Duration::from_millis(2));
        g.set_policy(VideoPolicy { game: true, max_fps: Some(60), ..Default::default() });
        for _ in 0..3 {
            g.rate.ack(Instant::now(), 320_000, (2, 5), 2, false);
        }
        assert_eq!(g.rate.burst_bps(Instant::now()), 0);
        g.rate.ack(Instant::now(), 320_000, (2, 5), 2, false);
        assert_eq!(g.single_game_delta(Instant::now(), g.last_rtt.unwrap()), 0);
        g.presented = Some((3400, now));
        for _ in 0..2 {
            g.rate.ack(Instant::now(), 320_000, (2, 5), 2, false);
        }
        g.publish_rate();
        let mut budget = EncodeBudget::new(now, 60, target);
        let mut quality = Quality::new(128_000_000, now);
        let frame = EncodedVideoFrame {
            codec: deskpane_protocol::VideoCodec::Hevc,
            recovery: Recovery::Normal,
            is_idr: false,
            width: 3840,
            height: 2160,
            capture_ts_us: 16_667,
            annex_b: vec![0; 1_051_367],
        };
        let event = budget.stream_event(now, frame, &ctrl, &mut quality);
        assert!(matches!(event, StreamPipelineEvent::Frame(_)), "frame 3401 was cut before transport");
        assert!(budget.blocked(now));
        assert!(!budget.blocked(now + frame_period(60)));
        let rtt = g.last_rtt.unwrap();
        let single = g.single_game_delta(Instant::now(), rtt);
        let normal = flight_limits(target, rtt, 0, frame_period(60), false).0;
        let wire = 1_051_367 + deskpane_protocol::MEDIA_HEADER_LEN as u64;
        assert_eq!(normal, 1_020_000);
        assert_eq!(single, 2_000_000);
        // A second spike still pays the first frame's remaining debt.
        budget.charge_bytes(now + frame_period(60), 1_051_367);
        assert!(budget.blocked(now + frame_period(60) * 2));
        assert_eq!(single_delta_window(normal, wire, single), wire);
        assert_eq!(single_delta_window(normal, single + 1, single), normal);
        assert_eq!(g.single_game_delta(Instant::now(), Duration::from_millis(20)), 0);
        assert_eq!(g.single_game_delta(now + rate::WINDOW, rtt), 0);
        g.seq = 3400;
        g.stats.encoder_bps = 128_000_000;
        g.observe_delta(260_000, 0, false, false);
        let old = g.epoch;
        let gate = Arc::new(Mutex::new(g));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
        assert!(sink.push(event));
        let queued = rx.try_recv().unwrap();
        assert_eq!((queued.epoch, queued.seq), (old, 3401));
        assert!(!ctrl.hold.load(Ordering::Acquire));
        let mut g = gate.lock().unwrap();
        assert!(g.repair.is_none());
        g.start -= LEASE;
        let w = g.window().unwrap();
        let spike = w.delta_spike.unwrap();
        assert_eq!((spike.seq, spike.bytes, spike.previous_bytes), (3401, 1_051_367, Some(260_000)));
        assert_eq!((spike.count, spike.cuts, spike.capture_gap_us), (1, 0, Some(16_667)));
        assert!(!spike.preflight_cut);
        assert!(g.stats.delta_spike.is_none());
        g.rate.ack(Instant::now(), 320_000, (24, 5), 2, false);
        assert!(g.single_game_delta(Instant::now(), rtt) < normal);
        g.publish_rate();
        assert_eq!(ctrl.game_delta_limit.load(Ordering::Acquire), 1_048_560);
        g.rate.pressure(Instant::now());
        assert_eq!(g.single_game_delta(Instant::now(), rtt), 0);
    }

    #[test]
    fn classify_local_game_cuts_before_the_replacement_changes_epoch() {
        use deskpane_media_win::pipeline::{quality::Quality, EncodeBudget};
        let now = Instant::now();
        let target = 160_000_000;
        let mut budget = EncodeBudget::new(now, 60, target);
        let mut quality = Quality::new(128_000_000, now);
        let ctrl = Arc::new(RecoveryControl::default());
        let mut g = Gate::new(60);
        g.recovery = Some(ctrl.clone());
        g.awaiting_key = false;
        g.compact_hevc = true;
        g.rate = rate::Rate::new(target, 3);
        g.last_rtt = Some(Duration::from_millis(3));
        g.set_policy(VideoPolicy { game: true, max_fps: Some(60), ..Default::default() });
        g.publish_rate();
        let gate = Arc::new(Mutex::new(g));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
        for (cause, size, limit) in [
            (RecoveryCause::OversizeDelta, 2_377_094, 1_048_560),
            (RecoveryCause::OversizeIdr, 4_266_667, 4_266_666),
        ] {
            let old = {
                let mut g = gate.lock().unwrap();
                g.seq = 948;
                g.epoch
            };
            let frame = EncodedVideoFrame {
                codec: deskpane_protocol::VideoCodec::Hevc,
                recovery: Recovery::Normal,
                is_idr: cause == RecoveryCause::OversizeIdr,
                width: 3840,
                height: 2160,
                capture_ts_us: 1,
                annex_b: vec![0; size],
            };
            assert!(sink.push(budget.stream_event(now, frame, &ctrl, &mut quality)));
            assert!(rx.try_recv().is_err());
            let mut g = gate.lock().unwrap();
            assert_ne!(g.epoch, old);
            assert_eq!(g.repair.unwrap().plan, Recovery::Compact);
            assert!(ctrl.hold.load(Ordering::Acquire));
            g.start -= LEASE;
            let w = g.window().unwrap();
            assert_eq!((w.skipped, w.expired, w.target_bps), (1, 0, target));
            if cause == RecoveryCause::OversizeDelta {
                let spike = w.delta_spike.unwrap();
                assert!(spike.preflight_cut);
                assert_eq!((spike.count, spike.cuts), (1, 1));
            }
            let t = w.recovery_trigger.unwrap();
            assert_eq!((t.epoch, t.seq, t.cause), (old, 949, cause));
            assert_eq!((t.bytes, t.limit), (size as u32, limit));
            assert_eq!(t.delta_window_bytes, Some(1_040_000));
            assert!(g.stats.recovery_trigger.is_none());
            g.resume();
            g.awaiting_key = false;
            g.failures = 0;
        }
        let mut g = gate.lock().unwrap();
        let epoch = g.epoch;
        g.sent.push_back(950);
        g.delivery(DeliveryEvent::Expired {
            epoch, seq: 950, bytes: 144_708, is_idr: true, elapsed_ms: 650,
        });
        let t = g.stats.recovery_trigger.unwrap();
        assert_eq!((t.cause, t.bytes), (RecoveryCause::DeliveryExpired, 144_692));
        assert_eq!(t.target_bps, target);
        assert!(g.rate.effective() <= 96_000_000);
        assert!(ctrl.hold.load(Ordering::Acquire));
    }

    #[test]
    fn local_3803_resumes_on_fast_compact_receipt_without_faking_presentation() {
        use deskpane_protocol::VideoCodec;
        for case in ["fast", "slow", "loss", "large", "cold", "office", "late"] {
            let ctrl = Arc::new(RecoveryControl::default());
            let mut g = Gate::new(60);
            g.recovery = Some(ctrl.clone());
            g.bind(Some(9));
            g.awaiting_key = false;
            g.compact_hevc = true;
            g.rate = rate::Rate::new(160_000_000, 2);
            g.last_rtt = Some(Duration::from_micros(2329));
            g.set_policy(VideoPolicy { game: true, max_fps: Some(60), ..Default::default() });
            g.seq = 3802;
            let old = g.epoch;
            let now = Instant::now();
            g.presented = Some((3802, now));
            if case != "cold" {
                for _ in 0..4 {
                    g.rate.ack(now, 300_023, (8, 6), 2, false);
                }
            }
            let gate = Arc::new(Mutex::new(g));
            let (frames, mut rx) = mpsc::channel(2);
            let (status, _control) = mpsc::unbounded_channel();
            let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
            assert!(sink.push(StreamPipelineEvent::OversizeDelta {
                bytes: 2_961_808, limit: 1_048_560, capture_ts_us: 38_328, marked_ltr: false,
            }));
            assert_eq!(std::mem::take(&mut *ctrl.pending.lock().unwrap()), Recovery::Compact);
            let mut frame = EncodedVideoFrame {
                codec: VideoCodec::Hevc, is_idr: true, recovery: Recovery::Compact,
                capture_ts_us: 55_000, width: 3840, height: 2160,
                annex_b: vec![0; if case == "large" { 450_000 } else { 89_369 }],
            };
            assert!(sink.push(StreamPipelineEvent::Frame(frame.clone())));
            let key = rx.try_recv().unwrap();
            let epoch = key.epoch;
            assert_ne!(old, epoch);
            assert_eq!(key.seq, 3804);
            let mut g = gate.lock().unwrap();
            g.sent.push_back(3804);
            let receipt = |epoch| DeliveryEvent::Acked {
                epoch, seq: 3804, bytes: frame.annex_b.len() + deskpane_protocol::MEDIA_HEADER_LEN,
                is_idr: true, delivery_ms: if case == "late" { 40 } else { 6 },
                quic_rtt_ms: if case == "slow" { 12 } else { 2 },
            };
            g.delivery(receipt(old));
            assert!(ctrl.hold.load(Ordering::Acquire));
            match case {
                "loss" => g.congestion("loss"),
                "office" => g.set_policy(VideoPolicy { game: false, ..Default::default() }),
                _ => {}
            }
            g.delivery(receipt(epoch));
            assert!(g.presented.is_none() && !g.permits(Some(epoch)));
            assert_eq!(ctrl.hold.load(Ordering::Acquire), case != "fast", "{case}");
            if case == "fast" {
                drop(g);
                frame.is_idr = false;
                frame.recovery = Recovery::Normal;
                frame.capture_ts_us += 16_667;
                assert!(sink.push(StreamPipelineEvent::Frame(frame)));
                let next = rx.try_recv().unwrap();
                assert_eq!((next.epoch, next.seq), (epoch, 3805));
                g = gate.lock().unwrap();
                g.sent.push_back(next.seq);
            }
            g.ack(VideoPresented { epoch, seq: 3804 });
            assert!(g.permits(Some(epoch)) && !ctrl.hold.load(Ordering::Acquire));
        }
    }

    #[test]
    fn local_cut_reseeds_without_path_pressure_or_dependent_frames() {
        use deskpane_media_win::EncoderTier;
        use deskpane_protocol::VideoCodec;
        let ctrl = Arc::new(RecoveryControl::default());
        let mut g = Gate::new(60);
        g.recovery = Some(ctrl.clone());
        g.awaiting_key = false;
        g.bind(Some(9));
        g.mark = Some((1, 77, Instant::now()));
        g.sent.push_back(1);
        g.seq = 1;
        let old = g.epoch;
        let gate = Arc::new(Mutex::new(g));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink {
            frames,
            status,
            gate: gate.clone(),
            token: 1,
            release: None,
        };
        for (tier, codec, enabled) in [
            (EncoderTier::Nvenc, VideoCodec::Hevc, false),
            (EncoderTier::MediaFoundationSw, VideoCodec::Hevc, false),
            (EncoderTier::MediaFoundationHw, VideoCodec::H264, false),
            (EncoderTier::Amf, VideoCodec::H264, false),
            (EncoderTier::Amf, VideoCodec::Hevc, true),
            (EncoderTier::MediaFoundationHw, VideoCodec::Hevc, true),
        ] {
            assert!(sink.push(StreamPipelineEvent::EncoderDiagnostics {
                stream_id: 0,
                diagnostics: deskpane_protocol::VideoEncoderDiagnostics {
                    backend: Some(tier.name().into()),
                    preference: "auto".into(),
                    pixel_format: "nv12".into(),
                    fallback_used: false,
                    recovery_retry_used: false,
                    last_failure: None,
                    attempts: vec![],
                },
            }));
            assert!(sink.push(StreamPipelineEvent::Started {
                stream_id: 0,
                codec,
                tier,
                width: 3840,
                height: 2160,
                fps: 60,
                cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
            }));
            assert_eq!(
                gate.lock()
                    .unwrap()
                    .format
                    .as_ref()
                    .and_then(|f| f.encoder_diagnostics.as_ref())
                    .and_then(|d| d.backend.as_deref()),
                Some(tier.name())
            );
            assert_eq!(ctrl.game_delta_limit.load(Ordering::Acquire) != 0, enabled);
        }
        for (game, mbps, max) in [(false, 12, 0), (true, 45, 1_048_560), (true, 12, 284_984)] {
            gate.lock().unwrap().set_policy(VideoPolicy {
                game,
                max_mbps: Some(mbps), ..Default::default()
            });
            assert_eq!(ctrl.game_delta_limit.load(Ordering::Acquire), max);
        }
        assert!(sink.push(StreamPipelineEvent::OversizeDelta { bytes: 1_620_877, limit: 284_984,
            capture_ts_us: 1, marked_ltr: false }));
        let epoch = gate.lock().unwrap().epoch;
        assert_ne!(old, epoch);
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 11_400_000);
        assert_eq!(
            std::mem::take(&mut *ctrl.pending.lock().unwrap()),
            Recovery::Compact
        );
        assert!(ctrl.hold.load(Ordering::Acquire));
        let mut f = EncodedVideoFrame {
            recovery: Recovery::Normal,
            codec: VideoCodec::Hevc,
            is_idr: false,
            capture_ts_us: 2,
            width: 3840,
            height: 2160,
            annex_b: vec![0; 52_000],
        };
        assert!(sink.push(StreamPipelineEvent::Frame(f.clone())));
        assert!(rx.try_recv().is_err());
        f.is_idr = true;
        f.recovery = Recovery::Compact;
        assert!(sink.push(StreamPipelineEvent::Frame(f)));
        let key = rx.try_recv().unwrap();
        assert!(key.frame.is_idr && key.epoch == epoch);
        let mut g = gate.lock().unwrap();
        g.sent.push_back(key.seq);
        g.ack(VideoPresented {
            epoch: old,
            seq: key.seq,
        });
        assert!(ctrl.hold.load(Ordering::Acquire));
        g.ack(VideoPresented {
            epoch,
            seq: key.seq,
        });
        assert!(!ctrl.hold.load(Ordering::Acquire));
    }

    #[test]
    fn large_key_keeps_headroom_during_short_path_rtt_jitter() {
        for (base, current, rate, factor) in [
            (3, 5, 45, 240), (3, 12, 45, 160), (3, 23, 45, 160),
            (3, 24, 45, 105), (16, 18, 45, 105), (3, 5, 12, 105),
        ] {
            let rtt = Duration::from_millis(current);
            let target = rate * 1_000_000;
            assert_eq!(pacing_factor(true, target, rtt, base), factor);
            assert!(factor <= pacing_factor(false, target, rtt, base));
        }
    }

    #[test]
    fn live_policy_reaches_producer_and_echo_without_new_epoch() {
        let ctrl = Arc::new(RecoveryControl::default());
        let mut g = Gate::new(60);
        g.recovery = Some(ctrl.clone());
        let epoch = g.epoch;
        let media = VideoPolicy { game: false, max_mbps: Some(6), ..Default::default() };
        g.set_policy(media);
        assert!(ctrl.media.load(Ordering::Acquire));
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 5_700_000);
        g.start -= LEASE;
        let w = g.window().unwrap();
        assert_eq!(w.policy, Some(media));
        assert_eq!(w.target_bps, 5_700_000);
        g.set_policy(VideoPolicy { game: true, max_mbps: Some(0), ..Default::default() });
        assert_eq!(g.policy, media);
        g.set_policy(VideoPolicy::default());
        assert!(!ctrl.media.load(Ordering::Acquire));
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 45_000_000);
        assert_eq!(epoch, g.epoch);
    }

    #[test]
    fn software_retry_keeps_the_same_repair_and_submits_a_decodable_idr() {
        let ctrl = Arc::new(RecoveryControl::default());
        let mut g = Gate::new(60);
        g.software = true;
        g.recovery = Some(ctrl.clone());
        g.bind(Some(7));
        g.failure();
        let mut frame = EncodedVideoFrame {
            recovery: Recovery::Compact,
            codec: deskpane_protocol::VideoCodec::H264,
            is_idr: true,
            capture_ts_us: 1,
            width: 3840,
            height: 2160,
            annex_b: vec![0; 414387],
        };
        assert!(!g.retry_large_idr(&frame)); // First repair on a normal LAN.
        g.failure();
        g.retry_at = Some(Instant::now());
        g.format = Some(status(0, VideoStreamState::Running, None));
        g.maintain();
        let epoch = g.epoch;
        let ticket = g.ticket;
        let gate = Arc::new(Mutex::new(g));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink {
            frames,
            status,
            gate: gate.clone(),
            token: 1,
            release: None,
        };
        for bytes in [298676, 217092, 184262, 106930] {
            assert_eq!(
                std::mem::take(&mut *ctrl.pending.lock().unwrap()),
                Recovery::Compact
            );
            frame.annex_b.truncate(bytes);
            assert!(sink.push(StreamPipelineEvent::Frame(frame.clone())));
            assert!(ctrl.hold.load(Ordering::Acquire));
            assert!(rx.try_recv().is_err());
        }
        assert_eq!(
            std::mem::take(&mut *ctrl.pending.lock().unwrap()),
            Recovery::Compact
        );
        frame.is_idr = false;
        assert!(sink.push(StreamPipelineEvent::Frame(frame.clone())));
        assert!(rx.try_recv().is_err());
        frame.is_idr = true;
        frame.annex_b.truncate(62074);
        assert!(sink.push(StreamPipelineEvent::Frame(frame)));
        let sent = rx.try_recv().unwrap();
        assert_eq!((sent.epoch, sent.ticket), (epoch, ticket));
        assert!(sent.frame.is_idr);
        let mut g = gate.lock().unwrap();
        g.sent.push_back(sent.seq);
        g.ack(VideoPresented {
            epoch,
            seq: sent.seq,
        });
        assert!(!ctrl.hold.load(Ordering::Acquire));
        assert_eq!(g.failures, 0);
    }

    #[test]
    fn local_attempts_stop_at_a_small_idr_or_at_the_count_or_time_bound() {
        let ctrl = Arc::new(RecoveryControl::default());
        let mut g = Gate::new(60);
        let mut frame = EncodedVideoFrame {
            recovery: Recovery::Compact,
            codec: deskpane_protocol::VideoCodec::H264,
            is_idr: true,
            capture_ts_us: 1,
            width: 3840,
            height: 2160,
            annex_b: vec![0; 222350],
        };
        g.recovery = Some(ctrl.clone());
        g.failures = 2;
        g.arm(Recovery::Compact);
        assert!(!g.retry_large_idr(&frame)); // Hardware is unchanged.
        g.software = true;
        frame.codec = deskpane_protocol::VideoCodec::Hevc;
        assert!(!g.retry_large_idr(&frame));
        frame.codec = deskpane_protocol::VideoCodec::H264;
        g.arm(Recovery::Ltr(1));
        assert!(!g.retry_large_idr(&frame));
        g.arm(Recovery::Compact);
        for _ in 0..5 {
            assert!(g.retry_large_idr(&frame));
        }
        // Never wait forever for an encoder that cannot shrink further.
        assert!(!g.retry_large_idr(&frame));
        g.arm(Recovery::Compact);
        g.repair.as_mut().unwrap().started -= Duration::from_millis(320);
        assert!(!g.retry_large_idr(&frame));
        g.arm(Recovery::Compact);
        frame.annex_b.truncate(102500);
        assert!(!g.retry_large_idr(&frame));
    }

    #[test]
    fn ltr_feedback_preserves_the_encoder_id_across_capture_time_restoration() {
        const SLOT: u64 = 50_001;
        for retired in [false, true] {
            let ctrl = Arc::new(RecoveryControl::default());
            let mut g = Gate::new(120);
            g.recovery = Some(ctrl.clone());
            g.format = Some(status(0, VideoStreamState::Running, None));
            g.awaiting_key = false;
            let epoch = g.epoch;
            let gate = Arc::new(Mutex::new(g));
            let (frames, mut rx) = mpsc::channel(2);
            let (status, _control) = mpsc::unbounded_channel();
            let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
            let generation = CaptureGeneration::default();
            let push = |recovery, capture_ts_us, is_idr| {
                assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
                    recovery, capture_ts_us, is_idr,
                    codec: deskpane_protocol::VideoCodec::Hevc,
                    width: 1280, height: 720, annex_b: vec![1],
                }, generation.clone())));
            };
            push(Recovery::Mark(SLOT), 42, false);
            let mark = rx.try_recv().unwrap();
            assert_eq!(mark.frame.capture_ts_us, 42);
            {
                let mut g = gate.lock().unwrap();
                g.sent.push_back(mark.seq);
                g.request_repair(Some(epoch), Some(mark.seq));
            }
            let plan = std::mem::take(&mut *ctrl.pending.lock().unwrap());
            assert_eq!(plan, Recovery::Ltr(SLOT));
            // A slot retired after feedback must yield an independent IDR.
            push(if retired { Recovery::Compact } else { plan }, 43, retired);
            let repair = rx.try_recv().unwrap();
            let g = gate.lock().unwrap();
            assert_eq!(repair.frame.is_idr, retired);
            assert_eq!(repair.epoch != epoch, retired);
            assert_eq!(g.repair.unwrap().plan, repair.frame.recovery);
            assert_eq!(g.repair.unwrap().seq, Some(repair.seq));
        }
    }

    #[test]
    fn rtc_pli_repairs_only_the_epoch_that_was_sent() {
        let mut gate = Gate::new(60);
        let control = Arc::new(RecoveryControl::default());
        gate.recovery = Some(control.clone());
        gate.format = Some(status(0, VideoStreamState::Running, None));
        let old = crate::webrtc::pli(gate.epoch);
        gate.invalidate();
        gate.request_repair(old.epoch, None);
        assert_eq!(*control.pending.lock().unwrap(), Recovery::Normal);
        let current = crate::webrtc::pli(gate.epoch);
        gate.request_repair(current.epoch, None);
        assert_eq!(*control.pending.lock().unwrap(), Recovery::Compact);
    }

    #[test]
    fn recovery_is_scoped_bounded_and_acknowledged_once() {
        let mut g = Gate::new(60);
        let ctrl = Arc::new(RecoveryControl::default());
        g.recovery = Some(ctrl.clone());
        g.format = Some(status(0, VideoStreamState::Running, None));
        g.bind(Some(5));
        g.seq = 7;
        g.mark = Some((3, 50001, Instant::now()));
        g.sent.push_back(3);
        let epoch = g.epoch;
        g.failure();
        assert!(ctrl.hold.load(Ordering::Acquire));
        assert_eq!(g.repair.unwrap().plan, Recovery::Normal);
        g.request_repair(Some(epoch + 1), Some(3));
        assert_eq!(g.repair.unwrap().plan, Recovery::Normal);
        g.request_repair(Some(epoch), Some(3));
        assert_eq!(g.repair.unwrap().plan, Recovery::Ltr(50001));
        g.repair.as_mut().unwrap().seq = Some(8);
        g.sent.push_back(8);
        let ticket = g.ticket;
        for _ in 0..120 {
            g.request_repair(Some(epoch), Some(3));
        }
        assert_eq!(ticket, g.ticket);
        g.ack(VideoPresented { epoch, seq: 3 });
        assert!(ctrl.hold.load(Ordering::Acquire));
        g.ack(VideoPresented { epoch, seq: 8 });
        assert!(!ctrl.hold.load(Ordering::Acquire));
        g.mark.as_mut().unwrap().2 -= Duration::from_secs(3);
        g.request_repair(Some(epoch), Some(3));
        assert_ne!(g.epoch, epoch);
        assert_eq!(g.repair.unwrap().plan, Recovery::Compact);
        g.failure();
        assert!(g.retry_at.is_some());
        let epoch = g.epoch;
        for _ in 0..120 {
            g.request_repair(Some(epoch), None);
            g.maintain();
        }
        assert_eq!(g.epoch, epoch);
        g.retry_at = Some(Instant::now());
        g.maintain();
        assert_ne!(g.epoch, epoch);
        assert_eq!(g.repair.unwrap().plan, Recovery::Compact);
        g.bind(None);
        assert!(g.mark.is_none() && g.repair.is_none());
        assert_eq!(*ctrl.pending.lock().unwrap(), Recovery::Normal);
    }

    #[test]
    fn transport_receipt_releases_hold_without_renewing_input_or_repeating_keys() {
        let mut g = Gate::new(60);
        g.recovery = Some(Arc::new(RecoveryControl::default()));
        g.format = Some(status(0, VideoStreamState::Running, None));
        g.bind(Some(7));
        g.arm(Recovery::Compact);
        let epoch = g.epoch;
        g.sent.push_back(1);
        g.repair.as_mut().unwrap().seq = Some(1);
        g.awaiting_key = false;
        g.delivery(DeliveryEvent::Acked {
            epoch,
            seq: 1,
            bytes: 50000,
            is_idr: true,
            delivery_ms: 50,
            quic_rtt_ms: 10,
        });
        g.repair.as_mut().unwrap().started -= LEASE * 3;
        g.maintain();
        assert!(g.repair.is_none());
        assert!(!g.accepts_input(g.input_epoch, true));
        g.ack(VideoPresented { epoch, seq: 1 });
        g.presented.as_mut().unwrap().1 -= LEASE * 3;
        g.maintain();
        assert_eq!(g.epoch, epoch);
        assert!(!g.permits(Some(epoch)));
        assert!(g.accepts_input(g.input_epoch, true));
        g.delivery(DeliveryEvent::Expired {
            epoch,
            seq: 1,
            bytes: 1,
            is_idr: true,
            elapsed_ms: 1,
        });
        assert!(g.repair.is_none());
        g.sent.push_back(2);
        g.delivery(DeliveryEvent::PeerStopped {
            epoch,
            seq: 2,
            bytes: 1,
            is_idr: false,
            code: 0,
            elapsed_ms: 2,
        });
        assert_eq!(g.repair.unwrap().plan, Recovery::Compact);
    }

    #[test]
    fn repeated_failure_waits_and_static_capture_recovers_in_the_same_desktop() {
        let mut g = Gate::new(60);
        g.recovery = Some(Arc::new(RecoveryControl::default()));
        g.format = Some(status(0, VideoStreamState::Running, None));
        g.bind(Some(5));
        let input = g.input_epoch;
        g.sent.push_back(1);
        g.ack(VideoPresented {
            epoch: g.epoch,
            seq: 1,
        });
        g.failure();
        for delay in [250, 500, 1000, 2000, 2000] {
            let before = Instant::now();
            let epoch = g.epoch;
            g.failure();
            let due = g.retry_at.unwrap();
            assert!(due >= before + Duration::from_millis(delay));
            assert!(due <= Instant::now() + Duration::from_millis(delay));
            g.retry_at = Some(Instant::now());
            g.capture_alive -= LEASE;
            g.maintain();
            assert_eq!(g.epoch, epoch);
            g.capture_alive = Instant::now();
            g.maintain();
            assert_ne!(g.epoch, epoch);
            assert_eq!(g.repair.unwrap().plan, Recovery::Compact);
            assert!(g.accepts_input(input, true));
        }
        g.repair.as_mut().unwrap().seq = Some(2);
        g.sent.push_back(2);
        g.ack(VideoPresented {
            epoch: g.epoch,
            seq: 2,
        });
        assert_eq!(g.failures, 0);
        assert!(g.repair.is_none());
    }

    #[test]
    fn lone_software_delta_cannot_borrow_beyond_the_send_deadline() {
        let floor = 256 * 1024;
        let frame = 278_600;
        assert_eq!(delta_window(floor, 338_000, true, 108_000_000), 338_000);
        assert_eq!(delta_window(floor, 540_001, true, 108_000_000), floor);
        assert_eq!(delta_window(floor, frame, true, 12_800_000), frame);
        assert_eq!(delta_window(floor, frame, false, 12_800_000), floor);
        assert_eq!(delta_window(floor, 315_001, true, 12_800_000), floor);
        assert_eq!(delta_window(floor, 90_000, true, 12_800_000), floor);
    }

    #[test]
    fn a_new_scene_may_go_alone_even_if_it_exceeds_the_window() {
        let frame = Duration::from_micros(16_666);
        let scene = 354_000;
        let window = |target| flight_limits(target, Duration::from_millis(1), 0, frame, false).0;
        assert!(window(45_000_000) < scene);
        assert_eq!(
            lone_delta_window(window(45_000_000), scene, 108_000_000),
            scene
        );
        // The window for ordinary frames stays, and so does the deadline.
        assert_eq!(lone_delta_window(1_000_000, scene, 108_000_000), 1_000_000);
        assert_eq!(
            lone_delta_window(window(12_000_000), scene, 19_200_000),
            window(12_000_000)
        );
        assert_eq!(lone_delta_window(0, 315_000, 24_000_000), 315_000);
        assert_eq!(lone_delta_window(0, 315_001, 24_000_000), 0);
    }

    #[test]
    fn flight_budget_is_bounded_even_on_a_slow_path() {
        let frame = Duration::from_micros(16666);
        let (bytes, frames) = flight_limits(45_000_000, Duration::from_millis(2), 0, frame, false);
        assert!((3 * 93750..4 * 93750).contains(&bytes));
        assert_eq!(frames, 4);
        assert_eq!(
            flight_limits(45_000_000, Duration::from_secs(1), 0, frame, false),
            (1024 * 1024, 12)
        );
        assert_eq!(
            flight_limits(2_000_000, Duration::from_millis(2), 0, frame, true).0,
            (deskpane_media_win::pipeline::KEY_LIMIT + deskpane_protocol::MEDIA_HEADER_LEN) as u64
        );
        // Faster paths keep three periods plus the round trip, for at most 100 ms.
        let rtt = Duration::from_millis(5);
        let fast = flight_limits(160_000_000, rtt, 0, frame, false).0;
        assert!((1_000_000..1_200_000).contains(&fast), "{fast}");
        assert_eq!(flight_limits(240_000_000, MAX_FLIGHT, 0, frame, false).0, 3_000_000);
        assert!(flight_limits(240_000_000, rtt, 0, frame, true).0 < 8 * 1024 * 1024);
    }

    #[test]
    fn a_distant_path_holds_what_is_on_its_way() {
        let frame = Duration::from_micros(16_666);
        let rtt = Duration::from_millis(600);
        // A queue on a near path gets nothing; the same round trip as the
        // shortest one ever seen gets room for all of it and three periods.
        assert_eq!(flight_limits(8_000_000, rtt, 20, frame, false).1, 12);
        let (bytes, frames) = flight_limits(8_000_000, rtt, 600, frame, false);
        assert_eq!((bytes, frames), (762_000, 45));
        assert!(flight_limits(u32::MAX, rtt, u64::MAX, frame, false).0 >= u64::from(u32::MAX) / 80);
        assert_eq!(flight_limits(60_000_000, rtt, 600, frame, false).0, 3 * 1024 * 1024);
        // Nothing changes up to an ordinary intercontinental round trip.
        assert_eq!(distance(150), Duration::ZERO);
        assert_eq!(distance(5000), Duration::from_millis(850));
        // While the congestion window is small, it is the limit there.
        assert_eq!(open_window(bytes, 600, 12_000, 9_000), 24_000);
        assert_eq!(open_window(bytes, 600, 12_000, 66_666), 66_666);
        assert_eq!(open_window(bytes, 600, 12_000, u64::MAX), bytes);
        assert_eq!(open_window(bytes, 600, u64::MAX, 9_000), bytes);
        assert_eq!(open_window(bytes, 20, 12_000, 9_000), bytes);
    }

    #[test]
    fn an_empty_distant_path_never_pauses_the_producer() {
        // A picture at 8 Mbps and 15 fps takes 66 666 bytes.
        for (base_ms, cwnd) in [(100, 24_000), (200, 24_000), (200, 40_000), (1000, 1_200)] {
            let ctrl = Arc::new(RecoveryControl::default());
            let mut g = Gate::new(15);
            g.recovery = Some(ctrl.clone());
            g.rate = rate::Rate::new(8_000_000, base_ms);
            let rtt = Duration::from_millis(base_ms);
            g.select_route(Route { id: PathId::ZERO, rtt, sent: 1, lost: 0, cwnd });
            g.publish_rate();
            assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 8_000_000);
            assert!(!ctrl.backpressure.load(Ordering::Acquire), "{base_ms} ms, {cwnd} bytes");
        }
    }

    #[test]
    fn time_allowances_do_not_shrink_above_60_fps() {
        let rtt = Duration::from_millis(40);
        let at = |fps| flight_limits(60_000_000, rtt, 0, frame_period(fps), false);
        assert_eq!(at(60).0, at(240).0);
        // 40 ms round trip and three 60 fps periods, in frames of each rate.
        assert_eq!((at(30).1, at(60).1, at(120).1, at(240).1), (4, 5, 10, 21));
        assert_eq!([30, 60, 120, 240].map(queue_slots), [2, 2, 4, 8]);
        let mut g = Gate::new(240);
        g.recovery = Some(Arc::new(RecoveryControl::default()));
        let late = |ms| Instant::now() - Duration::from_millis(ms);
        assert!(!g.queue_pressure(late(30), frame_period(240), true));
        assert!(g.queue_pressure(late(35), frame_period(240), true));
    }

    #[test]
    fn initial_rate_follows_the_policy_cap_from_the_first_frame() {
        use deskpane_protocol::VideoPolicy;
        assert_eq!(initial_max_fps(60, &VideoPolicy::default()), 60);
        assert_eq!(initial_max_fps(60, &VideoPolicy { max_fps: Some(15), ..Default::default() }), 15);
        assert_eq!(initial_max_fps(30, &VideoPolicy { max_fps: Some(60), ..Default::default() }), 30);
        assert_eq!(initial_max_fps(60, &VideoPolicy { max_fps: Some(240), ..Default::default() }), 60);
    }

    #[test]
    fn a_frame_rate_change_reaches_the_producer_and_follows_its_effective_rate() {
        use deskpane_media_win::{pipeline::AcquireSample, EncoderTier};
        let ctrl = Arc::new(RecoveryControl::default());
        let mut g = Gate::new(60);
        g.recovery = Some(ctrl.clone());
        let gate = Arc::new(Mutex::new(g));
        let (frames, _rx) = mpsc::channel(queue_slots(MAX_FPS));
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
        sink.push(StreamPipelineEvent::Started {
            stream_id: 0,
            codec: deskpane_protocol::VideoCodec::Hevc,
            tier: EncoderTier::Nvenc,
            width: 1920,
            height: 1080,
            fps: 60,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        });
        let epoch = gate.lock().unwrap().epoch;
        let capture = |acquire| {
            sink.push(StreamPipelineEvent::Capture {
                acquire,
                polled_at: Instant::now(),
                desktop_id: 1,
                idle: acquire.surplus,
                reused: false,
                wait_us: 0,
                convert_us: 0,
                encode_us: 0,
                target_bps: 15_000_000,
                rate: (true, Some(0)),
            })
        };
        capture(AcquireSample { fps: 60, ..Default::default() });
        let asked = VideoPolicy { max_fps: Some(240), ..Default::default() };
        gate.lock().unwrap().set_policy(asked);
        assert_eq!(ctrl.target_fps.load(Ordering::Acquire), 240);
        // Nothing but the producer decides what is achievable.
        assert_eq!(gate.lock().unwrap().stats.target_fps, 60);
        gate.lock().unwrap().rate.target = 80_000_000;
        assert_eq!(gate.lock().unwrap().rate.effective(), 50_000_000);
        capture(AcquireSample { fps: 120, source_updates: Some(1), ..Default::default() });
        capture(AcquireSample { fps: 120, source_updates: Some(4), surplus: true, ..Default::default() });
        capture(AcquireSample { fps: 120, source_updates: Some(0), waited: true, ..Default::default() });
        let mut g = gate.lock().unwrap();
        assert_eq!((g.stats.target_fps, g.stats.captured), (120, 3));
        assert_eq!(g.format.as_ref().unwrap().fps, Some(120));
        assert_eq!((g.rate.ceiling(), g.epoch), (100_000_000, epoch));
        g.start -= LEASE;
        let w = g.window().unwrap();
        assert_eq!((w.target_fps, w.policy), (120, Some(asked)));
        assert_eq!(w.source_updates, Some(5));
        assert_eq!(g.stats.source_updates, None);
        drop(g);
        capture(AcquireSample { pointer_only: true, source_updates: Some(0), ..Default::default() });
        assert_eq!(gate.lock().unwrap().stats.source_updates, Some(0));
    }

    #[test]
    fn all_modes_preserve_client_fps_under_low_bandwidth_and_slow_encoding() {
        for (requested, ceiling) in [(60, 160_000_000), (75, 240_000_000), (120, 240_000_000)] {
            check_mode_switch(requested, ceiling);
        }
    }

    fn check_mode_switch(requested: u16, ceiling: u32) {
        use deskpane_media_win::pipeline::{AcquireSample, Cadence};
        let ctrl = Arc::new(RecoveryControl::default());
        let (frames, _rx) = mpsc::channel(8);
        let (status, _status_rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        gate.lock().unwrap().recovery = Some(ctrl.clone());
        let sink = VideoSink {
            frames,
            gate: gate.clone(),
            status,
            token: 1,
            release: None,
        };
        sink.push(StreamPipelineEvent::Started {
            stream_id: 0,
            codec: deskpane_protocol::VideoCodec::Hevc,
            tier: deskpane_media_win::EncoderTier::MediaFoundationHw,
            width: 3840,
            height: 2160,
            fps: 60,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        });
        let mut cadence = Cadence::new(60);
        for game in [false, true, false] {
            gate.lock().unwrap().set_policy(VideoPolicy {
                game,
                max_mbps: Some(12),
                max_fps: Some(requested),
                ..Default::default()
            });
            assert_eq!(ctrl.media.load(Ordering::Acquire), !game);
            assert!(ctrl.target_bps.load(Ordering::Acquire) <= 12_000_000);
            cadence.request(ctrl.target_fps.load(Ordering::Acquire));
            assert_eq!(cadence.fps(), u32::from(requested));
            sink.push(StreamPipelineEvent::Capture {
                acquire: AcquireSample { fps: cadence.fps(), ..Default::default() },
                polled_at: Instant::now(),
                desktop_id: 1,
                idle: false,
                reused: false,
                wait_us: 0,
                convert_us: 0,
                encode_us: 20_000,
                target_bps: 12_000_000,
                rate: (true, Some(0)),
            });
            let g = gate.lock().unwrap();
            assert_eq!(g.stats.target_fps, u32::from(requested));
            assert_eq!(g.rate.ceiling(), ceiling);
            assert!(g.rate.effective() <= 12_000_000);
            assert_eq!(g.stats.budget_skips, 0);
        }
    }

    #[test]
    fn desktop_control_survives_codec_loss_but_never_follows_a_desktop_switch() {
        let mut g = Gate::new(60);
        g.bind(Some(7));
        let first = g.input_epoch;
        let ack = VideoPresented {
            epoch: g.epoch,
            seq: 1,
        };
        g.sent.push_back(1);
        assert!(!g.accepts_input(first, true));
        g.ack(ack);
        g.presented.as_mut().unwrap().1 -= LEASE * 3;
        g.capture_alive -= LEASE * 3;
        assert!(g.accepts_input(first, true));
        assert!(!g.accepts_input(Some(ack.epoch), false));
        for _ in 0..12 {
            g.invalidate();
            g.bind(Some(7));
            assert!(g.accepts_input(first, true));
            assert!(!g.accepts_input(Some(g.epoch), true));
        }
        g.bind(None);
        g.ack(ack);
        assert!(!g.accepts_input(first, true));
        g.bind(Some(7));
        assert_ne!(first, g.input_epoch);
        assert!(!g.accepts_input(g.input_epoch, true));
        g.sent.push_back(2);
        g.ack(VideoPresented {
            epoch: g.epoch,
            seq: 2,
        });
        assert!(g.accepts_input(g.input_epoch, true));
        g.bind(Some(8));
        assert!(!g.accepts_input(first, true));
        assert!(!g.accepts_input(g.input_epoch, true));
    }

    #[test]
    fn retired_input_needs_a_new_token_and_a_new_presentation() {
        let mut g = Gate::new(60);
        g.bind(Some(7));
        let mut tokens = Vec::new();
        for seq in 1..=3 {
            let ack = VideoPresented { epoch: g.epoch, seq };
            g.sent.push_back(seq);
            g.ack(ack);
            let token = g.input_epoch;
            assert!(g.accepts_input(token, true));
            assert!(g.permits(Some(ack.epoch)));
            tokens.push(token);
            g.retire_input();
            g.ack(ack);
            assert!(!g.accepts_input(g.input_epoch, true), "not shown yet");
            assert!(tokens.iter().all(|t| !g.accepts_input(*t, true)));
            assert!(!g.permits(Some(ack.epoch)));
        }
    }

    #[test]
    fn pausing_a_preview_fences_readback_without_resetting_live_video() {
        let mut gate = Gate::new(60);
        let control = Arc::new(RecoveryControl::default());
        gate.recovery = Some(control.clone());
        gate.bind(Some(1));
        gate.sent.push_back(7);
        let ack = VideoPresented { epoch: gate.epoch, seq: 7 };
        gate.ack(ack);
        assert!(gate.preview_presented);
        let preview = &control.preview;
        preview.enable(Arc::new(|| true));
        let sample = |shade| crate::preview::frost_bgra(128, 80, 512, &vec![shade; 512 * 80]);
        assert!(preview.report(true).is_none());
        preview.sample(preview.begin().unwrap(), || {
            gate.pause_preview();
            assert!(!gate.preview_presented);
            assert!(gate.permits(Some(ack.epoch)));
            assert!(preview.begin().is_none());
            gate.ack(VideoPresented { seq: 8, ..ack });
            assert!(!gate.preview_presented);
            gate.ack(ack);
            assert!(gate.preview_presented);
            assert!(preview.report(true).is_none());
            sample(51)
        });
        assert!(preview.report(true).is_none());
        preview.sample(preview.begin().unwrap(), || sample(102));
        assert_eq!(preview.report(true), sample(102));
    }

    #[test]
    fn desktop_identity_never_authorizes_a_preview() {
        use deskpane_media_win::pipeline::AcquireSample;
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let (frames, _rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink {
            frames,
            status,
            gate: gate.clone(),
            token: 1,
            release: None,
        };
        let poll = |desktop_id, ordinary| {
            sink.push(StreamPipelineEvent::Capture {
                acquire: AcquireSample {
                    ordinary,
                    ..Default::default()
                },
                polled_at: Instant::now(),
                desktop_id,
                idle: true,
                reused: false,
                wait_us: 0,
                convert_us: 0,
                encode_us: 0,
                target_bps: 1,
                rate: (false, None),
            });
            gate.lock().unwrap().reported_ordinary()
        };
        assert_eq!(gate.lock().unwrap().ordinary, None);
        assert_eq!(poll(1, Some(true)), None);
        assert_eq!(poll(1, Some(false)), Some(false)); // Masked content.
        assert_eq!(poll(2, Some(false)), Some(false)); // Lock screen.
        assert_eq!(poll(1, Some(true)), None);
        gate.lock().unwrap().bind(None);
        assert_eq!(gate.lock().unwrap().ordinary, None);
        assert_eq!(poll(1, None), None); // Unknown is never a promise.
    }

    #[test]
    fn first_frame_statistics_survive_windows_and_do_not_unlock_input() {
        use deskpane_media_win::pipeline::{AcquireSample, SnapshotResult};
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let started = gate.lock().unwrap().stream_start;
        let (frames, _rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink {
            frames,
            status,
            gate: gate.clone(),
            token: 1,
            release: None,
        };
        let poll = |ms, idle, acquire| {
            sink.push(StreamPipelineEvent::Capture {
                acquire,
                polled_at: started + Duration::from_millis(ms),
                desktop_id: 7,
                idle,
                reused: false,
                wait_us: 16000,
                convert_us: 0,
                encode_us: 0,
                target_bps: 45_000_000,
                rate: (true, Some(0)),
            })
        };
        assert!(poll(
            10,
            true,
            AcquireSample {
                wait_timeout: true,
                ..Default::default()
            }
        ));
        assert!(poll(
            26,
            true,
            AcquireSample {
                pointer_only: true,
                ..Default::default()
            }
        ));
        assert!(poll(
            42,
            true,
            AcquireSample {
                missing_texture: true,
                ..Default::default()
            }
        ));
        assert!(poll(
            200,
            false,
            AcquireSample {
                wait_timeout: true,
                snapshot: SnapshotResult::Copied,
                ..Default::default()
            }
        ));
        let mut g = gate.lock().unwrap();
        assert!(!g.permits(Some(g.epoch)));
        for _ in 0..2 {
            g.start -= LEASE;
            let s = g.window().unwrap().startup.unwrap();
            assert_eq!(s.first_poll_ms, Some(10));
            assert_eq!(s.first_image_ms, Some(216));
            assert_eq!(
                (
                    s.wait_timeouts,
                    s.pointer_only,
                    s.missing_texture,
                    s.snapshot_copied
                ),
                (2, 1, 1, 1)
            );
            assert!(s.first_sent_ms.is_none());
        }
    }

    #[test]
    fn one_missing_surface_retires_video_but_preserves_confirmed_input() {
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let (frames, _rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
        let (video, input) = {
            let mut g = gate.lock().unwrap();
            g.bind(Some(7));
            let epoch = g.epoch;
            g.sent.push_back(1);
            g.ack(VideoPresented { epoch, seq: 1 });
            assert!(g.accepts_input(g.input_epoch, true));
            (epoch, g.input_epoch)
        };
        for (desktop_id, missing_texture) in [(7, true), (7, false), (8, false)] {
            assert!(sink.push(StreamPipelineEvent::Capture {
                acquire: deskpane_media_win::pipeline::AcquireSample {
                    missing_texture,
                    ..Default::default()
                },
                polled_at: Instant::now(),
                desktop_id,
                idle: missing_texture,
                reused: false,
                wait_us: 0,
                convert_us: 0,
                encode_us: 0,
                target_bps: 45_000_000,
                rate: (true, None),
            }));
            let g = gate.lock().unwrap();
            assert_ne!(g.epoch, video);
            assert_eq!(g.accepts_input(input, true), desktop_id == 7);
        }
    }

    #[tokio::test]
    async fn capture_generation_fences_a_batch_queued_frames_and_a_stalled_write() {
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
        let generation = CaptureGeneration::default();
        let push = || sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
            recovery: Default::default(),
            codec: deskpane_protocol::VideoCodec::Hevc,
            is_idr: true,
            capture_ts_us: 1,
            width: 10,
            height: 10,
            annex_b: vec![1],
        }, generation.clone()));
        assert!(push());
        let queued = rx.try_recv().unwrap();
        let epoch = queued.epoch;
        let (entered, writing) = tokio::sync::oneshot::channel();
        let active = queued.generation.clone();
        let write = tokio::spawn(async move {
            send_while_current(active.as_ref(), async {
                entered.send(()).unwrap();
                std::future::pending::<()>().await
            }).await
        });
        writing.await.unwrap();
        generation.retire();
        assert!(push());
        assert!(rx.try_recv().is_err());
        assert_eq!(gate.lock().unwrap().epoch, epoch);
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), write).await.unwrap().unwrap(), None);
        assert_eq!(send_while_current(queued.generation.as_ref(), async {
            panic!("a queued stale frame started a write");
        }).await, None::<()>);
    }

    #[test]
    fn window_queue_overflow_and_failed_send_retire_every_old_key() {
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let (tx, mut updates) = mpsc::unbounded_channel();
        let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
        {
            let mut g = gate.lock().unwrap();
            g.window_capture = Some(WindowCapture::default());
            g.window_status_tx = Some((1, tx));
        }
        let start = || sink.push(StreamPipelineEvent::Started {
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
            stream_id: 12, codec: deskpane_protocol::VideoCodec::Hevc,
            tier: deskpane_media_win::EncoderTier::Nvenc, width: 640, height: 480, fps: 60,
        });
        let push = |generation, is_idr| sink.push(StreamPipelineEvent::CapturedFrame(
            EncodedVideoFrame {
                recovery: Default::default(), codec: deskpane_protocol::VideoCodec::Hevc,
                is_idr, capture_ts_us: 1, width: 640, height: 480, annex_b: vec![1],
            }, generation,
        ));
        let complete = |frame: &Queued, sent| {
            gate.lock().unwrap().complete_window_send(
                12, frame.epoch, frame.window_generation, frame.frame.is_idr, sent,
            );
        };
        assert!(start());
        let old = sink.window_capture_generation().unwrap();
        assert!(push(old.clone(), true));
        complete(&rx.try_recv().unwrap(), true);
        assert_eq!(updates.try_recv().unwrap().2.state, VideoStreamState::Running);
        assert!(push(old.clone(), true) && push(old.clone(), false) && push(old.clone(), false));
        assert_eq!(updates.try_recv().unwrap().2.state, VideoStreamState::Starting);
        assert!(!old.current());
        assert!(!gate.lock().unwrap().window_ready);
        complete(&rx.try_recv().unwrap(), true);
        complete(&rx.try_recv().unwrap(), false);
        assert!(push(old, true));
        assert!(rx.try_recv().is_err() && updates.try_recv().is_err());

        assert!(start());
        let next = sink.window_capture_generation().unwrap();
        assert!(push(next.clone(), true));
        let failed = rx.try_recv().unwrap();
        complete(&failed, false);
        assert_eq!(updates.try_recv().unwrap().2.state, VideoStreamState::Starting);
        assert!(!next.current());
        complete(&failed, true);
        assert!(!gate.lock().unwrap().window_ready && updates.try_recv().is_err());

        assert!(start());
        assert!(push(sink.window_capture_generation().unwrap(), true));
        complete(&rx.try_recv().unwrap(), true);
        assert_eq!(updates.try_recv().unwrap().2.state, VideoStreamState::Running);
        assert!(gate.lock().unwrap().window_ready);
        assert!(start());
        assert!(!gate.lock().unwrap().window_ready);
        assert_eq!(updates.try_recv().unwrap().2.state, VideoStreamState::Starting);
    }

    #[test]
    fn full_queue_and_desktop_loss_fence_both_pending_frames_and_old_acks() {
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let (frames, mut rx) = mpsc::channel(2);
        let (status, mut control) = mpsc::unbounded_channel();
        let sink = VideoSink {
            frames,
            status,
            gate: gate.clone(),
            token: 1,
            release: None,
        };
        let push = |is_idr| {
            sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                recovery: Default::default(),
                codec: deskpane_protocol::VideoCodec::Hevc,
                is_idr,
                capture_ts_us: 1,
                width: 10,
                height: 10,
                annex_b: vec![1],
            }))
        };
        assert!(push(true) && push(false) && push(false));
        let old = rx.try_recv().unwrap();
        let old_ack = VideoPresented {
            epoch: old.epoch,
            seq: old.seq,
        };
        assert_eq!(
            control.try_recv().unwrap().1.state,
            VideoStreamState::Starting
        );
        assert!(push(false) && push(true));
        let stale = rx.try_recv().unwrap();
        let fresh = rx.try_recv().unwrap();
        assert_ne!(fresh.epoch, stale.epoch);
        assert_eq!(fresh.seq, 5);
        assert!(fresh.frame.is_idr);
        let ack = VideoPresented {
            epoch: fresh.epoch,
            seq: fresh.seq,
        };
        {
            let mut g = gate.lock().unwrap();
            assert_eq!(
                (g.stats.encoded, g.stats.queue_full, g.stats.skipped),
                (5, 1, 1)
            );
            g.sent.push_back(fresh.seq);
            g.ack(old_ack);
            assert!(!g.permits(Some(ack.epoch)));
            g.ack(ack);
            assert!(g.permits(Some(ack.epoch)));
            assert!(!g.permits(None));
            assert!(!g.permits(Some(old.epoch)));
            g.start -= Duration::from_secs(2);
            assert_eq!(g.window().unwrap().queue_full, 1);
            assert_eq!(g.stats.encoded, 0);
        }
        assert!(sink.push(StreamPipelineEvent::SecureDesktopProtected {
            stream_id: 0,
            reason: "test".into()
        }));
        let mut g = gate.lock().unwrap();
        g.ack(ack);
        assert!(!g.permits(Some(ack.epoch)));
        assert!(g.sent.is_empty());
        assert_eq!(
            control.try_recv().unwrap().1.state,
            VideoStreamState::SecureDesktopProtected
        );
    }

    #[test]
    fn window_unavailable_maps_to_error_not_secure_desktop_and_preserves_reason() {
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let (frames, _rx) = mpsc::channel(2);
        let (status, _control) = mpsc::unbounded_channel();
        let (tx, mut updates) = mpsc::unbounded_channel();
        let sink = VideoSink { frames, status, gate: gate.clone(), token: 1, release: None };
        {
            let mut g = gate.lock().unwrap();
            g.window_capture = Some(WindowCapture::default());
            g.window_status_tx = Some((1, tx));
        }
        assert!(sink.push(StreamPipelineEvent::WindowUnavailable {
            stream_id: 12,
            reason: "deskpane:app_capture_failed".into(),
        }));
        let (_, _, update) = updates.try_recv().unwrap();
        assert_eq!(update.state, VideoStreamState::Error);
        assert_ne!(update.state, VideoStreamState::SecureDesktopProtected);
        assert_eq!(update.reason.as_deref(), Some("deskpane:app_capture_failed"));
    }

    #[test]
    fn window_unavailable_warnings_throttle_repeats_but_log_changes() {
        use std::collections::HashMap;
        let mut last: HashMap<String, std::time::Instant> = HashMap::new();
        let t0 = std::time::Instant::now();
        let cooldown = std::time::Duration::from_secs(5);
        assert!(window_unavailable_should_log(&mut last, "deskpane:app_capture_failed", t0, cooldown));
        assert!(!window_unavailable_should_log(&mut last, "deskpane:app_capture_failed", t0 + std::time::Duration::from_millis(250), cooldown));
        // A different reason logs immediately; the first logs again after cooldown.
        assert!(window_unavailable_should_log(&mut last, "deskpane:app_window_protected", t0 + std::time::Duration::from_millis(250), cooldown));
        assert!(window_unavailable_should_log(&mut last, "deskpane:app_capture_failed", t0 + cooldown, cooldown));
        // Sustained distinct reasons stay bounded.
        for i in 0..200 {
            window_unavailable_should_log(&mut last, &format!("reason-{i}"), t0, cooldown);
        }
        assert!(last.len() <= 64, "history grew unbounded: {}", last.len());
    }

    #[test]
    fn trailing_peak_expires_but_preserves_frame_identity() {
        let mut g = Gate::new(60);
        let at = Instant::now();
        g.sent_bytes(at, 1, 100);
        g.sent_bytes(at + Duration::from_millis(99), 2, 200);
        g.sent_bytes(at + Duration::from_millis(100), 3, 50);
        assert_eq!((g.stats.peak_100ms_bytes, g.burst_bytes), (300, 250));
        assert_eq!(
            (g.stats.bytes, g.stats.peak_bytes, g.stats.peak_seq),
            (350, 200, 2)
        );
    }

    #[test]
    fn a_late_presentation_is_ordered_by_sent_history_even_after_a_long_gap() {
        for end in [32_768_u32, 32_769, 32_770, 65_536, 65_537, 65_538] {
            let mut g = Gate::new(60);
            g.bind(Some(1));
            let epoch = g.epoch;
            let ack = |seq| VideoPresented { epoch, seq };
            g.record_sent(1);
            g.ack(ack(1));
            let token = g.input_epoch;
            g.presented.as_mut().unwrap().1 -= LEASE;
            for n in 2..=end {
                g.record_sent(n as u16);
            }
            let seq = end as u16;
            g.ack(VideoPresented { epoch: epoch.wrapping_add(1), seq });
            g.ack(ack(seq.wrapping_add(1)));
            assert!(!g.permits(Some(epoch)));
            assert!(g.accepts_input(token, true));
            g.ack(ack(seq));
            assert_eq!(g.presented.unwrap().0, seq, "submission {end}");
            assert!(g.permits(Some(epoch)));
            g.presented.as_mut().unwrap().1 -= LEASE;
            g.ack(ack(seq.wrapping_sub(1)));
            assert!(!g.permits(Some(epoch)));
            g.ack(ack(seq));
            assert!(g.permits(Some(epoch)));
            g.retire_input();
            g.ack(ack(seq));
            assert!(!g.accepts_input(token, true) && !g.permits(Some(epoch)));
        }
    }

    #[test]
    fn a_real_post_wrap_presentation_may_lag_the_latest_send() {
        // The wire identifies only epoch and sequence. The client must
        // suppress expired receipts, since a real new 1 can also arrive
        // while the producer has already sent 2, 13 or even 256.
        for end in [32_769_u32, 65_536, 65_537, 65_538, 65_549, 65_792, 65_793] {
            let mut g = Gate::new(60);
            let ack = VideoPresented { epoch: g.epoch, seq: 1 };
            g.record_sent(1);
            g.ack(ack);
            g.presented.as_mut().unwrap().1 -= LEASE;
            for n in 2..=end {
                g.record_sent(n as u16);
            }
            assert!(!g.permits(Some(g.epoch)));
            g.ack(VideoPresented { epoch: g.epoch.wrapping_add(1), ..ack });
            assert!(!g.permits(Some(g.epoch)));
            g.ack(ack);
            assert_eq!(g.permits(Some(g.epoch)), (65_537..=65_792).contains(&end), "send {end}");
            g.presented.as_mut().unwrap().1 -= LEASE;
            g.ack(ack);
            assert_eq!(g.permits(Some(g.epoch)), end == 65_537, "only the latest can renew");
            g.ack(VideoPresented { seq: end as u16, ..ack });
            assert!(g.permits(Some(g.epoch)));
        }
    }

    #[test]
    fn unchanged_visible_screen_renews_but_stalled_updates_expire() {
        let mut g = Gate::new(60);
        g.sent.push_back(65535);
        let ack = VideoPresented {
            epoch: g.epoch,
            seq: 65535,
        };
        for _ in 0..20 {
            g.ack(ack);
            assert!(g.permits(Some(g.epoch)));
        }
        g.sent.push_back(0);
        g.presented.as_mut().unwrap().1 -= LEASE;
        g.ack(ack);
        assert!(!g.permits(Some(g.epoch)));
        g.ack(VideoPresented {
            epoch: g.epoch,
            seq: 0,
        });
        assert!(g.permits(Some(g.epoch)));
        g.capture_alive -= LEASE;
        assert!(!g.permits(Some(g.epoch)));
    }

    #[test]
    fn office_chroma_444_follows_scene_and_reports_fallback_reasons() {
        let (frames, _rx) = mpsc::channel(4);
        let (status_tx, mut status_rx) = mpsc::unbounded_channel();
        let ctrl = Arc::new(RecoveryControl::default());
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        {
            let mut g = gate.lock().unwrap();
            g.recovery = Some(ctrl.clone());
            g.status_notify = Some((1, status_tx.clone()));
            // Office mode with 4:4:4 requested sets want_chroma_444 = true.
            g.set_policy(VideoPolicy {
                game: false,
                office_chroma_444: true,
                ..Default::default()
            });
            assert!(ctrl.want_chroma_444.load(Ordering::Acquire));
        }
        let sink = VideoSink {
            frames,
            gate: gate.clone(),
            status: status_tx,
            token: 1,
            release: None,
        };
        let diagnostics = |format: &str| StreamPipelineEvent::EncoderDiagnostics {
            stream_id: 0,
            diagnostics: deskpane_protocol::VideoEncoderDiagnostics {
                backend: Some("NVENC".into()),
                preference: "auto".into(),
                pixel_format: format.into(),
                fallback_used: false,
                recovery_retry_used: false,
                last_failure: None,
                attempts: vec![],
            },
        };
        assert!(sink.push(diagnostics("ayuv")));
        // Pipeline reports active 4:4:4 then Started.
        assert!(sink.push(StreamPipelineEvent::Chroma {
            stream_id: 0,
            chroma: VideoChroma::Yuv444,
            reason: None,
        }));
        assert!(sink.push(StreamPipelineEvent::Started {
            stream_id: 0,
            codec: deskpane_protocol::VideoCodec::Hevc,
            tier: deskpane_media_win::EncoderTier::Nvenc,
            width: 2560,
            height: 1440,
            fps: 60,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        }));
        let epoch_444 = {
            let g = gate.lock().unwrap();
            let fmt = g.format.as_ref().unwrap();
            assert_eq!(fmt.encoder_diagnostics.as_ref().unwrap().pixel_format, "ayuv");
            assert_eq!(fmt.chroma, Some(VideoChroma::Yuv444));
            assert_eq!(fmt.chroma_reason, None);
            g.epoch
        };

        // Entering Game mode immediately clears want_chroma_444 and, once pipeline
        // switches to 4:2:0, invalidates the old epoch and reports deskpane:chroma_game_mode.
        {
            let mut g = gate.lock().unwrap();
            let mut game_policy = g.policy;
            game_policy.game = true;
            g.set_policy(game_policy);
            assert!(!ctrl.want_chroma_444.load(Ordering::Acquire));
        }
        assert!(sink.push(diagnostics("nv12")));
        assert!(sink.push(StreamPipelineEvent::Chroma {
            stream_id: 0,
            chroma: VideoChroma::Yuv420,
            reason: None,
        }));
        {
            let g = gate.lock().unwrap();
            assert_ne!(g.epoch, epoch_444);
            let fmt = g.format.as_ref().unwrap();
            assert_eq!(fmt.chroma, Some(VideoChroma::Yuv420));
            assert_eq!(fmt.chroma_reason.as_deref(), Some("deskpane:chroma_game_mode"));
        }

        // Returning to Office when the encoder fails 4:4:4 reports the pipeline fallback reason.
        {
            let mut g = gate.lock().unwrap();
            let mut office_policy = g.policy;
            office_policy.game = false;
            g.set_policy(office_policy);
            assert!(ctrl.want_chroma_444.load(Ordering::Acquire));
        }
        assert!(sink.push(StreamPipelineEvent::Chroma {
            stream_id: 0,
            chroma: VideoChroma::Yuv420,
            reason: Some("deskpane:chroma_encoder_unsupported".into()),
        }));
        let last_status = std::iter::from_fn(|| status_rx.try_recv().ok())
            .last()
            .unwrap()
            .1;
        assert_eq!(last_status.encoder_diagnostics.as_ref().unwrap().pixel_format, "nv12");
        assert_eq!(last_status.chroma, Some(VideoChroma::Yuv420));
        assert_eq!(
            last_status.chroma_reason.as_deref(),
            Some("deskpane:chroma_encoder_unsupported")
        );
    }

    #[test]
    fn auto_mode_uses_recommended_start_and_preserves_measured_rate_across_format_changes() {
        let gate = Arc::new(Mutex::new(Gate::new(60)));
        let (tx, _rx) = mpsc::channel(4);
        let (status_tx, _status_rx) = mpsc::unbounded_channel();
        let token = gate.lock().unwrap().epoch;
        {
            let mut g = gate.lock().unwrap();
            g.rate = rate::Rate::new(START_BPS, 2);
        }
        let sink = VideoSink {
            frames: tx,
            gate: gate.clone(),
            status: status_tx,
            token,
            release: None,
        };
        // 4K60 HEVC 4:2:0 starts at the formula recommendation (75 Mbps), not hardcoded 45 Mbps.
        assert!(sink.push(StreamPipelineEvent::Started {
            stream_id: 0,
            codec: deskpane_protocol::VideoCodec::Hevc,
            tier: deskpane_media_win::EncoderTier::Nvenc,
            width: 3840,
            height: 2160,
            fps: 60,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        }));
        {
            let mut g = gate.lock().unwrap();
            assert_eq!(g.rate.effective(), 75_000_000);
            assert_eq!(g.rate.ceiling(), 160_000_000);

            // Simulate congestion settling the measured link estimate at 20 Mbps.
            g.rate.target = 20_000_000;
            assert_eq!(g.rate.effective(), 20_000_000);

            // Mid-stream FPS change (60 -> 120) must NOT raise the measured 20 Mbps target.
            g.set_policy(VideoPolicy {
                game: true,
                max_mbps: None,
                max_fps: Some(120),
                start_mbps: None,
                office_chroma_444: false,
            });
            g.follow_fps(120);
            assert_eq!(g.rate.effective(), 20_000_000);
            assert_eq!(g.rate.ceiling(), 240_000_000);

            // Switching Office 4:4:4 <-> Game must NOT raise the measured 20 Mbps target.
            g.set_policy(VideoPolicy {
                game: false,
                max_mbps: None,
                max_fps: Some(120),
                start_mbps: None,
                office_chroma_444: true,
            });
            assert_eq!(g.rate.effective(), 20_000_000);
        }
        // Chroma switch and codec fallback (HEVC -> H.264) must NOT raise 20 Mbps.
        assert!(sink.push(StreamPipelineEvent::Chroma {
            stream_id: 0,
            chroma: VideoChroma::Yuv444,
            reason: None,
        }));
        assert!(sink.push(StreamPipelineEvent::Started {
            stream_id: 0,
            codec: deskpane_protocol::VideoCodec::H264,
            tier: deskpane_media_win::EncoderTier::Nvenc,
            width: 3840,
            height: 2160,
            fps: 120,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        }));
        assert_eq!(gate.lock().unwrap().rate.effective(), 20_000_000);

        // Simulate a fast link climbing to 160 Mbps: FPS, chroma, or codec changes
        // must NOT drop it back down to the formula starting bitrate.
        {
            let mut g = gate.lock().unwrap();
            g.rate.target = 160_000_000;
            g.set_policy(VideoPolicy {
                game: true,
                max_mbps: None,
                max_fps: Some(60),
                start_mbps: None,
                office_chroma_444: false,
            });
            g.follow_fps(60);
            assert_eq!(g.rate.effective(), 160_000_000);
        }
        assert!(sink.push(StreamPipelineEvent::Chroma {
            stream_id: 0,
            chroma: VideoChroma::Yuv420,
            reason: None,
        }));
        assert!(sink.push(StreamPipelineEvent::Started {
            stream_id: 0,
            codec: deskpane_protocol::VideoCodec::Hevc,
            tier: deskpane_media_win::EncoderTier::Nvenc,
            width: 3840,
            height: 2160,
            fps: 60,
            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        }));
        assert_eq!(gate.lock().unwrap().rate.effective(), 160_000_000);

        // An explicit user adjustment to start_mbps DOES apply immediately without capping.
        {
            let mut g = gate.lock().unwrap();
            g.set_policy(VideoPolicy {
                game: true,
                max_mbps: None,
                max_fps: Some(60),
                start_mbps: Some(100),
                office_chroma_444: false,
            });
            assert_eq!(g.rate.effective(), 100_000_000);
            g.rate.target = 140_000_000;
            assert_eq!(g.rate.effective(), 140_000_000);

            // Re-sending the same start_mbps alongside an FPS change keeps 140 Mbps.
            g.set_policy(VideoPolicy {
                game: true,
                max_mbps: None,
                max_fps: Some(120),
                start_mbps: Some(100),
                office_chroma_444: false,
            });
            assert_eq!(g.rate.effective(), 140_000_000);

            // Switching to a manual cap enforces that cap strictly.
            g.set_policy(VideoPolicy {
                game: true,
                max_mbps: Some(30),
                max_fps: Some(120),
                start_mbps: None,
                office_chroma_444: false,
            });
            assert_eq!(g.rate.effective(), 30 * 950_000);

            // Clearing the manual cap resumes without imposing a cap or resetting target.
            g.set_policy(VideoPolicy {
                game: true,
                max_mbps: None,
                max_fps: Some(120),
                start_mbps: None,
                office_chroma_444: false,
            });
            assert_eq!(g.rate.effective(), 140_000_000);
        }
    }

    #[test]
    fn resolution_changes_preserve_the_measured_rate_within_the_codec_ceiling() {
        let open = |measured: u32| {
            let gate = Arc::new(Mutex::new(Gate::new(60)));
            let (frames, frames_rx) = mpsc::channel(4);
            let (status, status_rx) = mpsc::unbounded_channel();
            let token = {
                let mut g = gate.lock().unwrap();
                g.rate = rate::Rate::new(START_BPS, 2);
                g.epoch
            };
            let sink = VideoSink { frames, gate: gate.clone(), status, token, release: None };
            let resize = move |width, height| {
                let _open = (&frames_rx, &status_rx);
                assert!(sink.push(StreamPipelineEvent::Started {
                    stream_id: 0,
                    codec: deskpane_protocol::VideoCodec::Hevc,
                    tier: deskpane_media_win::EncoderTier::Nvenc,
                    width,
                    height,
                    fps: 60,
                    cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                }));
                let g = sink.gate.lock().unwrap();
                (g.rate.effective(), g.rate.ceiling())
            };
            assert_eq!(resize(1920, 1080).0, 20_000_000);
            gate.lock().unwrap().rate.target = measured;
            resize
        };

        // A narrow link keeps its estimate at every size, up and down.
        let resize = open(12_000_000);
        for (width, height) in [(3840, 2160), (2560, 1440), (1920, 1080), (3840, 2160)] {
            assert_eq!(resize(width, height).0, 12_000_000, "{width}x{height}");
        }

        // A fast link only gives up what the smaller format cannot use. It never
        // falls back to the starting value or jumps up to the one of a larger size.
        let resize = open(45_000_000);
        assert_eq!(resize(3840, 2160).0, 45_000_000);
        let (rate, ceiling) = resize(1280, 720);
        assert_eq!(rate, ceiling.min(45_000_000));
        assert!(rate > 9_000_000, "started over at {rate}");
        assert_eq!(resize(3840, 2160).0, rate);
    }
}
