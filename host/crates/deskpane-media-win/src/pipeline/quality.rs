use std::time::{Duration, Instant};

use crate::EncoderTier;

/// Leave headroom for hardware rate-control bursts in every mode. The
/// byte budget still charges the full bitstream against the path rate.
pub fn initial_target(path: u32, tier: EncoderTier) -> u32 {
    let burst = matches!(
        tier,
        EncoderTier::MediaFoundationHw | EncoderTier::Nvenc | EncoderTier::Amf
    ) || macos_hardware(tier);
    if burst {
        AdaptiveRate::start(path)
    } else {
        path
    }
}

#[cfg(target_os = "macos")]
fn macos_hardware(tier: EncoderTier) -> bool {
    matches!(tier, EncoderTier::VideoToolbox)
}

#[cfg(not(target_os = "macos"))]
fn macos_hardware(_: EncoderTier) -> bool {
    false
}

#[derive(Default)]
struct AdaptiveRate {
    path: u32,
    bps: u32,
    rising: Option<Instant>,
    pressure: u32,
    hot: u8,
    clean: u8,
    backoff: u8,
    stable: Option<(u32, u8)>,
    trial: Option<QualityTrial>,
}

struct QualityTrial {
    previous: u32,
    first_cut: Option<Instant>,
    rollback: bool,
}

const MIN_REQUEST: u32 = 1_000_000;

impl AdaptiveRate {
    fn start(path: u32) -> u32 {
        (path / 5 * 4).max(2_000_000).min(path)
    }

    fn target(&mut self, path: u32, now: Instant) -> u32 {
        if self.path != path {
            self.clean = 0;
            self.hot = 0;
            self.pressure = 0;
            self.backoff = 0;
            self.stable = None;
            self.trial = None;
            if self.path == 0 {
                self.bps = Self::start(path);
            } else if path < self.path {
                self.bps = self.bps.min(Self::start(path));
                self.rising = None;
            } else if self.bps < Self::start(path) {
                self.rising.get_or_insert(now);
            }
            self.path = path;
        }
        // Coalesce adjacent path increases. Do not get stuck below the
        // sender's 75% goodput requirement for proving the next increase.
        if self.rising.is_some_and(|at| {
            now.duration_since(at) >= Duration::from_millis(900) || self.bps < path / 5 * 3
        }) {
            self.bps = self.bps.max(Self::start(path));
            self.rising = None;
            self.clean = 0;
            self.hot = 0;
            self.pressure = 0;
        }
        self.bps
    }

    // One measured window of deltas, normalized to the sample rate. Neither
    // a single scene cut nor a low capture rate alone calls for a reduction.
    fn observe(&mut self, normalized: u64, over: bool) {
        let pressure = std::mem::take(&mut self.pressure);
        if self.rising.is_some() {
            return;
        }
        let path = u64::from(self.path);
        if over {
            self.trial = None;
            self.clean = 0;
            // A live increase can disturb an otherwise healthy encoder.
            // Undo that experiment before attempting a deeper quality cut.
            if let Some((previous, _)) = self.stable.take() {
                self.bps = previous;
                self.backoff = (self.backoff + 1).min(3);
                self.hot = 0;
                return;
            }
            self.hot += 1;
            if self.hot == 2 {
                let scaled = (u64::from(self.bps) * path / normalized.max(path) * 96 / 100) as u32;
                self.bps = scaled
                    .max(self.bps / 4 * 3)
                    .max(MIN_REQUEST)
                    .min(self.bps);
                // Repeated failed probes need longer stable periods.
                self.backoff = (self.backoff + 1).min(3);
                self.hot = 0;
            }
        } else {
            self.hot = 0;
            // Wait for normal deltas after the repair. Never retune the
            // encoder immediately before requesting its compact key.
            if let Some(trial) = self.trial.take_if(|trial| trial.rollback) {
                self.bps = trial.previous;
                self.stable = None;
                self.clean = 0;
                self.backoff = (self.backoff + 1).min(3);
                return;
            }
            // Retire rollback state once this new setting has also held up.
            // A later scene cut may need a fresh estimate.
            self.stable = self.stable.and_then(|(rate, left)| {
                (left > 1).then_some((rate, left - 1))
            });
            // A driver may spend the whole path at an 80% request. Count
            // only windows whose observed bytes would still fit after the
            // next step, leaving a little slack until the final step.
            let next = (self.bps + self.path / 20).min(self.path);
            let allowance = if next == self.path { path } else { path * 97 / 100 };
            if pressure == 0 && self.bps < self.path
                && normalized.saturating_mul(u64::from(next)) <= allowance * u64::from(self.bps)
            {
                self.clean += 1;
                if self.clean >= 30 << self.backoff {
                    self.stable = Some((self.bps, 8));
                    self.bps = next;
                    self.clean = 0;
                }
            } else {
                self.clean = 0;
            }
        }
    }
}

/// Two attempts per stable path. Some MFTs report a successful dynamic
/// change yet leave the output at their initialization rate.
pub struct Quality {
    cold: u32,
    observed: u32,
    desired: u32,
    since: Instant,
    retry: Option<Instant>,
    failed: bool,
    overshoot_windows: u8,
    reopen_attempts: u8,
    attempt_path: u32,
    denominator_only: bool,
    skipped: u32,
    /// Windows in which the output filled the old rate but not more.
    capped_windows: u8,
    adaptive: Option<AdaptiveRate>,
}

