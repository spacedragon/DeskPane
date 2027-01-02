use deskpane_i18n as tr;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Base network audio ring-buffer latency configured on `NetworkAudioPlayer` (ms).
pub const BASE_AUDIO_TARGET_LATENCY_MS: f64 = 24.0;
/// Maximum video pacing hold delay in Media mode (ms).
/// Kept well below the 500 ms `behind` / 750 ms `stalled` watchdogs and within safe IOSurface pool depth.
pub const MAX_MEDIA_VIDEO_HOLD_MS: f64 = 150.0;
/// Maximum extra audio target buffer boost in Media mode (ms).
/// Added on top of `BASE_AUDIO_TARGET_LATENCY_MS` (24 + 60 = 84 ms total, well within 341 ms ring capacity).
pub const MAX_MEDIA_AUDIO_EXTRA_MS: f64 = 60.0;
/// Maximum number of decoded frames queued in the Media video pacer (protects VideoToolbox IOSurface pool).
pub const MAX_PACED_VIDEO_FRAMES: usize = 8;

/// Deadband around zero residual offset (ms) to avoid unnecessary actuator chatter.
const SYNC_DEADBAND_MS: f64 = 6.0;
/// Video hold slew rate in Media mode (ms of delay change per second). Smooth and imperceptible.
const VIDEO_HOLD_SLEW_MS_PER_SEC: f64 = 45.0;
/// Audio extra-buffer setpoint slew rate (ms per second).
/// Strictly below the SPSC ring buffer PI loop's 5.0 ms/s (+/- 5000 ppm) authority so it never fights or saturates PI!
const AUDIO_EXTRA_SLEW_UP_MS_PER_SEC: f64 = 3.0;
const AUDIO_EXTRA_SLEW_DOWN_MS_PER_SEC: f64 = 3.5;

/// Baseline systematic estimation error (ms) inherent to current Windows Host sampling points
/// (WASAPI shared loopback polling/drain delay + Opus FIFO remainder + DXGI acquire vs DWM present).
const BASE_HOST_ESTIMATION_UNCERTAINTY_MS: f64 = 6.0;

/// Rolling median window size for outlier-resistant AV offset estimation.
const MEDIAN_WINDOW: usize = 9;
/// Minimum valid samples before declaring `Locked`.
const MIN_LOCK_SAMPLES: usize = 4;
/// Maximum plausible raw offset before rejecting as outlier (ms).
const MAX_PLAUSIBLE_OFFSET_MS: f64 = 1_500.0;
/// Outlier jump threshold relative to current estimate (ms).
const OUTLIER_JUMP_MS: f64 = 140.0;
/// Consecutive large jumps required to accept a genuine step change (e.g. route/encoder latency shift).
const STEP_CONFIRM_COUNT: u32 = 4;

/// If no video presentation occurred within this duration, mark video as static/stale.
const VIDEO_STALE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// If audio output clock timestamp lags current Mac monotonic clock by more than this, audio is stale.
const AUDIO_CLOCK_STALE_NS: u64 = 500_000_000;

/// User-selected synchronization policy in the Control Center (persisted, defaults to `Auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncModePolicy {
    #[default]
    Auto,
    Game,
    Media,
}

impl SyncModePolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => tr::auto(),
            Self::Game => tr::scene_game(),
            Self::Media => tr::scene_media(),
        }
    }
}

/// Active effective runtime mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveSyncMode {
    #[default]
    Office,
    Game,
    Media,
}

impl EffectiveSyncMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Office => tr::scene_office(),
            Self::Game => tr::scene_game(),
            Self::Media => tr::scene_media(),
        }
    }
}

/// Validity state of AV synchronization measurement. Unknown/unavailable states NEVER report `0 ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncValidity {
    Locked,
    Measuring,
    NoAudio,
    NoVideo,
    StaticVideo,
    AudioMuted,
    AudioStale,
    DeviceSwitching,
    ProtectedDesktop,
    WindowHidden,
    #[default]
    Disconnected,
}

impl SyncValidity {
    pub fn is_valid(self) -> bool {
        matches!(self, Self::Locked)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Locked => tr::sync_locked(),
            Self::Measuring => tr::sync_measuring(),
            Self::NoAudio => tr::sync_no_audio(),
            Self::NoVideo => tr::sync_no_video(),
            Self::StaticVideo => tr::sync_static(),
            Self::AudioMuted => tr::muted(),
            Self::AudioStale => tr::sync_audio_stale(),
            Self::DeviceSwitching => tr::sync_switching(),
            Self::ProtectedDesktop => tr::sync_protected(),
            Self::WindowHidden => tr::sync_hidden(),
            Self::Disconnected => tr::not_connected(),
        }
    }
}

/// Snapshot of the macOS realtime audio output clock read lock-free from `NetworkAudioPlayer`.
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioClockObservation {
    pub valid: bool,
    pub is_active: bool,
    pub is_muted: bool,
    pub has_active_signal: bool,
    pub generation: u64,
    /// Unwrapped 64-bit Host QPC timestamp (microseconds) of the audio sample at `mac_host_time_ns`.
    pub host_ts_us: u64,
    /// Exact macOS `mach_absolute_time()` (nanoseconds) when that sample reaches acoustic output
    /// (including CoreAudio device/stream hardware output latency).
    pub mac_host_time_ns: u64,
    pub ring_latency_ms: f64,
    pub hw_output_latency_ms: f64,
    pub drift_ppm: f64,
    pub input_peak_dbfs: f64,
    pub underrun_count: u64,
    pub overrun_count: u64,
    pub rx_packets: u64,
    pub lost_packets: u64,
}

/// Read-only AV sync status snapshot for Performance Stats overlay, JSONL telemetry, and UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct AvSyncSnapshot {
    pub policy: SyncModePolicy,
    pub effective_mode: EffectiveSyncMode,
    pub validity: SyncValidity,
    /// Residual display-vs-audio offset in ms (`+` = video behind audio, `-` = video ahead of audio).
    /// Always `None` when `!validity.is_valid()` — NEVER uses `0.0` to represent unknown!
    pub offset_ms: Option<f64>,
    /// Unfiltered instantaneous residual offset from the latest valid sample, or `None`.
    pub raw_offset_ms: Option<f64>,
    /// Explicit estimation uncertainty (±ms) combining Host sampling bounds and observed jitter.
    pub uncertainty_ms: Option<f64>,
    /// Natural (zero-extra-buffering) reconstructed offset in ms, or `None`.
    pub natural_offset_ms: Option<f64>,
    /// Currently applied video pacing hold in ms (`0.0` in Office and Game modes).
    pub video_hold_ms: f64,
    /// Currently applied extra audio buffer target offset in ms (`0.0` in Office and Game modes once settled).
    pub audio_extra_ms: f64,
    /// Reported macOS audio hardware output latency in ms (e.g. ~3–8 ms speakers, ~150–200 ms Bluetooth).
    pub audio_hw_latency_ms: Option<f64>,
    /// Current audio ring buffer fill latency in ms.
    pub audio_ring_latency_ms: Option<f64>,
    pub sample_count: u64,
}

impl AvSyncSnapshot {
    pub fn mode_badge(&self) -> String {
        match self.policy {
            SyncModePolicy::Auto => tr::mode_auto(self.effective_mode.label()),
            SyncModePolicy::Game => tr::mode_manual_game().to_string(),
            SyncModePolicy::Media => tr::mode_manual_media().to_string(),
        }
    }
}

/// Core cross-stream AV synchronization estimator and smooth bounded actuator controller.
///
/// Design invariants:
/// - **Game mode**: zero video pacing hold immediately; audio extra buffer smoothly decays to 0 ms.
///   Dropped video frames or sync loss NEVER stall input or audio.
/// - **Media mode**: smoothly aligns video presentation to audio acoustic output using:
///   1. Bounded video pacing hold (`0..150 ms`) when video naturally leads audio (`natural_offset < 0`),
///   2. Bounded audio ring-buffer target setpoint boost (`0..60 ms`, slewed `<= 3 ms/s` so it never
///      fights the ring buffer's internal `±5 ms/s` PI clock-drift controller) when video lags audio.
/// - **Never reports 0 for unknown**: every non-locked state returns `offset_ms: None`.
pub struct AvSyncEngine {
    policy: SyncModePolicy,
    effective_mode: EffectiveSyncMode,

    // Lifecycle / environment flags
    connected: bool,
    video_active: bool,
    window_hidden: bool,
    protected_desktop: bool,

    // Clock tracking state
    last_video_epoch: Option<u32>,
    last_audio_generation: Option<u64>,
    last_audio_underruns: u64,
    last_video_present_at: Option<Instant>,
    last_audio_obs: Option<AudioClockObservation>,
    device_switching_until: Option<Instant>,

    // Robust offset filter state (stores recent residual & natural offsets in ms)
    residual_window: VecDeque<f64>,
    natural_window: VecDeque<f64>,
    smoothed_residual_ms: Option<f64>,
    smoothed_natural_ms: Option<f64>,
    raw_residual_ms: Option<f64>,
    measured_jitter_ms: f64,
    outlier_streak: u32,
    sample_count: u64,

