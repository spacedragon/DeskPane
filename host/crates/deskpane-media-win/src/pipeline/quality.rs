use std::time::{Duration, Instant};

/// Game changes bytes per frame. Media keeps the native sample quality and
/// spends fewer samples per second via the same measured-byte input gate.
/// Close below the native rate media gives up at most a quarter of the bits
/// per sample first, because a path just short of it would otherwise cost
/// frames all the time. From half the native rate down the quality is full.
/// Beyond the native rate both use what the path offers, up to the ceiling,
/// because more quality per sample would not be worth a lower frame rate.
pub fn encoder_target(path_bps: u32, native_bps: u32, ceiling_bps: u32, media: bool) -> u32 {
    // Spend up to five frame periods on a media sample. Below the
    // corresponding ~12 fps, large P frames risk the delivery deadline.
    if media {
        let sample = if path_bps >= native_bps / 4 * 3 {
            path_bps
        } else {
            native_bps - path_bps.saturating_sub(native_bps / 2)
        };
        path_bps.saturating_mul(5).min(sample).min(ceiling_bps)
    } else {
        path_bps.min(ceiling_bps)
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
    oversized_windows: u8,
    /// Windows in which the output filled the old rate but not more.
    capped_windows: u8,
}

impl Quality {
    pub fn new(cold: u32, now: Instant) -> Self {
        Self {
            cold,
            native: u32::MAX,
            desired: cold,
            since: now,
            retry: None,
            failed: false,
            overshoot_windows: 0,
            oversized_windows: 0,
            capped_windows: 0,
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

    pub fn request(&mut self, desired: u32, now: Instant) -> bool {
        if desired == self.desired {
            return false;
        }
        self.desired = desired;
        self.since = now;
        self.overshoot_windows = 0;
        true
    }

    /// The encoder gives each sample the same bits as before, which is another
    /// bitrate at the new frame rate. The next `request` corrects it.
    pub fn set_fps(&mut self, old: u32, new: u32) {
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
    }

    pub fn observe(&mut self, normalized_bps: u64) {
        self.observe_sample(normalized_bps, false);
    }

    pub(super) fn observe_sample(&mut self, normalized_bps: u64, media: bool) {
        // Only use observations made before the cut. Sparse samples after
        // throttling can inflate deltas even on otherwise compressible motion.
        if self.desired == self.cold {
            self.oversized_windows = if normalized_bps > u64::from(self.cold) * 2 {
                self.oversized_windows.saturating_add(1)
            } else {
                0
            };
        }
        let cold = u64::from(self.cold);
        if u64::from(self.desired) * 100 > cold * 115 {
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
        // A live game cut can include a short burst at the previous rate.
        // Require a second measured window before blocking capture to reopen.
        // A gross miss (under half cadence at budget) still acts immediately.
        // This changes only the retry decision, never the measured byte debt.
        let desired = u64::from(self.desired);
        self.overshoot_windows = if normalized_bps <= desired * 11 / 10 {
            0
        } else if media || normalized_bps > desired * 2 {
            2
        } else {
            self.overshoot_windows.saturating_add(1)
        };
    }

    pub fn should_reopen(&mut self, now: Instant) -> bool {
        self.should_reopen_with_policy(now, false)
    }

    pub fn should_reopen_with_policy(&mut self, now: Instant, keep_on_rejection: bool) -> bool {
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
        self.retry = Some(now + Duration::from_secs(if extra { 10 } else { 3 }));
        true
    }

    pub fn reopened(&mut self) {
        self.cold = self.desired;
        self.capped_windows = 0;
        self.oversized_windows = 0;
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
        media: bool,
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
        let eligible = quality.needs_background_rate(current, media);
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
    pub fn rejected(&self) -> bool {
        self.failed
    }

    #[cfg(any(windows, test))]
    fn needs_background_rate(&self, current: u32, media: bool) -> bool {
        self.failed
            && (self.desired > current
                || (!media
                    && self.oversized_windows < 2
                    && current >= 30_000_000
                    && self.desired <= current / 2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_keeps_native_quality_below_the_native_rate_and_uses_spare_capacity() {
        let target = |path, media| encoder_target(path, 45_000_000, 160_000_000, media);
        for (path, game, media) in [
            (6_000_000, 6_000_000, 30_000_000),
            (12_000_000, 12_000_000, 45_000_000),
            (22_500_000, 22_500_000, 45_000_000),
            (28_000_000, 28_000_000, 39_500_000),
            (33_750_000, 33_750_000, 33_750_000),
            (40_000_000, 40_000_000, 40_000_000),
            (45_000_000, 45_000_000, 45_000_000),
            (90_000_000, 90_000_000, 90_000_000),
            (200_000_000, 160_000_000, 160_000_000),
        ] {
            assert_eq!((target(path, false), target(path, true)), (game, media));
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
        // Replay two game windows as normalized samples, not as device timings.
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

        let mut media = Quality::new(45_000_000, t);
        media.request(11_400_000, t);
        media.accepted(true);
        media.observe_sample(14_100_000, true);
        assert!(media.should_reopen(t + Duration::from_millis(510)));
    }

    #[test]
    fn persistent_native_overshoot_skips_a_futile_switch_but_scene_cuts_do_not() {
        let t = Instant::now();
        for (windows, allow) in [(1, true), (2, false)] {
            let mut q = Quality::new(45_000_000, t);
            for _ in 0..windows {
                q.observe(139_000_000);
            }
            assert!(q.request(12_000_000, t));
            q.accepted(false);
            q.observe(139_000_000);
            assert_eq!(q.needs_background_rate(45_000_000, false), allow);
            assert!(q.request(45_000_000, t));
            q.observe(42_000_000);
            assert!(q.request(12_000_000, t));
            q.accepted(false);
            assert!(q.needs_background_rate(45_000_000, false));
        }
    }

    #[test]
    fn prepare_only_rejected_deep_game_cuts_and_restore() {
        let mut q = Quality::new(45_000_000, Instant::now());
        assert!(q.request(11_400_000, Instant::now()));
        q.accepted(true);
        assert!(!q.needs_background_rate(45_000_000, false));
        q.accepted(false);
        assert!(q.needs_background_rate(45_000_000, false));
        assert!(!q.needs_background_rate(45_000_000, true));
        assert!(!q.needs_background_rate(15_000_000, false));
        assert!(q.request(45_000_000, Instant::now()));
        q.accepted(false);
        assert!(!q.needs_background_rate(45_000_000, false));
        assert!(q.needs_background_rate(11_400_000, true));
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