impl Quality {
    /// Rate observations and accepted requests belong to one encoder session.
    #[cfg(any(windows, test))]
    pub(super) fn for_session(
        config: &crate::EncoderConfig,
        fps: u32,
        now: Instant,
    ) -> Self {
        let programmed = super::programmed_bps(config.bitrate_bps, fps, config.fps);
        Self::new(programmed, now)
    }

    pub fn new(cold: u32, now: Instant) -> Self {
        Self {
            cold,
            observed: cold,
            desired: cold,
            since: now,
            retry: None,
            failed: false,
            overshoot_windows: 0,
            reopen_attempts: 0,
            attempt_path: 0,
            denominator_only: false,
            skipped: 0,
            capped_windows: 0,
            adaptive: None,
        }
    }

    /// Give each sample its share of the available bitrate, independently
    /// of the scene policy. Hardware can probe for extra headroom.
    pub fn target(&mut self, path: u32, ceiling: u32, tier: EncoderTier, now: Instant) -> u32 {
        let path = path.min(ceiling);
        let adaptive = self.adaptive.get_or_insert_with(AdaptiveRate::default);
        if adaptive.path != path {
            self.denominator_only = false;
            self.overshoot_windows = 0;
            self.skipped = 0;
        }
        if (tier == EncoderTier::MediaFoundationSw && adaptive.path != path)
            || (adaptive.path == 0 && self.desired == path && !self.failed)
        {
            *adaptive = AdaptiveRate::default();
            adaptive.path = path;
            adaptive.bps = path;
        }
        adaptive.target(path, now)
    }

    /// Count pressure before the last-resort input gate starts dropping.
    pub fn budget_pressure(&mut self) {
        if let Some(rate) = &mut self.adaptive {
            rate.pressure = rate.pressure.saturating_add(1);
        }
    }

    /// A local cut breaks the clean run even if no trial is in progress.
    /// Only undo an actual quality increase, never reduce the baseline
    /// because two unrelated pictures were too large.
    pub fn local_cut(&mut self, now: Instant) {
        let Some(g) = &mut self.adaptive else { return };
        g.clean = 0;
        let Some(trial) = &mut g.trial else { return };
        if now.saturating_duration_since(self.since) > Duration::from_secs(8) {
            g.trial = None;
            return;
        }
        if trial.first_cut.replace(now).is_some_and(|first| {
            now.saturating_duration_since(first) <= Duration::from_secs(3)
        }) {
            trial.rollback = true;
        }
    }

    pub fn request(&mut self, desired: u32, now: Instant) -> bool {
        if desired == self.desired {
            return false;
        }
        if let Some(g) = &mut self.adaptive {
            g.trial = g.stable.and_then(|(previous, _)| {
                (previous == self.desired && desired > previous && !self.failed)
                    .then_some(QualityTrial { previous, first_cut: None, rollback: false })
            });
        }
        // Successive emergency cuts respond to the same measured overrun.
        // A driver ignoring live writes must not restart its grace period
        // on each lower request and starve a necessary cold replacement.
        if desired >= self.desired || self.overshoot_windows < 2 {
            self.since = now;
        }
        self.overshoot_windows = 0;
        self.capped_windows = 0;
        self.desired = desired;
        true
    }

    /// The encoder gives each sample the same bits as before, which is another
    /// bitrate at the new frame rate. The next `request` corrects it.
    pub fn set_fps(&mut self, old: u32, new: u32) {
        if let Some(g) = &mut self.adaptive {
            g.pressure = 0;
            g.hot = 0;
            g.clean = 0;
            g.stable = None;
            g.trial = None;
        }
        let scale = |bps: u32| {
            (u64::from(bps) * u64::from(new) / u64::from(old.max(1))).min(u64::from(u32::MAX)) as u32
        };
        self.denominator_only = true;
        self.skipped = 0;
        self.cold = scale(self.cold);
        self.observed = scale(self.observed);
        self.desired = scale(self.desired);
        self.capped_windows = 0;
        self.overshoot_windows = 0;
    }

    pub fn accepted(&mut self, ok: bool) {
        self.failed = !ok;
        if !ok {
            if let Some(g) = &mut self.adaptive {
                g.trial = None;
            }
        }
    }

    pub fn budget_skip(&mut self) {
        self.skipped = self.skipped.saturating_add(1);
    }

