//! Track encoder service time only. Time blocked on capture, pacing and
//! transport credits is not evidence of insufficient encoder throughput.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct EncodeLoad {
    end: Option<Instant>,
    fps: u32,
    work_us: u64,
    count: u64,
    slow_windows: u32,
}

impl EncodeLoad {
    pub fn record(&mut self, now: Instant, fps: u32, us: u64, key: bool) -> bool {
        if key
            || fps != self.fps
            || self
                .end
                .is_some_and(|t| now.duration_since(t) > Duration::from_micros(us + 250_000))
        {
            *self = Self {
                fps,
                ..Default::default()
            };
        }
        self.end = Some(now);
        if !key {
            self.work_us += us;
            self.count += 1;
        }
        if self.work_us >= 1_000_000 {
            if self.work_us * u64::from(fps) > self.count * 1_000_000 {
                self.slow_windows = self.slow_windows.saturating_add(1);
            } else {
                self.slow_windows = 0;
            }
            self.work_us = 0;
            self.count = 0;
        }
        self.slow_windows >= 2
    }
}

#[test]
fn sustained_work_excludes_idle_credits_keys_and_old_caps() {
    let mut t = Instant::now();
    let mut load = EncodeLoad::default();
    for i in 0..100 {
        t += Duration::from_millis(20);
        assert_eq!(load.record(t, 60, 20_000, false), i == 99);
    }
    assert!(!load.record(t, 30, 20_000, false));
    for i in 0..201 {
        t += Duration::from_millis(20);
        if i == 90 {
            t += Duration::from_secs(1);
        }
        assert!(!load.record(t, 60, 20_000, i == 160));
    }
}
