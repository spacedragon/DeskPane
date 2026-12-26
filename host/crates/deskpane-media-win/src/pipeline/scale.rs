//! Only the coded picture may shrink. Sampling, capture, input, and the
//! desktop dimensions reported to the peer all remain in desktop pixels.
use std::time::{Duration, Instant};

#[derive(Default)]
struct Window {
    start: Option<Instant>,
    samples: u32,
    blocked: u32,
    frames: u32,
    total: u64,
    largest: u64,
}

#[derive(Default)]
pub(super) struct Resolution {
    enabled: bool,
    reduced_at_bps: Option<u32>,
    last_sample: Option<Instant>,
    cooldown: Option<Instant>,
    path: u32,
    window: Window,
    consecutive: u32,
    probes: u32,
    failures: u32,
    recovered_since: Option<Instant>,
    native_retry_used: bool,
}

impl Resolution {
    pub(super) fn new(negotiated: bool, width: u32, height: u32) -> Self {
        let enabled = negotiated
            && width.min(height) >= 720
            && width.is_multiple_of(4)
            && height.is_multiple_of(4);
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub(super) fn half(&self) -> bool {
        self.reduced_at_bps.is_some()
    }

    pub(super) fn interrupt(&mut self) {
        self.window = Window::default();
        self.consecutive = 0;
        self.last_sample = None;
        self.recovered_since = None;
    }

    /// Only ordinary deltas enter the size estimate. Discard the largest
    /// sample per window so a single scene cut cannot justify a resize.
    pub(super) fn delta(&mut self, bytes: usize, fps: u32) {
        let w = &mut self.window;
        if w.start.is_some() {
            let rate = bytes as u64 * 8 * u64::from(fps);
            w.frames += 1;
            w.total += rate;
            w.largest = w.largest.max(rate);
        }
    }

    /// Some denotes a new desktop sample. Only byte debt can prove
    /// that the encoder cannot fit, never a local scheduling delay.
    pub(super) fn observe(
        &mut self,
        now: Instant,
        path: u32,
        native: u32,
        exhausted: bool,
        debt: Option<bool>,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        let recovered = self
            .reduced_at_bps
            .is_some_and(|entry| path >= entry.saturating_mul(2) || path >= native);
        if self.path.abs_diff(path) > self.path / 4 {
            self.path = path;
            if !recovered || self.recovered_since.is_none() {
                self.interrupt();
            }
            if !self.half() {
                self.failures = 0;
            }
        }
        // A failed speculative restore must not keep a genuinely recovered
        // path waiting. Do this at most once per reduced-size session.
        let early_retry = recovered && self.failures > 0 && !self.native_retry_used;
        let last = *self.last_sample.get_or_insert(now);
        if debt.is_some() {
            self.last_sample = Some(now);
        }
        if !early_retry && (self.cooldown.is_some_and(|until| now < until) || self.failures >= 3) {
            return false;
        }
        if now.duration_since(last) >= Duration::from_secs(1) {
            self.interrupt();
            self.last_sample = Some(now);
            self.recovered_since = recovered.then_some(now);
            return self.half() && debt.is_none();
        }
        // Once the path can fund native detail, count time, not frames.
        // Repairs interrupt observation. An isolated blocked slot delays
        // the switch to the next safe picture without restarting the clock.
        if recovered {
            if self.recovered_since.is_none() {
                self.window = Window::default();
                self.consecutive = 0;
            }
            let since = *self.recovered_since.get_or_insert(now);
            return debt == Some(false) && now.duration_since(since) >= Duration::from_secs(4);
        }
        self.recovered_since = None;
        if !self.half() && (!exhausted || path >= native) {
            self.interrupt();
            return false;
        }
        let Some(blocked) = debt else { return false };
        let w = &mut self.window;
        let elapsed = now.duration_since(*w.start.get_or_insert(now));
        w.samples += 1;
        w.blocked += u32::from(blocked);
        if elapsed < Duration::from_secs(1) {
            return self.ready();
        }
        let w = std::mem::replace(
            w,
            Window {
                start: Some(now),
                ..Window::default()
            },
        );
        let rate = u64::from(path);
        let steady = elapsed < Duration::from_secs(2) && w.frames >= 3;
        let qualifies = if self.half() {
            // Try native detail even at the same limit when the content
            // becomes easier. Back off if that trial later had to be undone.
            // Smooth delivery at the cap is not spare capacity. Require
            // a quarter of the budget free throughout a same-path trial.
            let spare = w.total <= rate * u64::from(w.frames) * 3 / 4;
            w.blocked == 0 && spare
        } else {
            w.blocked >= 2
                && w.blocked * 20 >= w.samples
                && w.total - w.largest > rate * u64::from(w.frames.saturating_sub(1))
        };
        self.consecutive = if steady && qualifies {
            self.consecutive + 1
        } else {
            0
        };
        self.ready()
    }

    fn ready(&self) -> bool {
        let seconds = if self.half() {
            6 << self.probes.min(3)
        } else {
            2
        };
        self.consecutive >= seconds
    }

    pub(super) fn applied(&mut self, now: Instant, path: u32) {
        if let Some(entry) = self.reduced_at_bps {
            self.probes = if path < entry.saturating_mul(2) {
                self.probes + 1
            } else {
                0
            };
        }
        let reduce = !self.half();
        *self = Self {
            enabled: self.enabled,
            probes: self.probes,
            path,
            reduced_at_bps: reduce.then_some(path),
            last_sample: Some(now),
            cooldown: Some(now + Duration::from_secs(if reduce { 1 } else { 8 })),
            ..Self::default()
        };
    }

    pub(super) fn failed(&mut self, now: Instant) {
        self.native_retry_used |= self.recovered_since.is_some();
        self.interrupt();
        self.failures += 1;
        self.cooldown = Some(now + Duration::from_secs(30 << self.failures.min(3)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PATH: u32 = 9_500_000;
    const NATIVE: u32 = 45_000_000;

    fn run(
        ctl: &mut Resolution,
        start: Instant,
        seconds: u64,
        path: u32,
        exhausted: bool,
        over: bool,
    ) -> bool {
        for i in 0..seconds * 60 {
            let now = start + Duration::from_secs_f64(i as f64 / 60.);
            let debt = over && i % 4 == 0;
            if ctl.observe(now, path, NATIVE, exhausted, Some(debt)) && !debt {
                return true;
            }
            if !debt {
                ctl.delta(if over { 30_000 } else { 10_000 }, 60);
            }
        }
        false
    }

    #[test]
    fn only_sustained_oversize_at_the_compression_limit_can_reduce() {
        let t = Instant::now();
        for (enabled, w, h) in [(false, 3840, 2160), (true, 1366, 768), (true, 800, 600)] {
            assert!(!run(
                &mut Resolution::new(enabled, w, h),
                t,
                10,
                PATH,
                true,
                true
            ));
        }
        let mut c = Resolution::new(true, 3840, 2160);
        assert!(!run(&mut c, t, 5, PATH, false, true));
        let t = t + Duration::from_secs(5);
        assert!(!run(&mut c, t, 1, PATH, true, true));
        c.interrupt();
        assert!(!run(
            &mut c,
            t + Duration::from_secs(1),
            2,
            PATH,
            true,
            true
        ));
        assert!(run(&mut c, t + Duration::from_secs(3), 1, PATH, true, true));
    }

    #[test]
    fn clean_samples_restore_native_even_at_the_same_limit() {
        let mut c = Resolution::new(true, 3840, 2160);
        let t = Instant::now();
        c.applied(t, PATH);
        assert!(!run(&mut c, t, 4, PATH, false, false));
        c.interrupt();
        let t = t + Duration::from_secs(10);
        assert!(!run(&mut c, t, 5, PATH, false, false));
        assert!(run(
            &mut c,
            t + Duration::from_secs(5),
            3,
            PATH,
            false,
            false
        ));
        let t = t + Duration::from_secs(8);
        c.applied(t, PATH);
        assert!(!c.half());
        assert!(!run(&mut c, t, 8, PATH, true, true));
        assert!(run(&mut c, t + Duration::from_secs(8), 4, PATH, true, true));
    }

    #[test]
    fn a_smooth_but_saturated_half_size_stream_cannot_fund_a_native_trial() {
        let mut c = Resolution::new(true, 3840, 2160);
        let t = Instant::now();
        let path = 2_000_000;
        c.applied(t, path);
        // 4K60 at the minimum path: 1080p is smooth at about 1.91 Mbps,
        // but an early 4K trial dropped the stream back to 12 fps.
        for i in 0..36_000 {
            let now = t + Duration::from_secs_f64(i as f64 / 60.);
            assert!(
                !c.observe(now, path, NATIVE, false, Some(false)),
                "slot {i}"
            );
            c.delta(3975, 60);
        }
        assert!(run(
            &mut c,
            t + Duration::from_secs(600),
            6,
            NATIVE,
            false,
            false
        ));
    }

    fn restored_at(interval_ms: u64, jitter: bool, stall: bool) -> u64 {
        let t = Instant::now();
        let mut c = Resolution::new(true, 3840, 2160);
        c.applied(t, 2_000_000);
        let start = t + Duration::from_secs(5);
        for i in 0..36_000 {
            let ms = if interval_ms == 0 {
                i * 1000 / 60
            } else {
                i * interval_ms + if jitter && i % 2 == 1 { 11 } else { 0 }
            };
            let pressure = stall && (i % 180 == 0 || i == 240);
            let now = start + Duration::from_millis(ms);
            if c.observe(now, 75_000_000, NATIVE, false, Some(pressure)) {
                assert!(!pressure);
                return ms;
            }
            if !pressure {
                c.delta(10_000, 60);
            }
        }
        panic!("native resolution never restored");
    }

    #[test]
    fn sparse_updates_restore_on_the_first_safe_frame_after_four_seconds() {
        assert_eq!(restored_at(500, false, false), 4000);
        assert_eq!(restored_at(550, false, false), 4400);
        assert_eq!(restored_at(500, true, false), 4000);
        assert_eq!(restored_at(550, true, false), 4400);
    }

    #[test]
    fn isolated_pressure_delays_only_the_unsafe_frame() {
        assert_eq!(restored_at(0, false, true), 4016);
    }

    #[test]
    fn spare_windows_do_not_prequalify_a_new_recovery() {
        let t = Instant::now();
        let mut c = Resolution::new(true, 3840, 2160);
        c.applied(t, 2_000_000);
        let t = t + Duration::from_secs(5);
        for i in 0..=540 {
            let at = t + Duration::from_secs_f64(i as f64 / 60.);
            let rising = i >= 300;
            let path = if rising { 4_000_000 } else { 3_800_000 };
            assert_eq!(
                c.observe(at, path, NATIVE, false, Some(false)),
                i == 540,
                "slot {i}"
            );
            c.delta(if rising { 7700 } else { 4000 }, 60);
        }
    }

    #[test]
    fn a_budget_jump_unlocks_only_one_early_native_retry() {
        let t = Instant::now();
        let mut c = Resolution::new(true, 3840, 2160);
        c.applied(t, 2_000_000);
        c.failed(t + Duration::from_secs(10));
        assert!(!run(
            &mut c,
            t + Duration::from_secs(10),
            1,
            75_000_000,
            false,
            false
        ));
        assert!(!run(
            &mut c,
            t + Duration::from_secs(11),
            1,
            2_000_000,
            false,
            false
        ));
        assert!(run(
            &mut c,
            t + Duration::from_secs(12),
            5,
            75_000_000,
            false,
            false
        ));
        c.failed(t + Duration::from_secs(17));
        assert!(!run(
            &mut c,
            t + Duration::from_secs(18),
            5,
            2_000_000,
            false,
            false
        ));
        assert!(!run(
            &mut c,
            t + Duration::from_secs(23),
            10,
            75_000_000,
            false,
            false
        ));
    }

    #[test]
    fn recovery_requires_continuous_observation_and_open_failures_are_bounded() {
        let mut c = Resolution::new(true, 3840, 2160);
        let t = Instant::now();
        c.applied(t, PATH);
        assert!(!run(&mut c, t, 4, NATIVE, false, false));
        assert!(!run(
            &mut c,
            t + Duration::from_secs(9),
            2,
            NATIVE,
            false,
            false
        ));
        assert!(run(
            &mut c,
            t + Duration::from_secs(11),
            4,
            NATIVE,
            false,
            false
        ));
        for i in 1..=3 {
            let now = t + Duration::from_secs(i * 600);
            c.failed(now);
            assert!(!run(&mut c, now, 10, NATIVE, false, false));
        }
        assert!(!run(
            &mut c,
            t + Duration::from_secs(3000),
            20,
            NATIVE,
            false,
            false
        ));
    }

    #[test]
    fn idle_native_seed_keeps_one_refresh_until_a_clear_picture_arrives() {
        use super::super::cadence::StillRefresh;
        let t = Instant::now();
        let mut c = Resolution::new(true, 3840, 2160);
        c.applied(t, PATH);
        let mut still = StillRefresh::default();
        let low = 7_600_000 / 60;
        let native = NATIVE / 60;
        still.submitted(t, low, native);
        let now = t + Duration::from_secs(1);
        assert!(c.observe(now, PATH, NATIVE, false, None));
        assert!(still.can_reuse(false));
        c.applied(now, PATH);
        assert!(!c.half());
        // A new converter uses cached BGRA even though this poll is idle.
        still.converted();
        still.submitted(now, low, native);
        still.output(41);
        let later = now + Duration::from_secs(30);
        assert!(!c.observe(later, NATIVE, NATIVE, false, None));
        assert!(!still.ready(later, low));
        assert!(still.ready(later, native));
        still.refining(42);
        assert!(!still.ready(later, native));
        still.output(42);
        assert!(!still.ready(later + Duration::from_secs(1), native));
    }

    #[test]
    fn crossing_a_window_does_not_turn_a_burst_or_a_cut_into_two_failures() {
        use super::super::budget::Budget;
        let start = Instant::now();
        for exhausted in [false, true] {
            for cut in [None, Some(56), Some(20)] {
                let mut ctl = Resolution::new(true, 3840, 2160);
                let mut budget = Budget::new(start, 60, 9_500_000);
                for slot in 0..3600 {
                    let now = start + Duration::from_secs_f64(slot as f64 / 60.);
                    let pressure = cut.is_none() && (57..=64).contains(&slot);
                    let blocked = budget.blocked(now);
                    assert!(
                        !ctl.observe(now, 9_500_000, 45_000_000, exhausted, Some(blocked)),
                        "slot {slot}, cut {cut:?}"
                    );
                    if !pressure && !blocked {
                        let bytes = if cut == Some(slot) { 239_875 } else { 15833 };
                        budget.charge(now, bytes);
                        ctl.delta(bytes, 60);
                    }
                }
            }
        }
    }
}