    /// The last working configuration is the reference, even if a live
    /// write returned success. Never compound a cut on an unverified one.
    pub fn observe(&mut self, normalized_bps: u64) {
        let cold = u64::from(self.cold);
        let desired = u64::from(self.desired);
        let path = u64::from(self.adaptive.as_ref().map_or(self.desired, |g| g.path));
        let skips = std::mem::take(&mut self.skipped);
        let rounding = u64::from(super::MAX_FPS) * 8;
        let over = normalized_bps > path + rounding || skips >= 2;
        let working = u64::from(self.observed.max(self.cold));
        let at_old_rate = normalized_bps * 100 >= cold * 85;
        let cut_pending = desired < cold && over && at_old_rate;
        if let Some(rate) = &mut self.adaptive {
            if cut_pending {
                rate.pressure = 0;
                rate.clean = 0;
            } else {
                rate.observe(normalized_bps, over);
            }
        }
        self.overshoot_windows = if over { self.overshoot_windows.saturating_add(1) } else { 0 };
        // An active picture saturating the old setting after a substantial
        // path increase is evidence for an upward replacement. A sparse
        // picture or a frame-rate conversion alone is not.
        self.capped_windows = if !self.denominator_only && desired * 100 > cold * 115
            && at_old_rate && normalized_bps * 100 <= working * 110
        {
            self.capped_windows.saturating_add(1)
        } else {
            0
        };
        // One byte of truncation per sample is normal. Leave the baseline
        // alone when there is too little content to verify any change.
        if !over && (normalized_bps.abs_diff(desired) <= rounding
            || desired < cold && !at_old_rate
            || desired > cold && normalized_bps * 100 > working * 110)
        {
            self.cold = self.desired;
        }
        if self.cold == self.desired && !over {
            self.observed = normalized_bps.min(u64::from(u32::MAX)) as u32;
        }
    }

    pub fn should_reopen(&mut self, now: Instant) -> bool {
        if !self.needs_replacement() || now.duration_since(self.since) < Duration::from_millis(500) {
            return false;
        }
        let path = self.adaptive.as_ref().map_or(self.desired, |g| g.path);
        // Two tries for the same bottleneck, even if opening succeeded
        // but the replacement did not improve its actual output.
        if self.attempt_path.abs_diff(path) > self.attempt_path / 4 {
            self.attempt_path = path;
            self.reopen_attempts = 0;
            self.retry = None;
        }
        if self.reopen_attempts >= 2 || self.retry.is_some_and(|t| now < t) {
            return false;
        }
        self.reopen_attempts += 1;
        self.retry = Some(now + Duration::from_secs(3));
        true
    }

    pub fn reopened(&mut self) {
        if let Some(g) = &mut self.adaptive {
            g.trial = None;
        }
        self.cold = self.desired;
        self.observed = self.desired;
        self.capped_windows = 0;
        self.failed = false;
        self.overshoot_windows = 0;
    }
}

// Intel HEVC can reject live rate writes. Prepare one replacement on the same
// protected D3D device, keeping the current stream on the measured-byte gate.
// This object belongs to a single capture generation and never holds a frame.
#[cfg(windows)]
#[derive(Default)]
pub struct IntelRateChange {
    pending: Option<std::thread::JoinHandle<Result<crate::MftHardwareEncoder, String>>>,
}

#[cfg(windows)]
impl IntelRateChange {
    pub fn poll(
        &mut self,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        current: &dyn crate::HardwareVideoEncoder,
        quality: &mut Quality,
        fps: u32,
        now: Instant,
    ) -> Option<crate::MftHardwareEncoder> {
        use crate::{HardwareVideoEncoder, MftHardwareEncoder};
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::ID3D11Multithread;
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        let mut cfg = current.config().clone();
        // `Quality` counts in bits per second at the effective frame rate.
        let desired = super::programmed_bps(quality.desired, cfg.fps, fps);
        let eligible = quality.needs_replacement();
        if let Some(task) = &self.pending {
            if !task.is_finished() {
                return None;
            }
            return match self.pending.take()?.join() {
                Ok(Ok(next))
                    if eligible
                        && next.config().bitrate_bps == desired
                        && next.intel_hevc() =>
                {
                    Some(next)
                }
                Ok(Ok(_)) => None, // A newer ceiling or a mode change superseded this request.
                _ => {
                    tracing::warn!("Intel HEVC replacement unavailable, retaining current stream");
                    None
                }
            };
        }
        if !eligible || !quality.should_reopen(now) {
            return None;
        }
        let guard = device.cast::<ID3D11Multithread>().ok()?;
        if !unsafe { guard.GetMultithreadProtected() }.as_bool() {
            return None;
        }
        cfg.bitrate_bps = desired;
        let device = device.clone();
        self.pending = std::thread::Builder::new()
            .name("deskpane-intel-rate".into())
            .spawn(move || {
                unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                    .ok()
                    .map_err(|e| e.to_string())?;
                let next =
                    MftHardwareEncoder::new_hardware(&device, cfg).map_err(|e| e.to_string());
                unsafe { CoUninitialize() };
                next
            })
            .ok();
        None
    }
}

impl Quality {
    /// A whole window of ordinary frames still over budget even if the
    /// encoder scaled linearly to its minimum. Try that setting directly
    /// before considering a smaller picture. Normal recovery still applies.
    #[cfg(any(windows, target_os = "linux", test))]
    pub fn for_overrun(&mut self, request: u32, path: u32, actual: u64) -> u32 {
        if request <= MIN_REQUEST || actual.saturating_mul(u64::from(MIN_REQUEST))
            <= u64::from(request) * u64::from(path)
        {
            return request;
        }
        if let Some(g) = &mut self.adaptive {
            g.bps = MIN_REQUEST;
            g.stable = None;
            g.rising = None;
            g.clean = 0;
        }
        MIN_REQUEST
    }

