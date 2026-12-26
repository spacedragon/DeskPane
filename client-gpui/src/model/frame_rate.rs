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
    pub fn parse_custom(raw: &str) -> Result<u16, ()> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        let value = trimmed.parse::<u16>().map_err(|_| ())?;
        if (CUSTOM_MIN_FPS..=CUSTOM_MAX_FPS).contains(&value) {
            Ok(value)
        } else {
            Err(())
        }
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

pub fn display_hz(interval: Option<Duration>) -> u32 {
    interval
        .filter(|i| !i.is_zero())
        .map(|i| (1. / i.as_secs_f64()).round() as u32)
        .filter(|hz| (24..=1000).contains(hz))
        .unwrap_or(DEFAULT_HZ)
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

/// Asks for a whole fraction of the rate while the local decoder cannot keep
/// up with it. Only a new target starts over, so the rate does not swing.
#[derive(Debug, Default)]
pub struct DecoderLimit {
    target: u32,
    divisor: u32,
    slow: u8,
}

impl DecoderLimit {
    pub fn target(&mut self, target: u32) {
        if self.target != target {
            *self = Self { target, divisor: 1, slow: 0 };
        }
    }

    pub fn current(&self, target: u32) -> u32 {
        if target == self.target { target / self.divisor } else { target }
    }

    /// One report per second. Returns true when the rate changed. Up to 60 fps
    /// the Host and the network decide, as they always did.
    pub fn observe(&mut self, received_fps: f64, decoded_fps: f64) -> bool {
        if self.divisor == 0 || self.target / self.divisor <= DEFAULT_HZ {
            return false;
        }
        let behind = received_fps > 30. && decoded_fps < received_fps * 0.9;
        self.slow = if behind { self.slow + 1 } else { 0 };
        if self.slow == 3 {
            self.divisor += 1;
            self.slow = 0;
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
        assert_eq!(FrameRate::parse_custom("15"), Ok(15));
        assert_eq!(FrameRate::parse_custom(" 75 "), Ok(75));
        assert_eq!(FrameRate::parse_custom("480"), Ok(480));
        for bad in ["", " ", "0", "14", "481", "9999", "-30", "60.5", "abc"] {
            assert!(FrameRate::parse_custom(bad).is_err(), "{bad:?}");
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

    #[test]
    fn a_slow_decoder_lowers_only_high_rates() {
        let mut d = DecoderLimit::default();
        assert!(!d.observe(120., 10.));
        d.target(120);
        for _ in 0..10 {
            assert!(!d.observe(120., 80.) && !d.observe(120., 118.));
        }
        assert_eq!(d.current(120), 120);
        assert_eq!([80.; 3].map(|fps| d.observe(120., fps)), [false, false, true]);
        assert_eq!(d.current(120), 60);
        for _ in 0..9 {
            assert!(!d.observe(60., 20.));
        }
        // The same target keeps the result, another one starts over.
        d.target(120);
        assert_eq!((d.current(120), d.current(90)), (60, 90));
        d.target(90);
        assert_eq!(d.current(90), 90);
    }
}
