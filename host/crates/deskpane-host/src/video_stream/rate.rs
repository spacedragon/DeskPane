//! Only positive load signals can cut the rate. Low throughput on an
//! unchanged desktop is not a bandwidth estimate.
use std::time::{Duration, Instant};

pub(super) const FLOOR: u32 = 2_000_000;
pub(super) const WINDOW: Duration = Duration::from_millis(300);

pub(super) struct Rate {
    pub target: u32,
    ceiling: u32,
    limit: u32,
    pub base_ms: u64,
    since: Instant,
    bytes: u64,
    delayed: u32,
    samples: u32,
    last_cut: Option<Instant>,
    last_rise: Instant,
}

impl Rate {
    pub fn new(ceiling: u32, rtt_ms: u64) -> Self {
        let now = Instant::now();
        Self {
            ceiling,
            limit: u32::MAX,
            target: ceiling.min(match rtt_ms {
                80.. => 8_000_000,
                40.. => 16_000_000,
                _ => ceiling,
            }),
            base_ms: rtt_ms.max(1),
            since: now,
            bytes: 0,
            delayed: 0,
            samples: 0,
            last_cut: None,
            last_rise: now,
        }
    }

    // Keep the path estimate separate from a manual video ceiling. A low
    // user setting or static desktop says nothing about available throughput.
    pub fn effective(&self) -> u32 {
        self.target.min(self.limit).min(self.ceiling)
    }

    pub fn set_limit(&mut self, limit: u32) {
        self.limit = limit.max(FLOOR);
        self.reset(Instant::now());
    }

    pub fn set_ceiling(&mut self, ceiling: u32) {
        self.ceiling = ceiling;
        self.target = self.target.min(ceiling);
    }

    fn reset(&mut self, now: Instant) {
        self.since = now;
        self.bytes = 0;
        self.delayed = 0;
        self.samples = 0;
    }

    pub fn pressure(&mut self, now: Instant) {
        if self
            .last_cut
            .is_some_and(|t| now.duration_since(t) < WINDOW)
        {
            return;
        }
        let observed = self.goodput(now);
        let current = self.effective();
        let mut next = current * 60 / 100;
        if self.samples >= 4 && now.duration_since(self.since) >= WINDOW / 2 {
            next = next.min(observed * 85 / 100);
        }
        // A repair pauses encoding, so the measured window may include
        // intentional silence. Do not compound that pause into a 4x cut.
        self.target = next.max(FLOOR).max(current * 45 / 100);
        self.last_cut = Some(now);
        self.last_rise = now;
        self.reset(now);
    }

    fn goodput(&self, now: Instant) -> u32 {
        (self.bytes * 8000 / (now.duration_since(self.since).as_millis() as u64).max(1))
            .min(u64::from(self.ceiling)) as u32
    }

    pub fn ack(&mut self, now: Instant, bytes: usize, age_ms: u64, rtt_ms: u64, software: bool) {
        self.base_ms = self.base_ms.min(rtt_ms.max(1));
        // At 8 Mbps a 278 KB P frame costs 279 ms. Four clean deliveries
        // cannot fit in 300 ms. Allow four byte budgets for software, bounded
        // even at the floor. Keep the normal idle and goodput checks.
        let horizon = if software || bytes as u64 * 32_000 > u64::from(self.effective()) * 300 {
            Duration::from_millis(bytes as u64 * 32_000 / u64::from(self.effective().max(1)))
                .clamp(WINDOW, Duration::from_secs(5))
        } else {
            WINDOW
        };
        // Start a new observation after an idle gap. Do not average a few
        // frames over minutes of silence.
        if now.duration_since(self.since) > (horizon + WINDOW) {
            self.reset(now);
        }
        self.bytes += bytes as u64;
        self.samples += 1;
        // Smoothed RTT can remain high after the queue drained. Require
        // current delivery to agree before taking another step down.
        if (rtt_ms > self.base_ms + 20 && age_ms > self.base_ms + 24) || age_ms > self.base_ms + 48
        {
            self.delayed += 1;
        }
        if self.delayed >= 3 && self.delayed * 3 >= self.samples {
            self.pressure(now);
        } else if now.duration_since(self.since) >= WINDOW
            && (self.samples >= 4 || now.duration_since(self.since) >= horizon)
        {
            if self.delayed == 0
                && self.samples >= 4
                && self.target < self.limit
                && self.goodput(now) >= self.target / 2
                && now.duration_since(self.last_rise) >= WINDOW * 2
            {
                self.target = (self.target + (self.target / 8).max(750_000)).min(self.ceiling);
                self.last_rise = now;
            }
            self.reset(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_ceiling_does_not_erase_path_estimate_or_bypass_pressure() {
        let mut r = Rate::new(45_000_000, 4);
        r.set_limit(6_000_000);
        assert_eq!(r.effective(), 6_000_000);
        r.set_limit(45_000_000);
        assert_eq!(r.effective(), 45_000_000);
        r.set_limit(12_000_000);
        r.pressure(Instant::now());
        assert_eq!(r.effective(), 7_200_000);
        r.set_limit(45_000_000);
        assert_eq!(r.effective(), 7_200_000);
    }

    #[test]
    fn idle_does_not_cut_or_probe_and_bursts_do_not_compound() {
        let mut r = Rate::new(45_000_000, 20);
        let t = r.since;
        for i in 1..60 {
            r.ack(t + Duration::from_secs(i), 500, 24, 20, false);
        }
        assert_eq!(r.target, 45_000_000);
        for _ in 0..50 {
            r.pressure(t + Duration::from_secs(60));
        }
        assert_eq!(r.target, 27_000_000);
        for i in 61..80 {
            r.ack(t + Duration::from_secs(i), 500, 24, 20, false);
        }
        assert_eq!(r.target, 27_000_000);
    }

    #[test]
    fn sparse_software_acks_recover_without_probing_idle_or_ignoring_pressure() {
        let mut r = Rate::new(45_000_000, 2);
        r.target = FLOOR;
        let mut now = r.since;
        for _ in 0..12 {
            now += Duration::from_secs(10);
            r.ack(now, 278_500, 8, 2, true);
        }
        assert_eq!(r.target, FLOOR);
        for _ in 0..160 {
            now += Duration::from_millis((278_500 * 8000 / u64::from(r.target)).max(95));
            r.ack(now, 278_500, 8, 2, true);
            assert!(r.target <= 45_000_000);
        }
        assert!(r.target > 20_000_000);
        let before = r.target;
        for _ in 0..8 {
            now += Duration::from_millis(100);
            r.ack(now, 278_500, 80, 30, true);
        }
        assert!(r.target < before);
    }

    #[test]
    fn queue_growth_cuts_to_delivery_then_recovers_slowly() {
        let mut r = Rate::new(45_000_000, 20);
        let t = r.since;
        for i in 1..=10 {
            r.ack(
                t + Duration::from_millis(i * 20),
                30000,
                if i >= 7 { 105 } else { 32 },
                20,
                false,
            );
        }
        assert_eq!(r.target, 20_250_000);
        for i in 11..=1000 {
            r.ack(
                t + Duration::from_millis(i * 20),
                (r.target / 400) as usize,
                32,
                20,
                false,
            );
            if i <= 35 {
                assert_eq!(r.target, 20_250_000);
            }
            assert!(r.target <= 45_000_000);
        }
        assert_eq!(r.target, 45_000_000);
        for i in 21..40 {
            r.pressure(t + Duration::from_secs(i));
        }
        assert_eq!(r.target, FLOOR);
        assert_eq!(Rate::new(45_000_000, 120).target, 8_000_000);
    }
}