    /// A driver stuck at its cold rate can also exhaust the available
    /// compression controls. Output must still prove a sustained overrun.
    #[cfg(any(windows, target_os = "linux", test))]
    pub fn exhausted(&self, request: u32) -> bool {
        request == self.desired && (request <= MIN_REQUEST || (
            self.reopen_attempts >= 2 && self.desired < self.cold && self.overshoot_windows >= 2
        ))
    }

    fn needs_replacement(&self) -> bool {
        self.desired < self.cold && self.overshoot_windows >= 2 || self.capped_windows >= 3
    }
}

#[test]
fn exhaustion_needs_the_floor_or_a_persistently_ineffective_downshift() {
    let t = Instant::now();
    let mut quality = Quality::new(7_600_000, t);
    assert!(!quality.exhausted(7_600_000));
    assert!(!quality.exhausted(MIN_REQUEST));
    assert!(quality.request(MIN_REQUEST, t));
    assert!(quality.exhausted(MIN_REQUEST));
    assert!(quality.request(3_000_000, t));
    quality.observe(7_600_000);
    quality.observe(7_600_000);
    assert!(!quality.exhausted(3_000_000));
    assert!(quality.should_reopen(t + Duration::from_secs(1)));
    assert!(!quality.exhausted(3_000_000));
    assert!(quality.should_reopen(t + Duration::from_secs(5)));
    assert!(quality.exhausted(3_000_000));
    quality.observe(3_000_000);
    assert!(!quality.exhausted(3_000_000));
}

#[cfg(test)]
mod tests {
    use super::*;
    use EncoderTier::{Amf, MediaFoundationHw, MediaFoundationSw, Nvenc};

    #[test]
    fn chroma_replacements_reapply_constant_office_budget_before_the_first_sample() {
        use deskpane_protocol::{VideoChroma, VideoCodec};
        let now = Instant::now();
        let (native, path, ceiling) = (20_000_000, 30_000_000, 40_000_000);
        for chroma in [VideoChroma::Yuv420, VideoChroma::Yuv444, VideoChroma::Yuv420] {
            let mut config = crate::EncoderConfig::for_display_with_chroma(
                VideoCodec::Hevc, 1920, 1080, 60, crate::ColorMatrix::Bt601FullRange, chroma,
            );
            config.bitrate_bps = native;
            let mut quality = Quality::for_session(&config, 60, now);
            let desired = quality.target(path, ceiling, EncoderTier::Nvenc, now);
            assert!(quality.request(desired, now));
            assert_eq!(super::super::programmed_bps(desired, config.fps, 60), path / 5 * 4);
            quality.accepted(true);
            assert!(!quality.request(desired, now));
        }
    }

    #[test]
    fn amf_and_mft_replacements_restore_the_live_budget_above_sixty_fps() {
        let now = Instant::now();
        let (native, path, ceiling) = (20_000_000, 30_000_000, 40_000_000);
        let mut config = crate::EncoderConfig::for_display(
            deskpane_protocol::VideoCodec::Hevc,
            1920,
            1080,
            60,
            crate::ColorMatrix::Bt601FullRange,
        );
        config.bitrate_bps = native / 2;
        for tier in [Amf, MediaFoundationHw, Amf] {
            let mut quality = Quality::for_session(&config, 120, now);
            let desired = quality.target(path, ceiling, tier, now);
            assert!(quality.request(desired, now));
            assert_eq!(
                super::super::programmed_bps(desired, config.fps, 120),
                path / 5 * 2
            );
            quality.accepted(true);
            assert!(!quality.request(desired, now));
        }
    }

    #[test]
    fn adaptive_reserves_room_only_on_hardware_and_coalesces_rises() {
        let t = Instant::now();
        let mut q = Quality::new(36_000_000, t);
        let cap = 160_000_000;
        for tier in [MediaFoundationHw, Nvenc, Amf] {
            assert_eq!(initial_target(45_000_000, tier), 36_000_000);
        }
        assert_eq!(initial_target(45_000_000, MediaFoundationSw), 45_000_000);
        let mut rate = |path, ms| {
            q.target(path, cap, MediaFoundationHw, t + Duration::from_millis(ms))
        };
        assert_eq!(rate(45_000_000, 0), 36_000_000);
        assert_eq!(rate(50_625_000, 600), 36_000_000);
        assert_eq!(rate(56_953_125, 1200), 36_000_000);
        assert_eq!(rate(56_953_125, 1500), 45_562_500);
        assert_eq!(rate(200_000_000, 1600), 128_000_000);
        assert_eq!(rate(18_000_000, 1700), 14_400_000);
        assert_eq!(rate(2_000_000, 1800), 2_000_000);
        assert_eq!(q.target(12_000_000, cap, MediaFoundationHw, t), 9_600_000);
        let mut software = Quality::new(45_000_000, t);
        assert_eq!(software.target(12_000_000, cap, MediaFoundationSw, t), 12_000_000);
    }

