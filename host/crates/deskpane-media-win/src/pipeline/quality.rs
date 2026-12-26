use std::time::{Duration, Instant};

use crate::EncoderTier;

/// Leave headroom for hardware rate-control bursts in every mode. The
/// byte budget still charges the full bitstream against the path rate.
pub fn initial_target(path: u32, tier: EncoderTier) -> u32 {
    if matches!(tier, EncoderTier::MediaFoundationHw | EncoderTier::Nvenc | EncoderTier::Amf) {
        AdaptiveRate::start(path)
    } else {
        path
    }
}

#[derive(Default)]
struct AdaptiveRate {
    path: u32,
    bps: u32,
    rising: Option<Instant>,
    pressure: u32,
    sender: SenderWindow,
    hot: u8,
    clean: u8,
    backoff: u8,
    stable: Option<(u32, u8)>,
    trial: Option<QualityTrial>,
    // An adjustment within an unchanged path is never a reason to force a key.
    tuning: bool,
}

#[derive(Default)]
struct SenderWindow {
    since: Option<Instant>,
    samples: u32,
    skipped: u32,
}

struct QualityTrial {
    previous: u32,
    first_cut: Option<Instant>,
    rollback: bool,
}

impl AdaptiveRate {
    fn start(path: u32) -> u32 {
        (path / 5 * 4).max(2_000_000).min(path)
    }

    fn target(&mut self, path: u32, now: Instant) -> u32 {
        if self.path != path {
            self.clean = 0;
            self.hot = 0;
            self.pressure = 0;
            self.sender = SenderWindow::default();
            self.backoff = 0;
            self.stable = None;
            self.trial = None;
            self.tuning = false;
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
    fn observe(&mut self, normalized: u64) {
        let pressure = std::mem::take(&mut self.pressure);
        if self.rising.is_some() {
            return;
        }
        let path = u64::from(self.path);
        if pressure >= 2 && normalized > path * 105 / 100 {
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
                let scaled = (u64::from(self.bps) * path / normalized * 96 / 100) as u32;
                self.bps = scaled
                    .max(self.bps / 4 * 3)
                    .max(1_000_000)
                    .min(self.bps);
                self.tuning = true;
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
                    self.tuning = true;
                    self.clean = 0;
                }
            } else {
                self.clean = 0;
            }
        }
    }
}