    // Smooth actuator states
    desired_video_hold_ms: f64,
    applied_video_hold_ms: f64,
    desired_audio_extra_ms: f64,
    applied_audio_extra_ms: f64,
    last_slew_at: Option<Instant>,
}

impl Default for AvSyncEngine {
    fn default() -> Self {
        Self::new(SyncModePolicy::Auto)
    }
}

impl AvSyncEngine {
    pub fn new(policy: SyncModePolicy) -> Self {
        let effective_mode = match policy {
            SyncModePolicy::Media => EffectiveSyncMode::Media,
            SyncModePolicy::Auto => EffectiveSyncMode::Office,
            SyncModePolicy::Game => EffectiveSyncMode::Game,
        };
        Self {
            policy,
            effective_mode,
            connected: false,
            video_active: false,
            window_hidden: false,
            protected_desktop: false,
            last_video_epoch: None,
            last_audio_generation: None,
            last_audio_underruns: 0,
            last_video_present_at: None,
            last_audio_obs: None,
            device_switching_until: None,
            residual_window: VecDeque::with_capacity(MEDIAN_WINDOW + 1),
            natural_window: VecDeque::with_capacity(MEDIAN_WINDOW + 1),
            smoothed_residual_ms: None,
            smoothed_natural_ms: None,
            raw_residual_ms: None,
            measured_jitter_ms: 0.0,
            outlier_streak: 0,
            sample_count: 0,
            desired_video_hold_ms: 0.0,
            applied_video_hold_ms: 0.0,
            desired_audio_extra_ms: 0.0,
            applied_audio_extra_ms: 0.0,
            last_slew_at: None,
        }
    }

    pub fn policy(&self) -> SyncModePolicy {
        self.policy
    }

    pub fn effective_mode(&self) -> EffectiveSyncMode {
        self.effective_mode
    }

    pub fn set_policy(&mut self, policy: SyncModePolicy, now: Instant) {
        self.policy = policy;
        match policy {
            SyncModePolicy::Game => self.set_effective_mode(EffectiveSyncMode::Game, now),
            SyncModePolicy::Media => self.set_effective_mode(EffectiveSyncMode::Media, now),
            SyncModePolicy::Auto => {}
        }
    }

    /// Updates effective mode (called by `ModeClassifier` in Auto mode or directly on manual lock).
    /// Smoothly transitions actuators without reconnecting, restarting decode, or forcing keyframes.
    pub fn set_effective_mode(&mut self, mode: EffectiveSyncMode, now: Instant) {
        if self.effective_mode == mode {
            return;
        }
        self.effective_mode = mode;
        if mode != EffectiveSyncMode::Media {
            // Fast return to low latency: drop video pacing hold immediately;
            // audio extra buffer slews down smoothly to avoid any audible click or PI fight.
            self.desired_video_hold_ms = 0.0;
            self.applied_video_hold_ms = 0.0;
            self.desired_audio_extra_ms = 0.0;
        } else {
            self.recompute_targets();
        }
        self.last_slew_at = Some(now);
    }

    pub fn on_connected(&mut self, now: Instant) {
        self.connected = true;
        self.protected_desktop = false;
        self.clear_measurements();
        self.applied_video_hold_ms = 0.0;
        self.desired_video_hold_ms = 0.0;
        self.applied_audio_extra_ms = 0.0;
        self.desired_audio_extra_ms = 0.0;
        self.last_slew_at = Some(now);
    }

    pub fn on_disconnected(&mut self) {
        self.connected = false;
        self.video_active = false;
        self.protected_desktop = false;
        self.last_video_epoch = None;
        self.last_audio_generation = None;
        self.last_audio_obs = None;
        self.clear_measurements();
        self.desired_video_hold_ms = 0.0;
        self.applied_video_hold_ms = 0.0;
        self.desired_audio_extra_ms = 0.0;
        self.applied_audio_extra_ms = 0.0;
    }

    pub fn set_video_active(&mut self, active: bool) {
        if self.video_active != active {
            self.video_active = active;
            if !active {
                self.last_video_present_at = None;
                self.desired_video_hold_ms = 0.0;
                self.applied_video_hold_ms = 0.0;
                self.desired_audio_extra_ms = 0.0;
            }
        }
    }

    pub fn set_window_hidden(&mut self, hidden: bool) {
        if self.window_hidden != hidden {
            self.window_hidden = hidden;
            if hidden {
                self.desired_video_hold_ms = 0.0;
                self.applied_video_hold_ms = 0.0;
                self.desired_audio_extra_ms = 0.0;
                self.clear_measurements();
            }
        }
    }

    pub fn set_protected_desktop(&mut self, protected: bool) {
        if self.protected_desktop != protected {
            self.protected_desktop = protected;
            if protected {
                self.desired_video_hold_ms = 0.0;
                self.applied_video_hold_ms = 0.0;
                self.desired_audio_extra_ms = 0.0;
                self.clear_measurements();
            }
        }
    }

    pub fn on_video_epoch_change(&mut self, new_epoch: Option<u32>) {
        if self.last_video_epoch != new_epoch {
            self.last_video_epoch = new_epoch;
            // Keep prior audio generation; only reset stale presentation timestamp so we wait for
            // a presented frame from the new generation without fighting audio.
            self.last_video_present_at = None;
        }
    }

    fn clear_measurements(&mut self) {
        self.residual_window.clear();
        self.natural_window.clear();
        self.smoothed_residual_ms = None;
        self.smoothed_natural_ms = None;
        self.raw_residual_ms = None;
        self.measured_jitter_ms = 0.0;
        self.outlier_streak = 0;
        self.last_video_present_at = None;
    }

    /// Current video hold delay to apply to newly decoded frames in Media mode (`0.0` in Office and Game modes).
    pub fn applied_video_hold_ms(&self) -> f64 {
        if self.effective_mode != EffectiveSyncMode::Media {
            0.0
        } else {
            self.applied_video_hold_ms.clamp(0.0, MAX_MEDIA_VIDEO_HOLD_MS)
        }
    }

    /// Current extra audio buffer latency target (ms) to send to `NetworkAudioPlayer` (`0..60 ms`).
    pub fn applied_audio_extra_ms(&self) -> f64 {
        self.applied_audio_extra_ms
            .clamp(0.0, MAX_MEDIA_AUDIO_EXTRA_MS)
    }

    /// Periodic maintenance tick (e.g. every 50–200 ms) to handle audio-only / static-video /
    /// device-switch states and slew actuators smoothly even when video stops arriving.
    pub fn tick(&mut self, now: Instant, now_mac_ns: u64, audio: AudioClockObservation) {
        self.observe_audio_state(now, audio);
        let validity = self.compute_validity(now, now_mac_ns);
        if !validity.is_valid() && validity != SyncValidity::Measuring {
            // Release extra buffers smoothly when sync is not actionable (muted, no audio, static, etc.)
            self.desired_video_hold_ms = 0.0;
            self.desired_audio_extra_ms = 0.0;
        } else if self.effective_mode != EffectiveSyncMode::Media {
            self.desired_video_hold_ms = 0.0;
            self.applied_video_hold_ms = 0.0;
            self.desired_audio_extra_ms = 0.0;
        }
        self.slew_actuators(now);
    }

    fn observe_audio_state(&mut self, now: Instant, audio: AudioClockObservation) {
        if audio.is_active && audio.generation != 0 {
            if let Some(prev_gen) = self.last_audio_generation {
                if prev_gen != audio.generation {
                    // Audio device switch or Host audio stream discontinuity: clear old clock filter
                    // and re-lock cleanly to the new hardware/stream latency!
                    self.clear_measurements();
                    self.device_switching_until = Some(now + Duration::from_millis(600));
                }
            }
            self.last_audio_generation = Some(audio.generation);
        }
        if audio.underrun_count > self.last_audio_underruns {
            self.last_audio_underruns = audio.underrun_count;
            // Don't let an underrun spike corrupt the filter; reset outlier streak.
            self.outlier_streak = 0;
        }
        self.last_audio_obs = Some(audio);
    }

