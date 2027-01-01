//! Frame rate and bitrate that this client asks a Host for.
use deskpane_protocol::{Capabilities, VideoPolicy};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Refresh rate to assume when the platform does not report one.
pub const DEFAULT_HZ: u32 = 60;
/// Minimum allowed custom frame rate cap.
pub const CUSTOM_MIN_FPS: u16 = 15;
/// Maximum allowed custom frame rate cap.
pub const CUSTOM_MAX_FPS: u16 = 480;

/// Legacy `frameRates` values understood by v0.2.3-rc.5 and earlier.
///
/// Older clients deserialize `ClientPrefsData::frame_rates` strictly and reset
/// all client preferences on any unknown variant, so newer variants (`Half`,
/// `Custom`) must never be written into `frameRates`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyFrameRate {
    #[default]
    Auto,
    Higher,
    Double,
}

/// Frame rate cap for a Host: a multiple of the session display refresh rate,
/// or a fixed custom cap in `CUSTOM_MIN_FPS..=CUSTOM_MAX_FPS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameRate {
    Half,
    #[default]
    Auto,
    Higher,
    Double,
    Custom(u16),
}

impl From<LegacyFrameRate> for FrameRate {
    fn from(value: LegacyFrameRate) -> Self {
        match value {
            LegacyFrameRate::Auto => Self::Auto,
            LegacyFrameRate::Higher => Self::Higher,
            LegacyFrameRate::Double => Self::Double,
        }
    }
}

impl FrameRate {
    pub const MULTIPLIERS: [Self; 4] = [Self::Half, Self::Auto, Self::Higher, Self::Double];

    /// Normalizes any out-of-range custom value loaded from disk.
    pub fn normalized(self) -> Self {
        match self {
            Self::Custom(fps) => Self::Custom(fps.clamp(CUSTOM_MIN_FPS, CUSTOM_MAX_FPS)),
            other => other,
        }
    }

    /// Parses and validates user text for the custom frame rate input.
    pub fn parse_custom(raw: &str) -> Option<u16> {
        let trimmed = raw.trim();
        if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        trimmed
            .parse::<u16>()
            .ok()
            .filter(|value| (CUSTOM_MIN_FPS..=CUSTOM_MAX_FPS).contains(value))
    }

    pub fn is_custom(self) -> bool {
        matches!(self, Self::Custom(_))
    }

    pub fn custom_value(self) -> Option<u16> {
        match self {
            Self::Custom(fps) => Some(fps.clamp(CUSTOM_MIN_FPS, CUSTOM_MAX_FPS)),
            _ => None,
        }
    }

    /// Legacy representation safe for v0.2.3-rc.5 `frameRates`, or `None` when
    /// this setting can only live in the newer `frameRateCaps` field.
    pub fn to_legacy(self) -> Option<LegacyFrameRate> {
        match self {
            Self::Auto => Some(LegacyFrameRate::Auto),
            Self::Higher => Some(LegacyFrameRate::Higher),
            Self::Double => Some(LegacyFrameRate::Double),
            Self::Half | Self::Custom(_) => None,
        }
    }

    /// Frames per second on a display with this refresh rate.
    pub fn on(self, hz: u32) -> u32 {
        match self {
            // 0.5x rounds half up (e.g. 75 Hz -> 38, 165 Hz -> 83).
            Self::Half => hz.div_ceil(2).max(u32::from(CUSTOM_MIN_FPS)),
            Self::Auto => hz,
            Self::Higher => (hz * 3).div_ceil(2),
            Self::Double => hz * 2,
            Self::Custom(fps) => u32::from(fps.clamp(CUSTOM_MIN_FPS, CUSTOM_MAX_FPS)),
        }
    }
}

/// The refresh rate implied by `interval`, or `None` when the display
/// does not report one. Callers that must not guess (such as the
/// display-link frame-rate range) use this distinct unknown state.
pub fn display_hz_known(interval: Option<Duration>) -> Option<u32> {
    interval
        .filter(|i| !i.is_zero())
        .map(|i| (1. / i.as_secs_f64()).round() as u32)
        .filter(|hz| (24..=1000).contains(hz))
}