/// One cold retry per stable rate. Some MFTs report a successful dynamic
/// change yet leave the output at their initialization rate.
pub struct Quality {
    cold: u32,
    native: u32,
    desired: u32,
    since: Instant,
    retry: Option<Instant>,
    failed: bool,
    overshoot_windows: u8,
    reopen_attempts: u8,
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
        native: u32,
        now: Instant,
    ) -> Self {
        let programmed = super::programmed_bps(config.bitrate_bps, fps, config.fps);
        Self::new(programmed, now).with_native(native)
    }

    pub fn new(cold: u32, now: Instant) -> Self {
        Self {
            cold,
            native: u32::MAX,
            desired: cold,
            since: now,
            retry: None,
            failed: false,
            overshoot_windows: 0,
            reopen_attempts: 0,
            capped_windows: 0,
            adaptive: None,
        }
    }

    /// Reopening costs a key frame. Up to the native rate the quality is worth
    /// it. Beyond that a replacement needs proof that the encoder ignores the
    /// higher rate while the picture could use it.
    pub fn with_native(mut self, native: u32) -> Self {
        self.native = native;
        self
    }

    pub fn set_native(&mut self, native: u32) {
        self.native = native;
    }

    /// Give each sample its share of the available bitrate, independently
    /// of the scene policy. Hardware can probe for extra headroom.
    pub fn target(&mut self, path: u32, ceiling: u32, tier: EncoderTier, now: Instant) -> u32 {
        let path = path.min(ceiling);
        let adaptive = self.adaptive.get_or_insert_with(AdaptiveRate::default);
        if (tier == EncoderTier::MediaFoundationSw && adaptive.path != path)
            || (adaptive.path == 0 && self.desired == path && !self.failed)
        {
            *adaptive = AdaptiveRate::default();
            adaptive.path = path;
            adaptive.bps = path;
        }
        adaptive.target(path, now)
    }

    /// Timely transport receipts can still occupy all the in-flight slots
    /// even when the encoder meets the byte budget. Leave more headroom
    /// after sustained missed slots, without repricing the link or its debt.
    pub fn sender_sample(&mut self, now: Instant, blocked: bool) {
        let Some(rate) = &mut self.adaptive else { return };
        let window = &mut rate.sender;
        let start = *window.since.get_or_insert(now);
        window.samples += 1;
        window.skipped += u32::from(blocked);
        let elapsed = now.duration_since(start);
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let missed = std::mem::take(window);
        if elapsed < Duration::from_secs(2) && missed.samples >= 10
            && missed.skipped >= 2 && missed.skipped * 20 >= missed.samples
        {
            let floor = (rate.path / 4).max(1_000_000);
            rate.bps = (rate.bps / 5 * 4).max(floor).min(rate.bps);
            rate.clean = 0;
            rate.tuning = true;
            rate.trial = None;
            rate.stable = None;
        }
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
            g.tuning = false;
            g.stable = None;
            g.trial = None;
        }
        let scale = |bps: u32| {
            (u64::from(bps) * u64::from(new) / u64::from(old.max(1))).min(u64::from(u32::MAX)) as u32
        };
        self.cold = scale(self.cold);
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

    pub fn observe(&mut self, normalized_bps: u64) {
        if let Some(adaptive) = &mut self.adaptive {
            adaptive.observe(normalized_bps);
        }
        let cold = u64::from(self.cold);
        let desired = u64::from(self.desired);
        if !self.failed && desired > cold && desired * 100 <= cold * 115
            && normalized_bps >= desired && normalized_bps <= desired * 11 / 10
        {
            // A small live increase is already visible in the bitstream.
            self.cold = self.desired;
            self.capped_windows = 0;
        } else if desired * 100 > cold * 115 {
            if normalized_bps * 100 > cold * 110 {
                // The live increase took effect, or the last accepted one did.
                self.cold = if self.failed {
                    normalized_bps.min(u64::from(self.desired)) as u32
                } else {
                    self.desired
                };
                self.capped_windows = 0;
            } else if normalized_bps * 100 > cold * 85 {
                self.capped_windows = self.capped_windows.saturating_add(1);
            } else {
                self.capped_windows = 0;
            }
        }
        // A live rate cut can include a short burst at the previous rate.
        // Require a second measured window before blocking capture to reopen.
        // A gross miss (under half cadence at budget) still acts immediately.
        // This changes only the retry decision, never the measured byte debt.
        // A driver may miss a soft quality target but still respect the path.
        let desired = u64::from(self.adaptive.as_ref().map_or(self.desired, |g| g.path));
        self.overshoot_windows = if normalized_bps <= desired * 11 / 10 {
            0
        } else if normalized_bps > desired * 2 {
            2
        } else {
            self.overshoot_windows.saturating_add(1)
        };
    }

    pub fn should_reopen(&mut self, now: Instant) -> bool {
        self.should_reopen_with_policy(now, false)
    }

    pub fn should_reopen_with_policy(&mut self, now: Instant, keep_on_rejection: bool) -> bool {
        // A failed quality probe is optional. A confirmed path overshoot
        // needs a real replacement even when the cold target looked safe.
        if self.overshoot_windows < 2
            && self.adaptive.as_ref().is_some_and(|g| g.tuning && self.cold <= g.path)
        {
            return false;
        }
        if self.failed && keep_on_rejection {
            return false;
        }
        let extra = self.desired > self.cold && self.cold >= self.native;
        if extra && self.capped_windows < 3 {
            return false;
        }
        // Also restore quality after a cold downshift. A quiet scene cannot
        // prove that a live increase took effect.
        if (self.cold == self.desired && !self.failed)
            || !(self.failed || self.overshoot_windows >= 2 || self.desired > self.cold)
            || now.duration_since(self.since) < Duration::from_millis(500)
            || self.retry.is_some_and(|t| now < t)
        {
            return false;
        }
        self.reopen_attempts = self.reopen_attempts.saturating_add(1);
        let delay = if self.reopen_attempts >= 2 { 30 } else if extra { 10 } else { 3 };
        self.retry = Some(now + Duration::from_secs(delay));
        true
    }

    pub fn reopened(&mut self) {
        if let Some(g) = &mut self.adaptive {
            g.trial = None;
        }
        self.cold = self.desired;
        self.capped_windows = 0;
        self.reopen_attempts = 0;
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
        let current = super::programmed_bps(cfg.bitrate_bps, fps, cfg.fps);
        let desired = super::programmed_bps(quality.desired, cfg.fps, fps);
        let eligible = quality.needs_background_rate(current);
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
    #[cfg(any(windows, test))]
    fn needs_background_rate(&self, current: u32) -> bool {
        (self.failed && self.desired != current)
            || (self.desired < self.cold.max(current) && self.overshoot_windows >= 2)
    }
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
            let mut quality = Quality::for_session(&config, 60, native, now);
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
            let mut quality = Quality::for_session(&config, 120, native, now);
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
        let mut q = Quality::new(36_000_000, t).with_native(45_000_000);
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
    fn working_adaptive_rate_is_not_cut_until_repeated_budget_pressure() {
        let t = Instant::now();
        let path = 120_000_000;
        let mut q = Quality::new(path, t);
        let target = |q: &mut Quality| q.target(path, path, MediaFoundationHw, t);
        assert_eq!(target(&mut q), path);
        for _ in 0..4 {
            q.observe(145_000_000);
        }
        assert_eq!(target(&mut q), path);
        for expected in [path, 96_000_000] {
            q.budget_pressure();
            q.budget_pressure();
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
        assert!(q.should_reopen(t + Duration::from_secs(1)));
    }

    #[test]
    fn adaptive_recovery_prices_the_next_step_and_requires_unbroken_slack() {
        let mut adaptive = AdaptiveRate::default();
        let t = Instant::now();
        assert_eq!(adaptive.target(160_000_000, t), 128_000_000);
        for _ in 0..24 {
            adaptive.observe(154_000_000);
        }
        for _ in 0..29 {
            adaptive.observe(128_000_000);
        }
        adaptive.pressure = 1;
        adaptive.observe(128_000_000);
        for _ in 0..29 {
            adaptive.observe(128_000_000);
        }
        assert_eq!(adaptive.bps, 128_000_000);
        adaptive.observe(128_000_000);
        assert_eq!(adaptive.bps, 136_000_000);
        adaptive.pressure = 4;
        adaptive.observe(204_000_000);
        assert_eq!(adaptive.bps, 128_000_000);
        for _ in 0..240 {
            adaptive.observe(u64::from(adaptive.bps));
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
            let mut q = Quality::new(45_000_000, now).with_native(45_000_000);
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
                let mut q = Quality::new(45_000_000, t).with_native(45_000_000);
                assert!(q.request(100_000_000, t));
                q.accepted(accepted);
                for i in 1..20 {
                    q.observe(rate);
                    assert!(!q.should_reopen(at(i)));
                }
            }
            let mut q = Quality::new(45_000_000, t).with_native(45_000_000);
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
        let mut q = Quality::new(45_000_000, t).with_native(45_000_000);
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
        for sec in 1..34 {
            assert_eq!(q.should_reopen(t + Duration::from_secs(sec)), sec == 1 || sec == 4);
        }
        assert!(q.should_reopen(t + Duration::from_secs(34)));
    }

    #[test]
    fn prepare_rejected_cuts_and_restore() {
        let mut q = Quality::new(45_000_000, Instant::now());
        assert!(q.request(11_400_000, Instant::now()));
        q.accepted(true);
        assert!(!q.needs_background_rate(45_000_000));
        q.accepted(false);
        assert!(q.needs_background_rate(45_000_000));
        assert!(q.needs_background_rate(15_000_000));
        assert!(q.request(45_000_000, Instant::now()));
        q.accepted(false);
        assert!(!q.needs_background_rate(45_000_000));
        assert!(q.needs_background_rate(11_400_000));
    }

    #[test]
    fn rejected_downshift_can_use_byte_gate_without_blocking_recovery() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        assert!(q.request(12_000_000, t));
        q.accepted(false);
        q.observe(45_000_000);
        assert!(!q.should_reopen_with_policy(t + Duration::from_secs(1), true));
        assert!(q.should_reopen_with_policy(t + Duration::from_secs(1), false));
        q.reopened();
        assert!(q.request(45_000_000, t + Duration::from_secs(2)));
        q.accepted(false);
        assert!(q.should_reopen_with_policy(t + Duration::from_secs(5), false));
    }

    #[test]
    fn failed_restore_after_live_downshift_retries_at_native_rate() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        assert!(q.request(12_000_000, t));
        q.accepted(true);
        assert!(q.request(45_000_000, t));
        q.accepted(false);
        assert!(q.should_reopen(t + Duration::from_secs(1)));
        q.reopened();
        assert!(!q.should_reopen(t + Duration::from_secs(5)));
    }

    #[test]
    fn ignores_false_readback_recovers_and_damps_rate_changes() {
        let t = Instant::now();
        let mut q = Quality::new(45_000_000, t);
        assert!(q.request(12_000_000, t));
        q.accepted(true);
        q.observe(45_000_000);
        assert!(!q.should_reopen(t + Duration::from_millis(490)));
        assert!(q.should_reopen(t + Duration::from_millis(510)));
        q.reopened();
        assert!(q.request(45_000_000, t + Duration::from_secs(1)));
        q.accepted(true);
        assert!(!q.should_reopen(t + Duration::from_secs(2)));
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
                // An MFT that lies about SetValue also reports the new target.
                let reported = if accepted { desired } else { current };
                assert!(q.needs_background_rate(reported), "{tier:?}, {path}, {accepted}");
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
fn persistent_sender_backpressure_trims_payload_without_changing_the_path() {
    let start = Instant::now();
    let path = 100_000_000;
    let mut q = Quality::new(80_000_000, start);
    let mut current = q.target(path, path, EncoderTier::Amf, start);
    for i in 0..=500 {
        let now = start + Duration::from_millis(i * 20);
        q.sender_sample(now, i == 1 || i >= 51 && i % 5 == 0);
        current = q.target(path, path, EncoderTier::Amf, now);
        if q.request(current, now) {
            q.accepted(true);
        }
        if i == 50 {
            assert_eq!(current, 80_000_000);
        }
        if i % 25 == 0 {
            q.observe(u64::from(current));
        }
        assert!(!q.should_reopen(now));
    }
    assert!((25_000_000..60_000_000).contains(&current));
    for _ in 0..100 {
        q.observe(u64::from(current));
    }
    assert!(q.target(path, path, EncoderTier::Amf, start + Duration::from_secs(60)) > current);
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
        let mut quality = Quality::new(current, now).with_native(30_000_000);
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
                if (!intel || quality.needs_background_rate(if accepts { desired } else { current }))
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