    /// Records a real display presentation callback (`MTLDrawable.presentedTime`) paired with a
    /// realtime CoreAudio output sample clock snapshot (`mHostTime + hwOutputLatency`).
    ///
    /// - `epoch`: video stream generation.
    /// - `video_host_ts_us`: unwrapped 64-bit Host QPC timestamp of this video frame (`0` = unknown).
    /// - `video_present_mac_ns`: `MTLDrawable.presentedTime` converted to Mach uptime nanoseconds.
    /// - `frame_hold_ms`: exact pacing delay this specific frame waited in `VideoPacingQueue`.
    /// - `audio`: realtime audio clock snapshot from `NetworkAudioPlayer`.
    /// - `now`: monotonic `Instant` for staleness and slew-rate calculations.
    pub fn on_video_presented(
        &mut self,
        epoch: u32,
        video_host_ts_us: u64,
        video_present_mac_ns: u64,
        frame_hold_ms: f64,
        audio: AudioClockObservation,
        now: Instant,
    ) {
        self.connected = true;
        self.video_active = true;
        self.protected_desktop = false;
        self.last_video_epoch = Some(epoch);
        self.last_video_present_at = Some(now);
        self.observe_audio_state(now, audio);

        if self.window_hidden
            || video_host_ts_us == 0
            || video_present_mac_ns == 0
            || !audio.is_active
            || audio.is_muted
            || !audio.valid
            || audio.host_ts_us == 0
            || audio.mac_host_time_ns == 0
        {
            self.slew_actuators(now);
            return;
        }

        // Check audio clock freshness relative to video presentation time.
        let clock_age_ns = video_present_mac_ns.abs_diff(audio.mac_host_time_ns);
        if clock_age_ns > AUDIO_CLOCK_STALE_NS {
            self.slew_actuators(now);
            return;
        }

        // Core cross-stream sync formula (both M_v and M_a in Mach ns, both H_v and H_a in Host QPC us):
        //   residual_us = (M_v - M_a) - (H_v - H_a)
        // Positive residual => video is presented LATER than audio (video behind / audio early).
        // Negative residual => video is presented EARLIER than audio (video ahead / audio late).
        let mac_diff_us = (video_present_mac_ns as i128 - audio.mac_host_time_ns as i128) as f64 / 1000.0;
        let host_diff_us = (video_host_ts_us as i128 - audio.host_ts_us as i128) as f64;
        let residual_ms = (mac_diff_us - host_diff_us) / 1000.0;

        if !residual_ms.is_finite() || residual_ms.abs() > MAX_PLAUSIBLE_OFFSET_MS {
            self.slew_actuators(now);
            return;
        }

        // Reconstruct zero-extra-buffering natural offset so closed-loop actuators never oscillate:
        //   residual = natural + frame_hold_ms - (ring_latency_ms - BASE_AUDIO_TARGET_LATENCY_MS)
        //   => natural = residual - frame_hold_ms + (ring_latency_ms - BASE_AUDIO_TARGET_LATENCY_MS)
        let audio_ring_delta_ms = (audio.ring_latency_ms - BASE_AUDIO_TARGET_LATENCY_MS)
            .clamp(-15.0, MAX_MEDIA_AUDIO_EXTRA_MS + 25.0);
        let clamped_hold_ms = frame_hold_ms.clamp(0.0, MAX_MEDIA_VIDEO_HOLD_MS);
        let natural_ms = residual_ms - clamped_hold_ms + audio_ring_delta_ms;

        // Outlier rejection with step-change detection (e.g., sudden network/HW latency shift).
        if let Some(prev_nat) = self.smoothed_natural_ms {
            if (natural_ms - prev_nat).abs() > OUTLIER_JUMP_MS {
                self.outlier_streak += 1;
                if self.outlier_streak < STEP_CONFIRM_COUNT {
                    self.slew_actuators(now);
                    return;
                }
                // Confirmed sustained step change: reset rolling windows to re-lock fast.
                self.residual_window.clear();
                self.natural_window.clear();
                self.smoothed_residual_ms = None;
                self.smoothed_natural_ms = None;
                self.outlier_streak = 0;
            } else {
                self.outlier_streak = 0;
            }
        }

        self.device_switching_until = None;
        self.raw_residual_ms = Some(residual_ms);
        self.sample_count = self.sample_count.saturating_add(1);

        if self.residual_window.len() >= MEDIAN_WINDOW {
            self.residual_window.pop_front();
        }
        self.residual_window.push_back(residual_ms);

        if self.natural_window.len() >= MEDIAN_WINDOW {
            self.natural_window.pop_front();
        }
        self.natural_window.push_back(natural_ms);

        let med_res = median(&self.residual_window);
        let med_nat = median(&self.natural_window);
        let mad_res = mad(&self.residual_window, med_res);

        // Smooth EWMA on top of rolling median for rock-solid display & control.
        let alpha = if self.residual_window.len() < MIN_LOCK_SAMPLES {
            0.5
        } else {
            0.18
        };
        self.smoothed_residual_ms = Some(match self.smoothed_residual_ms {
            Some(prev) => prev + alpha * (med_res - prev),
            None => med_res,
        });
        self.smoothed_natural_ms = Some(match self.smoothed_natural_ms {
            Some(prev) => prev + alpha * (med_nat - prev),
            None => med_nat,
        });
        // Scale MAD (~1.4826 * MAD approximates sigma) for jitter uncertainty estimate.
        self.measured_jitter_ms =
            self.measured_jitter_ms * 0.8 + (mad_res * 1.4826).clamp(0.0, 80.0) * 0.2;

        self.recompute_targets();
        self.slew_actuators(now);
    }

    fn recompute_targets(&mut self) {
        if self.effective_mode != EffectiveSyncMode::Media {
            self.desired_video_hold_ms = 0.0;
            self.desired_audio_extra_ms = 0.0;
            return;
        }
        if self.natural_window.len() < MIN_LOCK_SAMPLES {
            return;
        }
        let Some(nat) = self.smoothed_natural_ms else {
            return;
        };

        if nat < -SYNC_DEADBAND_MS {
            // Video naturally leads audio -> hold video up to MAX_MEDIA_VIDEO_HOLD_MS; audio stays at base 24 ms.
            let target_hold = (-nat).clamp(0.0, MAX_MEDIA_VIDEO_HOLD_MS);
            if (target_hold - self.desired_video_hold_ms).abs() > 3.0 || self.desired_video_hold_ms == 0.0 {
                self.desired_video_hold_ms = target_hold;
            }
            self.desired_audio_extra_ms = 0.0;
        } else if nat > SYNC_DEADBAND_MS {
            // Video naturally lags audio -> release video hold to 0; raise audio target buffer up to +60 ms.
            self.desired_video_hold_ms = 0.0;
            let target_audio = nat.clamp(0.0, MAX_MEDIA_AUDIO_EXTRA_MS);
            if (target_audio - self.desired_audio_extra_ms).abs() > 3.0 || self.desired_audio_extra_ms == 0.0 {
                self.desired_audio_extra_ms = target_audio;
            }
        } else {
            // Naturally aligned within deadband: keep extra buffering at zero.
            self.desired_video_hold_ms = 0.0;
            self.desired_audio_extra_ms = 0.0;
        }
    }

    fn slew_actuators(&mut self, now: Instant) {
        let dt_secs = self
            .last_slew_at
            .map(|prev| now.saturating_duration_since(prev).as_secs_f64())
            .unwrap_or(0.0)
            .clamp(0.0, 0.5);
        self.last_slew_at = Some(now);

        if self.effective_mode != EffectiveSyncMode::Media {
            self.applied_video_hold_ms = 0.0;
        } else if dt_secs > 0.0 {
            let max_step = VIDEO_HOLD_SLEW_MS_PER_SEC * dt_secs;
            let diff = self.desired_video_hold_ms - self.applied_video_hold_ms;
            self.applied_video_hold_ms = (self.applied_video_hold_ms
                + diff.clamp(-max_step, max_step))
            .clamp(0.0, MAX_MEDIA_VIDEO_HOLD_MS);
        }

        if dt_secs > 0.0 {
            let diff = self.desired_audio_extra_ms - self.applied_audio_extra_ms;
            let step = if diff >= 0.0 {
                diff.min(AUDIO_EXTRA_SLEW_UP_MS_PER_SEC * dt_secs)
            } else {
                diff.max(-AUDIO_EXTRA_SLEW_DOWN_MS_PER_SEC * dt_secs)
            };
            self.applied_audio_extra_ms = (self.applied_audio_extra_ms + step)
                .clamp(0.0, MAX_MEDIA_AUDIO_EXTRA_MS);
            if self.applied_audio_extra_ms < 0.05 && self.desired_audio_extra_ms == 0.0 {
                self.applied_audio_extra_ms = 0.0;
            }
        }
    }

    fn compute_validity(&self, now: Instant, now_mac_ns: u64) -> SyncValidity {
        if !self.connected {
            return SyncValidity::Disconnected;
        }
        if self.window_hidden {
            return SyncValidity::WindowHidden;
        }
        if self.protected_desktop {
            return SyncValidity::ProtectedDesktop;
        }
        if !self.video_active {
            return SyncValidity::NoVideo;
        }
        if self
            .device_switching_until
            .is_some_and(|until| now < until)
        {
            return SyncValidity::DeviceSwitching;
        }
        let Some(audio) = self.last_audio_obs else {
            return SyncValidity::NoAudio;
        };
        if !audio.is_active {
            return SyncValidity::NoAudio;
        }
        if audio.is_muted {
            return SyncValidity::AudioMuted;
        }
        if !audio.valid || audio.host_ts_us == 0 || audio.mac_host_time_ns == 0 {
            return SyncValidity::AudioStale;
        }
        if now_mac_ns > 0 && now_mac_ns.abs_diff(audio.mac_host_time_ns) > AUDIO_CLOCK_STALE_NS {
            return SyncValidity::AudioStale;
        }
        let Some(last_v) = self.last_video_present_at else {
            return SyncValidity::Measuring;
        };
        if now.saturating_duration_since(last_v) > VIDEO_STALE_TIMEOUT {
            return SyncValidity::StaticVideo;
        }
        if self.residual_window.len() < MIN_LOCK_SAMPLES || self.smoothed_residual_ms.is_none() {
            return SyncValidity::Measuring;
        }
        SyncValidity::Locked
    }

