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
        if self.path.abs_diff(path) > self.path / 4 {
            self.interrupt();
            self.path = path;
            self.failures = 0;
        }
        let last = *self.last_sample.get_or_insert(now);
        if debt.is_some() {
            self.last_sample = Some(now);
        }
        if self.cooldown.is_some_and(|until| now < until) || self.failures >= 3 {
            return false;
        }
        if now.duration_since(last) >= Duration::from_secs(1) {
            self.interrupt();
            self.last_sample = Some(now);
            return self.half() && debt.is_none();
        }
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
            return self.ready(path, native);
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
        let qualifies = if let Some(entry) = self.reduced_at_bps {
            // Try native detail even at the same limit when the content
            // becomes easier. Back off if that trial later had to be undone.
            let recovered = path >= entry.saturating_mul(2) || path >= native;
            // Smooth delivery at the cap is not spare capacity. Require
            // a quarter of the budget free throughout a same-path trial.
            let spare = w.total <= rate * u64::from(w.frames) * 3 / 4;
            w.blocked == 0 && (recovered || spare)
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
        self.ready(path, native)
    }
    fn ready(&self, path: u32, native: u32) -> bool {
        let seconds = match self.reduced_at_bps {
            None => 2,
            Some(entry) if path >= entry.saturating_mul(2) || path >= native => 4,
            Some(_) => 6 << self.probes.min(3),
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
        for i in 0..3600 {
            let now = t + Duration::from_secs_f64(i as f64 / 60.);
            assert!(
                !c.observe(now, path, NATIVE, false, Some(false)),
                "slot {i}"
            );
            c.delta(3975, 60);
        }
        assert!(run(
            &mut c,
            t + Duration::from_secs(60),
            6,
            NATIVE,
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