pub fn display_hz(interval: Option<Duration>) -> u32 {
    display_hz_known(interval).unwrap_or(DEFAULT_HZ)
}

/// What the connected Host accepts. The default fits every older version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLimits {
    pub max_mbps: u16,
    /// Present if the Host can change the rate of a running stream.
    pub max_fps: Option<u16>,
    /// True if the Host accepts `VideoPolicy::start_mbps` as an Auto-mode start hint.
    pub start_mbps: bool,
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            max_mbps: VideoPolicy::LEGACY_MAX,
            max_fps: None,
            start_mbps: false,
        }
    }
}

impl From<&Capabilities> for HostLimits {
    fn from(caps: &Capabilities) -> Self {
        Self {
            max_mbps: caps
                .video_max_mbps
                .map_or(VideoPolicy::LEGACY_MAX, |n| n.clamp(VideoPolicy::MIN, VideoPolicy::MAX)),
            max_fps: caps.video_max_fps,
            start_mbps: caps.video_start_mbps,
        }
    }
}

impl HostLimits {
    /// `StartStream::max_fps`. Older Hosts use at most 120.
    pub fn start_fps(self, fps: u32) -> u32 {
        fps.min(self.max_fps.map_or(120, u32::from))
    }

    /// An older Host ends the session on a limit it does not know, and would
    /// never confirm a policy with a frame rate.
    pub fn policy(self, game: bool, max_mbps: Option<u16>, fps: u32) -> VideoPolicy {
        self.policy_with_start(game, max_mbps, None, fps)
    }

    /// Builds a `VideoPolicy` including an optional Auto-mode starting bitrate hint
    /// when `max_mbps` is `None` and the Host supports `video_start_mbps`.
    pub fn policy_with_start(
        self,
        game: bool,
        max_mbps: Option<u16>,
        start_mbps: Option<u16>,
        fps: u32,
    ) -> VideoPolicy {
        let clamped_max = max_mbps.map(|n| n.clamp(VideoPolicy::MIN, self.max_mbps));
        let clamped_start = if clamped_max.is_none() && self.start_mbps {
            start_mbps.map(|n| n.clamp(VideoPolicy::MIN, self.max_mbps))
        } else {
            None
        };
        VideoPolicy {
            game,
            max_mbps: clamped_max,
            max_fps: self.max_fps.map(|_| self.start_fps(fps) as u16),
            office_chroma_444: false,
            start_mbps: clamped_start,
        }
    }

    pub fn presets(self) -> Vec<u16> {
        let choices: &[u16] = if self.max_mbps > VideoPolicy::LEGACY_MAX {
            &[6, 12, 25, 50, 100]
        } else {
            &[6, 12, 25, 45]
        };
        choices.iter().copied().filter(|n| *n <= self.max_mbps).collect()
    }
}

/// The next manual limit. Steps grow with the value: 1, 5 and 10 Mbps.
pub fn step_mbps(current: u16, up: bool) -> u16 {
    let step = |v: u16| match v {
        ..20 => 1,
        20..60 => 5,
        _ => 10,
    };
    if up {
        current + step(current)
    } else {
        current.saturating_sub(step(current.saturating_sub(1))).max(VideoPolicy::MIN)
    }
}

/// One unified sampling window of local decoder throughput.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecoderSample {
    /// Frames delivered to the local decoder during this window.
    pub submitted: u64,
    /// Frames emitted by the local decoder during this window.
    pub decoded: u64,
    /// Dropped after admission. Excludes queue-full rejections.
    pub drops: u64,
    /// Current frames refused before submission because the queue was full.
    pub queue_full: u64,
    /// Window length in seconds.
    pub seconds: f64,
}

/// Lowers high frame rates while the local decoder genuinely falls behind and
/// steps back up once active decoding stays healthy, with backoff on repeat
/// overload. Below 60 fps use smaller steps down to the minimum custom rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderLimit {
    target: u32,
    step: u32,
    slow: u8,
    full: u8,
    healthy: u32,
    recover_windows: u32,
    probe_active: bool,
}