    pub fn snapshot(&self, now: Instant, now_mac_ns: u64) -> AvSyncSnapshot {
        let validity = self.compute_validity(now, now_mac_ns);
        let (offset_ms, raw_offset_ms, uncertainty_ms, natural_offset_ms) = if validity.is_valid() {
            let unc = (BASE_HOST_ESTIMATION_UNCERTAINTY_MS + self.measured_jitter_ms).clamp(
                BASE_HOST_ESTIMATION_UNCERTAINTY_MS,
                99.0,
            );
            (
                self.smoothed_residual_ms,
                self.raw_residual_ms,
                Some(unc),
                self.smoothed_natural_ms,
            )
        } else {
            // Strictly NEVER emit 0.0 for unknown/unavailable states.
            (None, None, None, None)
        };
        let (audio_hw_latency_ms, audio_ring_latency_ms) = match self.last_audio_obs {
            Some(a) if a.is_active && a.valid => {
                (Some(a.hw_output_latency_ms), Some(a.ring_latency_ms))
            }
            _ => (None, None),
        };
        AvSyncSnapshot {
            policy: self.policy,
            effective_mode: self.effective_mode,
            validity,
            offset_ms,
            raw_offset_ms,
            uncertainty_ms,
            natural_offset_ms,
            video_hold_ms: self.applied_video_hold_ms(),
            audio_extra_ms: self.applied_audio_extra_ms(),
            audio_hw_latency_ms,
            audio_ring_latency_ms,
            sample_count: self.sample_count,
        }
    }
}

/// Entry held in the bounded decoded video pacing queue (Media mode only).
pub struct PacedVideoFrame<T> {
    pub frame: T,
    pub epoch: u32,
    pub enqueued_at: Instant,
    pub release_at: Instant,
}

/// Bounded FIFO pacer for decoded video frames.
///
/// - In Game mode (`hold_ms <= 0`): never delays frames; draining immediately returns the newest frame.
/// - In Media mode (`hold_ms > 0`): releases each frame at its scheduled `release_at` (capped to
///   `MAX_MEDIA_VIDEO_HOLD_MS` and `MAX_PACED_VIDEO_FRAMES`) without ever blocking audio or input.
pub struct VideoPacingQueue<T> {
    queue: VecDeque<PacedVideoFrame<T>>,
    dropped_overflow: u64,
    refresh: Duration,
    /// Recent arrivals, to tell a stream faster than the display from jitter.
    arrivals: VecDeque<Instant>,
    /// Release time from which the next frame of a faster stream is kept.
    slot: Option<Instant>,
    /// Newest frame between two slots. Shown if nothing follows it.
    spare: Option<PacedVideoFrame<T>>,
    /// DeskPane modification. With VSync off, frames are not thinned to
    /// refresh slots or held back as spares; they release at their hold
    /// expiry (`pop_due`), keeping the audio-sync hold but not the
    /// refresh quantization.
    unsynced: bool,
}

impl<T> Default for VideoPacingQueue<T> {
    fn default() -> Self {
        Self {
            queue: VecDeque::with_capacity(MAX_PACED_VIDEO_FRAMES + 1),
            dropped_overflow: 0,
            refresh: Duration::from_secs(1) / 60,
            arrivals: VecDeque::with_capacity(ARRIVALS),
            slot: None,
            spare: None,
            unsynced: false,
        }
    }
}

/// Measures a rate over at least 130 ms at 120 fps.
const ARRIVALS: usize = 16;
/// Hard bound on held frames. At this depth, intermediate frames are
/// merged away instead of letting a no-draw burst retain every buffer.
const MAX_PACED_QUEUE: usize = 128;

impl<T> VideoPacingQueue<T> {
    pub fn set_refresh(&mut self, refresh: Duration) {
        self.refresh = refresh;
        self.slot = None;
    }

    /// Enables or disables unsynced release. Enabling promotes any held
    /// spare into the queue. Returns true only when the deadline task
    /// needs to take over a nonempty queue from the display link.
    pub fn set_unsynced(&mut self, unsynced: bool) -> bool {
        let enabling = unsynced && !self.unsynced;
        if enabling {
            if let Some(spare) = self.spare.take() {
                self.queue.push_back(spare);
            }
            self.slot = None;
        }
        self.unsynced = unsynced;
        enabling && !self.queue.is_empty()
    }

    /// Whether the front frame's hold has expired.
    pub fn has_due(&self, now: Instant) -> bool {
        self.queue.front().is_some_and(|front| front.release_at <= now)
    }

    /// The arrival interval implied by recent arrivals, or the display
    /// refresh when too few arrivals have been seen to estimate one.
    fn arrival_interval(&self) -> Duration {
        if self.arrivals.len() >= 2 {
            let span = self.arrivals.back().unwrap()
                .saturating_duration_since(*self.arrivals.front().unwrap());
            return span / (self.arrivals.len() - 1) as u32;
        }
        self.refresh
    }

    /// Frames that can be in flight for `hold_ms` at the arrival rate.
    /// A fixed bound evicts the front before its hold expires whenever
    /// hold * rate exceeds it (for example 100 ms at 90 fps needs 10
    /// frames, not the old fixed 8), so the bound follows the hold.
    fn capacity_for(&self, hold_ms: f64) -> usize {
        let interval_ms = self.arrival_interval().as_secs_f64() * 1_000.0;
        let needed = if interval_ms > 0.0 {
            (hold_ms / interval_ms).ceil() as usize + ARRIVALS / 2
        } else {
            MAX_PACED_VIDEO_FRAMES
        };
        needed.max(MAX_PACED_VIDEO_FRAMES).min(MAX_PACED_QUEUE)
    }

    /// Applies the same spacing to what arrived before the rate was known.
    /// Returns the next slot.
    fn thin(&mut self) -> Instant {
        let (refresh, mut slot) = (self.refresh, None::<Instant>);
        self.queue.retain(|item| {
            let keep = slot.is_none_or(|slot| item.release_at + refresh / 32 >= slot);
            if keep {
                slot = Some(slot.unwrap_or(item.release_at) + refresh);
            }
            keep
        });
        slot.unwrap_or_else(Instant::now)
    }

    /// True if more frames arrive than the display can show.
    fn surplus(&mut self, now: Instant) -> bool {
        if self.arrivals.back().is_some_and(|last| now.saturating_duration_since(*last) > Duration::from_millis(100)) {
            self.arrivals.clear();
        }
        if self.arrivals.len() == ARRIVALS {
            self.arrivals.pop_front();
        }
        self.arrivals.push_back(now);
        let span = now.saturating_duration_since(self.arrivals[0]);
        self.arrivals.len() == ARRIVALS && span.mul_f64(1.15) < self.refresh * (ARRIVALS as u32 - 1)
    }

