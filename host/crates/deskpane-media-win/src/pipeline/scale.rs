//! Only the coded picture may shrink. Sampling, capture, input, and the
//! desktop dimensions reported to the peer all remain in desktop pixels.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Resolution {
    enabled: bool,
    reduced_at_bps: Option<u32>,
    last_sample: Option<Instant>,
    recovered: Option<Instant>,
    cooldown: Option<Instant>,
    since: Option<Instant>,
    samples: u32,
    missed: u32,
    bad_windows: u8,
}

impl Resolution {
    pub(super) fn new(negotiated: bool, width: u32, height: u32) -> Self {
        // Exact 2:1 on both axes, with an even NV12 output on either orientation.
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

    /// A sample is a selected desktop update, not a poll or a repair.
    /// Its flag says that byte debt or the transport prevented admission.
    pub(super) fn observe(
        &mut self,
        now: Instant,
        path: u32,
        native: u32,
        requested: u32,
        sample: Option<bool>,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        if sample.is_some() {
            self.last_sample = Some(now);
        }
        if self.cooldown.is_some_and(|until| now < until) {
            return false;
        }
        if let Some(entry) = self.reduced_at_bps {
            if self
                .last_sample
                .is_some_and(|last| now.duration_since(last) >= Duration::from_secs(1))
            {
                return true;
            }
            if path >= entry.saturating_mul(2) || path >= native {
                return now.duration_since(*self.recovered.get_or_insert(now))
                    >= Duration::from_secs(4);
            }
            self.recovered = None;
            return false;
        }
        // Do not resize for a busy encoder, a transient spike, or a path
        // where lowering the bitrate can still reasonably do the job.
        let exhausted = path <= native / 4 || (path <= native / 2 && requested <= path / 2);
        if !exhausted {
            self.since = None;
            self.bad_windows = 0;
            self.samples = 0;
            self.missed = 0;
            return false;
        }
        let Some(missed) = sample else { return false };
        let elapsed = now.duration_since(*self.since.get_or_insert(now));
        self.samples += 1;
        self.missed += u32::from(missed);
        if elapsed >= Duration::from_secs(1) {
            let severe = elapsed < Duration::from_secs(2)
                && self.samples >= 10
                && self.missed >= 2
                && self.missed * 20 >= self.samples;
            self.bad_windows = if severe {
                self.bad_windows.saturating_add(1)
            } else {
                0
            };
            self.since = Some(now);
            self.samples = 0;
            self.missed = 0;
        }
        self.bad_windows >= 2
    }

    pub(super) fn applied(&mut self, now: Instant, path: u32) {
        let reduce = !self.half();
        *self = Self {
            enabled: self.enabled,
            reduced_at_bps: reduce.then_some(path),
            last_sample: Some(now),
            cooldown: Some(now + Duration::from_secs(if reduce { 1 } else { 8 })),
            ..Self::default()
        };
    }

    pub(super) fn failed(&mut self, now: Instant) {
        self.cooldown = Some(now + Duration::from_secs(30));
        self.recovered = None;
        self.bad_windows = 0;
        self.since = None;
        self.samples = 0;
        self.missed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(ctl: &mut Resolution, start: Instant, frames: u64, path: u32, every: u64) -> bool {
        let mut resize = false;
        for i in 0..frames {
            let at = start + Duration::from_millis(i * 20);
            resize |= ctl.observe(at, path, 45_000_000, path * 4 / 5, Some(i % every == 0));
        }
        resize
    }

    #[test]
    fn downscale_requires_negotiation_geometry_and_sustained_exhaustion() {
        let start = Instant::now();
        for (enabled, width, height) in [(false, 3840, 2160), (true, 1366, 768), (true, 800, 600)] {
            let mut ctl = Resolution::new(enabled, width, height);
            assert!(!run(&mut ctl, start, 300, 6_000_000, 4));
        }
        let mut ctl = Resolution::new(true, 3840, 2160);
        assert!(!run(&mut ctl, start, 400, 45_000_000, 4));
        assert!(!run(
            &mut ctl,
            start + Duration::from_secs(8),
            200,
            6_000_000,
            999
        ));
        assert!(!run(
            &mut ctl,
            start + Duration::from_secs(12),
            50,
            6_000_000,
            4
        ));
        assert!(run(
            &mut ctl,
            start + Duration::from_secs(13),
            100,
            6_000_000,
            4
        ));
    }

    #[test]
    fn bandwidth_and_still_recovery_are_stable_and_failures_back_off() {
        let start = Instant::now();
        for still in [false, true] {
            let mut ctl = Resolution::new(true, 3840, 2160);
            assert!(run(&mut ctl, start, 150, 6_000_000, 4));
            let switch = start + Duration::from_secs(3);
            ctl.applied(switch, 6_000_000);
            assert!(ctl.half());
            assert!(!run(&mut ctl, switch, 300, 8_000_000, 999));
            assert!(!run(
                &mut ctl,
                switch + Duration::from_secs(6),
                100,
                30_000_000,
                999
            ));
            if still {
                assert!(ctl.observe(
                    switch + Duration::from_secs(10),
                    6_000_000,
                    45_000_000,
                    4_000_000,
                    None
                ));
            } else {
                assert!(run(
                    &mut ctl,
                    switch + Duration::from_secs(8),
                    200,
                    30_000_000,
                    999
                ));
            }
            let now = switch + Duration::from_secs(12);
            ctl.applied(now, 30_000_000);
            assert!(!ctl.half());
            assert!(!run(&mut ctl, now, 300, 6_000_000, 4));
            assert!(run(
                &mut ctl,
                now + Duration::from_secs(6),
                300,
                6_000_000,
                4
            ));
            let failed = now + Duration::from_secs(13);
            ctl.failed(failed);
            assert!(!run(&mut ctl, failed, 500, 6_000_000, 4));
        }
    }
}
