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
    last_poll: Option<Instant>,
    cooldown: Option<Instant>,
    path: u32,
    window: Window,
    consecutive: u32,
    native_since: Option<Instant>,
    relapses: u32,
    last_stall: Option<Instant>,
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

    /// One frame of byte debt already rules out a safe restore. Only hard
    /// budget admission failures count toward a reduction.
    pub(super) fn constrained(
        &self,
        budget: &super::budget::Budget,
        now: Instant,
        pressure: bool,
    ) -> bool {
        if self.half() {
            pressure || budget.under_pressure(now)
        } else {
            budget.blocked(now)
        }
    }

    /// A different sample rate invalidates the byte estimate, but the
    /// observed link and its recent stalls are still the same.
    pub(super) fn reset_samples(&mut self) {
        self.window = Window::default();
        self.consecutive = 0;
    }

    pub(super) fn interrupt(&mut self) {
        self.reset_samples();
        self.last_poll = None;
        self.last_sample = None;
        self.recovered_since = None;
        self.last_stall = None;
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
        // Empty polls still observe the path. Only an actual gap in polling
        // breaks continuity when desktop updates are infrequent.
        if self
            .last_poll
            .is_some_and(|prev| now.duration_since(prev) >= Duration::from_secs(1))
        {
            self.interrupt();
        }
        self.last_poll = Some(now);
        // Even during construction cooldown, crossing below the threshold
        // invalidates the time earned on a better path.
        if !recovered {
            self.recovered_since = None;
            self.last_stall = None;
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
        let idle_for = now.duration_since(last).as_secs();
        if idle_for > 0 && debt.is_some() {
            self.reset_samples();
        }
        let still = debt.is_none() && idle_for >= self.restore_seconds(1);
        if still && !early_retry {
            self.recovered_since = recovered.then_some(now);
            return self.half();
        }
        // A larger budget can still be saturated. Two stalls within a
        // second cancel the trial, even across a window boundary. A single
        // stall defers the switch but preserves sparse desktops' elapsed time.
        if recovered {
            if debt == Some(true)
                && self
                    .last_stall
                    .replace(now)
                    .is_some_and(|prev| now.duration_since(prev) < Duration::from_secs(1))
            {
                self.recovered_since = None;
                return false;
            }
            if self.recovered_since.is_none() {
                self.reset_samples();
            }
            let since = *self.recovered_since.get_or_insert(now);
            return (debt == Some(false) || still)
                && now.duration_since(since).as_secs() >= self.restore_seconds(4);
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

    // All routes back to native share one backoff. A budget jump changes
    // the evidence required, never the history of failed native trials.
    fn restore_seconds(&self, base: u64) -> u64 {
        (base << self.relapses).min(60)
    }

    fn ready(&self) -> bool {
        let seconds = if self.half() {
            self.restore_seconds(6) as u32
        } else {
            2
        };
        self.consecutive >= seconds
    }

    pub(super) fn applied(&mut self, now: Instant, path: u32) {
        let reduce = !self.half();
        if reduce {
            self.relapses = match self.native_since {
                Some(start) if now.duration_since(start) < Duration::from_secs(60) => {
                    (self.relapses + 1).min(6)
                }
                _ => 0,
            };
        }
        *self = Self {
            enabled: self.enabled,
            relapses: self.relapses,
            native_since: (!reduce).then_some(now),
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

    #[test]
    fn resize_on_virtual_desktop_traces() {
        use super::super::budget::Budget;
        #[derive(Debug, Clone, Copy)]
        enum Trace {
            Stall(u64),
            Debt,
            SoftDebt,
            Released,
            Flap,
            CleanFlap,
            Sparse(u64, bool),
            Isolated,
            Saturated,
            Idle,
            Burst,
            Failed,
        }
        use Trace::*;
        const LOW: u32 = 2_000_000;
        const HIGH: u32 = 4_000_000;
        // Expected switch times in ms. The two flapping traces exercise
        // both rejection under load and backoff after genuinely clean trials.
        let cases: &[(Trace, u64, &[u64])] = &[
            (Stall(3), 25, &[]),
            (Stall(6), 25, &[]),
            (Debt, 25, &[]),
            (SoftDebt, 25, &[]),
            (Released, 12, &[9000]),
            (Flap, 600, &[]),
            (CleanFlap, 600, &[4000, 22016, 48000, 62016, 96000, 106033]),
            (Sparse(500, false), 6, &[4000]),
            (Sparse(550, false), 6, &[4400]),
            (Sparse(500, true), 6, &[4000]),
            (Sparse(550, true), 6, &[4400]),
            (Sparse(667, true), 6, &[4002]),
            (Isolated, 8, &[4016]),
            (Saturated, 600, &[]),
            (Idle, 3, &[1000]),
            (Burst, 10, &[]),
            (Failed, 20, &[14000]),
        ];
        let mut mismatches = Vec::new();
        for &(trace, seconds, expected) in cases {
            let t = Instant::now();
            let mut c = Resolution::new(true, 3840, 2160);
            if !matches!(trace, Burst) {
                c.applied(t, LOW);
                if matches!(trace, Failed) {
                    c.failed(t + Duration::from_secs(2));
                }
            }
            let start = if matches!(trace, Idle) {
                t
            } else {
                t + Duration::from_secs(5)
            };
            let mut budget = Budget::new(start, 60, LOW);
            let mut switches = Vec::new();
            for i in 0..seconds * 60 {
                let elapsed = match trace {
                    Sparse(ms, jitter) => {
                        Duration::from_millis(i * ms + if jitter && i % 2 == 1 { 11 } else { 0 })
                    }
                    _ => Duration::from_secs_f64(i as f64 / 60.),
                };
                let sec = elapsed.as_secs();
                if sec >= seconds {
                    break;
                }
                let now = start + elapsed;
                let path = match trace {
                    Flap if sec % 20 >= 6 => LOW,
                    CleanFlap if sec % 40 >= 20 => LOW,
                    Saturated | Idle | Burst => LOW,
                    Failed if sec < 10 && sec % 2 == 1 => 3_800_000,
                    Sparse(..) | Isolated => 75_000_000,
                    _ => HIGH,
                };
                if budget.target != path {
                    budget.change(now, path);
                }
                let pressure = match trace {
                    Stall(n) => i % n == 0,
                    Released => sec < 5,
                    Flap => path == HIGH && i % 6 == 0,
                    Isolated => i % 180 == 0 || i == 240,
                    _ => false,
                };
                let blocked = budget.blocked(now);
                let constrained = c.constrained(&budget, now, pressure);
                let sample = (!matches!(trace, Idle)).then_some(constrained);
                if c.observe(now, path, NATIVE, true, sample) && !pressure && !constrained {
                    switches.push(elapsed.as_millis() as u64);
                    c.applied(now, path);
                    if !matches!(trace, Flap | CleanFlap) {
                        break;
                    }
                }
                if !blocked && !pressure && sample.is_some() {
                    let bytes = match trace {
                        Debt => 10_000,
                        SoftDebt if i % 6 == 0 => 18_000,
                        SoftDebt => 4_000,
                        Burst if i == 56 => 239_875,
                        Flap if !c.half() => 19_000,
                        CleanFlap if !c.half() && path == LOW => 19_000,
                        _ => (path / 480 * 95 / 100) as usize,
                    };
                    budget.charge(now, bytes);
                    c.delta(bytes, 60);
                }
            }
            if switches != expected {
                mismatches.push(format!("{trace:?}: {switches:?}, expected {expected:?}"));
            }
        }
        // Continuous polling with a stable path must eventually restore even
        // if no two samples share a cadence. Zero selects a 120/60 fps mix.
        for relapses in 0..=6 {
            for interval in [
                0, 10, 17, 100, 500, 667, 990, 1000, 1200, 1500, 2200, 5000, 10000,
            ] {
                let mut c = Resolution::new(true, 3840, 2160);
                let mut now = Instant::now();
                c.applied(now, LOW);
                for _ in 0..relapses {
                    now += Duration::from_secs(65);
                    c.applied(now, NATIVE);
                    now += Duration::from_secs(20);
                    c.applied(now, LOW);
                }
                let start = now + Duration::from_secs(2);
                let wait = Duration::from_secs((4 << relapses).min(60));
                let deadline = wait + Duration::from_millis(interval + 20);
                let mut budget = Budget::new(start, 120, 75_000_000);
                let mut cadence = super::super::cadence::Cadence::new(120);
                let mut fps = 120;
                let mut next = Duration::ZERO;
                for slot in 0.. {
                    let elapsed = if interval == 0 {
                        Duration::from_secs_f64(slot as f64 / 120.)
                    } else {
                        Duration::from_millis(slot * 10)
                    };
                    if elapsed > deadline {
                        mismatches.push(format!("late: {interval}ms, {relapses} relapses"));
                        break;
                    }
                    now = start + elapsed;
                    if fps != cadence.budget_fps() {
                        c.reset_samples();
                        fps = cadence.budget_fps();
                        budget.set_fps(now, fps);
                    }
                    let fresh = if interval == 0 {
                        elapsed.as_secs() % 10 < 5 || slot % 2 == 0
                    } else if elapsed >= next {
                        next +=
                            Duration::from_millis(interval + if slot % 3 == 0 { 10 } else { 0 });
                        true
                    } else {
                        false
                    };
                    if fresh {
                        cadence.sampled(now);
                    }
                    let constrained = c.constrained(&budget, now, false);
                    assert!(!constrained);
                    if c.observe(
                        now,
                        budget.target,
                        NATIVE,
                        false,
                        fresh.then_some(constrained),
                    ) {
                        break;
                    }
                    if fresh {
                        c.delta(10_000, fps);
                        budget.charge(now, 10_000);
                    }
                }
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn backoff_survives_changes_of_evidence_until_native_is_stable() {
        let mut c = Resolution::new(true, 3840, 2160);
        let mut now = Instant::now();
        // Alternate spare capacity and budget jumps. After a minute at
        // native the next reduction starts with the original six windows.
        for (path, wait, native_seconds) in [
            (PATH, 6, 59),
            (NATIVE, 8, 59),
            (PATH, 24, 59),
            (NATIVE, 32, 59),
            (PATH, 60, 59),
            (NATIVE, 60, 60),
            (PATH, 6, 60),
        ] {
            c.applied(now, PATH);
            now += Duration::from_secs(1);
            for i in 0..=wait * 60 {
                let at = now + Duration::from_secs_f64(i as f64 / 60.);
                assert_eq!(
                    c.observe(at, path, NATIVE, false, Some(false)),
                    i == wait * 60,
                    "expected {wait}s, slot {i}"
                );
                c.delta(10_000, 60);
            }
            now += Duration::from_secs(wait);
            c.applied(now, path);
            now += Duration::from_secs(native_seconds);
        }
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