    pub fn len(&self) -> usize {
        self.queue.len() + usize::from(self.spare.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.spare.is_none()
    }

    /// Only synchronized playback needs refresh ticks to drain the queue.
    /// Unsynced playback notifies the window when the next hold expires.
    pub fn needs_animation_frame(&self) -> bool {
        !self.unsynced && !self.is_empty()
    }

    pub fn dropped_overflow(&self) -> u64 {
        self.dropped_overflow
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.spare = None;
        self.slot = None;
        self.arrivals.clear();
    }

    /// Discards any held frames that do not belong to `keep_epoch`.
    pub fn retain_epoch(&mut self, keep_epoch: u32) {
        self.queue.retain(|item| item.epoch == keep_epoch);
        self.spare = self.spare.take().filter(|item| item.epoch == keep_epoch);
    }

    /// Enqueues a decoded frame with bounded hold delay `hold_ms`.
    pub fn push(&mut self, frame: T, epoch: u32, now: Instant, hold_ms: f64) {
        let clamped_ms = hold_ms.clamp(0.0, MAX_MEDIA_VIDEO_HOLD_MS);
        let hold = Duration::from_secs_f64(clamped_ms / 1000.0);
        let release_at = now + hold;
        // Maintain strictly monotonic release timestamps across sequential frames.
        let adjusted_release = self
            .queue
            .back()
            .map(|back| release_at.max(back.release_at))
            .unwrap_or(release_at);

        let item = PacedVideoFrame {
            frame,
            epoch,
            enqueued_at: now,
            release_at: adjusted_release,
        };
        // Thin before queueing, evenly and at one frame per refresh. Otherwise
        // surplus frames fill the queue and everything behind them gets late.
        // Unsynced frames skip thinning: they release at hold expiry.
        // Arrivals are still tracked so the capacity follows the rate.
        let faster = self.surplus(now);
        if !self.unsynced && faster {
            let slot = self.slot.unwrap_or_else(|| self.thin());
            if adjusted_release + self.refresh / 32 < slot {
                self.make_room_for_newest();
                self.spare = Some(item);
                return;
            }
            let next = slot + self.refresh;
            self.slot = Some(if next < adjusted_release { adjusted_release + self.refresh } else { next });
        } else {
            self.slot = None;
        }
        self.spare = None;
        // Evict only a front frame whose hold has already expired, and
        // only once the queue exceeds what this hold needs. An undue
        // front is never dropped to make room: it is due within the hold
        // and a later wake or draw will release it.
        while self.queue.len() >= self.capacity_for(clamped_ms)
            && self.queue.front().is_some_and(|front| front.release_at <= now)
        {
            self.queue.pop_front();
            self.dropped_overflow = self.dropped_overflow.saturating_add(1);
        }
        self.make_room_for_newest();
        self.queue.push_back(item);
    }

    // The newest frame occupies one slot whether queued or held as a
    // spare. Preserve the earliest deadline by dropping an intermediate.
    fn make_room_for_newest(&mut self) {
        if self.queue.len() >= MAX_PACED_QUEUE {
            self.queue.remove(1);
            self.dropped_overflow = self.dropped_overflow.saturating_add(1);
        }
    }

    /// Select once per draw, never once per decoder wakeup. Quantize the
    /// requested hold to the closest refresh. Keep distinct frames for
    /// adjacent refreshes, but retire stale work after a stall.
    pub fn pop_for_display(&mut self, now: Instant) -> Option<(T, f64)> {
        let near = now + self.refresh / 2;
        // Surplus frames leave enough choice to stay closer to the sound.
        let (late, extra) = if self.slot.is_some() {
            (self.refresh, self.refresh)
        } else {
            (self.refresh * 3 / 2, Duration::ZERO)
        };
        if self.queue.is_empty() && self.spare.as_ref().is_some_and(|s| s.release_at <= near) {
            self.queue.extend(self.spare.take());
        }
        while self.queue.len() > 1
            && self.queue[1].release_at <= near
            && (now.saturating_duration_since(self.queue[0].release_at) > late
                || now.saturating_duration_since(self.queue[0].enqueued_at)
                    > Duration::from_millis(MAX_MEDIA_VIDEO_HOLD_MS as u64) + extra)
        {
            self.queue.pop_front();
        }
        // A 150 ms target can exceed the surface budget.
        // Release at capacity instead of evicting every frame before its due time.
        if self.queue.front()?.release_at > near
            && self.queue.len() < self.capacity_for(MAX_MEDIA_VIDEO_HOLD_MS)
        {
            return None;
        }
        let item = self.queue.pop_front()?;
        Some((item.frame, now.saturating_duration_since(item.enqueued_at).as_secs_f64() * 1_000.))
    }

    /// Pops the newest frame whose `release_at <= now` and discards any
    /// older due frames. Returns `(frame, actual_hold_ms)` if a frame is
    /// ready now. Frames whose hold has not expired are never touched:
    /// under backpressure the queue therefore holds only undue frames
    /// and the next pop stays within about one hold of the newest
    /// arrival, instead of draining oldest-first and lagging without
    /// bound. One pop per call, so a due wake per release still
    /// releases every frame when draws keep up.
    pub fn pop_due(&mut self, now: Instant) -> Option<(T, f64)> {
        let mut due: Option<PacedVideoFrame<T>> = None;
        while self.queue.front().is_some_and(|front| front.release_at <= now) {
            due = self.queue.pop_front();
        }
        let item = due?;
        Some((
            item.frame,
            now.saturating_duration_since(item.enqueued_at).as_secs_f64() * 1_000.0,
        ))
    }

    /// Immediately flushes the queue and returns the freshest held frame (used on fast Game switch).
    pub fn flush_to_latest(&mut self, now: Instant) -> Option<(T, f64)> {
        let latest = self.spare.take().or_else(|| self.queue.pop_back());
        self.clear();
        latest.map(|item| {
            let held_ms = now
                .saturating_duration_since(item.enqueued_at)
                .as_secs_f64()
                * 1000.0;
            (item.frame, held_ms)
        })
    }

    /// Returns the next scheduled wakeup instant if a future frame is waiting.
    pub fn next_release_at(&self) -> Option<Instant> {
        self.queue.front().map(|f| f.release_at)
    }
}

/// Bounded retry state for the pacer due-wake task. The backoff is
/// bound to the front frame of the last unsuccessful attempt: it is
/// reset as soon as that front changes or the queue clears, and it
/// grows only once per attempt when the front is still due, so the
/// task yields instead of polling. A generation (epoch) change
/// cancels a pending attempt.
#[derive(Default)]
pub struct DueWakeRetry {
    failures: u32,
    not_before: Option<Instant>,
    generation: Option<Option<u32>>,
    /// Front deadline of the last attempt not yet checked for progress.
    attempt_front: Option<Instant>,
    /// Whether an attempt is waiting to be checked at the next observe.
    attempt_pending: bool,
}

impl DueWakeRetry {
    /// Arms for `generation`. Returns false when the generation
    /// changed since the last arm, cancelling the pending attempt and
    /// resetting the retry state.
    pub fn arm(&mut self, generation: Option<u32>) -> bool {
        if self.generation.is_some_and(|armed| armed != generation) {
            self.failures = 0;
            self.not_before = None;
            self.attempt_front = None;
            self.attempt_pending = false;
            self.generation = Some(generation);
            return false;
        }
        self.generation = Some(generation);
        true
    }

    /// Minimum extra wait imposed by a previous no-progress attempt.
    pub fn floor(&self, now: Instant) -> Duration {
        self.not_before
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
    }

    /// Checks the queue state after a sleep, before the next attempt.
    /// A changed or cleared front resets the backoff immediately; an
    /// unchanged front records one no-progress step per attempt,
    /// never more. Returns the backoff floor for the next wait.
    pub fn observe(&mut self, now: Instant, next_release: Option<Instant>, empty: bool) -> Duration {
        if let Some(front) = self.attempt_front {
            if next_release != Some(front) || empty {
                self.failures = 0;
                self.not_before = None;
                self.attempt_front = None;
                self.attempt_pending = false;
            } else if self.attempt_pending {
                self.attempt_pending = false;
                self.failures = self.failures.saturating_add(1).min(4);
                self.not_before =
                    Some(now + Duration::from_millis(25 * (1u64 << (self.failures - 1))));
            }
        }
        self.not_before
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now))
    }

    /// Records an attempt against `front`, to be checked by the next
    /// [`Self::observe`].
    pub fn record_attempt(&mut self, front: Option<Instant>) {
        self.attempt_front = front;
        self.attempt_pending = true;
    }
}

/// How long the independent due-wake task sleeps before checking again.
/// Idle or synced queues poll slowly; a future release sleeps until it;
/// an already-due frame retries after a short interval instead of
/// spinning while power or thermal limits defer its draw.
pub fn due_wake_wait(
    unsynced: bool,
    empty: bool,
    next_release: Option<Instant>,
    now: Instant,
) -> Duration {
    if !unsynced || empty {
        return Duration::from_millis(250);
    }
    match next_release {
        // The caller races this against an enqueue signal, so waiting
        // the full interval is safe and does not overshoot the release.
        Some(at) if at > now => at.saturating_duration_since(now).max(Duration::from_millis(1)),
        _ => Duration::from_millis(25),
    }
}

fn median(values: &VecDeque<f64>) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f64> = values.iter().copied().collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        0.5 * (sorted[mid - 1] + sorted[mid])
    }
}

