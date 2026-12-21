//! Follows the path with the video itself. There is no padding traffic: the
//! target rises only while real frames fill it and arrive without a queue,
//! and only positive load signals can cut it. Low throughput on an unchanged
//! desktop is neither a bandwidth estimate nor proof of spare capacity.
mod probe;
pub(super) use probe::PCM_BPS;
use std::time::{Duration, Instant};

pub(super) const FLOOR: u32 = 2_000_000;
pub(super) const WINDOW: Duration = Duration::from_millis(300);
/// Stay below a known bottleneck for this long before testing it again. Each
/// test costs a short queue, which input and audio notice, so the time doubles
/// up to `MAX_HOLD` while the tests keep finding the same bottleneck.
const HOLD: Duration = Duration::from_secs(8);
/// The speed of a single frame is only a rough measure, and loss makes it too
/// low. Search normally once the queue has certainly drained.
const ROUGH_HOLD: Duration = Duration::from_secs(1);
/// Above this rate a frame is so large that a sudden drop of the path turns
/// one or two of them into a queue that input and audio have to wait behind.
/// Streams below it keep the allowances that fit paths of their own speed.
pub(super) const LARGE: u32 = 45_000_000;
const MAX_HOLD: Duration = Duration::from_secs(32);

/// Delivery rate of the path when it last showed congestion.
#[derive(Clone, Copy)]
struct Knee {
    bps: u32,
    at: Instant,
    hold: Duration,
}

pub(super) struct Rate {
    probe: probe::Probe,
    pub target: u32,
    ceiling: u32,
    limit: u32,
    pub base_ms: u64,
    since: Instant,
    bytes: u64,
    delayed: u32,
    samples: u32,
    /// Frames that arrived faster than the knee, or four times the floor, allows.
    fast: u32,
    last_cut: Option<Instant>,
    last_rise: Instant,
    knee: Option<Knee>,
    opened: bool,
    floor_since: Instant,
    packets: (Instant, u64, u64),
    lossy: bool,
    /// Usual delivery time beyond pacing and round trip, in ms.
    lag_ms: f32,
    /// Speed at which a large frame crossed a path that should be faster.
    slow: Option<(u32, Instant)>,
    last_ack: Option<Instant>,
    // Recent complete delivery rates, including pacing, queueing and RTT.
    pub(super) bursts: probe::Bursts,
    receipts: [Option<(Instant, u64)>; 4],
    /// Rate before a rough measurement, and whether frames have since crossed
    /// the path faster than measured. Then it was a stall, not a bottleneck.
    before: Option<(u32, bool)>,
}

