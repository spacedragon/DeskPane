//! Local monotonic timings only. Metal times are differenced only against Metal times.
use deskpane_i18n as tr;
use crate::bridge::{DecoderMetrics, NativeBridge, display::SurfaceEvent};
use crate::model::frame_rate::{DecoderLimit, DecoderSample, FrameRate, HostLimits};
use crate::sync::{AvSyncEngine, AvSyncSnapshot};
use crate::transport::NetworkVideoMetrics;
use deskpane_protocol::{HostWindow, VideoHealth, VideoPresented};
use parking_lot::Mutex;
use serde_json::json;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Display {
    last: Option<(VideoPresented, f64, Instant)>,
    embedded_cursor: bool,
    presentation_delayed: bool,
    picked: Option<u16>,
    drawn: Option<VideoPresented>,
    // The decoder can keep replacing the selected picture while rendering
    // is paused, even through a complete cycle of the wire sequence.
    selection: u64,
    submitted: Option<(VideoPresented, u64)>,
    submitted_order: u64,
    presented_order: u64,
    picks: u32,
    replaced: u32,
    draws: u32,
    first_presented: Option<(Instant, VideoPresented)>,
    submits: u32,
    shown: u32,
    max_ms: f64,
    peak_seq: u16,
    long: u32,
    recovering: Option<Instant>,
    repaired: Option<(u32, u16, u64)>,
}

/// The renderer can retain a trace across redraws. Bind it to its first
/// submission, never to whichever picture is current when the callback runs.
struct Submission {
    frame: VideoPresented,
    tag: u64,
    selection: u64,
    order: OnceLock<u64>,
}

impl Submission {
    fn new(frame: VideoPresented, tag: u64) -> Self {
        Self { frame, tag, selection: 0, order: OnceLock::new() }
    }
}

/// One remote window during one uninterrupted period of focus. The registration
/// follows the selected buffer, but only a presentation can change the cursor.
#[derive(Default)]
pub(super) struct WindowPresentation {
    epoch: Option<u32>,
    display: Arc<Mutex<Display>>,
    surface: Option<Arc<crate::bridge::WindowSurface>>,
}

impl WindowPresentation {
    pub fn clear(&mut self) {
        if self.epoch.is_some() {
            *self = Self::default();
        }
    }

    pub fn select(&mut self, id: usize, tag: u64, wake: &async_channel::Sender<()>) {
        if !cfg!(any(target_os = "macos", windows, test)) {
            return;
        }
        let frame = VideoPresented { epoch: (tag >> 16) as u32, seq: tag as u16 };
        if self.epoch != Some(frame.epoch) {
            self.clear();
            self.epoch = Some(frame.epoch);
        }
        let submission = Submission::new(frame, tag);
        let display = Arc::downgrade(&self.display);
        let wake = wake.clone();
        self.surface = Some(crate::bridge::WindowSurface::watch(id, Arc::new(move |event| {
            if let Some(display) = display.upgrade() {
                display.lock().surface_event(&submission, event, &wake);
            }
        })));
    }

    pub fn embedded(&self, remote_epoch: Option<u32>) -> bool {
        remote_epoch.is_some() && remote_epoch == self.epoch && self.display.lock().embedded_cursor
    }
}

impl Display {
    fn desktop_submission(&self, frame: VideoPresented, tag: u64) -> Submission {
        Submission { selection: self.selection, ..Submission::new(frame, tag) }
    }

    fn pick(&mut self, seq: u16) {
        self.selection += 1;
        if self.picked.replace(seq).is_some() {
            self.replaced += 1;
        }
        self.picks += 1;
    }

    fn draw(&mut self, frame: VideoPresented) {
        if self.picked == Some(frame.seq) {
            self.picked = None;
        }
        if self.drawn.replace(frame) != Some(frame) {
            self.draws += 1;
        }
    }

    fn commit(&mut self, submission: &Submission) -> u64 {
        let picture = (submission.frame, submission.selection);
        if self.submitted.replace(picture) != Some(picture) {
            self.submits += 1;
            self.submitted_order += 1;
        }
        self.submitted_order
    }

    /// Only a new displayed frame advances recovery and A/V sync. Showing the
    /// same still picture again can re-confirm its cursor after a focus change.
    fn surface_event(
        &mut self, submission: &Submission, event: SurfaceEvent,
        wake: &async_channel::Sender<()>,
    ) -> Option<f64> {
        let previous = (self.embedded_cursor, self.presentation_delayed);
        let shown = match event {
            SurfaceEvent::Committed => {
                submission.order.get_or_init(|| self.commit(submission));
                return None;
            }
            #[cfg(windows)]
            SurfaceEvent::Unconfirmed | SurfaceEvent::Delayed => {
                if submission.order.get().is_none_or(|&order| order < self.submitted_order) {
                    return None;
                }
                self.presentation_delayed |= matches!(event, SurfaceEvent::Delayed);
                self.embedded_cursor = false;
                None
            }
            SurfaceEvent::Presented(time) => {
                self.present_tag(submission, time).then_some(time)
            }
        };
        if previous != (self.embedded_cursor, self.presentation_delayed) {
            // Still images may never get another decoder notification.
            let _ = wake.try_send(());
        }
        shown
    }

    #[cfg(test)]
    fn presented(&mut self, frame: VideoPresented, time: f64) {
        self.present_tag(&self.desktop_submission(frame, 0), time);
    }