impl Default for DecoderLimit {
    fn default() -> Self {
        Self {
            target: 0,
            step: 0,
            slow: 0,
            full: 0,
            healthy: 0,
            recover_windows: Self::RECOVER_BASE_WINDOWS,
            probe_active: false,
        }
    }
}

impl DecoderLimit {
    const OVERLOAD_MIN_FPS: f64 = 30.0;
    const OVERLOAD_RATIO: f64 = 0.90;
    const OVERLOAD_MIN_DEFICIT: u64 = 6;
    const DROP_OVERLOAD_MIN: u64 = 3;
    const DROP_OVERLOAD_RATIO: f64 = 0.95;
    const OVERLOAD_WINDOWS: u8 = 3;
    const RECOVER_MIN_FPS: f64 = 30.0;
    const RECOVER_RATIO: f64 = 0.95;
    const RECOVER_MAX_DEFICIT: u64 = 2;
    pub const RECOVER_BASE_WINDOWS: u32 = 10;
    pub const RECOVER_MAX_WINDOWS: u32 = 300;
    pub const PROBE_STABLE_WINDOWS: u32 = 10;

    pub fn target(&mut self, target: u32) {
        if self.target != target {
            self.reset(target);
        }
    }

    /// Resets any active decoder throttle for an explicit user target change.
    pub fn reset(&mut self, target: u32) {
        *self = Self { target, ..Self::default() };
    }

    pub fn current(&self, target: u32) -> u32 {
        if target != self.target {
            return target;
        }
        // Preserve integral divisors at high rates. A further three slow
        // windows at 60 are needed before a 90 fps request can reach 45.
        let mut rate = target;
        for divisor in 2..=self.step + 1 {
            rate = match rate {
                61.. => (target / divisor).max(DEFAULT_HZ),
                46.. => 45,
                31.. => 30,
                _ => u32::from(CUSTOM_MIN_FPS),
            };
        }
        rate
    }

    /// Same-stream IDR repair discards queued frames. Only actual local
    /// queue refusals remain meaningful across that boundary.
    pub fn interrupt_throughput(&mut self) {
        self.slow = 0;
        self.healthy = 0;
    }

    /// A new source, suspension or invalid interval ends both streaks.
    pub fn interrupt(&mut self) {
        self.interrupt_throughput();
        self.full = 0;
    }