impl Rate {
    pub fn new(start: u32, rtt_ms: u64) -> Self {
        let now = Instant::now();
        Self {
            probe: Default::default(),
            ceiling: start,
            limit: u32::MAX,
            target: start.min(match rtt_ms {
                80.. => 8_000_000,
                40.. => 16_000_000,
                _ => start,
            }),
            base_ms: rtt_ms.max(1),
            since: now,
            bytes: 0,
            delayed: 0,
            samples: 0,
            fast: 0,
            last_cut: None,
            last_rise: now,
            knee: None,
            opened: false,
            floor_since: now,
            packets: (now, 0, 0),
            lossy: false,
            lag_ms: 5.,
            slow: None,
            last_ack: None,
            bursts: Default::default(),
            receipts: [None; 4],
            before: None,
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

    /// The picture format is known. The first stream starts no higher than
    /// `start`. Later encoder resets keep what was learned about the path.
    pub fn set_format(&mut self, start: u32, ceiling: u32) {
        if !self.opened {
            self.opened = true;
            self.target = self.target.min(start);
        }
        self.ceiling = ceiling;
        self.target = self.target.min(ceiling);
    }

    #[cfg(test)]
    pub fn ceiling(&self) -> u32 {
        self.ceiling
    }

    pub(super) fn reset(&mut self, now: Instant) {
        self.bursts = Default::default();
        self.receipts = [None; 4];
        self.reset_window(now);
    }

    fn reset_window(&mut self, now: Instant) {
        self.probe.sample = Default::default();
        self.since = now;
        self.bytes = 0;
        self.delayed = 0;
        self.samples = 0;
        self.fast = 0;
    }

    pub fn pressure(&mut self, now: Instant) {
        self.cut(now, false);
    }

    /// Frames had to wait for their turn, but none was lost.
    pub fn queued(&mut self, now: Instant) {
        self.cut(now, true);
    }

    fn cut(&mut self, now: Instant, queue: bool) {
        self.bursts = Default::default();
        if self
            .last_cut
            .is_some_and(|t| now.duration_since(t) < WINDOW)
        {
            return;
        }
        // Something was lost right after a frame had measured the path.
        if let Some((path, _)) = self.slow.filter(|s| now.duration_since(s.1) < WINDOW * 2) {
            return self.settle(now, path);
        }
        self.before = None;
        let observed = self.goodput(now);
        let current = self.effective();
        let mut next = (u64::from(current) * 60 / 100) as u32;
        let mut knee = current;
        if self.samples >= 4 && now.duration_since(self.since) >= WINDOW / 2 {
            knee = knee.min(observed);
            next = if queue && observed >= current / 4 * 3 {
                // The path still carries most of it. Undercut it enough to
                // drain the queue, which is short by definition of `delayed`.
                (u64::from(observed) * 80 / 100) as u32
            } else {
                next.min((u64::from(observed) * 85 / 100) as u32)
            };
        }
        // A test of a known bottleneck that just found it again needs no
        // search. A second cut soon after means that the path got worse.
        if let Some(old) = self.knee.filter(|old| {
            queue
                && now.duration_since(old.at) >= Duration::from_secs(2)
                && current <= old.bps / 4 * 5
                && self.samples >= 4
                && observed >= old.bps / 2
        }) {
            knee = old.bps.min(current);
            next = (u64::from(knee) * 80 / 100) as u32;
        }
        // A repair pauses encoding, so the measured window may include
        // intentional silence. Do not compound that pause into a 4x cut.
        self.target = next.max(FLOOR).max((u64::from(current) * 45 / 100) as u32);
        let knee = knee.max(FLOOR);
        let hold = match self.knee {
            Some(old) if old.hold >= HOLD && knee.abs_diff(old.bps) <= old.bps / 4 => (old.hold * 2).min(MAX_HOLD),
            _ => HOLD,
        };
        self.knee = Some(Knee { bps: knee, at: now, hold });
        self.last_cut = Some(now);
        self.last_rise = now;
        self.reset(now);
    }

    /// When the receipt of a frame is overdue, so that it must still be queued.
    /// Follows the receipts that usually take long, because a client without
    /// audio may send them up to 25 ms late.
    pub fn due(&self, sent: Instant, paced_ms: u64) -> Instant {
        sent + Duration::from_millis(self.base_ms + paced_ms + self.lag_ms.ceil() as u64 + 3)
    }

    /// Send the frame after a slow one no faster than the path may be now.
    pub fn pace_limit(&self, now: Instant) -> u32 {
        self.slow
            .filter(|s| now.duration_since(s.1) < WINDOW)
            .map_or(u32::MAX, |s| s.0 / 2 * 3)
    }

    /// `bytes` left for at least `elapsed` without a receipt, so the path is no
    /// faster than that. Limits the next pace, and the rate if a frame is lost.
    pub fn stalled(&mut self, now: Instant, bytes: u64, elapsed: Duration) {
        let most = (bytes * 8000 / (elapsed.as_millis() as u64).max(1)).min(u64::from(u32::MAX));
        if self.effective() > LARGE && most < u64::from(self.effective() / 2) {
            self.slow = Some((most as u32, now));
        }
    }

    /// Measures each large frame on its own. Two in a row at less than half
    /// the target are a new bottleneck of known speed. Time behind earlier
    /// frames does not count, so a single stall shows up only once: the
    /// receipts of all frames it delayed arrive together.
    fn collapse(&mut self, now: Instant, bytes: usize, total_ms: u64) -> bool {
        let since_last = self.last_ack.replace(now).map_or(u64::MAX, |t| now.duration_since(t).as_millis() as u64);
        let transfer = total_ms.saturating_sub(self.base_ms).min(since_last).max(1);
        let measured = (bytes as u64 * 8000 / transfer).min(u64::from(u32::MAX)) as u32;
        let current = self.effective();
        if current <= LARGE || transfer < 40 || measured >= current / 2 {
            self.slow = None;
            return false;
        }
        let Some((old, _)) = self.slow.filter(|s| now.duration_since(s.1) < WINDOW) else {
            self.slow = Some((measured, now));
            return false;
        };
        if measured > old / 4 * 5 {
            return false;
        }
        self.settle(now, old.max(measured));
        true
    }

    fn settle(&mut self, now: Instant, path: u32) {
        let path = path.max(FLOOR);
        self.before = Some((self.effective(), false));
        self.target = (u64::from(path) * 80 / 100).max(u64::from(FLOOR)) as u32;
        self.knee = Some(Knee { bps: path, at: now, hold: ROUGH_HOLD });
        self.slow = None;
        self.last_cut = Some(now);
        self.last_rise = now;
        self.reset(now);
    }

    fn goodput(&self, now: Instant) -> u32 {
        (self.bytes * 8000 / (now.duration_since(self.since).as_millis() as u64).max(1))
            .min(u64::from(u32::MAX)) as u32
    }

    /// Cumulative packet counters of the selected path. Returns true when loss
    /// alone proves overload. Moderate loss only stops the search for more,
    /// because a wireless link also loses packets at a rate it can carry.
    pub fn packets(&mut self, now: Instant, sent: u64, lost: u64) -> bool {
        let (at, old_sent, old_lost) = self.packets;
        if sent < old_sent || lost < old_lost {
            self.packets = (now, sent, lost); // Another path was selected.
            return false;
        }
        let (n, bad) = (sent - old_sent, lost - old_lost);
        if n < 100 || now.duration_since(at) < WINDOW {
            return false;
        }
        self.packets = (now, sent, lost);
        self.lossy = bad * 50 >= n;
        bad * 10 >= n
    }

    /// `age_ms` is the delivery time without the pauses that pacing inserted,
    /// `paced_ms` is the sum of those pauses.
    pub fn ack(
        &mut self,
        now: Instant,
        bytes: usize,
        (age_ms, paced_ms): (u64, u64),
        rtt_ms: u64,
        software: bool,
    ) {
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
        self.sample_delay(age_ms, rtt_ms);
        // Millisecond delivery times are truncated. Round up for admission.
        let ms = age_ms.saturating_add(paced_ms).saturating_add(1);
        self.receipts.rotate_left(1);
        self.receipts[3] = Some((now, bytes as u64 * 8000 / ms));
        self.bytes += bytes as u64;
        self.samples += 1;
        self.rebase(now, bytes, age_ms, rtt_ms);
        if self.collapse(now, bytes, age_ms + paced_ms) {
            return;
        }
        // Settles where four of five receipts are faster.
        let usual = age_ms.saturating_sub(self.base_ms) as f32 <= self.lag_ms;
        self.lag_ms = (self.lag_ms + if usual { -0.2 } else { 0.8 }).clamp(0., 30.);
        // A frame leaves faster than the average rate, so it is a packet train
        // that measures the bottleneck. At the old knee it would take longer.
        if let Some(knee) = self.knee {
            let at_knee = bytes as u64 * 8000 / u64::from(knee.bps);
            self.fast += u32::from(age_ms + paced_ms + 2 < self.base_ms + at_knee);
        }
        // Smoothed RTT can remain high after the queue drained. Require
        // current delivery to agree before taking another step down.
        if (rtt_ms > self.base_ms + 20 && age_ms > self.base_ms + 24) || age_ms > self.base_ms + 48
        {
            self.delayed += 1;
        }
        if self.delayed >= 3 && self.delayed * 3 >= self.samples {
            self.cut(now, true);
        } else if now.duration_since(self.since) >= WINDOW
            && (self.samples >= 4 || now.duration_since(self.since) >= horizon)
        {
            let previous = self.effective();
            if self.delayed == 0 && self.samples >= 4 {
                self.rise(now);
            }
            self.log_probe(now, previous);
            self.reset_window(now);
        }
    }

    pub(super) fn burst_bps(&self, now: Instant) -> u64 {
        if self.lossy || self.delayed != 0 || self.pace_limit(now) != u32::MAX
            || self.last_cut.is_some_and(|t| now.saturating_duration_since(t) < WINDOW)
        {
            return 0;
        }
        self.receipts.iter().map(|sample| match sample {
            Some((at, bps)) if now.saturating_duration_since(*at) < WINDOW => *bps,
            _ => 0,
        }).min().unwrap_or(0)
    }

    fn rise(&mut self, now: Instant) {
        if let Some(knee) = self.knee {
            if knee.hold == ROUGH_HOLD && self.fast * 4 >= self.samples * 3 {
                self.before = self.before.map(|b| (b.0, true));
            }
            // The bottleneck is gone or was never the path.
            let age = now.duration_since(knee.at);
            if self.target > knee.bps / 10 * 11
                || (knee.hold == ROUGH_HOLD && age >= ROUGH_HOLD)
                || (self.fast * 4 >= self.samples * 3
                    && age >= Duration::from_secs(2))
            {
                self.knee = None;
            }
        }
        // Frames that do not fill the target prove nothing beyond themselves.
        if self.lossy
            || self.target >= self.limit
            || u64::from(self.goodput(now)) * 4 < u64::from(self.target) * 3
            || now.duration_since(self.last_rise) < WINDOW * 2
        {
            return;
        }
        let step = (self.target / 8).max(750_000).max(self.measured_step(now));
        if let Some((before, true)) = self.before {
            // Still only as fast as real frames fill the target.
            self.knee = None;
            self.target = (self.target * 2).min(before).min(self.ceiling);
            self.before = self.before.filter(|_| self.target < before);
            self.last_rise = now;
            return;
        }
        self.target = match self.knee {
            Some(knee) if now.duration_since(knee.at) < knee.hold => {
                (self.target + step).min(knee.bps / 20 * 19).max(self.target)
            }
            Some(knee) if self.target >= knee.bps / 10 * 9 => {
                self.target + (self.target / 32).max(250_000)
            }
            _ => self.target + step,
        }
        .min(self.ceiling);
        self.last_rise = now;
    }

    // A switch to a longer route looks like a queue that never drains. Accept
    // the new round trip once even the floor rate did not shorten it, while
    // frames cross the bottleneck too fast for a queue of this stream.
    fn rebase(&mut self, now: Instant, bytes: usize, age_ms: u64, rtt_ms: u64) {
        let transfer = bytes as u64 * 8000 / u64::from(FLOOR * 4);
        if self.target > FLOOR || rtt_ms <= self.base_ms + 20 || age_ms > rtt_ms + transfer + 4 {
            self.floor_since = now;
        } else if now.duration_since(self.floor_since) >= Duration::from_secs(2) {
            self.base_ms = rtt_ms;
            self.knee = None;
            self.floor_since = now;
            self.reset(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K4: (u32, u32) = (45_000_000, 160_000_000);

    fn open(rtt_ms: u64) -> Rate {
        let mut r = Rate::new(K4.0, rtt_ms);
        r.set_format(K4.0, K4.1);
        r
    }

    /// A 60 fps stream over a bottleneck with a queue, on a simulated clock.
    struct Path {
        bps: f64,
        rtt: f64,
        /// Seconds until the queue ahead of a new frame has drained.
        queue: f64,
        now: Instant,
        lowest: u32,
    }

    impl Path {
        fn new(r: &Rate, mbps: f64, rtt: f64) -> Self {
            Self { bps: mbps * 1e6, rtt, queue: 0., now: r.since, lowest: u32::MAX }
        }

        /// `demand` limits the bytes the picture can use, in bits per second.
        fn run(&mut self, r: &mut Rate, secs: f64, demand: f64) {
            self.lowest = u32::MAX;
            for _ in 0..(secs * 60.) as u32 {
                let bits = f64::from(r.effective()).min(demand) / 60.;
                let pace = f64::from(r.effective()) * 1.6;
                let sending = bits / pace;
                // The sender skips input while its flight window is full.
                let flight = f64::from(r.effective()) * (self.rtt / 1e3 + 0.05);
                if self.queue * self.bps > flight.max(256. * 8192.) {
                    self.queue = (self.queue - 1. / 60.).max(0.);
                    self.now += Duration::from_micros(16_667);
                    continue;
                }
                // The queue grows only where the bottleneck is below the pace.
                let transfer = (bits / self.bps - sending).max(0.);
                let total = self.queue + sending + transfer + self.rtt / 1e3;
                self.queue = (self.queue + bits / self.bps - 1. / 60.).max(0.);
                self.now += Duration::from_micros(16_667);
                if total > 0.17 + 2. * self.rtt / 1e3 {
                    r.pressure(self.now); // The frame expires.
                    continue;
                }
                r.ack(
                    self.now,
                    (bits / 8.) as usize,
                    (((total - sending) * 1e3) as u64, (sending * 1e3) as u64),
                    (self.rtt + self.queue * 1e3) as u64,
                    false,
                );
                self.lowest = self.lowest.min(r.target);
            }
        }
    }

    #[test]
    fn fast_path_rises_far_above_the_start_up_to_the_codec_ceiling() {
        let mut r = open(2);
        let mut path = Path::new(&r, 1000., 2.);
        path.run(&mut r, 10., f64::MAX);
        assert_eq!((r.target, path.lowest), (K4.1, 45_000_000));
        // The start still depends on the format and the round trip.
        assert_eq!(open(120).target, 8_000_000);
        let mut r = Rate::new(K4.0, 2);
        r.set_format(15_000_000, 50_000_000);
        assert_eq!(r.target, 15_000_000);
    }

    #[test]
    fn narrow_paths_settle_below_capacity_without_hitting_it_often() {
        for mbps in [12., 30., 50., 100.] {
            let mut r = open(4);
            let mut path = Path::new(&r, mbps, 4.);
            path.run(&mut r, 20., f64::MAX);
            let (mut sum, mut cuts, mut worst) = (0., 0, 0f64);
            for _ in 0..600 {
                let cut = r.last_cut;
                path.run(&mut r, 0.1, f64::MAX);
                cuts += u32::from(cut != r.last_cut);
                worst = worst.max(path.queue);
                sum += f64::from(r.target) / 1e6 / 600.;
            }
            assert!(sum > mbps * 0.75 && sum < mbps, "{mbps}: mean {sum}");
            assert!(cuts <= 8 && worst < 0.09, "{mbps}: {cuts} cuts, queue {worst}");
        }
    }

    #[test]
    fn a_drop_is_followed_and_the_path_is_used_again_once_it_recovers() {
        let mut r = open(4);
        let mut path = Path::new(&r, 400., 4.);
        path.run(&mut r, 10., f64::MAX);
        assert_eq!(r.target, K4.1);
        path.bps = 20e6;
        path.run(&mut r, 2., f64::MAX);
        assert!(r.target < 20_000_000, "{}", r.target);
        path.run(&mut r, 5., f64::MAX);
        assert!(r.target < 22_000_000 && path.lowest >= 5_000_000);
        path.bps = 400e6;
        path.run(&mut r, 20., f64::MAX);
        assert_eq!(r.target, K4.1);
    }

    #[test]
    fn two_slow_large_frames_reveal_the_new_speed_but_one_stall_does_not() {
        let fast = || {
            let mut r = open(4);
            let mut path = Path::new(&r, 1000., 4.);
            path.run(&mut r, 10., f64::MAX);
            assert_eq!(r.target, K4.1);
            (r, path.now)
        };
        let ms = Duration::from_millis;
        // 333 KB take 89 ms at 30 Mbps. The next frame is paced at 45 Mbps.
        let (mut r, now) = fast();
        assert_eq!(r.pace_limit(now), u32::MAX);
        r.ack(now + ms(93), 333_000, (87, 6), 4, false);
        assert_eq!(r.target, K4.1);
        assert!((43_000_000..47_000_000).contains(&r.pace_limit(now + ms(93))));
        r.ack(now + ms(186), 333_000, (34, 59), 4, false);
        assert!((23_000_000..25_000_000).contains(&r.target), "{}", r.target);
        // A loss right after the first slow frame uses its measurement.
        let (mut r, now) = fast();
        r.stalled(now + ms(70), 333_000, ms(60));
        assert!(r.pace_limit(now + ms(70)) < 67_000_000 && r.target == K4.1);
        r.ack(now + ms(93), 333_000, (87, 6), 4, false);
        r.pressure(now + ms(200));
        assert!((20_000_000..37_000_000).contains(&r.target), "{}", r.target);
        // A stall of 90 ms releases all receipts at once.
        let (mut r, now) = fast();
        for i in 0..3 {
            r.ack(now + ms(93 + i), 333_000, (87 - 16 * i, 6), 4, false);
        }
        assert!(r.target >= K4.1 / 2, "{}", r.target);
        // The path is as fast as before. Only the pace of the test was lower.
        let (mut r, now) = fast();
        r.ack(now + ms(93), 333_000, (87, 6), 4, false);
        r.ack(now + ms(160), 333_000, (4, 59), 4, false);
        assert_eq!(r.target, K4.1);
    }

    #[test]
    fn a_stall_mistaken_for_a_bottleneck_is_made_up_for_quickly() {
        for (mbps, high) in [(1000., true), (30., false)] {
            let mut r = open(4);
            let mut path = Path::new(&r, 1000., 4.);
            path.run(&mut r, 10., f64::MAX);
            r.settle(path.now, 30_000_000);
            path.bps = mbps * 1e6;
            path.run(&mut r, 2.5, f64::MAX);
            assert_eq!(r.target >= 150_000_000, high, "{}", r.target);
            assert!(high || r.target < 35_000_000, "{}", r.target);
        }
    }

    #[test]
    fn receipts_that_are_always_late_are_not_overdue() {
        let mut r = open(4);
        let mut now = r.since;
        assert_eq!(r.due(now, 6), now + Duration::from_millis(18));
        for i in 0..200 {
            now += Duration::from_millis(17);
            r.ack(now, 90_000, (if i % 2 == 0 { 29 } else { 5 }, 6), 4, false);
        }
        assert!(r.due(now, 6) >= now + Duration::from_millis(36));
    }

    #[test]
    fn idle_or_limited_content_neither_cuts_nor_proves_capacity() {
        let mut r = open(2);
        let mut path = Path::new(&r, 1000., 2.);
        for demand in [30_000., 10e6, 25e6] {
            path.run(&mut r, 60., demand);
            assert_eq!((r.target, path.lowest), (45_000_000, 45_000_000));
        }
        // Sparse frames after long silence.
        for _ in 0..60 {
            path.now += Duration::from_secs(1);
            r.ack(path.now, 500, (4, 0), 2, false);
        }
        assert_eq!(r.target, 45_000_000);
        // A burst of failures is one event.
        for _ in 0..50 {
            r.pressure(path.now);
        }
        assert_eq!(r.target, 27_000_000);
        path.run(&mut r, 60., 1e6);
        assert_eq!(r.target, 27_000_000);
    }

    #[test]
    fn manual_ceiling_does_not_erase_path_estimate_or_bypass_pressure() {
        let mut r = open(4);
        r.set_limit(6_000_000);
        assert_eq!(r.effective(), 6_000_000);
        r.set_limit(u32::MAX);
        assert_eq!(r.effective(), 45_000_000);
        r.set_limit(12_000_000);
        r.pressure(Instant::now());
        assert_eq!(r.effective(), 7_200_000);
        r.set_limit(u32::MAX);
        assert_eq!(r.effective(), 7_200_000);

        let mut r = open(4);
        r.set_limit(95_000_000);
        let mut path = Path::new(&r, 1000., 4.);
        path.run(&mut r, 20., f64::MAX);
        assert_eq!(r.effective(), 95_000_000);
        assert!(r.target < 110_000_000);
    }

    #[test]
    fn encoder_resets_keep_the_estimate_within_the_new_ceiling() {
        let mut r = open(4);
        r.pressure(Instant::now());
        r.set_format(K4.0, K4.1);
        assert_eq!(r.target, 27_000_000);
        r.set_format(15_000_000, 20_000_000);
        assert_eq!(r.target, 20_000_000);
    }

    #[test]
    fn heavy_loss_cuts_and_moderate_loss_only_stops_the_search() {
        let mut r = open(2);
        let mut path = Path::new(&r, 1000., 2.);
        let mut sent = 0;
        let mut lost = 0;
        let mut step = |r: &mut Rate, path: &mut Path, percent: u64, secs: u32| {
            let mut heavy = 0;
            for _ in 0..secs * 2 {
                path.run(r, 0.5, f64::MAX);
                sent += 2000;
                lost += 20 * percent;
                heavy += u32::from(r.packets(path.now, sent, lost));
            }
            heavy
        };
        assert_eq!(step(&mut r, &mut path, 4, 5), 0);
        let held = r.target;
        assert!(held < 65_000_000);
        assert_eq!(step(&mut r, &mut path, 12, 2), 4);
        assert_eq!(step(&mut r, &mut path, 0, 10), 0);
        assert_eq!(r.target, K4.1);
        // New counters after a route change are not a negative loss.
        assert!(!r.packets(path.now + WINDOW, 10, 0));
    }

    #[test]
    fn a_longer_route_is_not_a_queue_that_never_drains() {
        let mut r = open(4);
        let mut path = Path::new(&r, 300., 4.);
        path.run(&mut r, 5., f64::MAX);
        path.rtt = 90.;
        path.run(&mut r, 40., f64::MAX);
        assert_eq!(r.base_ms, 90);
        assert!(r.target > 45_000_000, "{}", r.target);
        // Below the floor rate the delay is a real queue.
        let mut r = open(4);
        let mut path = Path::new(&r, 1.5, 4.);
        path.run(&mut r, 30., f64::MAX);
        assert_eq!((r.base_ms, r.target), (4, FLOOR));
    }

    #[test]
    fn sparse_software_acks_recover_without_probing_idle_or_ignoring_pressure() {
        let mut r = Rate::new(45_000_000, 2);
        r.target = FLOOR;
        let mut now = r.since;
        for _ in 0..12 {
            now += Duration::from_secs(10);
            r.ack(now, 278_500, (8, 0), 2, true);
        }
        assert_eq!(r.target, FLOOR);
        for _ in 0..160 {
            now += Duration::from_millis((278_500 * 8000 / u64::from(r.target)).max(95));
            r.ack(now, 278_500, (8, 0), 2, true);
            assert!(r.target <= 45_000_000);
        }
        assert!(r.target > 20_000_000);
        let before = r.target;
        for _ in 0..8 {
            now += Duration::from_millis(100);
            r.ack(now, 278_500, (80, 0), 30, true);
        }
        assert!(r.target < before);
    }

    #[test]
    fn queue_growth_cuts_to_delivery_then_recovers() {
        let mut r = Rate::new(45_000_000, 20);
        let t = r.since;
        for i in 1..=10 {
            r.ack(
                t + Duration::from_millis(i * 20),
                30000,
                (if i >= 7 { 105 } else { 32 }, 0),
                20,
                false,
            );
        }
        assert_eq!(r.target, 20_250_000);
        for i in 11..=1000 {
            r.ack(
                t + Duration::from_millis(i * 20),
                (r.target / 400) as usize,
                (32, 0),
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
    }
}