fn mad(values: &VecDeque<f64>, med: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut devs: Vec<f64> = values.iter().map(|v| (v - med).abs()).collect();
    devs.sort_by(|a, b| a.total_cmp(b));
    let mid = devs.len() / 2;
    if devs.len() % 2 == 1 {
        devs[mid]
    } else {
        0.5 * (devs[mid - 1] + devs[mid])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::clock::UNWRAPPED_QPC_BASE;

    fn audio_obs(host_us: u64, mac_ns: u64, ring_ms: f64, hw_ms: f64) -> AudioClockObservation {
        AudioClockObservation {
            valid: true,
            is_active: true,
            is_muted: false,
            has_active_signal: true,
            generation: 1,
            host_ts_us: host_us,
            mac_host_time_ns: mac_ns,
            ring_latency_ms: ring_ms,
            hw_output_latency_ms: hw_ms,
            drift_ppm: 0.0,
            input_peak_dbfs: -18.0,
            underrun_count: 0,
            overrun_count: 0,
            rx_packets: 100,
            lost_packets: 0,
        }
    }

    #[test]
    fn never_reports_zero_when_unknown_or_single_stream() {
        let mut eng = AvSyncEngine::new(SyncModePolicy::Auto);
        let t0 = Instant::now();
        // Disconnected
        let s = eng.snapshot(t0, 1_000_000_000);
        assert_eq!(s.validity, SyncValidity::Disconnected);
        assert_eq!(s.offset_ms, None);

        // Connected, video active, no audio
        eng.on_connected(t0);
        eng.set_video_active(true);
        let mut no_audio = AudioClockObservation::default();
        no_audio.is_active = false;
        eng.tick(t0, 1_000_000_000, no_audio);
        let s = eng.snapshot(t0, 1_000_000_000);
        assert_eq!(s.validity, SyncValidity::NoAudio);
        assert_eq!(s.offset_ms, None);

        // Muted audio
        let mut muted = audio_obs(UNWRAPPED_QPC_BASE + 100_000, 1_000_000_000, 24.0, 5.0);
        muted.is_muted = true;
        eng.tick(t0, 1_000_000_000, muted);
        let s = eng.snapshot(t0, 1_000_000_000);
        assert_eq!(s.validity, SyncValidity::AudioMuted);
        assert_eq!(s.offset_ms, None);

        // Protected desktop & hidden window
        eng.set_protected_desktop(true);
        assert_eq!(eng.snapshot(t0, 1_000_000_000).validity, SyncValidity::ProtectedDesktop);
        assert_eq!(eng.snapshot(t0, 1_000_000_000).offset_ms, None);
        eng.set_protected_desktop(false);
        eng.set_window_hidden(true);
        assert_eq!(eng.snapshot(t0, 1_000_000_000).validity, SyncValidity::WindowHidden);
        assert_eq!(eng.snapshot(t0, 1_000_000_000).offset_ms, None);
    }

    #[test]
    fn media_mode_converges_video_ahead_of_audio_without_oscillation() {
        let mut eng = AvSyncEngine::new(SyncModePolicy::Media);
        let t0 = Instant::now();
        eng.on_connected(t0);
        eng.set_video_active(true);

        // Simulate video naturally 40 ms ahead of audio (e.g. audio takes 70ms, video takes 30ms).
        let base_mac_ns = 10_000_000_000u64;
        for i in 0..180u64 {
            let dt_ms = i * 16;
            let now = t0 + Duration::from_millis(dt_ms);
            let host_us = UNWRAPPED_QPC_BASE + dt_ms * 1_000;
            let hold_ms = eng.applied_video_hold_ms();
            let v_mac_ns = base_mac_ns + ((dt_ms as f64 + 30.0 + hold_ms) * 1_000_000.0) as u64;
            let a_mac_ns = base_mac_ns + ((dt_ms as f64 + 70.0) * 1_000_000.0) as u64;
            let audio = audio_obs(host_us, a_mac_ns, 24.0, 10.0);
            eng.on_video_presented(1, host_us, v_mac_ns, hold_ms, audio, now);
        }

        let snap = eng.snapshot(
            t0 + Duration::from_millis(180 * 16),
            base_mac_ns + (180 * 16 + 70) * 1_000_000,
        );
        assert_eq!(snap.validity, SyncValidity::Locked);
        let residual = snap.offset_ms.unwrap();
        assert!(
            residual.abs() < 3.0,
            "expected converged residual near 0 ms, got {residual:.2} ms (hold={:.2})",
            snap.video_hold_ms
        );
        assert!((snap.video_hold_ms - 40.0).abs() < 3.0);
        assert_eq!(snap.audio_extra_ms, 0.0);
    }

    #[test]
    fn media_mode_converges_video_behind_audio_via_bounded_audio_setpoint() {
        let mut eng = AvSyncEngine::new(SyncModePolicy::Media);
        let t0 = Instant::now();
        eng.on_connected(t0);
        eng.set_video_active(true);

        // Simulate video naturally 24 ms BEHIND audio (audio 40 ms, video 64 ms).
        let base_mac_ns = 20_000_000_000u64;
        let mut simulated_ring_ms = BASE_AUDIO_TARGET_LATENCY_MS;
        for i in 0..700u64 {
            let dt_ms = i * 16;
            let now = t0 + Duration::from_millis(dt_ms);
            let host_us = UNWRAPPED_QPC_BASE + dt_ms * 1_000;
            // Ring buffer PI loop tracks target smoothly
            let target_ring = BASE_AUDIO_TARGET_LATENCY_MS + eng.applied_audio_extra_ms();
            simulated_ring_ms += (target_ring - simulated_ring_ms) * 0.08;

            let v_mac_ns = base_mac_ns + ((dt_ms as f64 + 64.0) * 1_000_000.0) as u64;
            let extra_ring = simulated_ring_ms - BASE_AUDIO_TARGET_LATENCY_MS;
            let a_mac_ns = base_mac_ns + ((dt_ms as f64 + 40.0 + extra_ring) * 1_000_000.0) as u64;
            let audio = audio_obs(host_us, a_mac_ns, simulated_ring_ms, 5.0);
            eng.on_video_presented(1, host_us, v_mac_ns, 0.0, audio, now);
        }

        let snap = eng.snapshot(
            t0 + Duration::from_millis(700 * 16),
            base_mac_ns + (700 * 16 + 64) * 1_000_000,
        );
        assert_eq!(snap.validity, SyncValidity::Locked);
        let residual = snap.offset_ms.unwrap();
        assert!(
            residual.abs() < 3.0,
            "expected converged residual near 0 ms, got {residual:.2} ms (audio_extra={:.2})",
            snap.audio_extra_ms
        );
        assert!((snap.audio_extra_ms - 24.0).abs() < 3.0);
        assert_eq!(snap.video_hold_ms, 0.0);
    }

    #[test]
    fn game_mode_keeps_zero_video_hold_and_handles_static_screen() {
        let mut eng = AvSyncEngine::new(SyncModePolicy::Game);
        let t0 = Instant::now();
        eng.on_connected(t0);
        eng.set_video_active(true);

        let base_mac_ns = 30_000_000_000u64;
        for i in 0..20u64 {
            let dt_ms = i * 16;
            let now = t0 + Duration::from_millis(dt_ms);
            let host_us = UNWRAPPED_QPC_BASE + dt_ms * 1_000;
            let audio = audio_obs(
                host_us,
                base_mac_ns + (dt_ms + 75) * 1_000_000,
                24.0,
                10.0,
            );
            eng.on_video_presented(1, host_us, base_mac_ns + (dt_ms + 25) * 1_000_000, 0.0, audio, now);
        }
        let s1 = eng.snapshot(
            t0 + Duration::from_millis(320),
            base_mac_ns + 395_000_000,
        );
        assert_eq!(s1.validity, SyncValidity::Locked);
        assert!((s1.offset_ms.unwrap() - (-50.0)).abs() < 2.0);
        assert_eq!(s1.video_hold_ms, 0.0);
        assert_eq!(s1.audio_extra_ms, 0.0);

        // Static screen for 2 seconds -> StaticVideo, offset becomes None
        let static_t = t0 + Duration::from_millis(2_500);
        let static_audio = audio_obs(
            UNWRAPPED_QPC_BASE + 2_500_000,
            base_mac_ns + 2_575_000_000,
            24.0,
            10.0,
        );
        eng.tick(static_t, base_mac_ns + 2_575_000_000, static_audio);
        let s2 = eng.snapshot(static_t, base_mac_ns + 2_575_000_000);
        assert_eq!(s2.validity, SyncValidity::StaticVideo);
        assert_eq!(s2.offset_ms, None);
    }

    #[test]
    fn video_pacing_queue_respects_bounds_and_epoch_fences() {
        let mut q = VideoPacingQueue::default();
        let t0 = Instant::now();
        for seq in 1..=12u32 {
            q.push(seq, 1, t0 + Duration::from_millis(seq as u64 * 16), 80.0);
        }
        // An 80 ms hold at a 16 ms arrival interval needs 5 frames plus
        // headroom, so all 12 fit and none is evicted before its hold.
        assert_eq!(q.len(), 12);
        assert_eq!(q.dropped_overflow(), 0);

        // Epoch change drops stale epoch frames cleanly
        q.retain_epoch(2);
        assert!(q.is_empty());

        q.push(100, 2, t0, 50.0);
        assert!(q.pop_due(t0 + Duration::from_millis(30)).is_none());
        let (frame, held_ms) = q.pop_due(t0 + Duration::from_millis(55)).unwrap();
        assert_eq!(frame, 100);
        assert!(held_ms >= 50.0);
    }

    #[test]
    fn unsynced_pacing_keeps_frames_and_releases_at_hold_expiry() {
        let mut q = VideoPacingQueue::default();
        q.set_unsynced(true);
        let t0 = Instant::now();
        // Arrive faster than the 60 Hz refresh; synced pacing would thin
        // these to one per refresh and park the rest as spares.
        for seq in 1..=8u32 {
            q.push(seq, 1, t0 + Duration::from_millis(seq as u64 * 2), 10.0);
        }
        assert_eq!(q.len(), 8);
        assert!(!q.has_due(t0 + Duration::from_millis(10)));
        assert!(q.has_due(t0 + Duration::from_millis(12)));
        // The hold still applies: nothing due before it expires.
        assert!(q.pop_due(t0 + Duration::from_millis(11)).is_none());
        // All eight are due at t0+26: the newest is presented and the
        // older due frames are coalesced, not kept for later draws.
        let (frame, _) = q.pop_due(t0 + Duration::from_millis(26)).unwrap();
        assert_eq!(frame, 8);
        assert!(q.is_empty());
    }

    #[test]
    fn only_synchronized_holds_request_continuous_animation() {
        let mut q = VideoPacingQueue::default();
        let t = Instant::now();
        assert!(!q.needs_animation_frame());
        q.push(1, 1, t, 30.0);
        assert!(q.needs_animation_frame());
        assert!(q.set_unsynced(true));
        assert!(!q.needs_animation_frame());
        assert_eq!(q.next_release_at(), Some(t + Duration::from_millis(30)));
        assert!(!q.set_unsynced(false));
        assert!(q.needs_animation_frame());
        assert_eq!(q.pop_for_display(t + Duration::from_millis(30)).unwrap().0, 1);
        assert!(!q.needs_animation_frame());
    }

    #[test]
    fn a_spare_counts_toward_the_limit_before_and_after_a_live_switch() {
        let mut q = VideoPacingQueue::default();
        q.set_refresh(Duration::from_millis(1));
        let t = Instant::now();
        for seq in 0..256 {
            q.push(seq, 1, t + Duration::from_micros(seq * 500), 150.0);
            assert!(q.len() <= MAX_PACED_QUEUE);
        }
        assert_eq!(q.spare.as_ref().unwrap().frame, 255);
        assert_eq!(q.len(), MAX_PACED_QUEUE);
        assert_eq!(q.dropped_overflow(), 1);
        assert!(q.set_unsynced(true));
        assert!(!q.set_unsynced(true));
        assert_eq!(q.len(), MAX_PACED_QUEUE);
        assert_eq!(q.dropped_overflow(), 1);
        assert_eq!(q.pop_due(t + Duration::from_millis(150)).unwrap().0, 0);
        assert_eq!(q.pop_due(t + Duration::from_millis(280)).unwrap().0, 255);
        assert!(q.is_empty());
    }

    #[test]
    fn enabling_unsynced_promotes_a_held_spare() {
        let mut q = VideoPacingQueue::default();
        let t0 = Instant::now();
        for seq in 1..=20u32 {
            q.push(seq, 1, t0 + Duration::from_millis(seq as u64 * 2), 100.0);
        }
        assert!(!q.is_empty());
        q.set_unsynced(true);
        let (frame, _) = q.pop_due(t0 + Duration::from_millis(200)).unwrap();
        assert_eq!(frame, 20);
    }

    #[test]
    fn sustained_90fps_100ms_hold_releases_every_frame_with_due_wakes() {
        // The reported regression: 60 Hz display, 90 fps input, 100 ms
        // hold, two seconds. The old fixed capacity of 8 evicted 172 of
        // 180 undue frames and left 0 to release.
        let mut q = VideoPacingQueue::default();
        q.set_unsynced(true);
        let t0 = Instant::now();
        let mut released: Vec<u32> = Vec::new();
        // One due wake per release, as the independent task fires:
        // push arrivals up to each release, then pop exactly once.
        let mut next = 1u32;
        let mut releasing = 1u32;
        while releasing <= 180 {
            let release = t0 + Duration::from_micros(u64::from(releasing) * 11_111 + 100_000);
            while next <= 180 && t0 + Duration::from_micros(u64::from(next) * 11_111) <= release {
                q.push(next, 1, t0 + Duration::from_micros(u64::from(next) * 11_111), 100.0);
                next += 1;
            }
            if let Some((frame, _)) = q.pop_due(release) {
                released.push(frame);
            }
            releasing += 1;
        }
        assert_eq!(released.len(), 180);
        assert_eq!(released, (1..=180u32).collect::<Vec<_>>());
        assert_eq!(q.dropped_overflow(), 0);
        assert!(q.is_empty());
    }

    #[test]
    fn sustained_120fps_120ms_hold_releases_every_frame_over_four_seconds() {
        let mut q = VideoPacingQueue::default();
        q.set_unsynced(true);
        let t0 = Instant::now();
        let mut released: Vec<u32> = Vec::new();
        let mut next = 1u32;
        let mut releasing = 1u32;
        while releasing <= 480 {
            let release = t0 + Duration::from_micros(u64::from(releasing) * 8_333 + 120_000);
            while next <= 480 && t0 + Duration::from_micros(u64::from(next) * 8_333) <= release {
                q.push(next, 1, t0 + Duration::from_micros(u64::from(next) * 8_333), 120.0);
                next += 1;
            }
            if let Some((frame, _)) = q.pop_due(release) {
                released.push(frame);
            }
            releasing += 1;
        }
        assert_eq!(released, (1..=480u32).collect::<Vec<_>>());
        assert_eq!(q.dropped_overflow(), 0);
        assert!(q.is_empty());
    }

    #[test]
    fn backpressure_coalesces_due_frames_and_bounds_tail_latency() {
        // Draws only at 60 Hz while input runs at 120 fps. Expired
        // frames merge into the newest due one; undue frames are kept,
        // so the last frame is never more than about one hold late.
        for (hold_ms, max_held_ms_bound) in [(40.0, 60.0), (120.0, 140.0)] {
            let mut q = VideoPacingQueue::default();
            q.set_unsynced(true);
            let t0 = Instant::now();
            let mut next = 1u32;
            let mut draw_at = t0 + Duration::from_micros(16_667);
            let mut max_held_ms = 0.0f64;
            let mut max_depth = 0usize;
            while draw_at <= t0 + Duration::from_secs(2) {
                while next <= 240 && t0 + Duration::from_micros(u64::from(next) * 8_333) <= draw_at {
                    q.push(next, 1, t0 + Duration::from_micros(u64::from(next) * 8_333), hold_ms);
                    next += 1;
                    max_depth = max_depth.max(q.len());
                }
                if let Some((_, held_ms)) = q.pop_due(draw_at) {
                    max_held_ms = max_held_ms.max(held_ms);
                }
                draw_at += Duration::from_micros(16_667);
            }
            assert!(
                max_held_ms <= max_held_ms_bound,
                "hold {hold_ms}: max held {max_held_ms} ms"
            );
            assert_eq!(q.dropped_overflow(), 0);
            // Depth stays within what one hold needs at 120 fps.
            assert!(max_depth <= 32, "hold {hold_ms}: depth {max_depth}");
            // Push the last arrivals the draw loop did not reach.
            while next <= 240 {
                q.push(next, 1, t0 + Duration::from_micros(u64::from(next) * 8_333), hold_ms);
                next += 1;
            }
            // Tail: remaining frames are undue and release in order as
            // due wakes fire, each within about one hold.
            let mut tail_held_ms = 0.0f64;
            let mut tail_count = 0usize;
            let mut last_frame = 0u32;
            while !q.is_empty() {
                let release = q.next_release_at().unwrap();
                let (frame, held_ms) = q.pop_due(release).unwrap();
                assert!(frame > last_frame);
                last_frame = frame;
                tail_count += 1;
                tail_held_ms = tail_held_ms.max(held_ms);
            }
            assert!(
                tail_held_ms <= max_held_ms_bound + 1.0,
                "hold {hold_ms}: tail held {tail_held_ms} ms"
            );
            assert_eq!(last_frame, 240);
            assert!(tail_count > 0);
        }
    }

    #[test]
    fn a_burst_coalesces_only_expired_frames() {
        let mut q = VideoPacingQueue::default();
        q.set_unsynced(true);
        let t0 = Instant::now();
        // An 18-frame burst at 120 fps, then one draw 150 ms in.
        for seq in 1..=18u32 {
            q.push(seq, 1, t0 + Duration::from_micros(u64::from(seq) * 8_333), 100.0);
        }
        let (frame, _) = q.pop_due(t0 + Duration::from_millis(150)).unwrap();
        assert_eq!(frame, 6);
        // Frames 7..=18 are still inside their hold and are kept.
        assert_eq!(q.len(), 12);
        assert_eq!(q.dropped_overflow(), 0);
        let (frame, _) = q.pop_due(t0 + Duration::from_millis(300)).unwrap();
        assert_eq!(frame, 18);
        assert!(q.is_empty());
    }

    #[test]
    fn due_wake_retry_backs_off_and_cancels_on_generation_change() {
        let mut retry = DueWakeRetry::default();
        let now = Instant::now();
        assert!(retry.arm(Some(1)));
        let front = now;
        // Attempts that make no progress back off 25, 50, 100, then 200.
        let mut at = now;
        for expected in [25u64, 50, 100, 200, 200] {
            retry.record_attempt(Some(front));
            at += Duration::from_millis(expected / 2);
            assert_eq!(retry.observe(at, Some(front), false), Duration::from_millis(expected));
            at += Duration::from_millis(expected);
        }
        // A wake with no new attempt does not grow the backoff further.
        assert_eq!(retry.observe(at, Some(front), false), Duration::ZERO);
        assert!(!retry.arm(Some(2)));
        assert!(retry.arm(Some(2)));
    }

    #[test]
    fn external_refresh_progress_resets_backoff_for_the_next_frame() {
        // The review timeline: attempts back off to 200 ms, an external
        // refresh clears the queue at 281 ms, and a new frame enqueued
        // at 282 ms with a 100 ms hold must be due at 382 ms, not
        // delayed by the stale backoff.
        let mut retry = DueWakeRetry::default();
        let t0 = Instant::now();
        let front = t0;
        assert!(retry.arm(Some(1)));
        let mut at = t0;
        for wait in [25u64, 50, 100, 200] {
            retry.record_attempt(Some(front));
            at += Duration::from_millis(wait);
            assert_eq!(retry.observe(at, Some(front), false), Duration::from_millis(wait));
        }
        // External refresh at 281 ms clears the queue.
        assert_eq!(retry.observe(t0 + Duration::from_millis(281), None, true), Duration::ZERO);
        // New frame at 282 ms, due at 382 ms: no backoff remains.
        let wait = due_wake_wait(true, false, Some(t0 + Duration::from_millis(382)), t0 + Duration::from_millis(282))
            .max(retry.observe(t0 + Duration::from_millis(282), Some(t0 + Duration::from_millis(382)), false));
        assert_eq!(wait, Duration::from_millis(100));
    }

    #[test]
    fn power_recovery_frame_is_not_delayed_by_a_stale_backoff() {
        // A 20 ms hold attempted once under deferral, then delivered
        // by the next allowed refresh: the backoff resets on that
        // front change, so a following frame is not held to 43 ms.
        let mut retry = DueWakeRetry::default();
        let t0 = Instant::now();
        assert!(retry.arm(Some(1)));
        retry.record_attempt(Some(t0 + Duration::from_millis(20)));
        assert_eq!(retry.observe(t0, Some(t0 + Duration::from_millis(20)), false), Duration::from_millis(25));
        // The refresh pops the frame at 20 ms.
        assert_eq!(retry.observe(t0 + Duration::from_millis(20), None, true), Duration::ZERO);
        // The next frame's wait is its own hold, not a stale floor.
        let wait = due_wake_wait(true, false, Some(t0 + Duration::from_millis(40)), t0 + Duration::from_millis(20))
            .max(retry.observe(t0 + Duration::from_millis(20), Some(t0 + Duration::from_millis(40)), false));
        assert_eq!(wait, Duration::from_millis(20));
    }

    #[test]
    fn asynchronous_draws_do_not_accumulate_backoff_across_frames() {
        // Four deferred attempts, each consumed by the next refresh a
        // few milliseconds later: the backoff must stay at zero, so a
        // later isolated frame is due on its own deadline.
        let mut retry = DueWakeRetry::default();
        let t0 = Instant::now();
        assert!(retry.arm(Some(1)));
        let mut front = t0;
        for step in 0..4u32 {
            retry.record_attempt(Some(front));
            front += Duration::from_millis(17);
            assert_eq!(retry.observe(t0 + Duration::from_millis(u64::from(step) * 17 + 5), Some(front), false), Duration::ZERO);
        }
        let isolated = t0 + Duration::from_millis(103);
        let wait = due_wake_wait(true, false, Some(isolated + Duration::from_millis(40)), isolated)
            .max(retry.observe(isolated, Some(isolated + Duration::from_millis(40)), false));
        assert_eq!(wait, Duration::from_millis(40));
    }

    #[test]
    fn front_progress_with_frames_behind_reschedules_to_the_next_deadline() {
        // Attempts back off to 200 ms. A second frame arrives at
        // 274 ms (front unchanged), an external refresh pops the old
        // front at 281 ms while frames remain, and a third arrives at
        // 282 ms. The task must reschedule to 374 ms, not sleep to
        // the stale 200 ms floor.
        let mut retry = DueWakeRetry::default();
        let t0 = Instant::now();
        let front = t0;
        assert!(retry.arm(Some(1)));
        // Attempts at 0, 50, 125, 225 ms; observe runs after each
        // sleep, before the next attempt, and the backoff grows.
        retry.record_attempt(Some(front));
        assert_eq!(retry.observe(t0 + Duration::from_millis(50), Some(front), false), Duration::from_millis(25));
        retry.record_attempt(Some(front));
        assert_eq!(retry.observe(t0 + Duration::from_millis(125), Some(front), false), Duration::from_millis(50));
        retry.record_attempt(Some(front));
        assert_eq!(retry.observe(t0 + Duration::from_millis(225), Some(front), false), Duration::from_millis(100));
        retry.record_attempt(Some(front));
        // 274 ms: second frame enqueued, front still the old deadline;
        // the pop signal does not fire, and the sleep continues.
        // 281 ms: refresh pops the old front; the next deadline is 374.
        // The pop signal wakes the task at 282 ms: observe sees the
        // changed front and resets the backoff.
        let wait = due_wake_wait(true, false, Some(t0 + Duration::from_millis(374)), t0 + Duration::from_millis(282))
            .max(retry.observe(t0 + Duration::from_millis(282), Some(t0 + Duration::from_millis(374)), false));
        assert_eq!(wait, Duration::from_millis(92));
    }

    #[test]
    fn isolated_frame_after_drain_is_selected_on_first_eligible_refresh() {
        // Synchronized Media at 60 Hz, 30 fps input, 12 ms hold.
        // Frame A is picked at 0 ms, draining the queue. B arrives at
        // 21 ms and is eligible at 33 ms; a render at 33 ms must
        // select it, not wait for an unrelated wake.
        let mut q = VideoPacingQueue::default();
        q.set_refresh(Duration::from_micros(16_667));
        let t0 = Instant::now();
        q.push(1, 1, t0 - Duration::from_millis(12), 12.0);
        assert_eq!(q.pop_for_display(t0).unwrap().0, 1);
        assert!(q.is_empty());
        q.push(2, 1, t0 + Duration::from_millis(21), 12.0);
        assert!(q.pop_for_display(t0 + Duration::from_millis(21)).is_none());
        assert_eq!(q.pop_for_display(t0 + Duration::from_millis(33)).unwrap().0, 2);
        assert!(q.is_empty());
    }

    #[test]
    fn continuous_30fps_synced_media_never_stalls() {
        let mut q = VideoPacingQueue::default();
        q.set_refresh(Duration::from_micros(16_667));
        let t0 = Instant::now();
        let mut next = 1u32;
        let mut draw_at = t0;
        let mut seen = Vec::new();
        while draw_at <= t0 + Duration::from_micros(2_100_000) {
            while next <= 60 && t0 + Duration::from_micros(u64::from(next) * 33_333) <= draw_at {
                q.push(next, 1, t0 + Duration::from_micros(u64::from(next) * 33_333), 12.0);
                next += 1;
            }
            if let Some((frame, _)) = q.pop_for_display(draw_at) {
                seen.push(frame);
            }
            draw_at += Duration::from_micros(16_667);
        }
        assert_eq!(seen.len(), 60, "every frame selected on a refresh");
        assert_eq!(seen, (1..=60u32).collect::<Vec<_>>());
    }

    #[test]
    fn burst_over_the_hard_bound_keeps_first_and_last_frames() {
        let mut q = VideoPacingQueue::default();
        q.set_unsynced(true);
        let t0 = Instant::now();
        // 200 frames during a 120 ms hold, no draws at all.
        for seq in 1..=200u32 {
            q.push(seq, 1, t0 + Duration::from_micros(u64::from(seq) * 500), 120.0);
            assert!(q.len() <= 128, "after push {seq}: len {}", q.len());
        }
        assert_eq!(q.len(), 128);
        assert_eq!(q.dropped_overflow(), 72);
        // First and last deliveries are on time.
        let (frame, held_ms) = q.pop_due(t0 + Duration::from_micros(500) + Duration::from_millis(120)).unwrap();
        assert_eq!(frame, 1);
        assert!((held_ms - 120.0).abs() < 1.0);
        let (frame, _) = q.pop_due(t0 + Duration::from_micros(200 * 500) + Duration::from_millis(120)).unwrap();
        assert_eq!(frame, 200);
    }

    #[test]
    fn due_wakes_release_the_tail_without_any_new_arrival() {
        // Independent due wake: after the last arrival, frames still
        // release on schedule, driven only by due_wake_wait and pop_due.
        let mut q = VideoPacingQueue::default();
        q.set_unsynced(true);
        let t0 = Instant::now();
        for seq in 1..=9u32 {
            q.push(seq, 1, t0 + Duration::from_millis(seq as u64 * 11), 100.0);
        }
        let mut released: Vec<u32> = Vec::new();
        let mut now = t0 + Duration::from_millis(99);
        for _ in 0..40 {
            if q.is_empty() {
                break;
            }
            let wait = due_wake_wait(true, q.is_empty(), q.next_release_at(), now);
            now += wait;
            if let Some((frame, _)) = q.pop_due(now) {
                released.push(frame);
            }
        }
        assert_eq!(released, (1..=9u32).collect::<Vec<_>>());
        assert_eq!(q.dropped_overflow(), 0);
    }

    #[test]
    fn tail_frame_releases_only_at_hold_expiry() {
        let mut q = VideoPacingQueue::default();
        q.set_unsynced(true);
        let t0 = Instant::now();
        q.push(7, 1, t0, 100.0);
        assert!(q.pop_due(t0 + Duration::from_millis(99)).is_none());
        assert!(q.has_due(t0 + Duration::from_millis(100)));
        let (frame, held_ms) = q.pop_due(t0 + Duration::from_millis(100)).unwrap();
        assert_eq!(frame, 7);
        assert!((held_ms - 100.0).abs() < 1.0);
        assert!(q.is_empty());
    }

    #[test]
    fn due_wake_wait_sleeps_until_release_and_polls_slowly_when_idle() {
        let now = Instant::now();
        assert_eq!(due_wake_wait(false, false, Some(now), now), Duration::from_millis(250));
        assert_eq!(due_wake_wait(true, true, None, now), Duration::from_millis(250));
        assert_eq!(
            due_wake_wait(true, false, Some(now + Duration::from_millis(30)), now),
            Duration::from_millis(30)
        );
        assert_eq!(
            due_wake_wait(true, false, Some(now + Duration::from_secs(1)), now),
            Duration::from_secs(1)
        );
        assert_eq!(due_wake_wait(true, false, Some(now), now), Duration::from_millis(25));
        assert_eq!(due_wake_wait(true, false, None, now), Duration::from_millis(25));
    }
}