    #[test]
    fn local_cuts_interrupt_clean_windows_without_lowering_a_working_baseline() {
        let t = Instant::now();
        for (path, start) in [(160_000_000, 128_000_000), (120_000_000, 120_000_000)] {
            let mut q = Quality::new(start, t);
            for n in 0..90 {
                let now = t + Duration::from_millis(n * 500);
                assert_eq!(q.target(path, path, MediaFoundationHw, now), start);
                if n % 5 == 0 {
                    q.local_cut(now);
                }
                q.observe(u64::from(start));
                assert!(!q.should_reopen(now));
            }
        }
    }

    #[test]
    fn only_repeated_local_cuts_during_a_recent_quality_increase_undo_one_step() {
        let t = Instant::now();
        let path = 160_000_000;
        let trial = || {
            let mut q = Quality::new(128_000_000, t);
            q.target(path, path, MediaFoundationHw, t);
            for expected in [136_000_000, 144_000_000] {
                for _ in 0..30 {
                    q.observe(u64::from(q.desired));
                }
                assert_eq!(q.target(path, path, MediaFoundationHw, t), expected);
                assert!(q.request(expected, t));
                q.accepted(true);
            }
            q
        };
        for (first, second, expected) in [
            (4_800, 5_722, 136_000_000),
            (1_000, 5_000, 144_000_000),
            (7_500, 8_500, 144_000_000),
        ] {
            let mut q = trial();
            for _ in 0..9 {
                q.observe(144_000_000);
            }
            q.local_cut(t + Duration::from_millis(first));
            q.observe(144_000_000);
            let now = t + Duration::from_millis(second);
            q.local_cut(now);
            assert_eq!(q.target(path, path, MediaFoundationHw, now), 144_000_000);
            q.observe(144_000_000);
            assert_eq!(q.target(path, path, MediaFoundationHw, now), expected);
            if q.request(expected, now) {
                q.accepted(true);
                for _ in 0..59 {
                    q.observe(136_000_000);
                }
                assert_eq!(q.target(path, path, MediaFoundationHw, now), expected);
                assert!(!q.should_reopen(now + Duration::from_secs(5)));
                q.observe(136_000_000);
                assert_eq!(q.target(path, path, MediaFoundationHw, now), 144_000_000);
            }
        }
        let mut q = trial();
        q.local_cut(t);
        q.target(90_000_000, path, MediaFoundationHw, t);
        q.local_cut(t + Duration::from_secs(1));
        q.observe(72_000_000);
        assert_eq!(q.target(90_000_000, path, MediaFoundationHw, t), 72_000_000);
    }

    #[test]
    fn sustained_excess_delta_bytes_reduce_quality_before_budget_skips() {
        let t = Instant::now();
        let path = 120_000_000;
        let mut q = Quality::new(path, t);
        let target = |q: &mut Quality| q.target(path, path, MediaFoundationHw, t);
        assert_eq!(target(&mut q), path);
        for expected in [path, 96_000_000] {
            q.observe(144_000_000);
            assert_eq!(target(&mut q), expected);
        }
        assert!(q.request(96_000_000, t));
        q.accepted(false);
        assert!(!q.should_reopen(t + Duration::from_secs(10)));
        for n in 1..=240 {
            q.observe(96_000_000);
            assert_eq!(target(&mut q), 96_000_000 + n / 60 * 6_000_000);
        }
        // A real path cut retains the ordinary rejection/recovery behavior.
        let next = q.target(20_000_000, path, MediaFoundationHw, t);
        assert!(q.request(next, t));
        q.accepted(false);
        assert!(!q.should_reopen(t + Duration::from_secs(1)));
        q.observe(96_000_000);
        q.observe(96_000_000);
        assert!(q.should_reopen(t + Duration::from_secs(1)));
    }

    #[test]
    fn adaptive_recovery_prices_the_next_step_and_requires_unbroken_slack() {
        let mut adaptive = AdaptiveRate::default();
        let t = Instant::now();
        assert_eq!(adaptive.target(160_000_000, t), 128_000_000);
        for _ in 0..24 {
            adaptive.observe(154_000_000, false);
        }
        for _ in 0..29 {
            adaptive.observe(128_000_000, false);
        }
        adaptive.pressure = 1;
        adaptive.observe(128_000_000, false);
        for _ in 0..29 {
            adaptive.observe(128_000_000, false);
        }
        assert_eq!(adaptive.bps, 128_000_000);
        adaptive.observe(128_000_000, false);
        assert_eq!(adaptive.bps, 136_000_000);
        adaptive.pressure = 4;
        adaptive.observe(204_000_000, true);
        assert_eq!(adaptive.bps, 128_000_000);
        for _ in 0..240 {
            adaptive.observe(u64::from(adaptive.bps), false);
        }
        assert_eq!(adaptive.bps, 160_000_000);
    }

