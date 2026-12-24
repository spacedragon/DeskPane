//! Compress the transmission time of a few real deltas. No extra bytes,
//! streams, control messages or encoder changes are needed for the test.
use super::{Duration, Instant, Rate, WINDOW};

const LIFETIME: Duration = Duration::from_secs(4);
const INTERVAL: Duration = Duration::from_millis(45);
pub(super) const MIN_BYTES: u64 = 32 * 1024;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TRAINS: u32 = 32;

// 200 PCM datagrams/s at 960 payload + 16 header bytes, with room
// for QUIC, UDP and IP headers. Reserve at least this much on small paths.
pub(crate) const PCM_BPS: u32 = 1_760_000;

pub(super) fn video_share(bps: u32) -> u32 {
    // Allow for audio and transport, then reserve another 5% for repairs.
    bps.saturating_sub((bps / 20).max(PCM_BPS))
        .saturating_sub(bps / 20)
}

#[derive(Default)]
pub(super) struct Probe {
    start: Option<Instant>,
    last: Option<Instant>,
    bytes: u64,
    sent: u32,
    pub(super) sample: Sample,
    recovery: Option<(Instant, u32)>,
    last_recovery: Option<Instant>,
}

impl Probe {
    pub(super) fn cancel_return(&mut self) {
        self.recovery = None;
    }
}

#[derive(Default)]
pub(super) struct Sample {
    trains: u32,
    slowest_bps: Option<u32>,
    train_bytes: u64,
    transfer_ms: u64,
    first: Option<u16>,
    presented: bool,
    min_age: Option<u64>,
    max_age: u64,
    max_rtt: u64,
}

impl Sample {
    pub(super) fn clean(&self, base_ms: u64) -> bool {
        self.max_rtt <= base_ms + 20 && self.max_age <= base_ms + 24
    }

    fn estimate(&self) -> u32 {
        (self.train_bytes * 8000 / self.transfer_ms.max(1)).min(u64::from(u32::MAX)) as u32
    }

    fn jitter(&self) -> u64 {
        self.max_age - self.min_age.unwrap_or(0)
    }
}

impl Rate {
    // Keep this budget across repairs and encoder restarts. A route flapping
    // back and forth must not renew the byte allowance on every transition.
    pub fn new_path(&mut self, rtt_ms: u64, sent: u64, lost: u64) {
        let mut fresh = Self::new(self.target.min(super::LARGE), rtt_ms);
        fresh.opened = self.opened;
        fresh.limit = self.limit;
        fresh.ceiling = self.ceiling;
        fresh.packets = (fresh.since, sent, lost);
        if self
            .probe
            .start
            .is_some_and(|t| fresh.since.duration_since(t) < LIFETIME)
        {
            fresh.probe = std::mem::take(&mut self.probe);
            fresh.probe.sample = Sample::default();
            fresh.probe.cancel_return();
        }
        *self = fresh;
    }

    // One cluster after a large drop, with WebRTC's probe fraction and
    // cooldown. Only the pace of four ordinary real deltas can change.
    pub(super) fn schedule_return(&mut self, now: Instant) {
        let (Some(before), Some(cut)) = (self.before, self.last_cut) else {
            return;
        };
        let age = now.duration_since(cut);
        let timeout = Duration::from_secs(5);
        if age >= self.return_after
            && age < timeout
            && self.effective() < before / 100 * 66
            && self
                .probe
                .last_recovery
                .is_none_or(|at| now.duration_since(at) > timeout)
        {
            self.probe.recovery = Some((now, 4));
            self.probe.last_recovery = Some(now);
        }
    }

    pub(super) fn return_speed(&self) -> u32 {
        let s = &self.probe.sample;
        if s.trains >= 4 && s.presented && s.clean(self.base_ms) && s.jitter() <= 12 {
            s.estimate()
        } else {
            0
        }
    }

    pub fn probe_pace(
        &mut self,
        now: Instant,
        bytes: u64,
        normal: u32,
        rtt_ms: u64,
    ) -> Option<u32> {
        let recovery = self
            .probe
            .recovery
            .filter(|&(at, left)| left > 0 && now.duration_since(at) < WINDOW);
        let cap = match (recovery, self.before) {
            (Some(_), Some(before)) => before / 100 * 85,
            _ => u32::MAX,
        };
        let pace = normal
            .saturating_add(normal / 2)
            .min(cap)
            .min(self.limit)
            .min(self.ceiling.saturating_mul(3));
        let p = &mut self.probe;
        let start = *p.start.get_or_insert(now);
        let startup = now.duration_since(start) < LIFETIME
            && p.sent < MAX_TRAINS
            && p.bytes + bytes <= MAX_BYTES
            && self.knee.is_none();
        if (recovery.is_none() && !startup)
            || p.last
                .is_some_and(|last| now.duration_since(last) < INTERVAL)
            || !(MIN_BYTES..=393_216).contains(&bytes)
            || pace <= normal
            || bytes <= u64::from((pace / 3200).min(65_536))
            || self.slow.is_some()
            || self.lossy
            || self.delayed != 0
            || rtt_ms > self.base_ms + 8
        {
            return None;
        }
        if let Some((at, left)) = recovery {
            p.recovery = Some((at, left - 1));
        } else {
            p.sent += 1;
            p.bytes += bytes;
        }
        p.last = Some(now);
        Some(pace)
    }