    fn present_tag(&mut self, submission: &Submission, time: f64) -> bool {
        if !time.is_finite() || time <= 0.0 {
            return false;
        }
        let frame = submission.frame;
        if self.last.is_some_and(|(prev, stamp, _)| time <= stamp || prev.epoch != frame.epoch) {
            return false;
        }
        // A Metal presented handler may run before the commit notification.
        // A matched presentation itself also proves submission.
        let order = *submission.order.get_or_init(|| self.commit(submission));
        let embedded = submission.tag & crate::transport::media::EMBEDDED_CURSOR_TAG != 0;
        if let Some((prev, stamp, _)) = self.last {
            if order < self.presented_order {
                return false;
            }
            if order == self.presented_order {
                if prev == frame {
                    self.presentation_delayed = false;
                    self.embedded_cursor = embedded;
                }
                return false;
            }
            let gap = (time - stamp) * 1000.;
            if gap > 1000. / 30. {
                self.long += 1;
            }
            if gap > self.max_ms {
                self.max_ms = gap;
                self.peak_seq = frame.seq;
            }
        }
        let at = Instant::now();
        self.first_presented.get_or_insert((at, frame));
        self.last = Some((frame, time, at));
        self.presented_order = order;
        self.presentation_delayed = false;
        self.embedded_cursor = embedded;
        self.shown += 1;
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VideoAction {
    Stop,
    Start,
}

// These states are independent of keyboard focus. A partially visible window
// still draws, even when another application owns the keyboard.
#[derive(Default)]
pub(super) struct Visibility {
    hidden: bool,
    stopping: bool,
}

impl Visibility {
    pub fn suspended(&self) -> bool {
        self.hidden || self.stopping
    }

    pub fn change(&mut self, visible: bool, active: bool) -> Option<VideoAction> {
        if visible != self.hidden {
            return None;
        }
        self.hidden = !visible;
        if !active || self.stopping {
            return None;
        }
        if visible {
            Some(VideoAction::Start)
        } else {
            self.stopping = true;
            Some(VideoAction::Stop)
        }
    }

    // StopStream and its explicit reply share FIFO control ordering with
    // VideoHealth. Never let pre-stop announcements authorize a new surface.
    pub fn stopped(&mut self) -> Option<VideoAction> {
        (std::mem::take(&mut self.stopping) && !self.hidden).then_some(VideoAction::Start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Rebuild {
    AccessDenied,
    DesktopChangedOrUnavailable,
    DesktopAccess,
    DuplicationLost,
    CaptureBackend,
    Resize,
    FirstImageTimeout,
    EncoderOutputTimeout,
    KeyframeTimeout,
    Other,
}

// The installed host sends diagnostic strings. Only persist known categories,
// never the original text (which may contain device or user details).
impl Rebuild {
    pub fn classify(reason: &str) -> Self {
        match reason {
            "display resized" => Self::Resize,
            "desktop changed during encode" => Self::DesktopChangedOrUnavailable,
            "no first image after desktop bind" => Self::FirstImageTimeout,
            "new desktop image produced no encoded output" => Self::EncoderOutputTimeout,
            "encoder did not produce requested keyframe" => Self::KeyframeTimeout,
            r if r.contains("E_ACCESSDENIED")
                || r.contains("0x80070005")
                || r.starts_with("secure desktop (") =>
            {
                Self::AccessDenied
            }
            r if r.contains("input desktop changed or unavailable") => {
                Self::DesktopChangedOrUnavailable
            }
            r if r.starts_with("OpenInputDesktop:")
                || r.starts_with("SetThreadDesktop:")
                || r.starts_with("desktop identity unavailable:") =>
            {
                Self::DesktopAccess
            }
            r if r.contains("desktop duplication access lost") => Self::DuplicationLost,
            r if r.starts_with("GPU/Win32 capture failure:")
                || r.starts_with("DuplicateOutput failed:")
                || r.starts_with("DXGI display unavailable:") =>
            {
                Self::CaptureBackend
            }
            _ => Self::Other,
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::AccessDenied | Self::DesktopAccess | Self::DesktopChangedOrUnavailable => {
                tr::desktop_changed()
            }
            Self::FirstImageTimeout => tr::first_frame(),
            Self::KeyframeTimeout | Self::EncoderOutputTimeout => tr::encode_timeout(),
            _ => tr::restoring_video(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Request {
    Gap(u32),
    Decoder,
    Watchdog,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameRates {
    pub source: Option<f64>,
    pub sent: Option<f64>,
    pub decoded: f64,
    pub presented: Option<f64>,
}

/// Which counters can describe the interval since the last sample?
#[derive(Clone, Copy, PartialEq, Eq)]
enum DecoderWindow {
    Reset,
    QueueOnly,
    Steady,
}

pub(super) struct Stream {
    pub visibility: Visibility,
    pub video_draw: crate::sync::video_draw::VideoDraw,
    rebuilding: Option<Rebuild>,
    capture_blocked: bool,
    last_rebuild: Option<Rebuild>,
    rebuilds: u64,
    restored: u64,
    by_cause: [u64; 3],
    last_request: Option<Instant>,
    pub health: Option<(VideoHealth, Instant)>,
    pub rejected: Option<u32>,
    pub metrics: NetworkVideoMetrics,
    pub legacy: bool,
    pub desktop_input: bool,
    pub hevc_recovery: bool,
    pub adaptive_encoding: bool,
    pub adaptive_encoding_steps: bool,
    pub desktop_size: Option<(u32, u32)>,
    pub holding: bool,
    pub stats: crate::model::stats_overlay::StatsSnapshot,
    pub frame_rates: Option<FrameRates>,
    metrics_at: Option<Instant>,
    pub requests: u64,
    pub handoff_us: u64,
    pub input_peak: u64,
    pub last_decode: Option<u16>,
    picked_at: Option<Instant>,
    waiting: Option<Instant>,
    behind: Option<(u64, Instant)>,
    pub decoder_limit: DecoderLimit,
    pub waiting_for_display: bool,
    pub pending_audio: bool,
    pub start_fps: Option<u32>,
    target: Option<(u32, u32)>,
    display: Arc<Mutex<Display>>,
    start: Instant,
    request_at: Option<Instant>,
    request_number: u32,
    written: Option<(Instant, Instant, u64)>,
    suspended_at: Option<Instant>,
    first_key: Option<(u32, u16, Instant)>,
    pub first_decode: Option<Instant>,
    pub setup_ms: Option<u64>,
    window: Instant,
    host: Option<HostWindow>,
    counters: (u64, u64, u64, DecoderMetrics),
    decoder_window: DecoderWindow,
    decoder_sample: Option<DecoderSample>,
    log: Option<mpsc::SyncSender<String>>,
}

impl Default for Stream {
    fn default() -> Self {
        Self {
            visibility: Default::default(),
            video_draw: Default::default(),
            rebuilding: None,
            capture_blocked: false,
            last_rebuild: None,
            rebuilds: 0,
            restored: 0,
            by_cause: [0; 3],
            last_request: None,
            health: None,
            rejected: None,
            metrics: Default::default(),
            legacy: false,
            desktop_input: false,
            hevc_recovery: false,
            adaptive_encoding: false,
            adaptive_encoding_steps: false,
            desktop_size: None,
            holding: false,
            stats: Default::default(),
            frame_rates: None,
            metrics_at: None,
            requests: 0,
            handoff_us: 0,
            input_peak: 0,
            last_decode: None,
            picked_at: None,
            waiting: None,
            behind: None,
            decoder_limit: Default::default(),
            waiting_for_display: false,
            pending_audio: false,
            start_fps: None,
            target: None,
            display: Default::default(),
            start: Instant::now(),
            request_at: None,
            request_number: 0,
            written: None,
            suspended_at: None,
            first_key: None,
            first_decode: None,
            setup_ms: None,
            window: Instant::now(),
            host: None,
            counters: Default::default(),
            decoder_window: DecoderWindow::Reset,
            decoder_sample: None,
            log: None,
        }
    }
}

impl Stream {
    pub fn start(&mut self, submitted: u64, received: u64, dropped: u64, waiting_for_display: bool) {
        // A new viewer must report its own refresh rate even if the last one
        // was hidden and never sent another visibility event before closing.
        *self = Self {
            waiting_for_display,
            legacy: self.legacy,
            desktop_input: self.desktop_input,
            hevc_recovery: self.hevc_recovery,
            adaptive_encoding: self.adaptive_encoding,
            adaptive_encoding_steps: self.adaptive_encoding_steps,
            visibility: Visibility {
                hidden: self.visibility.hidden,
                stopping: false,
            },
            log: log_writer("Streams", "stream-", 4),
            counters: (submitted, received, dropped, DecoderMetrics::default()),
            decoder_window: DecoderWindow::Reset,
            decoder_sample: None,
            ..Default::default()
        };
    }

    fn reset_decoder_window(&mut self) {
        self.decoder_limit.interrupt();
        self.decoder_window = DecoderWindow::Reset;
        self.decoder_sample = None;
    }

    fn repair_decoder_window(&mut self) {
        // VideoGap and Running can both follow a full queue. The native
        // refusal counter keeps advancing through IDR repair, even though
        // discarding old pictures invalidates the throughput comparison.
        self.decoder_limit.interrupt_throughput();
        if self.decoder_window != DecoderWindow::Reset {
            self.decoder_window = DecoderWindow::QueueOnly;
        }
        self.decoder_sample = None;
    }

    fn reset_rates(&mut self) {
        self.start_fps = None;
        self.target = None;
        self.frame_rates = None;
        self.host = None;
        self.stats = Default::default();
        self.reset_decoder_window();
    }

    pub fn set_visible(&mut self, visible: bool, active: bool) -> Option<VideoAction> {
        self.visibility.change(visible, active && !self.waiting_for_display)
    }

    pub fn prepare_start_fps(&mut self, hz: u32, rate: FrameRate, limits: HostLimits) -> Option<u32> {
        if self.waiting_for_display || self.visibility.suspended() {
            return None;
        }
        let requested = limits.start_fps(rate.on(hz));
        self.decoder_limit.target(requested);
        let fps = limits.start_fps(self.decoder_limit.current(requested));
        self.begin_video_request(fps);
        Some(fps)
    }

    fn begin_video_request(&mut self, fps: u32) {
        self.reset_rates();
        self.start_fps = Some(fps);
        self.request_number += 1;
        self.request_at = Some(Instant::now());
        self.written = None;
        self.suspended_at = None;
        self.first_key = None;
        self.first_decode = None;
        self.display.lock().first_presented = None;
    }

    pub fn note_suspension(&mut self) {
        self.reset_decoder_window();
        self.suspended_at.get_or_insert_with(Instant::now);
    }

    pub fn request_written(&mut self, started: Instant, written: Instant, connect_ms: u64) {
        if self.request_at.is_some_and(|at| started >= at) && written >= started {
            self.written = Some((started, written, connect_ms));
        }
    }

    pub fn update_metrics(&mut self, metrics: NetworkVideoMetrics) {
        if let Some(key) = metrics.first_key
            && self.request_at.is_some_and(|at| key.2 >= at)
            && self.health.is_some_and(|(h, _)| h.epoch == key.0)
        {
            self.first_key.get_or_insert(key);
        }
        self.metrics_at = Some(Instant::now());
        self.metrics = metrics;
    }

    pub fn target_fps(&self) -> Option<u32> {
        self.target.map(|(fps, _)| fps)
    }

    /// Consumes the latest clean unified decoder throughput sample, if any.
    pub fn take_decoder_load(&mut self) -> Option<DecoderSample> {
        self.decoder_sample.take()
    }

    pub fn received_mbps(&self) -> Option<f64> {
        // Receiver samples every 500 ms. Do not show its startup default or
        // leave an old rate on screen when the receiver stops reporting.
        self.metrics_at
            .filter(|at| !self.visibility.suspended() && at.elapsed() < Duration::from_secs(2))
            .map(|_| self.metrics.bitrate_mbps)
    }

    pub fn same_desktop(&self, active: Option<u32>, next: Option<u32>) -> bool {
        self.desktop_input && active.is_some() && active == next && !self.visibility.suspended()
    }

    /// Counts the picture of `sequence` as drawn, for tests without a window.
    #[cfg(all(test, target_os = "macos"))]
    pub fn draw_without_window(&mut self, sequence: u64) {
        let frame = VideoPresented { epoch: (sequence >> 16) as u32, seq: sequence as u16 };
        let now = crate::bridge::NativeBridge::mach_now_ns() as f64 / 1e9;
        if Some(frame.epoch) == self.epoch() {
            let mut display = self.display.lock();
            let submission = display.desktop_submission(frame, sequence);
            display.present_tag(&submission, now);
        }
    }

    pub fn input_token(&self, ack: VideoPresented) -> Option<u32> {
        if self.desktop_input {
            self.health
                .filter(|(h, _)| h.epoch == ack.epoch)?
                .0
                .input_epoch
        } else {
            Some(ack.epoch)
        }
    }

    /// Only a negotiated, exact coding size shares the desktop's
    /// geometry. Never stretch an unrelated frame during a display change.
    pub fn display_size(&self, decoded: (u32, u32)) -> (u32, u32) {
        self.desktop_size.filter(|&(w, h)| {
            let half = decoded.0.checked_mul(2) == Some(w) && decoded.1.checked_mul(2) == Some(h);
            self.adaptive_encoding && (half || self.adaptive_encoding_steps
                && [1080, 1440].into_iter().any(|short| {
                    deskpane_protocol::messages::coding_step((w, h), short) == Some(decoded)
                }))
        }).unwrap_or(decoded)
    }

    pub fn clear_source(&mut self) {
        self.desktop_size = None;
        self.reset_rates();
        self.video_draw.clear();
        self.health = None;
        self.display.lock().recovering = None;
        self.rejected = None;
        self.last_request = None;
    }

    pub fn unavailable(&mut self, reason: &str) -> Rebuild {
        let category = Rebuild::classify(reason);
        self.rebuilds += 1;
        self.last_rebuild = Some(category);
        self.rebuilding = Some(category);
        self.capture_blocked = true;
        self.clear_source();
        category
    }

    pub fn running(&mut self, fps: Option<u32>) {
        if let Some(fps) = fps.filter(|v| *v > 0) {
            self.target = Some((fps, 0));
        }
        // The host has sent its first frame; it has not necessarily been shown.
        self.capture_blocked = false;
        self.repair_decoder_window();
    }

    /// In-flight traces retain only a weak reference to the old target.
    /// Keep the actual last frame for input and metrics across a focus change.
    pub fn retire_presentations(&mut self) {
        crate::bridge::display::trace_surface(None);
        let previous = std::mem::take(&mut self.display);
        let mut counts = std::mem::take(&mut *previous.lock());
        counts.embedded_cursor = false;
        counts.presentation_delayed = false;
        *self.display.lock() = counts;
    }

    pub fn invalidate(&mut self) {
        self.frame_rates = None;
        self.metrics_at = None;
        self.host = None;
        self.repair_decoder_window();
        self.video_draw.clear();
        self.behind = None;
        self.retire_presentations();
        let mut counts = self.display.lock();
        counts.last = None;
        counts.picked = None;
        counts.drawn = None;
        counts.selection = 0;
        counts.submitted = None;
        counts.submitted_order = 0;
        counts.presented_order = 0;
        drop(counts);
        self.last_decode = None;
        self.picked_at = None;
        self.waiting = None;
    }

    pub fn update(&mut self, h: VideoHealth, at: Instant, input: u64) {
        if self.visibility.suspended() {
            return;
        }
        if self.health.is_none_or(|(old, _)| old.epoch != h.epoch) {
            self.rejected = None;
            self.waiting = None;
        }
        // The UI may drain a whole backlog between receipt checks. Even a
        // report too old to renew a lease can prove the picture fell behind.
        // Count only progress received after this particular presentation.
        if let Some(latest) = h.latest
            && self.health.is_none_or(|(_, previous)| at >= previous)
        {
            let display = self.display.lock();
            if let Some((shown, _, presented)) = display.last
                && shown.epoch == h.epoch
                && at >= presented
                && (1..0x8000).contains(&latest.wrapping_sub(shown.seq))
                && self.behind.is_none_or(|(order, _)| order != display.presented_order)
            {
                self.behind = Some((display.presented_order, at));
            }
        }
        self.health = Some((h, at));
        if let Some(w) = h.window {
            if w.target_fps > 0 {
                self.target = Some((w.target_fps, w.encoder_bps));
            }
            self.host = h.window;
        }
        self.input_peak = self.input_peak.max(input);
    }

    pub fn epoch(&self) -> Option<u32> {
        let (health, at) = self.health?;
        if self.visibility.suspended()
            || self.capture_blocked
            || health.latest.is_none()
            || at.elapsed() > Duration::from_millis(850)
            || self.rejected == Some(health.epoch)
        {
            return None;
        }
        Some(health.epoch)
    }

    pub fn picked(&mut self, seq: u16) {
        self.last_decode = Some(seq);
        self.picked_at = Some(Instant::now());
        self.display.lock().pick(seq);
    }

    /// Whether a change outside the picture can be drawn with the next one.
    /// When pictures stop, the 200 ms tick draws what was left waiting.
    pub fn next_picture_is_near(&self, now: Instant) -> bool {
        self.picked_at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(100))
    }

    pub fn presented_cursor(&self) -> bool {
        let d = self.display.lock();
        d.embedded_cursor && d.last.is_some_and(|(frame, _, _)| Some(frame.epoch) == self.epoch())
    }

    pub fn presentation_delayed(&self) -> bool {
        self.display.lock().presentation_delayed
    }

    pub fn surface_trace(
        &self,
        tag: u64,
        pts_us: u64,
        hold_ms: f64,
        client: &Arc<crate::transport::HostSessionClient>,
        av_sync: &Arc<Mutex<AvSyncEngine>>,
        bridge: &Arc<NativeBridge>,
        wake: async_channel::Sender<()>,
    ) -> Option<crate::bridge::SurfaceTrace> {
        let frame = VideoPresented {
            epoch: (tag >> 16) as u32,
            seq: tag as u16,
        };
        if Some(frame.epoch) != self.epoch() {
            return None;
        }
        let display = self.display.clone();
        let ready = (self.hevc_recovery && tag & ((1 << 60) | (1 << 61)) != 0)
            .then(|| Arc::downgrade(client));
        let submission = {
            let mut display = display.lock();
            display.draw(frame);
            display.desktop_submission(frame, tag)
        };
        let display = Arc::downgrade(&display);
        let sync_weak = Arc::downgrade(av_sync);
        let bridge_weak = Arc::downgrade(bridge);
        Some(Arc::new(move |event| {
            let Some(display) = display.upgrade() else {
                return;
            };
            let mut d = display.lock();
            let Some(time) = d.surface_event(&submission, event, &wake) else { return };
            if let Some(client) = ready.as_ref().and_then(|c| c.upgrade()) {
                if let Some(start) = d.recovering.take() {
                    d.repaired =
                        Some((frame.epoch, frame.seq, start.elapsed().as_micros() as u64));
                }
                drop(d);
                client.send(deskpane_protocol::WireMessage::v1(
                    deskpane_protocol::MessageBody::VideoPresented(frame),
                ));
            } else {
                drop(d);
            }
            if let (Some(sync), Some(bridge)) = (sync_weak.upgrade(), bridge_weak.upgrade())
            {
                let present_mac_ns = (time * 1_000_000_000.0).round() as u64;
                let audio_obs = bridge.network_audio_clock_snapshot();
                sync.lock().on_video_presented(
                    frame.epoch,
                    pts_us,
                    present_mac_ns,
                    hold_ms,
                    audio_obs,
                    Instant::now(),
                );
            }
        }))
    }

    /// Only renewed by an ordered Host report. A late decoder callback
    /// cannot authorize a preview or extend its lifetime.
    pub fn permits_preview(&self) -> bool {
        !self.legacy && !self.holding && self.epoch().is_some()
            && self.health.is_some_and(|(h, _)| {
                h.ordinary.is_none() && !h.repair && h.input_epoch.is_some()
            })
    }

    #[cfg(all(test, target_os = "macos", deskpane_isolated_tests))]
    pub fn expire_pending_receipt(&mut self) {
        self.behind.as_mut().unwrap().1 -= Duration::from_secs(1);
    }

    /// Renew a static frame only if the producer still reports that same frame.
    pub fn receipt(&mut self) -> Option<VideoPresented> {
        let display = self.display.lock();
        let (shown, _, at) = display.last?;
        let order = display.presented_order;
        let pending = display.submitted_order > order
            || display.submitted.is_some_and(|(_, selection)| selection != display.selection);
        drop(display);
        if self.hevc_recovery
            && self.last_request.is_some_and(|request| at >= request)
            && self.display.lock().recovering.is_none()
        {
            self.last_request = None;
        }
        if Some(shown.epoch) != self.epoch() {
            return None;
        }
        let latest = self.health?.0.latest?;
        let behind = latest.wrapping_sub(shown.seq);
        // Measure from the first evidence of a pending change. A minute-old
        // still image followed by a new packet is not a minute-long stall.
        // Once this presentation expires, only a new presentation can
        // renew it. Health alone can wrap even without another selection.
        let lagging = pending || (1..0x8000).contains(&behind);
        if let Some((previous, since)) = self.behind
            && previous == order
        {
            if since.elapsed() > Duration::from_millis(500) {
                return None;
            }
            if !lagging {
                self.behind = None;
            }
        } else {
            self.behind = lagging.then(|| (order, Instant::now()));
        }
        self.waiting = None;
        if self.rebuilding.take().is_some() {
            self.restored += 1;
        }
        Some(shown)
    }

    // A new IDR can only repair a broken decode chain. If the decoder
    // already delivered the producer's latest frame, wait for drawing.
    pub fn caught_up(&self) -> bool {
        self.epoch().is_some()
            && self
                .last_decode
                .zip(self.health.and_then(|h| h.0.latest))
                .is_some_and(|(seq, latest)| seq.wrapping_sub(latest) < 0x8000)
    }

    pub fn can_recover(&self, cause: Request) -> bool {
        !self.legacy
            && !self.visibility.suspended()
            && !self.capture_blocked
            && self.health.is_some_and(|(h, _)| {
                h.latest.is_some() && !matches!(cause, Request::Gap(epoch) if epoch != h.epoch)
            })
            // An untagged Swift notification can be in flight from the
            // previous decoder. A missing first frame has its own watchdog.
            && (!matches!(cause, Request::Decoder) || self.last_decode.is_some())
            && (matches!(cause, Request::Gap(_)) || (self.hevc_recovery && matches!(cause,Request::Decoder)) || !self.caught_up())
    }

    pub fn request(&mut self, cause: Request) -> bool {
        if !self.can_recover(cause)
            || self
                .health
                .is_none_or(|(_, at)| at.elapsed() > Duration::from_millis(850))
            || (!(self.hevc_recovery && matches!(cause, Request::Decoder) && self.holding)
                && self
                    .last_request
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(500)))
        {
            return false;
        }
        self.last_request = Some(Instant::now());
        self.display
            .lock()
            .recovering
            .get_or_insert_with(Instant::now);
        self.requests += 1;
        self.by_cause[match cause {
            Request::Gap(_) => 0,
            Request::Decoder => 1,
            Request::Watchdog => 2,
        }] += 1;
        true
    }

    pub fn stalled(&mut self) -> bool {
        if self.visibility.suspended() || self.capture_blocked {
            return false;
        }
        if self.receipt().is_some() {
            self.waiting = None;
            return false;
        }
        let Some((h, at)) = self.health else {
            return false;
        };
        if at.elapsed() > Duration::from_millis(850) {
            return true;
        }
        if h.latest.is_none() {
            return false;
        }
        self.rejected == Some(h.epoch)
            || self.waiting.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(750)
    }

    pub fn trace(&self, host: bool, rows: Vec<deskpane_protocol::messages::VideoTrace>) {
        if let Some(log) = self.log.as_ref()
            && rows.len() <= 24
        {
            let side = if host { "send" } else { "receive" };
            let _ = log.try_send(
                json!({"elapsed_ms":self.start.elapsed().as_millis() as u64,
                "video_request_at_log":self.request_number,
                "trace_side":side,"first_fault":rows})
                .to_string(),
            );
        }
    }

    #[cfg(all(test, deskpane_isolated_tests, target_os = "macos"))]
    pub(super) fn advance_test_window(&mut self) {
        self.window -= Duration::from_secs(1);
        self.last_request = None;
    }

    pub fn sample(
        &mut self,
        submitted: u64,
        decoded: u64,
        overwritten: u64,
        vt: DecoderMetrics,
        rtt: Option<u64>,
        encoder: Option<&str>,
        av_sync: AvSyncSnapshot,
    ) {
        let seconds = self.window.elapsed().as_secs_f64();
        if seconds < 0.95 {
            return;
        }
        self.window = Instant::now();
        let mut d = self.display.lock();
        let shown = d.shown;
        let submitted_draws = d.submits;
        let fps = shown as f64 / seconds;
        let rx = self.metrics;
        let host = self.host.take();
        let send = host.map(|w| w.bytes as f64 * 0.008 / w.duration_ms.max(1) as f64);
        let (prev_submitted, prev, slots, previous_metrics) = self.counters;
        let delta_submitted = submitted.saturating_sub(prev_submitted);
        let delta = decoded.saturating_sub(prev);
        let decoded_fps = delta as f64 / seconds;
        let host_source_fps = host
            .filter(|w| w.duration_ms > 0)
            .and_then(|w| Some(f64::from(w.source_updates?) * 1000. / w.duration_ms as f64));
        let host_sent_fps = host
            .filter(|w| w.duration_ms > 0)
            .map(|w| f64::from(w.sent) * 1000. / w.duration_ms as f64);
        self.frame_rates = (!self.visibility.suspended()).then(|| FrameRates {
            source: host_source_fps,
            sent: host_sent_fps,
            decoded: decoded_fps,
            presented: (!self.legacy && d.first_presented.is_some()).then_some(fps),
        });
        let slot_drops = overwritten.saturating_sub(slots);
        let vt_drops = vt.drops.saturating_sub(previous_metrics.drops);
        let queue_full = vt.queue_full.saturating_sub(previous_metrics.queue_full);
        self.counters = (submitted, decoded, overwritten, vt);
        let window = self.decoder_window;
        let active = !self.visibility.suspended() && !self.capture_blocked && !self.waiting_for_display;
        self.decoder_window = if active { DecoderWindow::Steady } else { DecoderWindow::Reset };
        self.decoder_sample = if !active || window == DecoderWindow::Reset
            || submitted < prev_submitted || decoded < prev
            || vt.drops < previous_metrics.drops || vt.queue_full < previous_metrics.queue_full
            || (window == DecoderWindow::QueueOnly && queue_full == 0)
        {
            self.decoder_limit.interrupt();
            None
        } else if window == DecoderWindow::QueueOnly {
            Some(DecoderSample { submitted: 0, decoded: 0, drops: 0, queue_full, seconds })
        } else {
            Some(DecoderSample {
                submitted: delta_submitted,
                decoded: delta,
                drops: vt_drops.saturating_sub(queue_full),
                queue_full,
                seconds,
            })
        };
        let tx_snapshot = host.zip(send).map(|(w, mbps)| {
            crate::model::stats_overlay::StatsTxSnapshot {
                mbps,
                peak_mbps: w.peak_100ms_bytes as f64 * 0.00008,
                source_fps: host_source_fps,
                sent_fps: host_sent_fps,
                skips: w.budget_skips + w.hold_skips + w.pressure_skips,
                drops: w.skipped + w.queue_full + w.expired + w.timeouts + w.send_failed,
            }
        });
        self.stats = crate::model::stats_overlay::StatsSnapshot {
            sampled: true,
            has_presented: !self.legacy && d.first_presented.is_some(),
            target: self.target,
            route: crate::model::stats_overlay::StatsRoute::from_path(rx.path),
            rtt_ms: rtt,
            tx: tx_snapshot,
            rx_mbps: rx.bitrate_mbps,
            decoded_fps,
            submitted_fps: submitted_draws as f64 / seconds,
            displayed_fps: fps,
            max_gap_ms: d.max_ms,
            long_gaps: d.long,
            decoder_drops: vt_drops,
            sequence_gaps: rx.sequence_gaps,
            av_sync,
        };
        if let Some(log) = &self.log {
            let since_request = |at: Option<Instant>| {
                at.zip(self.request_at)
                    .and_then(|(end, start)| end.checked_duration_since(start))
                    .map(|elapsed| elapsed.as_millis() as u64)
            };
            let from_write = |end: Option<Instant>| {
                end.zip(self.written)
                    .and_then(|(at, (start, _, _))| at.checked_duration_since(start))
                    .map(|elapsed| elapsed.as_micros() as u64)
            };
            let presented = d.first_presented.map(|(at, _)| at);
            let startup = json!({
                "client_setup_ms":self.setup_ms,
                "connect_to_welcome_ms":self.written.map(|(_,_,ms)| ms),
                "request_number":self.request_number,
                "video_request_at_ms":self.request_at.map(|at|at.duration_since(self.start).as_millis() as u64),
                "enqueue_to_write_ms":since_request(self.written.map(|(a,_,_)| a)),
                "write_us":from_write(self.written.map(|(_,b,_)| b)),
                "write_to_key_us":from_write(self.first_key.map(|k| k.2)),
                "key_epoch_seq":self.first_key.map(|(epoch,seq,_)| (epoch,seq)),
                "write_to_decode_us":from_write(self.first_decode),
                "write_to_present_callback_us":from_write(presented),
                "present_epoch_seq":d.first_presented.map(|(_,f)| (f.epoch,f.seq)),
                "write_to_suspend_us":from_write(self.suspended_at),
                "first_decode_ms":since_request(self.first_decode),
                "first_present_callback_ms":since_request(presented)
            });
            let mut row = json!({
                "elapsed_ms":self.start.elapsed().as_millis() as u64,"window_ms":(seconds*1000.) as u64,
                "epoch":self.health.map(|h|h.0.epoch),"host_last_seq":self.health.and_then(|h|h.0.latest),
                "host":host,"encoder":encoder.filter(|s|matches!(*s,"MFT-HW"|"MFT-SW"|"NVENC"|"AMF"|"INTEL-QSV")),
                "send_peak_100ms_mbps":host.map(|h|h.peak_100ms_bytes as f64*0.00008),
                "send_mbps":send,"path":rx.path,"ping_rtt_ms":rtt,
                "rx_mbps":rx.bitrate_mbps,"rx_fps":rx.rx_fps,"gap_total":rx.sequence_gaps,
                "reorder_total":rx.reordered,"late_total":rx.late,"incomplete_total":rx.incomplete,
                "request_total":self.requests,"recovery_total":rx.recovered,
                "request_gap_total":self.by_cause[0],"request_decoder_total":self.by_cause[1],
                "request_watchdog_total":self.by_cause[2],"window_visible":!self.visibility.hidden,
                "video_suspended":self.visibility.suspended(),"rebuild_active":self.rebuilding,
                "last_rebuild":self.last_rebuild,"rebuild_total":self.rebuilds,"rebuild_presented_total":self.restored,
                "decoded":delta,"decode_drops":vt_drops,
                "decode_queue_to_callback_max_us":vt.peak_us,
                "slot_overwrites":slot_drops,"handoff_max_us":self.handoff_us,
                "submit":submitted_draws,"present":shown,"present_fps":fps,"present_seq":d.last.map(|v|v.0.seq),
                "interval_max_ms":d.max_ms,"interval_peak_seq":d.peak_seq,"over_33ms":d.long,
                "input_queue_max_us":self.input_peak,"input_to_photon_ms":null
            });
            row["decode_queue_full"] = queue_full.into();
            row["submitted"] = json!(delta_submitted);
            row["picked"] = json!(d.picks);
            row["replaced_before_draw"] = json!(d.replaced);
            row["draw"] = json!(d.draws);
            row["client_startup"] = startup;
            row["desktop_input"] = json!(self.desktop_input);
            row["hevc_recovery"] = json!(self.hevc_recovery);
            row["av_sync"] = json!({
                "policy": av_sync.policy,
                "effective_mode": av_sync.effective_mode,
                "validity": av_sync.validity,
                "valid": av_sync.validity.is_valid(),
                "offset_ms": av_sync.offset_ms,
                "raw_offset_ms": av_sync.raw_offset_ms,
                "uncertainty_ms": av_sync.uncertainty_ms,
                "natural_offset_ms": av_sync.natural_offset_ms,
                "video_hold_ms": av_sync.video_hold_ms,
                "audio_extra_ms": av_sync.audio_extra_ms,
                "audio_hw_latency_ms": av_sync.audio_hw_latency_ms,
                "audio_ring_latency_ms": av_sync.audio_ring_latency_ms,
                "sample_count": av_sync.sample_count,
            });
            if let Some((epoch, seq, us)) = d.repaired.take() {
                row["repair_presented"] =
                    json!({"epoch":epoch,"seq":seq,"request_to_metal_callback_us":us});
            }
            row["receive_total"] = json!({
                "frames":rx.frames_received,"keys":rx.keys_received,
                "header_timeouts":rx.header_timeouts,"payload_timeouts":rx.payload_timeouts,
                "transport_errors":rx.read_errors,"invalid":rx.invalid_frames
            });
            let _ = log.try_send(row.to_string());
        }
        self.input_peak = 0;
        self.handoff_us = 0;
        d.picks = 0;
        d.replaced = 0;
        d.draws = 0;
        d.submits = 0;
        d.shown = 0;
        d.max_ms = 0.;
        d.long = 0;
        d.peak_seq = 0;
    }
}

// Separate desktop processes share the same directory. Hold the lock only
// while changing the file set, never while waiting for events or writing rows.
fn open_session_log(dir: &std::path::Path, prefix: &str, path: &std::path::Path, rotate: bool) -> std::io::Result<std::fs::File> {
    use std::fs;
    let mut options = fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let gate = options.clone().create(true).truncate(false).open(dir.join(".retention.lock"))?;
    gate.lock()?;
    if rotate {
        fs::rename(path, path.with_extension("prev.jsonl"))?;
    } else {
        let mut files: Vec<_> = fs::read_dir(dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|s| s.to_str()).is_some_and(|s| {
                s.starts_with(prefix) && s.ends_with(".jsonl") && !s.contains(".prev.")
            }))
            .collect();
        files.sort();
        for stale in files.into_iter().rev().skip(7) {
            let _ = fs::remove_file(stale.with_extension("prev.jsonl"));
            fs::remove_file(stale)?;
        }
    }
    options.create_new(true).open(path)
}

// A slow disk cannot backlog frame delivery. Keep eight sessions, each with
// one 4 MiB file and at most one rotated predecessor. Never log packet bodies.
pub(super) fn log_writer(folder: &str, prefix: &'static str, capacity: usize) -> Option<mpsc::SyncSender<String>> {
    use std::{fs, io::Write};
    let dir = crate::platform::log_dir()?.join(folder);
    let (tx, rx) = mpsc::sync_channel::<String>(capacity);
    std::thread::Builder::new()
        .name("video-windows".into())
        .spawn(move || {
            let result = (|| -> std::io::Result<()> {
                fs::create_dir_all(&dir)?;
                let path = dir.join(format!(
                    "{prefix}{}-{}.jsonl",
                    chrono::Local::now().format("%Y%m%d-%H%M%S"),
                    uuid::Uuid::new_v4()
                ));
                let mut f = open_session_log(&dir, prefix, &path, false)?;
                let mut size = 0;
                for line in rx {
                    if size + line.len() + 1 > 4 * 1024 * 1024 {
                        f = open_session_log(&dir, prefix, &path, true)?;
                        size = 0;
                    }
                    writeln!(f, "{line}")?;
                    size += line.len() + 1;
                }
                Ok(())
            })();
            if let Err(err) = result {
                tracing::warn!(%err,"stream log unavailable");
            }
        })
        .ok()?;
    Some(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_log_starts_keep_eight_sessions_and_prune_rotated_files() {
        use std::{fs, sync::Barrier, thread};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for i in 0..7 {
            fs::write(dir.join(format!("display-{i}.jsonl")), []).unwrap();
        }
        fs::write(dir.join("display-0.prev.jsonl"), []).unwrap();
        fs::write(dir.join("other-0.jsonl"), []).unwrap();
        let start = Barrier::new(2);
        thread::scope(|scope| {
            for i in 7..9 {
                let start = &start;
                scope.spawn(move || {
                    let path = dir.join(format!("display-{i}.jsonl"));
                    start.wait();
                    open_session_log(dir, "display-", &path, false).unwrap();
                });
            }
        });
        assert!(!dir.join("display-0.jsonl").exists());
        assert!(!dir.join("display-0.prev.jsonl").exists());
        assert!(dir.join("other-0.jsonl").exists());
        for i in 1..9 {
            assert!(dir.join(format!("display-{i}.jsonl")).exists());
        }
    }

    fn health(epoch: u32, seq: u16) -> VideoHealth {
        VideoHealth {
            epoch,
            repair: false,
            input_epoch: None,
            ordinary: Some(true),
            preview: None,
            latest: Some(seq),
            window: None,
        }
    }

    #[test]
    fn first_request_uses_the_new_viewer_after_any_previous_visibility() {
        let old = HostLimits::default();
        for previous_hidden in [false, true] {
            for initially_hidden in [false, true] {
                for (hz, expected) in [(60, 30), (120, 60), (165, 83)] {
                    let mut s = Stream::default();
                    s.set_visible(!previous_hidden, true);
                    s.start(0, 0, 0, true);
                    assert_eq!(s.prepare_start_fps(60, FrameRate::Half, old), None);
                    // SessionWindowView reports visibility first, then refresh rate.
                    assert_eq!(s.set_visible(!initially_hidden, true), None);
                    assert!(std::mem::take(&mut s.waiting_for_display));
                    if initially_hidden {
                        assert_eq!(s.prepare_start_fps(hz, FrameRate::Half, old), None);
                        assert_eq!(s.set_visible(true, true), Some(VideoAction::Start));
                    }
                    assert_eq!(s.prepare_start_fps(hz, FrameRate::Half, old), Some(expected));
                    assert_eq!(s.set_visible(true, true), None);
                    assert_eq!(s.request_number, 1);
                }
            }
        }
        let mut headless = Stream::default();
        headless.start(0, 0, 0, false);
        assert_eq!(headless.prepare_start_fps(60, FrameRate::Half, old), Some(30));
    }

    #[test]
    fn first_request_waits_for_the_viewer_and_reconnect_uses_current_display() {
        let mut s = Stream::default();
        let old = HostLimits::default();
        let new = HostLimits { max_fps: Some(90), ..old };
        s.start(0, 0, 0, true);
        assert_eq!(s.prepare_start_fps(60, FrameRate::Half, old), None);
        assert!(s.waiting_for_display);
        assert_eq!(s.request_number, 0);
        assert!(std::mem::take(&mut s.waiting_for_display));
        assert_eq!(s.prepare_start_fps(120, FrameRate::Half, old), Some(60));
        assert!(!s.waiting_for_display);
        assert_eq!(s.request_number, 1);
        // Changing the preference cannot retroactively change the legacy request.
        assert_eq!(old.policy(false, None, 240).max_fps, None);
        assert_eq!(s.start_fps, Some(60));
        assert_eq!(s.target_fps(), None);
        s.start(0, 0, 0, false);
        assert_eq!(s.prepare_start_fps(165, FrameRate::Half, new), Some(83));
        for (choice, hz, expected) in [
            (FrameRate::Half, 24, 15), (FrameRate::Half, 75, 38),
            (FrameRate::Higher, 120, 90), (FrameRate::Custom(75), 144, 75),
        ] {
            let requested = choice.on(hz);
            s.decoder_limit.target(requested);
            let policy = new.policy(false, None, s.decoder_limit.current(requested));
            assert_eq!(policy.max_fps, Some(expected));
            assert_eq!(s.prepare_start_fps(hz, choice, new), Some(u32::from(expected)));
        }
    }

    #[test]
    fn stream_rate_is_reported_not_inferred_and_restarts_cleanly() {
        let mut s = Stream::default();
        s.begin_video_request(120);
        assert_eq!(s.start_fps, Some(120));
        assert_eq!(s.target_fps(), None);
        s.running(None);
        assert_eq!(s.target_fps(), None);
        s.running(Some(90));
        assert_eq!(s.target_fps(), Some(90));
        let mut h = health(1, 1);
        h.window = Some(HostWindow {
            target_fps: 60, target_bps: 45_000_000, encoder_bps: 20_000_000,
            ..Default::default()
        });
        s.update(h, Instant::now(), 0);
        assert_eq!(s.target, Some((60, 20_000_000)));
        s.begin_video_request(75);
        assert_eq!(s.target_fps(), None);
        assert!(s.host.is_none());
        s.decoder_limit.target(120);
        for _ in 0..3 {
            s.decoder_limit.observe(DecoderSample {
                submitted: 120,
                decoded: 80,
                drops: 0,
                queue_full: 0,
                seconds: 1.0,
            });
        }
        assert_eq!(s.decoder_limit.current(120), 60);
        let limits = HostLimits { max_fps: Some(120), ..Default::default() };
        // Resuming a hidden stream retains its decoder limit. Reselecting
        // even the same display opens a new stream and probes again.
        assert_eq!(s.prepare_start_fps(120, FrameRate::Auto, limits), Some(60));
        s.start(0, 0, 0, false);
        assert_eq!(s.decoder_limit.current(120), 120);
        assert_eq!(s.start_fps, None);
        assert_eq!(s.prepare_start_fps(120, FrameRate::Auto, limits), Some(120));
    }

    #[test]
    fn repro_bursty_90fps_zero_drops_does_not_halve_to_45() {
        let mut s = Stream::default();
        s.start(0, 0, 0, false);
        let limits = HostLimits { max_fps: Some(480), ..Default::default() };
        assert_eq!(s.prepare_start_fps(60, FrameRate::Higher, limits), Some(90));
        // Replay three zero-drop windows where 500ms rx_fps bursts exceed 1s+ decoded_fps.
        let windows = [
            (1600u64, 38.0f64, 24u64),
            (1000, 80.0, 55),
            (1050, 72.0, 60),
            (1000, 76.0, 58),
        ];
        let mut total = 0u64;
        for (win_ms, rx_fps, delta_frames) in windows {
            total += delta_frames;
            s.update_metrics(NetworkVideoMetrics {
                rx_fps,
                frames_received: total,
                ..Default::default()
            });
            s.window -= Duration::from_millis(win_ms);
            s.sample(total, total, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
            if let Some(load) = s.take_decoder_load() {
                s.decoder_limit.observe(load);
            }
        }
        assert_eq!(s.decoder_limit.current(90), 90);
    }

    #[test]
    fn stream_decoder_load_skips_warmup_rebuild_and_consumes_once() {
        let mut s = Stream::default();
        s.start(0, 0, 0, false);
        let limits = HostLimits { max_fps: Some(480), ..Default::default() };
        assert_eq!(s.prepare_start_fps(60, FrameRate::Higher, limits), Some(90));

        // 1) Startup warmup window is skipped even if submitted > decoded.
        s.window -= Duration::from_millis(1700);
        s.sample(90, 20, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
        assert_eq!(s.take_decoder_load(), None);

        // 2) Clean steady 90 fps window produces one unified sample and consumes it once.
        s.window -= Duration::from_millis(1000);
        s.sample(180, 110, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
        let first = s.take_decoder_load().expect("clean sample");
        assert_eq!((first.submitted, first.decoded, first.drops), (90, 90, 0));
        assert_eq!(s.take_decoder_load(), None);
        // Calling sample() before 0.95s returns early and must never re-emit the previous sample.
        s.sample(190, 120, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
        assert_eq!(s.take_decoder_load(), None);

        // 3) Rebuild / invalidate skips the dirty transition window.
        s.unavailable("desktop_changed");
        s.running(Some(90));
        s.window -= Duration::from_millis(1000);
        s.sample(280, 150, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
        assert_eq!(s.take_decoder_load(), None);

        // 4) Sustained genuine overload drops 90 -> 60, then healthy active windows recover -> 90.
        let (mut sub, mut dec) = (280u64, 150u64);
        for _ in 0..3 {
            sub += 90;
            dec += 50;
            s.window -= Duration::from_millis(1000);
            s.sample(sub, dec, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
            let load = s.take_decoder_load().expect("overload sample");
            s.decoder_limit.observe(load);
        }
        assert_eq!(s.decoder_limit.current(90), 60);

        for _ in 0..DecoderLimit::RECOVER_BASE_WINDOWS {
            sub += 60;
            dec += 60;
            s.window -= Duration::from_millis(1000);
            s.sample(sub, dec, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
            let load = s.take_decoder_load().expect("healthy sample");
            s.decoder_limit.observe(load);
        }
        assert_eq!(s.decoder_limit.current(90), 90);
    }

    #[test]
    fn sustained_full_queue_limits_successful_throughput_and_recovers() {
        let mut s = Stream::default();
        s.decoder_limit.target(90);
        let mut frames = 0;
        let mut metrics = DecoderMetrics::default();
        let mut window = |s: &mut Stream, rejected: u64| {
            frames += 55;
            metrics.drops += rejected;
            metrics.queue_full += rejected;
            s.window -= Duration::from_secs(1);
            s.sample(frames, frames, 0, metrics, None, None, AvSyncSnapshot::default());
            assert_eq!(s.stats.decoder_drops, rejected);
            s.take_decoder_load().is_some_and(|load| {
                assert_eq!((load.submitted, load.decoded), (55, 55));
                assert_eq!((load.drops, load.queue_full), (0, rejected));
                s.decoder_limit.observe(load)
            })
        };
        assert!(!window(&mut s, 0)); // warmup
        assert_eq!([5, 5, 5].map(|n| window(&mut s, n)), [false, false, true]);
        assert_eq!(s.decoder_limit.current(90), 60);
        for _ in 1..DecoderLimit::RECOVER_BASE_WINDOWS {
            assert!(!window(&mut s, 0));
        }
        assert!(window(&mut s, 0));
        assert_eq!(s.decoder_limit.current(90), 90);
    }

    #[test]
    fn local_refusals_survive_gap_repair_but_network_gaps_do_not_throttle() {
        let mut s = Stream::default();
        s.decoder_limit.target(90);
        let mut metrics = DecoderMetrics::default();
        let mut frames = 0;
        let mut epoch = 0;
        let mut window = |s: &mut Stream, gap: bool, refusals: u64| {
            metrics.drops += refusals;
            metrics.queue_full += refusals;
            if gap {
                // The transport asks for an IDR on both network loss and
                // a failed local push. Reproduce the non-LTR repair path.
                epoch += 1;
                s.update(health(epoch, 42), Instant::now(), 0);
                s.last_request = None;
                assert!(s.request(Request::Gap(epoch)));
                s.rejected = Some(epoch);
                s.invalidate();
                s.running(Some(s.decoder_limit.current(90)));
            }
            frames += match s.decoder_limit.current(90) {
                60 if refusals > 0 => 42,
                _ => 45,
            };
            s.window -= Duration::from_secs(1);
            s.sample(frames, frames, 0, metrics, None, None, AvSyncSnapshot::default());
            s.take_decoder_load().is_some_and(|load| s.decoder_limit.observe(load))
        };
        assert!(!window(&mut s, false, 0));
        for _ in 0..6 {
            assert!(!window(&mut s, true, 0));
        }
        assert_eq!(s.decoder_limit.current(90), 90);
        // Two bursts followed by a network-only repair break the streak.
        for refusals in [8, 8, 0] {
            assert!(!window(&mut s, true, refusals));
        }
        // At 60 fps fewer frames are rejected, but the queue still fills.
        for (refusals, expected) in [(6, 60), (2, 45)] {
            for _ in 0..2 {
                assert!(!window(&mut s, true, refusals));
            }
            assert!(window(&mut s, true, refusals));
            assert_eq!(s.decoder_limit.current(90), expected);
        }
        for expected in [60, 90] {
            for _ in 1..DecoderLimit::RECOVER_BASE_WINDOWS {
                assert!(!window(&mut s, false, 0));
            }
            assert!(window(&mut s, false, 0));
            assert_eq!(s.decoder_limit.current(90), expected);
        }
        // A real decoder rebuild, suspension or new stream ends the streak.
        for boundary in 0..3 {
            for _ in 0..2 {
                assert!(!window(&mut s, true, 6));
            }
            match boundary {
                0 => { s.unavailable("desktop_changed"); s.running(Some(90)); }
                1 => s.note_suspension(),
                _ => { s.start(0, 0, 0, false); s.decoder_limit.target(90); }
            }
            assert!(!window(&mut s, true, 6));
            assert!(!window(&mut s, true, 6));
            assert_eq!(s.decoder_limit.current(90), 90);
            assert!(!window(&mut s, true, 0));
        }
    }

    #[test]
    fn long_windows_protect_a_slow_decoder_without_carrying_over_a_rebuild() {
        let mut s = Stream::default();
        s.decoder_limit.target(90);
        let mut totals = (0, 0);
        let mut sample = |s: &mut Stream, submitted: u64, decoded: u64| {
            totals.0 += submitted;
            totals.1 += decoded;
            s.window -= Duration::from_millis(1360);
            s.sample(totals.0, totals.1, 0, DecoderMetrics::default(), None, None, AvSyncSnapshot::default());
            s.take_decoder_load().is_some_and(|load| s.decoder_limit.observe(load))
        };
        for _ in 0..3 { // warmup, then two slow windows
            assert!(!sample(&mut s, 122, 62));
        }
        s.unavailable("desktop_changed");
        s.running(Some(90));
        for _ in 0..3 {
            assert!(!sample(&mut s, 122, 62));
        }
        assert!(sample(&mut s, 122, 62));
        assert_eq!(s.decoder_limit.current(90), 60);
        for _ in 0..DecoderLimit::RECOVER_BASE_WINDOWS {
            sample(&mut s, 81, 81);
        }
        assert_eq!(s.decoder_limit.current(90), 90);
    }

    #[test]
    fn stream_decoder_limit_respects_host_fps_ceiling() {
        let mut s = Stream::default();
        s.start(0, 0, 0, false);
        // User asks for 240 fps (Double on 120 Hz), but Host advertises a 120 fps ceiling.
        let limits = HostLimits { max_fps: Some(120), ..Default::default() };
        assert_eq!(s.prepare_start_fps(120, FrameRate::Double, limits), Some(120));
        // Overload immediately steps 120 -> 60 (not a no-op 240 -> 120).
        for _ in 0..3 {
            s.decoder_limit.observe(DecoderSample {
                submitted: 120,
                decoded: 70,
                drops: 0,
                queue_full: 0,
                seconds: 1.0,
            });
        }
        assert_eq!(s.decoder_limit.current(limits.start_fps(240)), 60);
    }

    #[test]
    fn absent_source_count_never_uses_sampled_capture() {
        for (duration_ms, source_updates, expected) in [
            (1000, None, None),
            (0, Some(100), None),
            (1000, Some(0), Some(0.)),
            (500, Some(60), Some(120.)),
        ] {
            let mut s = Stream {
                host: Some(HostWindow { source_updates, captured: 30, duration_ms, ..Default::default() }),
                ..Default::default()
            };
            s.window -= Duration::from_secs(1);
            s.sample(0, 0, 0, DecoderMetrics::default(), None, None, AvSyncSnapshot::default());
            assert_eq!(s.frame_rates.unwrap().source, expected);
            assert_eq!(s.stats.tx.unwrap().source_fps, expected);
        }
    }

    #[test]
    fn sparse_desktop_and_repair_only_affect_video_details() {
        use crate::model::link::LinkQuality;
        use crate::model::state::{HostLink, TransportKind};
        use crate::ui::session_window::signal_bars;
        let link = HostLink::Connected {
            transport: TransportKind::Iroh,
            quality: LinkQuality { rtt_ms: Some(1), ..Default::default() },
        };
        let mut s = Stream::default();
        assert!(s.frame_rates.is_none());
        assert!(s.received_mbps().is_none());
        // A quiet desktop can exceed 1 Mbps at just seven updates per second.
        s.update_metrics(NetworkVideoMetrics { bitrate_mbps: 1.8, ..Default::default() });
        s.host = Some(HostWindow { source_updates: Some(9), captured: 8, sent: 5, duration_ms: 1250, ..Default::default() });
        for seq in 1..=7 {
            s.display.lock().presented(VideoPresented { epoch: 1, seq }, f64::from(seq));
        }
        s.window -= Duration::from_millis(1045);
        s.sample(7, 7, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
        let rates = s.frame_rates.unwrap();
        assert_eq!(s.received_mbps(), Some(1.8));
        assert_eq!(rates.source, Some(7.2));
        assert_eq!(rates.sent, Some(4.0));
        assert_eq!(rates.presented, Some(rates.decoded));
        assert!(rates.decoded > 0. && rates.decoded < 15.);
        assert_eq!(signal_bars(&link, false).2, 3);

        s.holding = true;
        s.window -= Duration::from_secs(1);
        s.sample(7, 7, 0, DecoderMetrics::default(), Some(1), None, AvSyncSnapshot::default());
        let rates = s.frame_rates.unwrap();
        assert_eq!(rates.source, None);
        assert_eq!(rates.presented, Some(0.));
        assert_eq!(signal_bars(&link, false).2, 3);
        s.invalidate();
        assert!(s.frame_rates.is_none());
        assert!(s.received_mbps().is_none());
    }

    #[test]
    fn desktop_cursor_changes_only_on_a_new_presentation_in_the_current_generation() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        let mut s = Stream::default();
        s.update(health(7, 3), Instant::now(), 0);
        let first = VideoPresented { epoch: 7, seq: 1 };
        let skipped = VideoPresented { epoch: 7, seq: 2 };
        let next = VideoPresented { epoch: 7, seq: 3 };
        let old = s.display.clone();
        let skipped_trace = Submission::new(skipped, EMBEDDED_CURSOR_TAG);
        let (wake, _) = async_channel::bounded(1);
        old.lock().presented(first, 1.);
        old.lock().draw(skipped);
        old.lock().surface_event(&skipped_trace, SurfaceEvent::Committed, &wake);
        assert!(!old.lock().present_tag(&skipped_trace, 0.));
        assert!(!s.presented_cursor());
        assert!(old.lock().present_tag(&Submission::new(next, EMBEDDED_CURSOR_TAG), 3.));
        assert!(!old.lock().present_tag(&skipped_trace, 4.));
        assert!(s.presented_cursor());
        s.invalidate();
        s.update(health(8, 1), Instant::now(), 0);
        old.lock().present_tag(&Submission::new(next, EMBEDDED_CURSOR_TAG), 5.);
        assert!(!s.presented_cursor());
    }

    #[test]
    fn a_late_desktop_receipt_cannot_follow_focus_but_a_still_picture_can_be_confirmed_again() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        let mut s = Stream::default();
        let (wake, redraw) = async_channel::bounded(1);
        s.update(health(7, 3), Instant::now(), 0);
        let frame = VideoPresented { epoch: 7, seq: 3 };
        let before_blur = s.display.clone();
        let show = |d: &mut Display, t| {
            d.surface_event(&Submission::new(frame, EMBEDDED_CURSOR_TAG), SurfaceEvent::Presented(t), &wake)
        };
        assert_eq!(show(&mut before_blur.lock(), 1.), Some(1.));
        assert!(s.presented_cursor());
        redraw.try_recv().unwrap();
        s.retire_presentations();
        show(&mut before_blur.lock(), 2.);
        assert!(!s.presented_cursor());
        assert_eq!(show(&mut s.display.lock(), 3.), None);
        assert!(s.presented_cursor());
        assert_eq!(s.display.lock().shown, 1);
    }

    #[test]
    fn only_ordered_progress_after_presentation_expires_a_still_picture() {
        let start = Instant::now() - Duration::from_secs(5);
        let shown = VideoPresented { epoch: 7, seq: 1 };
        for (previous, seq, elapsed, expires) in [
            (2, 1, 3, false), // Same still picture.
            (0, 2, 1, false), // Received before this presentation.
            (3, 2, 2, false), // Older than the last report.
            (2, 2, 3, true),  // Progress, even if no tick saw a fresh 2.
        ] {
            let mut s = Stream::default();
            s.display.lock().presented(shown, 1.);
            s.display.lock().last.as_mut().unwrap().2 = start + Duration::from_millis(1500);
            s.update(health(7, 1), start + Duration::from_secs(previous), 0);
            s.update(health(7, seq), start + Duration::from_secs(elapsed), 0);
            assert_eq!(s.receipt(), None);
            for _ in 0..3 {
                s.update(health(7, 1), Instant::now(), 0);
                assert_eq!(s.receipt(), (!expires).then_some(shown));
            }
        }
    }

    #[test]
    fn health_only_progress_cannot_revive_an_expired_presentation() {
        let mut s = Stream::default();
        let first = VideoPresented { epoch: 7, seq: 1 };
        s.update(health(7, 1), Instant::now(), 0);
        s.picked(1);
        s.display.lock().presented(first, 1.);
        s.update(health(7, 2), Instant::now(), 0);
        assert_eq!(s.receipt(), Some(first));
        s.behind.as_mut().unwrap().1 -= Duration::from_secs(1);
        assert_eq!(s.receipt(), None);

        // Queued health reports can outlive their watchdog eligibility.
        // No frame has been selected since the original 1.
        let stale = Instant::now() - Duration::from_secs(1);
        s.update(health(7, 13), stale, 0);
        assert!(s.stalled());
        assert!(!s.request(Request::Watchdog));
        for n in [32_768_u32, 32_769, 32_770, 65_536, 65_537, 65_538] {
            s.update(health(7, n as u16), Instant::now(), 0);
            assert_eq!(s.receipt(), None, "health {n}");
        }

        // A redraw of the old picture is still the same submission.
        s.display.lock().presented(first, 2.);
        assert_eq!(s.receipt(), None);
        s.picked(2);
        assert_eq!(s.receipt(), None);
        let next = VideoPresented { seq: 2, ..first };
        s.display.lock().presented(next, 3.);
        for _ in 0..3 {
            s.update(health(7, 2), Instant::now(), 0);
            assert_eq!(s.receipt(), Some(next));
            assert!(!s.stalled());
        }
    }

    #[test]
    fn a_static_picture_after_a_long_stats_gap_uses_submission_order() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        use SurfaceEvent::{Committed, Presented};

        for end in [32_768_u32, 32_769, 32_770, 65_536, 65_537, 65_538] {
            let mut s = Stream { desktop_input: true, ..Stream::default() };
            let (wake, redraw) = async_channel::bounded(1);
            let report = |seq| VideoHealth { input_epoch: Some(55), ..health(7, seq) };
            s.update(report(1), Instant::now(), 0);
            let submit = |s: &mut Stream, n: u32| {
                let seq = n as u16;
                s.picked(seq);
                let frame = VideoPresented { epoch: 7, seq };
                let tag = if n == end { EMBEDDED_CURSOR_TAG } else { 0 };
                let submission = s.display.lock().desktop_submission(frame, tag);
                let display = Arc::downgrade(&s.display);
                let wake = wake.clone();
                let trace = move |event| {
                    display.upgrade()?.lock().surface_event(&submission, event, &wake)
                };
                assert_eq!(trace(Committed), None);
                trace
            };
            let first = submit(&mut s, 1);
            assert_eq!(first(Presented(1.)), Some(1.));
            assert_eq!(s.receipt().unwrap().seq, 1);
            let second = submit(&mut s, 2);
            s.update(report(2), Instant::now(), 0);
            assert_eq!(s.receipt().unwrap().seq, 1);
            s.behind.as_mut().unwrap().1 -= Duration::from_secs(1);
            for n in 3..end - 1 {
                drop(submit(&mut s, n));
            }
            let skipped = submit(&mut s, end - 1);
            let still = submit(&mut s, end);
            s.update(report(end as u16), Instant::now(), 0);
            s.display.lock().presentation_delayed = true;
            assert!(!s.presented_cursor());
            assert_eq!(s.receipt(), None, "stale renewal before submission {end}");
            assert_eq!(still(Presented(2.)), Some(2.), "submission {end}");
            assert!(redraw.try_recv().is_ok());
            // No new pictures, just renewed health and late callbacks.
            assert_eq!(first(Presented(3.)), None);
            assert_eq!(second(Presented(3.5)), None);
            assert_eq!(skipped(Presented(4.)), None);
            assert_eq!(still(Presented(5.)), None);
            for _ in 0..3 {
                s.update(report(end as u16), Instant::now(), 0);
                let ack = s.receipt().unwrap();
                assert_eq!(ack.seq, end as u16);
                assert_eq!(s.input_token(ack), Some(55));
                assert!(s.presented_cursor() && !s.presentation_delayed());
                assert!(s.caught_up() && redraw.is_empty());
                assert_eq!(s.display.lock().shown, 2);
            }
            s.invalidate();
            s.update(health(8, 1), Instant::now(), 0);
            assert_eq!(still(Presented(6.)), None);
            assert!(s.receipt().is_none() && !s.presented_cursor());
        }
    }

    #[cfg(windows)]
    fn flip_trace(s: &Stream, seq: u16, tag: u64) -> gpui_d3d11::video::SurfaceTrace {
        let (wake, _) = async_channel::bounded(1);
        let target = Arc::downgrade(&s.display);
        let submission = s.display.lock().desktop_submission(VideoPresented { epoch: 7, seq }, tag);
        Arc::new(move |event| {
            if let Some(d) = target.upgrade() {
                d.lock().surface_event(&submission, event, &wake);
            }
        })
    }

    #[cfg(windows)]
    #[test]
    fn dxgi_missing_statistics_back_off_without_authorizing_a_frame() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        use gpui_d3d11::video::PresentQueue;

        for (numbered, count) in [(true, None), (true, Some(0)), (false, None)] {
            let mut s = Stream::default();
            let mut queue = PresentQueue::default();
            for seq in 1..=32 {
                s.update(health(7, seq), Instant::now(), 0);
                s.picked(seq);
                queue.submitted(
                    numbered.then_some(u32::from(seq)),
                    flip_trace(&s, seq, EMBEDDED_CURSOR_TAG),
                );
                queue.displayed(count, f64::from(seq));
                assert!(s.caught_up());
                assert!(s.receipt().is_none());
                assert!(!s.presented_cursor());
                assert_eq!(s.presentation_delayed(), seq >= 8);
                let delay = queue.retry_delay().unwrap();
                assert_eq!(delay.is_zero(), numbered && seq < 8);
                assert!(delay <= Duration::from_millis(512));
            }
            // Evicted IDs cannot confirm a newer draw. No ID requires a redraw.
            queue.displayed(Some(1), 33.);
            assert!(s.receipt().is_none());
            assert!(!queue.displayed(Some(32), 34.));
            assert_eq!(s.receipt().map(|f| f.seq), numbered.then_some(32));
            assert_eq!(s.presented_cursor(), numbered);
            if !numbered {
                assert_eq!(queue.retry_delay(), Some(Duration::from_millis(500)));
                queue.submitted(Some(33), flip_trace(&s, 32, EMBEDDED_CURSOR_TAG));
                assert!(s.receipt().is_none());
                assert!(!queue.displayed(Some(33), 35.));
                assert_eq!(s.receipt().unwrap().seq, 32);
            }
            assert!(!s.presentation_delayed());
            assert!(queue.retry_delay().is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn dxgi_static_match_after_half_a_cycle_clears_the_hint_without_a_redraw() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        use gpui_d3d11::video::PresentQueue;

        let mut s = Stream::default();
        let mut queue = PresentQueue::default();
        s.update(health(7, 1), Instant::now(), 0);
        queue.submitted(Some(1), flip_trace(&s, 1, 0));
        assert!(!queue.displayed(Some(1), 1.));
        assert_eq!(s.receipt().unwrap().seq, 1);
        for id in 2..=32_769 {
            let tag = if id == 32_769 { EMBEDDED_CURSOR_TAG } else { 0 };
            queue.submitted(Some(id), flip_trace(&s, id as u16, tag));
            assert!(queue.displayed(None, 2.));
        }
        s.update(health(7, 32_769), Instant::now(), 0);
        assert!(queue.displayed(Some(1), 3.));
        assert!(s.presentation_delayed() && !s.presented_cursor());
        assert!(!queue.displayed(Some(32_769), 4.));
        assert!(queue.retry_delay().is_none());
        assert_eq!(s.receipt().unwrap().seq, 32_769);
        assert!(!s.presentation_delayed() && s.presented_cursor());
        assert_eq!(s.display.lock().shown, 2);
    }

    #[cfg(windows)]
    #[test]
    fn flip_statistics_confirm_only_the_matching_desktop_submission() {
        use crate::transport::media::EMBEDDED_CURSOR_TAG;
        use gpui_d3d11::video::PresentQueue;
        let mut s = Stream::default();
        s.update(health(7, 4), Instant::now(), 0);
        let mut queue = PresentQueue::default();
        queue.submitted(Some(10), flip_trace(&s, 1, EMBEDDED_CURSOR_TAG));
        assert!(!s.presented_cursor());
        queue.submitted(Some(11), flip_trace(&s, 2, 0));
        assert!(!queue.displayed(Some(11), 1.));
        assert!(!queue.displayed(Some(10), 2.));
        assert!(!s.presented_cursor());
        assert_eq!(s.display.lock().shown, 1);

        queue.submitted(Some(12), flip_trace(&s, 3, EMBEDDED_CURSOR_TAG));
        assert!(queue.displayed(None, 3.));
        assert!(!s.presented_cursor());
        assert!(!queue.displayed(Some(12), 4.));
        assert!(s.presented_cursor());
        queue.submitted(Some(13), flip_trace(&s, 4, 0));
        for _ in 0..8 {
            assert!(queue.displayed(None, 5.));
        }
        assert!(s.presentation_delayed());
        assert_eq!(s.display.lock().shown, 2);
        assert!(!queue.displayed(Some(13), 6.));
        assert!(!s.presented_cursor());
        assert!(!s.presentation_delayed());
        assert_eq!(s.display.lock().shown, 3);

        queue.submitted(Some(14), flip_trace(&s, 4, EMBEDDED_CURSOR_TAG));
        s.retire_presentations();
        queue.displayed(Some(14), 7.);
        assert!(!s.presented_cursor());
        queue.submitted(None, flip_trace(&s, 4, EMBEDDED_CURSOR_TAG));
        assert!(!queue.displayed(Some(14), 8.));
        assert!(!s.presented_cursor());
    }

    #[test]
    fn coalescing_draw_commit_and_presentation_are_distinct() {
        let mut s = Stream::default();
        let frame = VideoPresented { epoch: 7, seq: 8 };
        s.picked(7);
        s.picked(8);
        {
            let mut d = s.display.lock();
            d.draw(frame);
            d.draw(frame);
            assert_eq!((d.picks, d.replaced, d.draws, d.submits), (2, 1, 1, 0));
            let submission = d.desktop_submission(frame, 0);
            d.commit(&submission);
            d.commit(&submission);
            assert_eq!((d.submits, d.shown), (1, 0));
            d.presented(frame, 1.);
            d.presented(frame, 2.);
            assert_eq!(d.shown, 1);
        }
        s.picked(9);
        s.invalidate();
        s.picked(1);
        let d = s.display.lock();
        assert_eq!((d.picks, d.replaced, d.draws, d.submits, d.shown), (4, 1, 1, 1, 1));
    }

    #[test]
    fn video_gap_keeps_only_confirmed_same_desktop_input_and_never_counts_a_held_frame() {
        use crate::model::input::InputSessionController;
        use deskpane_protocol::{MessageBody, MouseButton};
        let mut s = Stream::default();
        let mut input = InputSessionController::default();
        input.set_host_state(true, true);
        input.set_window_focused(true);
        input.set_user_control_enabled(true);
        s.desktop_input = true;
        s.start(0, 0, 0, false);
        let mut h = health(7, 1);
        h.input_epoch = Some(81);
        s.update(h, Instant::now(), 0);
        let frame = VideoPresented { epoch: 7, seq: 1 };
        s.display.lock().presented(frame, 1.);
        let ack = s.receipt().unwrap();
        input.video_epoch = s.input_token(ack);
        input.set_video_signal_active(true);
        assert!(
            !input
                .handle_mouse_button(MouseButton::Left, true, None)
                .is_empty()
        );
        for epoch in 8..24 {
            h.epoch = epoch;
            s.invalidate();
            s.update(h, Instant::now(), 0);
            assert_eq!(s.receipt(), None);
            assert!(s.same_desktop(input.video_epoch, h.input_epoch));
            assert!(
                matches!(input.handle_mouse_move_abs(0.5,0.5).unwrap().body, MessageBody::InputEvent(ev) if ev.video_epoch==Some(81))
            );
        }
        assert!(
            !input
                .handle_mouse_button(MouseButton::Left, false, None)
                .is_empty()
        );
        assert!(
            input
                .handle_mouse_button(MouseButton::Left, false, Some((0.2, 0.2)))
                .is_empty()
        );
        assert!(!s.same_desktop(input.video_epoch, None));
        assert!(!s.same_desktop(input.video_epoch, Some(82)));
        assert_eq!(s.input_token(frame), None);
        input.set_window_focused(false);
        assert!(!input.is_forwarding_active());
        input.set_host_state(true, false);
        input.set_window_focused(true);
        assert!(!input.is_forwarding_active());
        input.set_host_state(true, true);
        input.set_user_control_enabled(false);
        assert!(!input.is_forwarding_active());
        s.desktop_input = false;
        assert!(!s.same_desktop(Some(81), Some(81)));
    }

    #[test]
    fn hidden_video_stops_once_and_rapid_reappearance_waits_for_stop_fence() {
        let mut s = Stream::default();
        let old = VideoPresented { epoch: 7, seq: 8 };
        s.update(health(7, 8), Instant::now(), 0);
        s.display.lock().presented(old, 1.);
        // Focus changes have no bearing on a still-visible session's video.
        assert_eq!(s.visibility.change(true, true), None);
        assert_eq!(s.receipt(), Some(old));
        assert_eq!(s.visibility.change(false, true), Some(VideoAction::Stop));
        assert!(s.receipt().is_none());
        let old_display = s.display.clone();
        s.invalidate();
        s.clear_source();
        for _ in 0..215 {
            assert_eq!(s.visibility.change(false, true), None);
            s.update(health(7, 9), Instant::now(), 0);
            assert!(!s.stalled());
            for cause in [Request::Gap(7), Request::Decoder, Request::Watchdog] {
                assert!(!s.request(cause));
            }
        }
        assert_eq!(s.requests, 0);
        assert_eq!(s.visibility.change(true, true), None);
        s.update(health(7, 10), Instant::now(), 0);
        assert!(s.health.is_none());
        assert_eq!(s.visibility.stopped(), Some(VideoAction::Start));
        assert_eq!(s.visibility.stopped(), None);
        s.update(health(8, 1), Instant::now(), 0);
        old_display
            .lock()
            .presented(VideoPresented { seq: 10, ..old }, 2.);
        assert!(s.receipt().is_none());
        assert!(!s.can_recover(Request::Gap(7)));
        assert!(!s.can_recover(Request::Decoder));
        let fresh = VideoPresented { epoch: 8, seq: 1 };
        s.display.lock().presented(fresh, 3.);
        assert_eq!(s.receipt(), Some(fresh));
    }

    #[test]
    fn initial_occlusion_and_multiple_visibility_changes_coalesce() {
        let mut v = Visibility::default();
        assert_eq!(v.change(false, false), None);
        assert!(v.suspended());
        assert_eq!(v.change(true, true), Some(VideoAction::Start));
        assert_eq!(v.change(false, true), Some(VideoAction::Stop));
        assert_eq!(v.change(true, true), None);
        assert_eq!(v.change(false, true), None);
        assert_eq!(v.stopped(), None);
        assert!(v.suspended());
        assert_eq!(v.change(true, true), Some(VideoAction::Start));
        assert!(!v.suspended());
        // Local capture never starts or stops a network producer.
        assert_eq!(v.change(false, false), None);
        assert_eq!(v.change(true, false), None);
    }

    #[test]
    fn draw_starvation_is_not_a_missing_reference_or_static_frame_loss() {
        let mut s = Stream::default();
        for seq in 1..=60 {
            s.update(health(1, seq), Instant::now(), 0);
            s.last_decode = Some(seq);
            s.waiting = Some(Instant::now() - Duration::from_secs(1));
            assert!(s.stalled());
            assert!(s.receipt().is_none());
            assert!(!s.request(Request::Watchdog));
        }
        let frame = VideoPresented { epoch: 1, seq: 60 };
        s.display.lock().presented(frame, 12.);
        for _ in 0..100 {
            s.update(health(1, 60), Instant::now(), 0);
            assert_eq!(s.receipt(), Some(frame));
            assert!(!s.stalled());
        }
        assert_eq!(s.requests, 0);
        s.update(health(1, 62), Instant::now(), 0);
        assert!(s.request(Request::Gap(1)));
        assert!(!s.request(Request::Decoder));
        assert!(!s.request(Request::Watchdog));
        s.last_request = Some(Instant::now() - Duration::from_secs(1));
        assert!(s.request(Request::Watchdog));
        s.health.as_mut().unwrap().1 -= Duration::from_secs(2);
        assert!(!s.request(Request::Watchdog));
        assert_eq!(s.by_cause, [1, 0, 1]);
        s.last_request = None;
        s.update(health(1, 63), Instant::now(), 0);
        assert!(s.request(Request::Decoder));
        assert_eq!(s.by_cause, [1, 1, 1]);
    }

    #[test]
    fn protected_desktop_ignores_late_callbacks_until_new_display_and_logs_only_categories() {
        let (tx, rx) = mpsc::sync_channel(2);
        let mut s = Stream {
            log: Some(tx),
            ..Default::default()
        };
        let stale = VideoPresented {
            epoch: 4,
            seq: 65535,
        };
        s.update(health(4, 65535), Instant::now(), 0);
        let previous = s.display.clone();
        previous.lock().presented(stale, 12.);
        assert_eq!(s.receipt(), Some(stale));
        s.invalidate();
        assert_eq!(
            s.unavailable("OpenInputDesktop: private_device_name"),
            Rebuild::DesktopAccess
        );
        previous
            .lock()
            .presented(VideoPresented { seq: 0, ..stale }, 13.);
        s.update(health(5, 1), Instant::now(), 0);
        assert_eq!(s.epoch(), None);
        assert!(!s.request(Request::Decoder));
        assert!(!s.stalled());
        s.window -= Duration::from_secs(1);
        s.sample(0, 0, 0, DecoderMetrics::default(), None, None, AvSyncSnapshot::default());
        let blocked = rx.recv().unwrap();
        assert!(!blocked.contains("private_device_name"));
        let row: serde_json::Value = serde_json::from_str(&blocked).unwrap();
        assert_eq!(row["rebuild_active"], "desktop_access");
        assert_eq!(row["present"], 1);
        assert!(row["present_seq"].is_null());
        s.running(None);
        assert!(s.receipt().is_none());
        assert!(!s.request(Request::Gap(4)));
        let fresh = VideoPresented { epoch: 5, seq: 1 };
        s.display.lock().presented(fresh, 0.);
        assert!(s.receipt().is_none());
        s.display.lock().presented(fresh, 14.);
        assert_eq!(s.receipt(), Some(fresh));
        assert_eq!(s.receipt(), Some(fresh));
        s.window -= Duration::from_secs(1);
        s.sample(1, 1, 0, DecoderMetrics::default(), None, None, AvSyncSnapshot::default());
        let row: serde_json::Value = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        assert!(row["rebuild_active"].is_null());
        assert_eq!(row["last_rebuild"], "desktop_access");
        assert_eq!(row["rebuild_total"], 1);
        assert_eq!(row["rebuild_presented_total"], 1);
        assert_eq!(row["present"], 1);
    }

    #[test]
    fn distinguishes_capture_and_encoder_rebuilds_without_guessing_uac() {
        for (reason, category) in [
            (
                "DuplicateOutput failed: secure desktop (lock screen / UAC) is protected by OS policy: DuplicateOutput E_ACCESSDENIED",
                Rebuild::AccessDenied,
            ),
            (
                "desktop duplication access lost (rebuilding): input desktop changed or unavailable",
                Rebuild::DesktopChangedOrUnavailable,
            ),
            (
                "desktop duplication access lost (rebuilding): DXGI_ERROR_ACCESS_LOST",
                Rebuild::DuplicationLost,
            ),
            (
                "desktop changed during encode",
                Rebuild::DesktopChangedOrUnavailable,
            ),
            (
                "no first image after desktop bind",
                Rebuild::FirstImageTimeout,
            ),
            (
                "new desktop image produced no encoded output",
                Rebuild::EncoderOutputTimeout,
            ),
            (
                "encoder did not produce requested keyframe",
                Rebuild::KeyframeTimeout,
            ),
            ("unknown data", Rebuild::Other),
        ] {
            assert_eq!(Rebuild::classify(reason), category);
        }
    }

    #[test]
    fn ui_changes_wait_only_while_pictures_arrive() {
        let ms = Duration::from_millis;
        let mut s = Stream::default();
        assert!(!s.next_picture_is_near(Instant::now()));
        s.picked(10);
        let at = s.picked_at.unwrap();
        assert!(s.next_picture_is_near(at + ms(17)));
        assert!(!s.next_picture_is_near(at + ms(100)));
        s.picked(11);
        assert!(s.next_picture_is_near(s.picked_at.unwrap() + ms(99)));
        // A new source has not delivered anything yet.
        s.invalidate();
        assert!(!s.next_picture_is_near(at));
    }

    #[test]
    fn preview_authority_expires_independently_of_decoded_frames() {
        let mut s = Stream::default();
        let h = VideoHealth {ordinary: None, input_epoch: Some(5), ..health(9, 10)};
        assert!(!s.permits_preview());
        s.update(h, Instant::now(), 0);
        assert!(s.permits_preview());
        for invalid in [
            VideoHealth {ordinary: Some(true), ..h}, // Legacy Host.
            VideoHealth {ordinary: Some(false), ..h},
            VideoHealth {repair: true, ..h},
            VideoHealth {input_epoch: None, ..h},
            VideoHealth {latest: None, ..h},
        ] {
            s.update(invalid, Instant::now(), 0);
            assert!(!s.permits_preview());
        }
        s.update(h, Instant::now()-Duration::from_secs(2), 0);
        s.display.lock().presented(VideoPresented {epoch:9,seq:10},1.);
        assert!(!s.permits_preview());
        s.update(h, Instant::now(), 0);
        s.holding = true;
        assert!(!s.permits_preview());
        s.holding = false;
        s.visibility.change(false,true);
        assert!(!s.permits_preview());
        s.clear_source();
        s.visibility.change(true,true);
        s.visibility.stopped();
        assert!(!s.permits_preview());
    }

    #[test]
    fn visible_generation_requires_non_skipped_metal_receipt_and_live_health() {
        let mut s = Stream::default();
        let ack = VideoPresented { epoch: 9, seq: 10 };
        let h = VideoHealth {
            epoch: 9,
            repair: false,
            input_epoch: None,
            ordinary: Some(true),
            preview: None,
            latest: Some(10),
            window: None,
        };
        s.update(h, Instant::now(), 0);
        s.display.lock().presented(ack, 0.);
        assert_eq!(s.receipt(), None);
        s.display.lock().presented(ack, 12.);
        s.display.lock().last.as_mut().unwrap().2 -= Duration::from_secs(600);
        assert_eq!(s.receipt(), Some(ack));
        s.update(
            VideoHealth {
                latest: Some(11),
                ..h
            },
            Instant::now(),
            0,
        );
        assert_eq!(s.receipt(), Some(ack));
        s.behind.as_mut().unwrap().1 -= Duration::from_secs(1);
        assert_eq!(s.receipt(), None);
        let old = s.display.clone();
        s.invalidate();
        s.update(VideoHealth { epoch: 10, ..h }, Instant::now(), 0);
        old.lock().presented(VideoPresented { seq: 11, ..ack }, 13.);
        assert_eq!(s.receipt(), None);
        s.display
            .lock()
            .presented(VideoPresented { epoch: 10, ..ack }, 14.);
        assert!(s.receipt().is_some());
        s.health.as_mut().unwrap().1 -= Duration::from_secs(1);
        assert!(s.stalled());
    }

    #[test]
    fn startup_times_use_the_current_request_and_only_real_presentations() {
        let (tx, rx) = mpsc::sync_channel(2);
        let mut s = Stream {
            log: Some(tx),
            ..Default::default()
        };
        s.begin_video_request(60);
        let at = Instant::now();
        s.request_written(at, at, 27);
        s.first_decode = Some(Instant::now());
        let frame = VideoPresented { epoch: 1, seq: 1 };
        s.display.lock().presented(frame, 0.);
        assert!(s.display.lock().first_presented.is_none());
        s.display.lock().presented(frame, 12.);
        s.window -= Duration::from_secs(1);
        s.sample(1, 1, 0, DecoderMetrics::default(), None, None, AvSyncSnapshot::default());
        let row: serde_json::Value = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        assert!(row["client_startup"]["first_decode_ms"].is_number());
        assert!(row["client_startup"]["first_present_callback_ms"].is_number());
        assert!(row["client_startup"]["write_to_present_callback_us"].is_number());
        assert_eq!(row["client_startup"]["present_epoch_seq"], json!([1, 1]));
        s.invalidate();
        s.begin_video_request(60);
        s.window -= Duration::from_secs(1);
        s.sample(1, 1, 0, DecoderMetrics::default(), None, None, AvSyncSnapshot::default());
        let row: serde_json::Value = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        assert!(row["client_startup"]["first_decode_ms"].is_null());
        assert!(row["client_startup"]["first_present_callback_ms"].is_null());
    }

    #[test]
    fn new_requests_discard_old_startup_events_and_distinguish_occlusion() {
        let (tx, rx) = mpsc::sync_channel(2);
        let mut s = Stream {
            log: Some(tx),
            ..Default::default()
        };
        s.begin_video_request(60);
        let old = Instant::now();
        s.invalidate();
        s.begin_video_request(60);
        s.request_written(old, old, 999);
        assert!(s.written.is_none());
        let start = Instant::now();
        s.request_written(start, start + Duration::from_micros(17), 91);
        s.update(health(3, 1), Instant::now(), 0);
        for epoch in [2, 3] {
            s.update_metrics(NetworkVideoMetrics {
                first_key: Some((epoch, 1, start + Duration::from_millis(270))),
                frames_received: 1,
                keys_received: 1,
                ..Default::default()
            });
        }
        s.first_decode = Some(start + Duration::from_millis(291));
        s.note_suspension();
        s.window -= Duration::from_secs(1);
        s.sample(1, 1, 0, DecoderMetrics::default(), None, None, AvSyncSnapshot::default());
        let row: serde_json::Value = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        let startup = &row["client_startup"];
        assert_eq!(startup["connect_to_welcome_ms"], 91);
        assert_eq!(startup["request_number"], 2);
        assert_eq!(startup["write_us"], 17);
        assert_eq!(startup["write_to_key_us"], 270000);
        assert_eq!(startup["key_epoch_seq"], json!([3, 1]));
        assert_eq!(startup["write_to_decode_us"], 291000);
        assert!(startup["write_to_present_callback_us"].is_null());
        assert!(startup["write_to_suspend_us"].is_number());
        assert_eq!(row["receive_total"]["keys"], 1);
        assert!(s.receipt().is_none());
    }

    #[test]
    fn peaks_repeats_and_zero_rate_windows_are_measured_without_payloads() {
        let (tx, rx) = mpsc::sync_channel(2);
        let mut s = Stream {
            log: Some(tx),
            ..Default::default()
        };
        let ack = VideoPresented { epoch: 3, seq: 7 };
        s.display.lock().presented(ack, 10.);
        s.display.lock().presented(ack, 10.01);
        s.display
            .lock()
            .presented(VideoPresented { seq: 8, ..ack }, 10.05);
        s.window -= Duration::from_secs(1);
        s.host = Some(HostWindow {
            duration_ms: 1000,
            bytes: 125000,
            ..Default::default()
        });
        s.sample(
            5,
            5,
            1,
            DecoderMetrics { drops: 2, peak_us: 888, queue_full: 1 },
            Some(4),
            Some("never record arbitrary host text"),
            AvSyncSnapshot::default(),
        );
        s.window -= Duration::from_secs(1);
        s.sample(5, 5, 1, DecoderMetrics { drops: 2, queue_full: 1, ..Default::default() }, None, None, AvSyncSnapshot::default());
        let first: serde_json::Value = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        let next: serde_json::Value = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        assert_eq!(first["present"], 2);
        assert_eq!(first["over_33ms"], 1);
        assert_eq!(first["interval_peak_seq"], 8);
        assert_eq!(first["send_mbps"], 1.);
        assert_eq!(first["decode_drops"], 2);
        assert_eq!(first["decode_queue_full"], 1);
        assert!(first["encoder"].is_null());
        assert_eq!(next["decode_drops"], 0);
        assert_eq!(next["present_fps"], 0.);
        assert!(next["send_mbps"].is_null());
    }

    #[test]
    fn reduced_pictures_keep_the_desktop_geometry_only_when_negotiated() {
        let mut stream = Stream { desktop_size: Some((3840, 2160)), ..Default::default() };
        assert_eq!(stream.display_size((1920, 1080)), (1920, 1080));
        stream.adaptive_encoding = true;
        assert_eq!(stream.display_size((1920, 1080)), (3840, 2160));
        assert_eq!(stream.display_size((2560, 1440)), (2560, 1440));
        stream.adaptive_encoding_steps = true;
        assert_eq!(stream.display_size((2560, 1440)), (3840, 2160));
        assert_eq!(stream.display_size((2558, 1440)), (2558, 1440));
        stream.clear_source();
        assert_eq!(stream.display_size((1920, 1080)), (1920, 1080));
    }

    #[test]
    fn native_and_half_size_surfaces_share_clipping_and_pointer_coordinates() {
        use crate::model::state::ScaleMode;
        use crate::model::viewport::{PointF, RectF, SizeF, effective_video_rect, normalized_video_point};

        let stream = Stream {
            desktop_size: Some((3840, 2160)),
            adaptive_encoding: true,
            adaptive_encoding_steps: true,
            ..Default::default()
        };
        let canvas = SizeF { width: 1440., height: 900. };
        for decoded in [(1920, 1080), (2560, 1440), (3840, 2160)] {
            let (w, h) = stream.display_size(decoded);
            for (mode, expected) in [
                (ScaleMode::Original1to1, RectF { x: -1200., y: -630., width: 3840., height: 2160. }),
                (ScaleMode::FitWindow, RectF { x: 0., y: 45., width: 1440., height: 810. }),
            ] {
                assert_eq!(effective_video_rect(canvas, w, h, mode), expected);
                let map = |x, y, drag| normalized_video_point(PointF { x, y }, canvas, w, h, mode, drag);
                for x in [0., 360., 720., 1439.] {
                    for y in [0., 45., 450., 855., 899.] {
                        let p = map(x, y, false);
                        if !expected.contains(PointF { x, y }) {
                            assert!(p.is_none());
                            assert_eq!(map(x, y, true).unwrap().y, if y < 45. { 0. } else { 1. });
                            continue;
                        }
                        let p = p.unwrap();
                        assert!((expected.x + p.x * expected.width - x).abs() < 0.001);
                        assert!((expected.y + p.y * expected.height - y).abs() < 0.001);
                    }
                }
                let click = map(360., 450., false).unwrap();
                assert_eq!(click.x * 3840., if mode == ScaleMode::Original1to1 { 1560. } else { 960. });
            }
        }
    }
}