    #[test]
    fn adaptive_burst_after_a_gap_reduces_encoder_rate_without_refunding_bytes() {
        use crate::pipeline::{EncodeBudget, RecoveryControl};
        use crate::{encode::Recovery, EncodedVideoFrame};
        let run = |adaptive: bool| {
            let t = Instant::now();
            let path = 160_000_000;
            let mut budget = EncodeBudget::new(t, 60, path);
            let initial = if adaptive { initial_target(path, MediaFoundationHw) } else { path };
            let mut q = Quality::new(initial, t);
            let ctrl = RecoveryControl::default();
            let (mut frames, mut bytes) = (0, 0u64);
            for tick in 0..480 {
                let gap = if tick > 0 { 133_333 } else { 0 };
                let now = t + Duration::from_micros(tick * 1_000_000 / 60 + gap);
                let bps = if adaptive {
                    q.target(path, path, MediaFoundationHw, now)
                } else {
                    path
                };
                if q.request(bps, now) {
                    q.accepted(true);
                }
                assert!(!q.should_reopen(now), "adaptive={adaptive}, tick={tick}");
                if budget.under_pressure(now) {
                    q.budget_pressure();
                }
                if budget.blocked(now) {
                    continue;
                }
                // Synthetic encoder consumes 18% more than requested per delta.
                let size = u64::from(bps) * 118 / (100 * 8 * 60);
                let frame = EncodedVideoFrame {
                    recovery: Recovery::Normal,
                    codec: deskpane_protocol::VideoCodec::Hevc,
                    is_idr: false,
                    capture_ts_us: 1,
                    width: 3840,
                    height: 2160,
                    annex_b: vec![0; size as usize],
                };
                budget.stream_event(now, frame, &ctrl, &mut q);
                assert_eq!(budget.target_bps(), path);
                bytes += size;
                frames += 1;
            }
            assert!(bytes * 8 <= u64::from(path) * 82 / 10);
            frames
        };
        assert!(run(false) < 420);
        assert!(run(true) > 465);
    }

    #[test]
    fn path_cuts_lower_bits_before_admission_even_with_a_high_native_rate() {
        let now = Instant::now();
        for tier in [Amf, Nvenc, MediaFoundationHw, MediaFoundationSw] {
            let mut q = Quality::new(45_000_000, now);
            for path in [45_000_000, 22_500_000, 11_250_000, 4_500_000] {
                assert!(q.target(path, 160_000_000, tier, now) <= path);
            }
        }
    }

    #[test]
    fn an_increase_beyond_native_reopens_only_an_encoder_that_ignores_it() {
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        for accepted in [true, false] {
            // A quiet picture or an encoder that follows needs no key frame.
            for rate in [10_000_000, 80_000_000] {
                if !accepted && rate == 80_000_000 {
                    continue;
                }
                let mut q = Quality::new(45_000_000, t);
                assert!(q.request(100_000_000, t));
                q.accepted(accepted);
                for i in 1..20 {
                    q.observe(rate);
                    assert!(!q.should_reopen(at(i)));
                }
            }
            let mut q = Quality::new(45_000_000, t);
            assert!(q.request(100_000_000, t));
            q.accepted(accepted);
            for _ in 0..2 {
                q.observe(45_000_000);
                assert!(!q.should_reopen(at(1)));
            }
            q.observe(45_000_000);
            assert!(q.should_reopen(at(2)));
            q.reopened();
            assert!(!q.should_reopen(at(20)));
        }
    }

    #[test]
    fn a_new_frame_rate_reprograms_an_unchanged_bitrate_once() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        q.set_fps(60, 120);
        assert!(q.request(45_000_000, t) && !q.request(45_000_000, t));
        q.accepted(true);
        q.observe(45_000_000);
        assert!(!q.should_reopen(t + Duration::from_secs(1)));
    }

    #[test]
    fn accepted_cut_ignores_one_burst_without_forcing_a_cold_restore() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        assert!(q.request(11_400_000, t));
        q.accepted(true);
        // Replay two observation windows as normalized samples, not as device timings.
        q.observe(1_426_031 * 8 * 60 / 54);
        assert!(!q.should_reopen(t + Duration::from_millis(510)));
        q.observe(1_163_628 * 8 * 60 / 53);
        assert!(!q.should_reopen(t + Duration::from_secs(1)));
        assert!(q.request(42_750_000, t + Duration::from_secs(7)));
        q.accepted(true);
        q.observe(42_750_000);
        assert!(!q.should_reopen(t + Duration::from_secs(8)));
    }

    #[test]
    fn confirmed_miss_reopens_and_attempts_do_not_cross_rate_changes() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        q.request(11_400_000, t);
        q.accepted(true);
        q.observe(14_100_000);
        assert!(!q.should_reopen(t + Duration::from_millis(510)));
        q.request(12_000_000, t + Duration::from_secs(1));
        q.accepted(true);
        q.observe(14_100_000);
        assert!(!q.should_reopen(t + Duration::from_millis(1510)));
        q.observe(13_400_000);
        assert!(q.should_reopen(t + Duration::from_secs(2)));
        q.reopened();
        assert!(!q.should_reopen(t + Duration::from_secs(6)));
    }

    #[test]
    fn failed_replacements_back_off_even_when_the_driver_stays_over_budget() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        q.request(12_000_000, t);
        q.accepted(false);
        assert!(!q.should_reopen(t + Duration::from_secs(1)));
        for sec in 1..=125 {
            q.observe(45_000_000);
            assert_eq!(q.should_reopen(t + Duration::from_secs(sec)), sec == 2 || sec == 5);
        }
    }

    #[test]
    fn a_rejected_write_is_only_a_hint_until_the_output_confirms_it() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        assert!(q.request(12_000_000, t));
        q.accepted(false);
        for _ in 0..4 { q.observe(12_000_000); }
        assert!(!q.should_reopen(t + Duration::from_secs(5)));
        assert!(q.request(45_000_000, t + Duration::from_secs(6)));
        q.accepted(false);
        for _ in 0..3 { q.observe(12_000_000); }
        assert!(q.should_reopen(t + Duration::from_secs(9)));
    }

    #[test]
    fn ignores_false_readback_recovers_and_damps_rate_changes() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        assert!(q.request(12_000_000, t));
        q.accepted(true);
        q.observe(45_000_000);
        assert!(!q.should_reopen(t + Duration::from_millis(490)));
        q.observe(45_000_000);
        assert!(q.should_reopen(t + Duration::from_millis(510)));
        q.reopened();
        assert!(q.request(45_000_000, t + Duration::from_secs(1)));
        q.accepted(true);
        assert!(!q.should_reopen(t + Duration::from_secs(2)));
        for _ in 0..3 { q.observe(12_000_000); }
        assert!(q.should_reopen(t + Duration::from_secs(4)));
        q.reopened();
        assert!(!q.should_reopen(t + Duration::from_secs(8)));
    }
}