    pub fn train_ack(&mut self, seq: u16, bytes: usize, delivery_ms: u64) {
        // Include queueing, serialization, return RTT and the fractional ms
        // lost in the tracker. This is a lower bound for this burst only.
        let bps =
            (bytes as u64 * 8000 / delivery_ms.saturating_add(1)).min(u64::from(u32::MAX)) as u32;
        let s = &mut self.probe.sample;
        s.first.get_or_insert(seq);
        s.trains += 1;
        s.train_bytes += bytes as u64;
        // Removing the observed baseline is a model, never a capacity guarantee.
        s.transfer_ms += delivery_ms.saturating_sub(self.base_ms) + 1;
        s.slowest_bps = Some(s.slowest_bps.map_or(bps, |old| old.min(bps)));
    }

    pub fn presented(&mut self, seq: u16) {
        let s = &mut self.probe.sample;
        if s.first
            .is_some_and(|first| seq.wrapping_sub(first) < 0x8000)
        {
            s.presented = true;
        }
    }

    pub(super) fn sample_delay(&mut self, age_ms: u64, rtt: u64) {
        let s = &mut self.probe.sample;
        s.max_rtt = s.max_rtt.max(rtt);
        s.min_age = Some(s.min_age.map_or(age_ms, |old| old.min(age_ms)));
        s.max_age = s.max_age.max(age_ms);
    }

    pub(super) fn measured_step(&self, now: Instant) -> u32 {
        let s = &self.probe.sample;
        if s.trains < 4
            || !s.presented
            || s.jitter() > 12
            || s.max_rtt > self.base_ms + 8
            || self.slow.is_some()
            || self.knee.is_some()
            || now.duration_since(self.since) < WINDOW
        {
            return 0;
        }
        // Compare against the already reserved manual limit independently.
        video_share(s.estimate())
            .min(self.limit)
            .saturating_sub(self.target)
            .min(self.target / 2)
    }

    pub(super) fn log_probe(&self, now: Instant, previous: u32) {
        if self
            .probe
            .start
            .is_none_or(|t| now.duration_since(t) > LIFETIME + WINDOW)
        {
            return;
        }
        let s = &self.probe.sample;
        tracing::info!(
            target: "video_feedback",
            window_ms = now.duration_since(self.since).as_millis() as u64,
            acked_bytes = self.bytes, acked_bps = self.goodput(now),
            trains = s.trains, burst_lower_bps = ?s.slowest_bps,
            estimate_bps = s.estimate(), video_share_bps = video_share(s.estimate()),
            base_ms = self.base_ms, train_bytes = s.train_bytes, transfer_ms = s.transfer_ms,
            presented = s.presented, rtt_ms = s.max_rtt, jitter_ms = s.jitter(),
            lossy = self.lossy, delayed = self.delayed,
            previous, target_bps = self.effective(), "video path probe"
        );
    }
}

// Sample only real, normally sized frames. Unlike the startup probe these
// receipts never directly raise the negotiated average bitrate.
#[derive(Default)]
pub(in crate::video_stream) struct Bursts {
    pending: Option<(Instant, u16, u32)>,
    last: Option<Instant>,
    rates: [Option<(Instant, u32)>; 4],
}

