//! Compare the slower of conversion and encoding with the slower of actual
//! capture and the client cap. Pacing and transport waits are not work.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct EncodeLoad {
    arrivals: VecDeque<Instant>,
    end: Option<Instant>,
    fps: u32,
    work_us: u64,
    budget_us: u64,
    slow_windows: u32,
    /// Slower parallel stage and the actual capped arrival period, in us.
    pub sample: Option<(u64, u64)>,
}

impl EncodeLoad {
    pub fn arrival(&mut self, now: Instant) {
        if self
            .arrivals
            .back()
            .is_some_and(|last| now.duration_since(*last) >= Duration::from_secs(1))
        {
            *self = Self::default();
        }
        self.arrivals.push_back(now);
        while self.arrivals.len() > 2
            && now.duration_since(self.arrivals[0]) > Duration::from_millis(500)
        {
            self.arrivals.pop_front();
        }
    }

    pub fn record(
        &mut self,
        now: Instant,
        fps: u32,
        encode_us: u64,
        convert_us: u64,
        key: bool,
    ) -> bool {
        self.sample = None;
        let us = encode_us.max(convert_us);
        if key
            || fps != self.fps
            || self
                .end
                .is_some_and(|t| now.duration_since(t) > Duration::from_micros(us + 250_000))
        {
            self.budget_us = 0;
            self.work_us = 0;
            self.slow_windows = 0;
            self.fps = fps;
            if key {
                self.arrivals.clear();
            }
        }
        self.end = Some(now);
        let n = self.arrivals.len();
        if n < 2 || fps == 0 {
            return false;
        }
        let interval = self.arrivals[n - 1].duration_since(self.arrivals[0]);
        let period = interval.as_micros() as u64 / (n - 1) as u64;
        let period = period.max(1_000_000 / u64::from(fps));
        self.sample = Some((us, period));
        self.budget_us += period;
        self.work_us += us;
        if self.work_us >= 1_000_000 {
            if self.work_us > self.budget_us {
                self.slow_windows = self.slow_windows.saturating_add(1);
            } else {
                self.slow_windows = 0;
            }
            self.work_us = 0;
            self.budget_us = 0;
        }
        self.slow_windows >= 2
    }
}

#[test]
fn sustained_work_uses_arrivals_and_excludes_idle_credits_keys_and_old_caps() {
    let mut t = Instant::now();
    let mut load = EncodeLoad::default();
    for _ in 0..260 {
        t += Duration::from_micros(33_333);
        load.arrival(t);
        assert!(!load.record(t, 120, 10_000, 0, false));
    }
    assert!(!load.record(t, 120, 1_000, 0, true));
    load.arrival(t);
    for i in 0..100 {
        for _ in 0..2 {
            t += Duration::from_millis(10);
            load.arrival(t);
        }
        assert_eq!(load.record(t, 60, 20_000, 0, false), i == 99);
    }
    assert!(!load.record(t, 30, 20_000, 0, false));
    for i in 0..201 {
        if i == 90 {
            t += Duration::from_secs(1);
        }
        for _ in 0..2 {
            t += Duration::from_millis(10);
            load.arrival(t);
        }
        assert!(!load.record(t, 60, 20_000, 0, i == 160));
    }
}

#[test]
fn parallel_stages_are_limited_by_the_slower_stage() {
    for (convert, slow) in [(9_000, false), (20_000, true)] {
        let mut t = Instant::now();
        let mut load = EncodeLoad::default();
        let mut overloaded = false;
        for _ in 0..300 {
            t += Duration::from_micros(16667);
            load.arrival(t);
            overloaded |= load.record(t, 60, 10_000, convert, false);
        }
        assert_eq!(overloaded, slow);
    }
}