#[test]
fn budget_jitter_never_forces_a_cold_restore() {
    use super::Cadence;
    let mut c = Cadence::new(120);
    let mut now = Instant::now();
    let mut q = Quality::new(72_000_000, now);
    let mut fps = 120;
    let mut restarts = 0;
    for sample in 0..4800 {
        now += Duration::from_secs(1) / (80 - (sample / 320) % 2);
        if c.budget_fps() != fps {
            q.set_fps(fps, c.budget_fps());
            fps = c.budget_fps();
        }
        c.sampled(now);
        let desired = q.target(60_000_000, 160_000_000, EncoderTier::Nvenc, now);
        if q.request(desired, now) {
            q.accepted(true);
        }
        if sample % 40 == 39 {
            q.observe(u64::from(desired));
        }
        if q.should_reopen(now) {
            restarts += 1;
            q.reopened();
        }
    }
    assert_eq!(restarts, 0);
}

#[test]
fn necessary_cuts_replace_unresponsive_encoders_even_below_thirty_mbps() {
    use EncoderTier::*;
    for tier in [MediaFoundationSw, MediaFoundationHw, Amf, Nvenc] {
        for accepted in [false, true] {
            let mut now = Instant::now();
            let mut q = Quality::new(24_000_000, now);
            let mut current = 24_000_000;
            for path in [15_000_000, 7_500_000, 3_000_000] {
                let desired = q.target(path, 30_000_000, tier, now);
                assert!(q.request(desired, now));
                q.accepted(accepted);
                for _ in 0..2 {
                    q.observe(u64::from(current));
                }
                assert!(q.needs_replacement(), "{tier:?}, {path}, {accepted}");
                assert!(q.should_reopen(now + Duration::from_secs(1)));
                q.reopened();
                current = desired;
                now += Duration::from_secs(10);
                q.observe(u64::from(current));
                assert!(!q.should_reopen(now));
            }
        }
    }
}

#[test]
fn necessary_cuts_can_reduce_software_and_replace_rejected_tuning() {
    for tier in [EncoderTier::MediaFoundationSw, EncoderTier::Nvenc] {
        let t = Instant::now();
        let path = 24_000_000;
        let mut q = Quality::new(path, t);
        q.target(path, path, tier, t);
        for _ in 0..2 {
            q.budget_pressure();
            q.budget_pressure();
            q.observe(31_000_000);
        }
        let cut = q.target(path, path, tier, t);
        assert!(cut < path);
        assert!(q.request(cut, t));
        q.accepted(false);
        q.observe(31_000_000);
        q.observe(31_000_000);
        assert!(q.should_reopen(t + Duration::from_secs(1)));
        assert!(!q.should_reopen(t + Duration::from_secs(2)));
    }
}

#[test]
fn a_driver_ignoring_live_changes_cannot_permanently_throttle_delivery() {
    use crate::pipeline::budget::Budget;
    for (tier, intel, accepts) in [
        (EncoderTier::MediaFoundationHw, true, false),
        (EncoderTier::MediaFoundationHw, true, true),
        (EncoderTier::MediaFoundationSw, false, true),
        (EncoderTier::Nvenc, false, false),
    ] {
        let mut now = Instant::now();
        let mut current = 24_000_000;
        let mut quality = Quality::new(current, now);
        let mut budget = Budget::new(now, 60, 30_000_000);
        for path in [30_000_000, 15_000_000, 7_500_000, 3_000_000, 30_000_000] {
            budget.change(now, path);
            let mut delivered = 0;
            let mut resets = 0;
            for _ in 0..1800 {
                now += Duration::from_secs_f64(1. / 60.);
                let desired = quality.target(path, 30_000_000, tier, now);
                if quality.request(desired, now) {
                    quality.accepted(accepts);
                }
                if budget.under_pressure(now) {
                    quality.budget_pressure();
                }
                if budget.blocked(now) {
                    continue;
                }
                if (!intel || quality.needs_replacement())
                    && quality.should_reopen(now)
                {
                    quality.reopened();
                    current = desired;
                    resets += 1;
                }
                delivered += 1;
                if let Some(normalized) = budget.charge(now, (current / 8 / 60) as usize) {
                    quality.observe(normalized);
                }
            }
            assert!(delivered >= 1710 && resets <= 2,
                "{tier:?} {accepts} {path}: delivered={delivered}, resets={resets}");
        }
    }
}