impl Bursts {
    pub(in crate::video_stream) fn sample(
        &mut self,
        now: Instant,
        seq: u16,
        bytes: u64,
        normal: u32,
    ) -> Option<u32> {
        if !(128_000..=393_216).contains(&bytes)
            || normal < 96_000_000
            || self
                .last
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(125))
        {
            return None;
        }
        let pace = normal
            .saturating_mul(2)
            .max(self.pace(now).saturating_mul(2))
            .min(normal.saturating_mul(4));
        self.pending = Some((now, seq, pace));
        self.last = Some(now);
        Some(pace)
    }

    pub(in crate::video_stream) fn received(
        &mut self,
        now: Instant,
        seq: u16,
        bytes: usize,
        ms: u64,
        base: u64,
    ) {
        let Some((sent, n, pace)) = self.pending else {
            return;
        };
        if n != seq {
            return;
        }
        self.pending = None;
        if now.saturating_duration_since(sent) >= WINDOW || ms > base + 12 {
            self.rates = [None; 4];
            return;
        }
        let transfer = ms.saturating_sub(base).saturating_add(1);
        let estimate = (bytes as u64 * 8000 / transfer).min(u64::from(pace));
        self.rates.rotate_left(1);
        self.rates[3] = Some((now, (estimate * 9 / 10) as u32));
    }

    pub(in crate::video_stream) fn pace(&self, now: Instant) -> u32 {
        self.rates
            .iter()
            .map(|s| match s {
                Some((at, rate)) if now.saturating_duration_since(*at) < Duration::from_secs(1) => {
                    *rate
                }
                _ => 0,
            })
            .min()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_stream::{pacing_factor, START_BPS};

    fn lan() -> Rate {
        let mut r = Rate::new(START_BPS, 3);
        r.set_format(START_BPS, 160_000_000);
        r
    }

    #[test]
    fn real_4k60_pacing_probes_above_normal_without_changing_the_byte_budget() {
        for target in [45_000_000, 67_500_000, 100_000_000] {
            let mut r = lan();
            r.target = target;
            let factor = pacing_factor(false, target, Duration::from_millis(3), 3);
            assert_eq!(factor, 240);
            let normal = (u64::from(target) * factor / 100) as u32;
            let bytes = u64::from(target) / 5 * 4 / 8 / 60;
            let mut trains = 0;
            for i in 0..600 {
                let now = r.since + Duration::from_micros(i * 1_000_000 / 60);
                if let Some(pace) = r.probe_pace(now, bytes, normal, 3) {
                    assert!(pace > normal && i < 240);
                    trains += 1;
                }
            }
            assert!((4..=MAX_TRAINS).contains(&trains));
            assert!(u64::from(trains) * bytes <= MAX_BYTES);
            assert_eq!(r.effective(), target);
        }
    }

    #[test]
    fn promotion_requires_presentations_clean_delivery_and_demand() {
        let run = |shown, jitter, loss, demand| {
            let mut r = lan();
            let t = r.since;
            for i in 1..=36 {
                let now = t + Duration::from_micros(i * 16_667);
                let bytes = if demand { 75_000 } else { 1_000 };
                if r.probe_pace(now, bytes, 108_000_000, 3).is_some() {
                    r.train_ack(i as u16, bytes as usize, 8);
                    if shown {
                        r.presented(i as u16);
                    }
                }
                if i == 36 && loss {
                    r.packets(now, 1000, 30);
                }
                let age = if jitter && i % 3 == 0 { 21 } else { 5 };
                r.ack(now, bytes as usize, (age, 3), 3, false);
            }
            r.target
        };
        assert_eq!(run(true, false, false, true), 67_500_000);
        assert_eq!(run(false, false, false, true), 50_625_000);
        assert_eq!(run(true, true, false, true), 50_625_000);
        assert_eq!(run(true, false, true, true), START_BPS);
        assert_eq!(run(true, false, false, false), START_BPS);
    }

    #[test]
    fn a_return_probe_is_one_bounded_cluster_of_presented_video() {
        let mut r = lan();
        r.target = 160_000_000;
        let cut = r.since + LIFETIME;
        r.probe.start = Some(r.since);
        r.settle(cut, 50_000_000);
        let now = cut + super::super::RETURN;
        r.schedule_return(now);
        let ordinary = 96_000_000;
        let bytes = 120_000;
        assert_eq!(r.probe_pace(now, MIN_BYTES - 1, ordinary, 3), None);
        for i in 0..4 {
            let at = now + INTERVAL * i;
            assert_eq!(r.probe_pace(at, bytes, ordinary, 3), Some(136_000_000));
            assert_eq!(r.return_speed(), 0);
            r.train_ack(i as u16, bytes as usize, 10);
        }
        assert_eq!(r.return_speed(), 0);
        r.presented(3);
        assert_eq!(r.return_speed(), 120_000_000);
        assert_eq!(r.probe_pace(now + INTERVAL * 4, bytes, ordinary, 3), None);
        assert_eq!(r.target, 40_000_000);
        r.schedule_return(now + WINDOW);
        assert_eq!(r.probe_pace(now + WINDOW, bytes, ordinary, 3), None);
        r.new_path(3, 0, 0);
        assert_eq!(r.before, None);
        assert!(r.probe.recovery.is_none());
    }

    #[test]
    fn pressure_caps_and_flapping_paths_cannot_refill_or_bypass_the_probe() {
        let mut r = lan();
        let t = r.since;
        assert!(r.probe_pace(t, 75_000, 108_000_000, 3).is_some());
        r.train_ack(9, 75_000, 8);
        assert_eq!(r.probe.sample.slowest_bps, Some(66_666_666));
        r.new_path(60, 100, 4);
        assert_eq!((r.effective(), r.base_ms), (16_000_000, 60));
        assert_eq!(r.probe.sample.trains, 0);
        assert_eq!(r.probe.sent, 1);
        assert!(r.probe_pace(t + INTERVAL, 50_000, 25_600_000, 90).is_none());
        r.pressure(t + WINDOW);
        assert!(r.probe_pace(t + WINDOW, 50_000, 25_600_000, 60).is_none());
        r.new_path(3, 1000, 14);
        r.set_limit(8_000_000);
        assert!(r.probe_pace(t + WINDOW, 50_000, 12_800_000, 3).is_none());
        assert!(r.effective() <= 8_000_000);
        r.set_limit(u32::MAX);
        assert!(r.probe_pace(t + LIFETIME, 50_000, 12_800_000, 3).is_none());
        assert!(video_share(12_000_000) + 976 * 200 * 8 < 12_000_000);
    }
}