    /// One unified ~1-second sample. Returns true when the effective cap
    /// changed (stepped down or stepped back up).
    pub fn observe(&mut self, sample: DecoderSample) -> bool {
        // A delayed UI tick still measures a valid interval. A long pause
        // (e.g. system sleep) cannot establish continuous pressure or health.
        if self.target <= u32::from(CUSTOM_MIN_FPS) || !(0.95..=5.0).contains(&sample.seconds) {
            self.interrupt();
            return false;
        }
        let current = self.current(self.target);
        let submitted_fps = sample.submitted as f64 / sample.seconds;
        let decoded_fps = sample.decoded as f64 / sample.seconds;
        let deficit = sample.submitted.saturating_sub(sample.decoded);
        // A saturated queue can decode every admitted frame. It can even
        // starve the decoder of new work while waiting for a fresh keyframe.
        // Once the first cap is in place there may be only two refusals
        // per second. Require twice as many consecutive intervals for
        // sparse rejections, and never count an isolated burst.
        let full_windows = if sample.queue_full >= 2 && sample.queue_full as f64 >= sample.seconds {
            Self::OVERLOAD_WINDOWS
        } else {
            2 * Self::OVERLOAD_WINDOWS
        };
        let behind = submitted_fps > Self::OVERLOAD_MIN_FPS.min(f64::from(current) * 0.5)
            && ((deficit >= Self::OVERLOAD_MIN_DEFICIT
                && decoded_fps < submitted_fps * Self::OVERLOAD_RATIO)
                || (sample.drops >= Self::DROP_OVERLOAD_MIN
                    && decoded_fps < submitted_fps * Self::DROP_OVERLOAD_RATIO));

        if sample.queue_full > 0 || behind {
            self.healthy = 0;
            if current <= u32::from(CUSTOM_MIN_FPS) {
                self.interrupt();
                return false;
            }
            self.full = if sample.queue_full > 0 { self.full + 1 } else { 0 };
            self.slow = if behind { self.slow + 1 } else { 0 };
            if self.slow >= Self::OVERLOAD_WINDOWS || self.full >= full_windows {
                self.step += 1;
                self.interrupt();
                if self.probe_active {
                    self.probe_active = false;
                    self.recover_windows =
                        (self.recover_windows.saturating_mul(2)).min(Self::RECOVER_MAX_WINDOWS);
                }
                return true;
            }
            return false;
        }

        self.slow = 0;
        self.full = 0;
        let active_healthy = submitted_fps >= Self::RECOVER_MIN_FPS.min(f64::from(current) * 0.8)
            && sample.drops == 0
            && sample.queue_full == 0
            && (decoded_fps >= submitted_fps * Self::RECOVER_RATIO
                || deficit <= Self::RECOVER_MAX_DEFICIT);
        if !active_healthy {
            self.healthy = 0;
            return false;
        }

        self.healthy = self.healthy.saturating_add(1);
        if self.probe_active && self.healthy >= Self::PROBE_STABLE_WINDOWS {
            self.probe_active = false;
            if self.step == 0 {
                self.recover_windows = Self::RECOVER_BASE_WINDOWS;
            }
        }
        if self.step > 0 && self.healthy >= self.recover_windows {
            self.step -= 1;
            self.healthy = 0;
            self.probe_active = true;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_follow_the_display() {
        let on = |hz| FrameRate::MULTIPLIERS.map(|r| r.on(hz));
        for hz in 24..=29 {
            assert_eq!(on(hz)[0], 15);
        }
        assert_eq!(on(90), [45, 90, 135, 180]);
        assert_eq!(on(60), [30, 60, 90, 120]);
        assert_eq!(on(75), [38, 75, 113, 150]);
        assert_eq!(on(120), [60, 120, 180, 240]);
        assert_eq!(on(144), [72, 144, 216, 288]);
        assert_eq!(on(165), [83, 165, 248, 330]);
        // Custom value stays fixed regardless of which display the window moves to.
        for hz in [24, 60, 75, 90, 120, 144, 165, 240] {
            assert_eq!(FrameRate::Custom(75).on(hz), 75);
        }
        assert_eq!(FrameRate::parse_custom("15"), Some(15));
        assert_eq!(FrameRate::parse_custom(" 75 "), Some(75));
        assert_eq!(FrameRate::parse_custom("480"), Some(480));
        for bad in ["", " ", "0", "14", "481", "9999", "-30", "60.5", "abc"] {
            assert!(FrameRate::parse_custom(bad).is_none(), "{bad:?}");
        }
        for (interval, hz) in [
            (Some(Duration::from_nanos(16_666_666)), 60),
            (Some(Duration::from_secs_f64(1. / 59.94)), 60),
            (Some(Duration::from_secs_f64(1. / 119.88)), 120),
            (Some(Duration::from_secs_f64(1. / 143.998)), 144),
            (Some(Duration::ZERO), 60),
            (Some(Duration::from_secs(1)), 60),
            (None, 60),
        ] {
            assert_eq!(display_hz(interval), hz);
        }
        // The same inputs stay unknown for callers that must not guess.
        for (interval, known) in [
            (Some(Duration::from_nanos(16_666_666)), Some(60)),
            (Some(Duration::from_secs_f64(1. / 119.88)), Some(120)),
            (Some(Duration::from_secs_f64(1. / 143.998)), Some(144)),
            (Some(Duration::ZERO), None),
            (Some(Duration::from_secs(1)), None),
            (None, None),
        ] {
            assert_eq!(display_hz_known(interval), known);
        }
    }

    #[test]
    fn an_old_host_never_sees_a_value_it_rejects_or_cannot_confirm() {
        let old = HostLimits::from(&Capabilities { video_policy: true, ..Default::default() });
        assert_eq!(old, HostLimits::default());
        for saved in [None, Some(2), Some(45), Some(46), Some(240), Some(u16::MAX)] {
            let p = old.policy(true, saved, 288);
            assert!(p.max_mbps.is_none_or(|n| (2..=45).contains(&n)));
            assert_eq!(p.max_mbps.is_none(), saved.is_none());
            assert!(!serde_json::to_string(&p).unwrap().contains("max_fps"));
        }
        assert_eq!((old.start_fps(288), old.start_fps(60)), (120, 60));
        assert!(old.presets().iter().all(|n| *n <= 45));
    }

    #[test]
    fn a_new_host_gets_the_saved_limit_and_the_display_rate() {
        let new = HostLimits::from(&Capabilities {
            video_policy: true,
            video_max_mbps: Some(240),
            video_max_fps: Some(480),
            ..Default::default()
        });
        let p = new.policy(false, Some(150), 288);
        assert_eq!((p.max_mbps, p.max_fps, p.valid()), (Some(150), Some(288), true));
        assert_eq!(new.policy(false, Some(999), 960).max_mbps, Some(240));
        assert_eq!(new.start_fps(960), 480);
        // A future Host may accept more than this client can check.
        let future = Capabilities { video_max_mbps: Some(u16::MAX), ..Default::default() };
        assert_eq!(HostLimits::from(&future).max_mbps, VideoPolicy::MAX);
    }

    #[test]
    fn an_advertised_ceiling_is_never_raised() {
        for (advertised, max, presets) in [
            (30, 30, &[6, 12, 25][..]),
            (10, 10, &[6]),
            (45, 45, &[6, 12, 25, 45]),
            (80, 80, &[6, 12, 25, 50]),
            (0, 2, &[]),
        ] {
            let caps = Capabilities {
                video_policy: true,
                video_max_mbps: Some(advertised),
                ..Default::default()
            };
            let host = HostLimits::from(&caps);
            assert_eq!((host.max_mbps, host.presets()), (max, presets.to_vec()));
            for saved in [2, 25, 45, 240] {
                let sent = host.policy(true, Some(saved), 60).max_mbps.unwrap();
                assert_eq!(sent, saved.min(max));
            }
            // Automatic stays automatic.
            assert_eq!(host.policy(true, None, 60).max_mbps, None);
        }
    }

    #[test]
    fn manual_steps_cover_the_range_and_return() {
        let mut v = VideoPolicy::MIN;
        let mut up = vec![v];
        while v < VideoPolicy::MAX {
            v = step_mbps(v, true);
            up.push(v);
        }
        assert_eq!((v, up.len()), (240, 45));
        for want in up.iter().rev().skip(1) {
            v = step_mbps(v, false);
            assert_eq!(v, *want);
        }
        assert_eq!(step_mbps(v, false), VideoPolicy::MIN);
    }

    fn sample(submitted: u64, decoded: u64, drops: u64) -> DecoderSample {
        DecoderSample { submitted, decoded, drops, queue_full: 0, seconds: 1.0 }
    }

    #[test]
    fn only_consecutive_overload_lowers_the_current_target() {
        let mut d = DecoderLimit::default();
        assert!(!d.observe(sample(120, 10, 0)));
        d.target(120);
        for _ in 0..10 {
            assert!(!d.observe(sample(120, 80, 0)) && !d.observe(sample(120, 118, 0)));
        }
        assert_eq!(d.current(120), 120);
        assert_eq!([80, 80, 80].map(|fps| d.observe(sample(120, fps, 0))), [false, false, true]);
        assert_eq!(d.current(120), 60);
        // The same target keeps the result, another one starts over.
        d.target(120);
        assert_eq!((d.current(120), d.current(90)), (60, 90));
        d.target(90);
        assert_eq!(d.current(90), 90);
    }

    #[test]
    fn steady_90_fps_keeps_the_requested_rate_across_window_boundaries() {
        let mut d = DecoderLimit::default();
        d.target(90);
        for decoded in [89, 90, 91].into_iter().cycle().take(90) {
            assert!(!d.observe(sample(90, decoded, 0)));
            assert_eq!(d.current(90), 90);
        }
    }

    #[test]
    fn idle_or_invalid_samples_break_both_streaks_but_keep_the_current_limit() {
        let mut d = DecoderLimit::default();
        let slow = sample(90, 50, 0);
        let healthy = sample(60, 60, 0);
        for gap in [
            sample(0, 0, 0),
            sample(10, 10, 0),
            DecoderSample { seconds: f64::NAN, ..healthy },
            DecoderSample { seconds: 10.0, ..healthy },
        ] {
            d.reset(90);
            for s in [slow, slow, gap, slow, slow] {
                assert!(!d.observe(s));
            }
            assert!(d.observe(slow));
            for _ in 1..DecoderLimit::RECOVER_BASE_WINDOWS {
                assert!(!d.observe(healthy));
            }
            assert!(!d.observe(gap));
            assert!(!d.observe(healthy));
            assert_eq!(d.current(90), 60);
        }
    }

    #[test]
    fn steady_and_bursty_90fps_never_false_throttle() {
        let mut d = DecoderLimit::default();
        d.target(90);
        // Steady 90 fps (89-90 decoded, 0 drops) and bursty VFR with small boundary in-flight lag.
        for &(sub, dec) in &[
            (90, 89), (90, 90), (89, 89), (58, 57), (72, 70),
            (35, 31), (35, 39), (40, 35), (40, 45), (90, 88),
        ] {
            assert!(!d.observe(sample(sub, dec, 0)), "sub={sub} dec={dec}");
            assert_eq!(d.current(90), 90);
        }
    }

    #[test]
    fn sustained_overload_at_90fps_steps_to_60_and_recovers_stably() {
        let mut d = DecoderLimit::default();
        d.target(90);
        // Three consecutive overloaded windows step 90 -> 60.
        assert_eq!(
            [0, 1, 2].map(|_| d.observe(sample(90, 55, 0))),
            [false, false, true]
        );
        assert_eq!(d.current(90), 60);

        // Idle desktop does not prematurely bounce back up.
        for _ in 0..15 {
            assert!(!d.observe(sample(5, 5, 0)));
            assert_eq!(d.current(90), 60);
        }

        // Active healthy decoding recovers cleanly back to 90 after base window count.
        for i in 1..DecoderLimit::RECOVER_BASE_WINDOWS {
            assert!(!d.observe(sample(60, 60, 0)), "step {i}");
            assert_eq!(d.current(90), 60);
        }
        assert!(d.observe(sample(60, 60, 0)));
        assert_eq!(d.current(90), 90);

        // Staying healthy at 90 remains stable.
        for _ in 0..15 {
            assert!(!d.observe(sample(90, 89, 0)));
            assert_eq!(d.current(90), 90);
        }
    }

    #[test]
    fn mixed_refusal_windows_need_current_pressure_for_the_early_step() {
        // Three consecutive nonempty windows permit an early step only
        // if pressure is still elevated. A sparse last window can wait
        // for the six-window threshold, even after a heavier burst.
        for (counts, expected) in [([1, 1, 2], 60), ([2, 1, 1], 90), ([1, 2, 1], 90)] {
            let mut d = DecoderLimit::default();
            d.target(90);
            for queue_full in counts {
                d.observe(DecoderSample { queue_full, ..sample(45, 45, 0) });
            }
            assert_eq!(d.current(90), expected);
        }
    }

    #[test]
    fn sparse_refusals_need_longer_than_a_burst_and_reset_on_user_change() {
        let mut d = DecoderLimit::default();
        d.target(90);
        let sparse = DecoderSample { queue_full: 1, ..sample(45, 45, 0) };
        for _ in 0..5 {
            assert!(!d.observe(sparse));
        }
        d.target(75);
        for _ in 0..5 {
            d.interrupt_throughput();
            assert!(!d.observe(sparse));
        }
        assert!(d.observe(sparse));
        assert_eq!(d.current(75), 60);
    }

    #[test]
    fn decoder_with_capacity_45_is_protected_and_can_recover_to_90() {
        let mut d = DecoderLimit::default();
        d.target(90);
        let full = DecoderSample { queue_full: 6, ..sample(45, 45, 0) };
        for (window, rate) in [(full, 60), (sample(60, 45, 15), 45)] {
            assert_eq!([window; 3].map(|s| d.observe(s)), [false, false, true]);
            assert_eq!(d.current(90), rate);
        }
        for rate in [45, 60] {
            for _ in 1..DecoderLimit::RECOVER_BASE_WINDOWS {
                assert!(!d.observe(sample(rate, rate, 0)));
            }
            assert!(d.observe(sample(rate, rate, 0)));
        }
        assert_eq!(d.current(90), 90);
    }

    #[test]
    fn minimum_rate_can_recover_but_never_exceeds_a_new_user_limit() {
        let mut d = DecoderLimit::default();
        d.target(90);
        for _ in 0..20 {
            d.observe(DecoderSample { queue_full: 5, ..sample(10, 10, 0) });
        }
        assert_eq!(d.current(90), 15);
        for _ in 0..DecoderLimit::RECOVER_BASE_WINDOWS {
            d.observe(sample(15, 15, 0));
        }
        assert_eq!(d.current(90), 30);
        d.target(24);
        for _ in 0..30 {
            assert!(!d.observe(sample(24, 24, 0)));
            assert_eq!(d.current(24), 24);
        }
    }

    #[test]
    fn persistent_overload_backs_off_recovery_to_avoid_oscillation() {
        let mut d = DecoderLimit::default();
        d.target(90);
        for _ in 0..3 {
            d.observe(sample(90, 55, 0));
        }
        assert_eq!(d.current(90), 60);

        // First recovery attempt after base windows (10).
        for _ in 0..DecoderLimit::RECOVER_BASE_WINDOWS {
            d.observe(sample(60, 60, 0));
        }
        assert_eq!(d.current(90), 90);

        // Immediately overloaded again at 90 -> steps down and doubles cooldown to 20.
        assert_eq!(
            [0, 1, 2].map(|_| d.observe(sample(90, 55, 0))),
            [false, false, true]
        );
        assert_eq!(d.current(90), 60);

        // 19 healthy windows is not enough (backed off to 20).
        for _ in 0..(DecoderLimit::RECOVER_BASE_WINDOWS * 2 - 1) {
            assert!(!d.observe(sample(60, 60, 0)));
            assert_eq!(d.current(90), 60);
        }
        // 20th window probes back up.
        assert!(d.observe(sample(60, 60, 0)));
        assert_eq!(d.current(90), 90);

        // Explicit user reset clears backoff and throttle immediately.
        for _ in 0..3 {
            d.observe(sample(90, 55, 0));
        }
        assert_eq!(d.current(90), 60);
        d.reset(90);
        assert_eq!(d.current(90), 90);
    }

    #[test]
    fn decoder_drops_trigger_protection_and_high_rates_step_and_recover() {
        let mut d = DecoderLimit::default();
        d.target(240);
        // Decoder drops (>= 3 drops and < 95% decoded) step 240 -> 120 -> 80 -> 60.
        for expected in [120, 80, 60] {
            assert_eq!(
                [0, 1, 2].map(|_| d.observe(sample(100, 94, 6))),
                [false, false, true]
            );
            assert_eq!(d.current(240), expected);
        }
        // Recovers step-by-step: 60 -> 80 -> 120 -> 240.
        for expected in [80, 120, 240] {
            for _ in 0..DecoderLimit::RECOVER_BASE_WINDOWS {
                d.observe(sample(60, 60, 0));
            }
            assert_eq!(d.current(240), expected);
        }
    }
}