#[cfg(test)]
mod response_tests {
    use super::*;
    use crate::pipeline::{budget::Budget, Cadence};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Writes { Effective, Rejected, Ignored }

    fn staircase(tier: EncoderTier, mode: Writes, scale: u32, intel: bool, delay_ms: u64) {
        let mut now = Instant::now();
        let native = 45_000_000;
        let mut current = initial_target(native, tier);
        let mut q = Quality::new(current, now);
        let mut budget = Budget::new(now, 60, native);
        for path in [native, native / 2, native / 4, native / 10, native] {
            budget.change(now, path);
            let mut pending = None;
            let (mut issued, mut installed, mut delivered, mut tail) = (0, 0, 0, 0u64);
            let mut worst = 0;
            let mut gap = 0;
            for slot in 0..1800 {
                now += Duration::from_secs_f64(1. / 60.);
                let desired = q.target(path, native, tier, now);
                if q.request(desired, now) {
                    if mode == Writes::Effective { current = desired; }
                    q.accepted(mode != Writes::Rejected);
                }
                if budget.under_pressure(now) { q.budget_pressure(); }
                if budget.blocked(now) {
                    q.budget_skip();
                    gap += 1;
                    worst = worst.max(gap);
                    continue;
                }
                gap = 0;
                let eligible = !intel || q.needs_replacement();
                if eligible && pending.is_none() && q.should_reopen(now) {
                    issued += 1;
                    pending = Some((now + Duration::from_millis(delay_ms), desired));
                }
                if let Some((_, bps)) = pending.take_if(|(at, _)| now >= *at) {
                    if eligible && bps == desired {
                        q.reopened();
                        installed += 1;
                        current = bps;
                    }
                }
                let bytes = (u64::from(current) * u64::from(scale) / 100 / 480) as usize;
                if slot >= 1500 { tail += bytes as u64 * 8; }
                if let Some(normalized) = budget.charge(now, bytes) { q.observe(normalized); }
                delivered += 1;
            }
            assert!(delivered >= 1710 && installed <= 2 && issued <= 2 && worst < 90
                && tail / 5 >= u64::from(path) * 7 / 10,
                "{tier:?} {mode:?} {scale}% intel={intel} delay={delay_ms}ms path={path} frames={delivered} attempts={issued} installed={installed} worst={worst} tail={}", tail/5);
        }
    }

    #[test]
    fn repeated_budget_skips_alone_trigger_a_cut_even_if_the_average_fits() {
        let t = Instant::now();
        let path = 45_000_000;
        let mut q = Quality::new(path, t);
        q.target(path, path, EncoderTier::MediaFoundationSw, t);
        for _ in 0..2 {
            q.budget_skip();
            q.budget_skip();
            q.observe(40_000_000);
        }
        assert!(q.target(path, path, EncoderTier::MediaFoundationSw, t) < path);
    }

    #[test]
    fn ordinary_bytes_drive_downshift_and_restore_across_hardware_and_software() {
        for mode in [Writes::Effective, Writes::Rejected, Writes::Ignored] {
            for scale in [100, 135, 140] { staircase(EncoderTier::Nvenc, mode, scale, false, 0); }
            for scale in [100, 108, 118] { staircase(EncoderTier::MediaFoundationSw, mode, scale, false, 0); }
        }
    }

    #[test]
    fn background_replacements_survive_slow_preparation_and_restore_quality() {
        for mode in [Writes::Rejected, Writes::Ignored] {
            for delay in [0, 100, 1000] {
                staircase(EncoderTier::MediaFoundationHw, mode, 100, true, delay);
            }
        }
    }

    #[test]
    fn source_denominator_changes_alone_never_reopen_even_at_integer_byte_precision() {
        for low in 76..80 {
            for cold in [36_000_000, 45_000_000, 72_000_000] {
                let mut now = Instant::now();
                let mut q = Quality::new(cold, now);
                let mut c = Cadence::new(120);
                let mut fps = c.budget_fps();
                let mut budget = Budget::new(now, fps, 60_000_000);
                for i in 0..4800 {
                    let src = if (i / 320) % 2 == 0 { 80 } else { low };
                    now += Duration::from_secs_f64(1. / f64::from(src));
                    if c.budget_fps() != fps {
                        q.set_fps(fps, c.budget_fps());
                        fps = c.budget_fps();
                        budget.set_fps(now, fps);
                    }
                    c.sampled(now);
                    let desired = q.target(60_000_000, 160_000_000, EncoderTier::Nvenc, now);
                    if q.request(desired, now) { q.accepted(true); }
                    assert!(!q.should_reopen(now), "80/{low} cold={cold} sample={i}");
                    if let Some(rate) = budget.charge(now, (desired/8/fps) as usize) {
                        q.observe(rate);
                    }
                }
            }
        }
    }
}
