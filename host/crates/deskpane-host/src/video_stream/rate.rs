//! Follows the path with the video itself. There is no padding traffic: the
//! target grows with demand and can return to a previously sustained rate
//! when receipts show enough room. Low throughput on an unchanged desktop
//! is neither a bandwidth estimate nor proof of spare capacity.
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
/// Return to the rate before a cut this long after it, if frames cross the path
/// faster than the bottleneck that the cut assumed. The time doubles up to
/// `HOLD` while the path does not carry that rate.
const RETURN: Duration = Duration::from_millis(600);

/// Delivery rate of the path when it last showed congestion.
#[derive(Clone, Copy)]
struct Knee {
    bps: u32,
    at: Instant,
    hold: Duration,
}

pub(super) struct Rate {
    /// Windows capture reports local scheduling misses separately from
    /// transport congestion. A miss pauses probing for one observation.
    last_miss: Option<Instant>,
    delivery_age: Option<u64>,
    last_rtt_ms: u64,
    probe: probe::Probe,
    pub target: u32,
    ceiling: u32,
    limit: u32,
    rtt_start_cap: u32,
    pub base_ms: u64,
    since: Instant,
    bytes: u64,
    delayed: u32,
    samples: u32,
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
    /// `slow` comes from a receipt, not only from waiting for one.
    received_slow: bool,
    last_ack: Option<Instant>,
    /// First interruption since the last clean delivery window.
    interrupted: Option<Instant>,
    // Recent complete delivery rates, including pacing, queueing and RTT.
    pub(super) bursts: probe::Bursts,
    receipts: [Option<(Instant, u64)>; 4],
    /// Rate before the cut, to return to if it was a stall, not a bottleneck.
    before: Option<u32>,
    returned: Option<Instant>,
    return_after: Duration,
    /// Time that the frames of this window needed beyond the round trip.
    transfer_ms: u64,
    /// Bitrate that the encoder was asked for.
    asked: u32,
}

impl Rate {
    pub fn new(start: u32, rtt_ms: u64) -> Self {
        let now = Instant::now();
        let rtt_start_cap = match rtt_ms {
            80.. => 8_000_000,
            40.. => 16_000_000,
            _ => u32::MAX,
        };
        Self {
            last_miss: None,
            delivery_age: None,
            last_rtt_ms: rtt_ms,
            probe: Default::default(),
            ceiling: start,
            limit: u32::MAX,
            rtt_start_cap,
            target: start.min(rtt_start_cap),
            base_ms: rtt_ms.max(1),
            since: now,
            bytes: 0,
            delayed: 0,
            samples: 0,
            last_cut: None,
            last_rise: now,
            knee: None,
            opened: false,
            floor_since: now,
            packets: (now, 0, 0),
            lossy: false,
            lag_ms: 5.,
            slow: None,
            received_slow: false,
            last_ack: None,
            interrupted: None,
            bursts: Default::default(),
            receipts: [None; 4],
            before: None,
            returned: None,
            return_after: RETURN,
            transfer_ms: 0,
            asked: u32::MAX,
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

    /// The encoder may be asked for less than the path carries.
    pub fn set_asked(&mut self, bps: u32) {
        self.asked = bps.max(FLOOR);
    }

    /// The picture format is known. The first stream starts at `start` (capped
    /// by high-RTT safety and the codec ceiling). Later encoder resets keep
    /// what was learned about the path.
    pub fn set_format(&mut self, start: u32, ceiling: u32) {
        self.ceiling = ceiling;
        if !self.opened {
            self.opened = true;
            self.target = start.min(self.rtt_start_cap).min(ceiling).max(FLOOR);
        } else {
            self.target = self.target.min(ceiling);
        }
    }

    pub fn is_opened(&self) -> bool {
        self.opened
    }

    /// Applies an Auto-mode starting bitrate reference without imposing a hard
    /// ceiling. Congestion control remains free to ramp higher or lower.
    pub fn set_start_hint(&mut self, start_bps: u32) {
        self.set_start_hint_at(Instant::now(), start_bps);
    }

    fn set_start_hint_at(&mut self, now: Instant, start_bps: u32) {
        let desired = start_bps
            .min(self.rtt_start_cap)
            .min(self.ceiling)
            .max(FLOOR);
        self.target = desired;
        self.knee = None;
        self.before = None;
        self.slow = None;
        self.last_cut = None;
        self.last_rise = now;
        self.reset(now);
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
        self.transfer_ms = 0;
    }

    pub fn admission(&mut self, now: Instant, missed: bool) {
        self.delivery_age.get_or_insert(0);
        if missed {
            self.last_miss = Some(now);
        }
    }

    /// A lone receipt can be held by the peer's ACK timer. Keep the
    /// measured sample for collapse(), but do not turn that delay into
    /// another long write when delivery is otherwise healthy.
    pub fn can_follow(&self, now: Instant, rtt: Duration) -> bool {
        self.delivery_age.is_some() && !self.lossy && self.delayed == 0
            && rtt < Duration::from_millis(12) && rtt.as_millis() <= u128::from(self.base_ms + 3)
            && self.last_cut.is_none_or(|t| now.saturating_duration_since(t) >= WINDOW)
            && (self.slow.is_none() || self.received_slow)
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
        self.probe.cancel_return();
        // A missing receipt already stops production and limits pacing.
        // An expiry after the same wait is not independent evidence.
        let slow = self
            .slow
            .take()
            .filter(|&(_, at)| now.duration_since(at) < WINDOW * 2);
        let measured = slow.filter(|_| self.received_slow);
        if let Some((path, _)) = measured.filter(|_| !queue) {
            return self.settle(now, path);
        }
        let current = self.effective();
        let silent = self
            .last_ack
            .is_some_and(|t| now.duration_since(t) > Duration::from_millis(self.base_ms + 48));
        // A late ACK or a yield also slows the next write. A full local
        // queue during that write can be a consequence of our own brake.
        let braked =
            self.last_ack.is_some() && slow.is_some_and(|(_, at)| now.duration_since(at) < WINDOW);
        if !self.lossy && self.delayed <= 1 {
            if let Some(at) = self.interrupted {
                if now.duration_since(at) < WINDOW {
                    return;
                }
            } else if silent || (queue && (braked || self.delayed == 1)) {
                // Do not average the pause into goodput. Another failure
                // before clean receipts resume confirms pressure.
                self.interrupted = Some(now);
                self.reset(now);
                return;
            }
        }
        self.remember(now);
        let observed = self.goodput(now);
        let mut next = (u64::from(current) * 60 / 100) as u32;
        let mut knee = current;
        // Underfilled windows may contain intentional silence. Use
        // throughput only under sustained demand or repeated queue delay.
        if self.samples >= 4
            && now.duration_since(self.since) >= WINDOW / 2
            && (self.delayed >= 3
                || u64::from(observed) * 3 >= u64::from(self.asked.min(current)) * 2)
        {
            knee = knee.min(observed);
            next = if queue && observed >= current / 4 * 3 {
                // The path still carries most of it. Undercut it enough to
                // drain the queue, which is short by definition of `delayed`.
                (u64::from(observed.min(current)) * 85 / 100) as u32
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

    /// Remembers the current rate before it is cut. If the path did not carry it
    /// after the last return, wait longer before trying again.
    fn remember(&mut self, now: Instant) {
        self.probe.cancel_return();
        self.interrupted = Some(now);
        self.return_after = match self.returned.take() {
            Some(at) if now.duration_since(at) < HOLD => (self.return_after * 2).min(HOLD),
            Some(_) => RETURN,
            None => self.return_after,
        };
        self.before = Some(self.before.unwrap_or(0).max(self.effective()));
    }

    /// When the receipt of a frame is overdue, so that it must still be queued.
    /// Follows the receipts that usually take long, because a client without
    /// audio may send them up to 25 ms late.
    pub fn due(&self, sent: Instant, paced_ms: u64) -> Instant {
        sent + Duration::from_millis(self.base_ms + paced_ms + self.lag_ms.ceil() as u64 + 3)
    }

    /// Send the frame after a slow one no faster than the path may be now.
    pub fn pace_limit(&self, now: Instant) -> u32 {
        if self.received_slow && self.can_follow(now, Duration::from_millis(self.last_rtt_ms)) {
            return u32::MAX;
        }
        self.slow
            .filter(|s| now.duration_since(s.1) < WINDOW)
            .map_or(u32::MAX, |s| s.0 / 2 * 3)
    }

    /// An overdue receipt limits the next pace while the sender waits.
    pub fn stalled(&mut self, now: Instant, bytes: u64, elapsed: Duration) {
        let most = (bytes * 8000 / (elapsed.as_millis() as u64).max(1)).min(u64::from(u32::MAX));
        if self.effective() > LARGE && most < u64::from(self.effective() / 2) {
            self.slow = Some((most as u32, now));
            self.received_slow = false;
        }
    }

    /// Measures each large frame on its own. Two in a row at less than half
    /// the target are a new bottleneck of known speed. Time behind earlier
    /// frames does not count, so a single stall shows up only once: the
    /// receipts of all frames it delayed arrive together.
    fn collapse(
        &mut self,
        now: Instant,
        bytes: usize,
        age_ms: u64,
        paced_ms: u64,
        since_last: u64,
        rtt_ms: u64,
    ) -> bool {
        let transfer = (age_ms + paced_ms)
            .saturating_sub(self.base_ms)
            .min(since_last)
            .max(1);
        let measured = (bytes as u64 * 8000 / transfer).min(u64::from(u32::MAX)) as u32;
        let current = self.effective();
        // Reject scheduling noise on tiny pictures and time deliberately
        // spent pacing. Use the same size and excess-delay gates as the
        // packet train and queue detectors.
        if current <= LARGE
            || (bytes as u64) < probe::MIN_BYTES
            || age_ms <= self.base_ms + 24
            || transfer < 40
            || measured >= current / 2
        {
            self.slow = None;
            return false;
        }
        // Once a large frame has exceeded even the large-delta budget,
        // a prior pacing brake plus elevated QUIC RTT corroborates the
        // queue. The speed still comes only from the completed transfer.
        if age_ms > self.base_ms + super::DELTA_SEND_MS
            && rtt_ms > self.base_ms + 20
            && self
                .slow
                .is_some_and(|(_, at)| now.duration_since(at) < WINDOW)
        {
            self.settle(now, measured);
            return true;
        }
        // The wait for this receipt is not a second slow frame.
        let received = std::mem::replace(&mut self.received_slow, true);
        let Some((old, _)) = self
            .slow
            .filter(|s| received && now.duration_since(s.1) < WINDOW)
        else {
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
        self.remember(now);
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
        self.last_rtt_ms = rtt_ms;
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
        let since_last = self.last_ack.replace(now).map_or(u64::from(u32::MAX), |t| {
            now.duration_since(t).as_millis() as u64
        });
        if self.collapse(now, bytes, age_ms, paced_ms, since_last, rtt_ms) {
            return;
        }
        // Settles where four of five receipts are faster.
        let usual = age_ms.saturating_sub(self.base_ms) as f32 <= self.lag_ms;
        self.lag_ms = (self.lag_ms + if usual { -0.2 } else { 0.8 }).clamp(0., 30.);
        // Delivery times are truncated to whole milliseconds.
        self.transfer_ms += (age_ms + paced_ms).saturating_sub(self.base_ms) + 1;
        // Smoothed RTT can remain high after the queue drained. Require
        // current delivery to agree before taking another step down.
        // A stall releases the receipts of all frames behind it together. They
        // follow each other faster than a full path lets them, so only the
        // first one counts.
        let released =
            bytes as u64 * 8000 > (u64::from(self.effective()) * 2).saturating_mul(since_last);
        if !released
            && ((rtt_ms > self.base_ms + 20 && age_ms > self.base_ms + 24)
                || age_ms > self.base_ms + 48)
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

    /// Speed at which the frames of this window crossed the path. A frame leaves
    /// faster than the average rate, so it is a packet train that measures the
    /// bottleneck. Small frames show less than the path carries, never more.
    fn speed(&self) -> u32 {
        (self.bytes * 8000 / self.transfer_ms.max(1)).min(u64::from(u32::MAX)) as u32
    }

    fn rise(&mut self, now: Instant) {
        // Compare complete delta delivery windows including pacing.
        // Ignore the millisecond quantization of the receipt clock.
        let age = self.transfer_ms / u64::from(self.samples.max(1));
        if let Some(last) = &mut self.delivery_age {
            let previous = std::mem::replace(last, age);
            if age > previous + 1
                || self.last_miss.is_some_and(|t| now.saturating_duration_since(t) < WINDOW * 2)
            {
                return;
            }
        }
        if !self.lossy && self.probe.sample.clean(self.base_ms) {
            self.interrupted = None;
            self.schedule_return(now);
        }
        let speed = self.speed();
        let faster = self.knee.is_none_or(|knee| speed > knee.bps / 10 * 11);
        if let Some(knee) = self.knee {
            // The bottleneck is gone or was never the path.
            let age = now.duration_since(knee.at);
            if self.target > knee.bps / 10 * 11
                || (knee.hold == ROUGH_HOLD && age >= ROUGH_HOLD)
                || (faster && age >= Duration::from_secs(2))
            {
                self.knee = None;
            }
        }
        if self.lossy || self.target >= self.limit || now.duration_since(self.last_rise) < WINDOW {
            return;
        }
        // The path carried this rate just before. Frames that cross it faster
        // than the assumed bottleneck are proof enough, even if they do not
        // fill the target: an encoder without filler data rarely does.
        if let Some(before) = self.before.filter(|&before| before > self.target) {
            // A return probe can use the ordinary paced pictures, too.
            // Require a full train's worth of acknowledged payload across
            // this window. Four tiny, fast replies do not prove capacity.
            let next = if self.bytes >= probe::MIN_BYTES {
                let measured = speed.max(self.return_speed()) / 10 * 10;
                probe::video_share(measured)
                    .min(before)
                    .min(self.ceiling)
                    .min(self.limit)
            } else {
                0
            };
            // A queue can leave the knee at the entire pre-cut rate. Smaller
            // pictures at the reduced pace may only prove an intermediate
            // step. Keep the knee until actual delivery disproves it.
            let partial = next >= self.target + self.target / 8;
            if (faster || partial)
                && next > self.target
                && self
                    .last_cut
                    .is_none_or(|t| now.duration_since(t) >= self.return_after)
            {
                if faster {
                    self.knee = None;
                }
                self.target = next;
                self.returned = Some(now);
                self.last_rise = now;
                return;
            }
        } else {
            self.before = None;
        }
        // Only measured returns can advance on consecutive clean windows.
        if now.duration_since(self.last_rise) < WINDOW * 2 {
            return;
        }
        // Frames that do not fill the target prove nothing beyond themselves.
        // An encoder that uses most of what it may shows demand, but then the
        // frames themselves must show that the path has room for more.
        let goodput = u64::from(self.goodput(now));
        let asked = u64::from(self.asked.min(self.target));
        let filled = goodput * 4 >= u64::from(self.target) * 3;
        let room = speed / 5 * 4 >= self.target && goodput * 3 >= asked * 2;
        if !filled && !room {
            return;
        }
        let step = (self.target / 8).max(750_000).max(self.measured_step(now));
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
                let rtt = Duration::from_micros((self.rtt * 1e3) as u64);
                let factor =
                    crate::video_stream::pacing_factor(false, r.effective(), rtt, r.base_ms);
                let pace = f64::from(r.effective()) * factor as f64 / 100.;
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

    /// Runs content that uses `fill` of the requested bitrate, like an encoder
    /// without filler data that is asked for 80 % of the path.
    fn sparse(path: &mut Path, r: &mut Rate, secs: f64, fill: f64) {
        for _ in 0..(secs * 10.) as u32 {
            let asked = r.effective() / 5 * 4;
            r.set_asked(asked);
            path.run(r, 0.1, f64::from(asked) * fill);
        }
    }

    #[test]
    fn an_encoder_without_filler_finds_the_path_and_returns_after_a_stall() {
        let mut r = open(1);
        let mut path = Path::new(&r, 1000., 1.);
        sparse(&mut path, &mut r, 10., 0.8);
        assert_eq!(r.target, K4.1);
        // The rates that real streams fell to within one report.
        for measured in [15_000_000, 16_100_000, 16_600_000] {
            r.settle(path.now, measured);
            assert!(r.target < 14_000_000);
            sparse(&mut path, &mut r, 3., 0.8);
            assert!(r.target >= 100_000_000, "{}", r.target);
            sparse(&mut path, &mut r, 10., 0.8);
            assert_eq!(r.target, K4.1);
        }
    }

    #[test]
    fn sparse_frames_can_recover_in_steps_below_the_old_knee() {
        let mut r = open(1);
        r.target = 100_000_000;
        let now = r.since;
        r.queued(now);
        assert_eq!(r.target, 60_000_000);
        r.set_asked(48_000_000);
        // 30 Mbps of pictures, each delivered at about 83 Mbps. Neither
        // goodput nor delivery speed reaches the old rate yet.
        for n in 1..=40 {
            r.ack(
                now + Duration::from_micros(n * 16_667),
                62_500,
                (2, 4),
                1,
                false,
            );
        }
        assert!(
            (74_000_000..=75_000_000).contains(&r.target),
            "{}",
            r.target
        );
        assert_eq!(r.knee.unwrap().bps, 100_000_000);
        for n in 41..=80 {
            r.ack(
                now + Duration::from_micros(n * 16_667),
                62_500,
                (1, 3),
                1,
                false,
            );
        }
        assert_eq!(r.target, 100_000_000);
    }

    #[test]
    fn little_demand_is_no_reason_to_rise() {
        let mut r = open(1);
        let mut path = Path::new(&r, 1000., 1.);
        sparse(&mut path, &mut r, 20., 0.4);
        assert_eq!(r.target, 45_000_000);
    }

    #[test]
    fn a_path_that_stays_narrow_is_not_overloaded_by_returns() {
        let mut r = open(1);
        let mut path = Path::new(&r, 1000., 1.);
        sparse(&mut path, &mut r, 10., 0.8);
        path.bps = 20e6;
        sparse(&mut path, &mut r, 5., 0.8);
        let (mut cuts, mut worst, mut highest) = (0, 0f64, 0);
        for _ in 0..600 {
            let cut = r.last_cut;
            sparse(&mut path, &mut r, 0.1, 0.8);
            cuts += u32::from(cut != r.last_cut);
            worst = worst.max(path.queue);
            highest = highest.max(r.target);
        }
        assert!(
            cuts <= 8 && worst < 0.09 && highest < 32_000_000,
            "{cuts} {worst} {highest}"
        );
    }

    #[test]
    fn returns_that_the_path_does_not_carry_wait_longer_each_time() {
        let mut r = open(1);
        let mut now = r.since;
        let mut waits = vec![];
        for _ in 0..6 {
            now += Duration::from_secs(1);
            r.returned = Some(now);
            r.cut(now, true);
            waits.push(r.return_after);
        }
        assert!(
            waits.windows(2).all(|w| w[1] == (w[0] * 2).min(HOLD)),
            "{waits:?}"
        );
        assert_eq!(waits[5], HOLD);
        // A return that held was right.
        r.returned = Some(now);
        now += HOLD;
        r.cut(now, true);
        assert_eq!(r.return_after, RETURN);
    }

    #[test]
    fn a_manual_limit_holds_during_a_return() {
        let mut r = open(1);
        r.set_limit(80_000_000);
        let mut path = Path::new(&r, 1000., 1.);
        sparse(&mut path, &mut r, 10., 0.8);
        assert_eq!(r.effective(), 80_000_000);
        r.settle(path.now, 16_000_000);
        for _ in 0..50 {
            sparse(&mut path, &mut r, 0.1, 0.8);
            assert!(r.effective() <= 80_000_000);
        }
        assert_eq!(r.effective(), 80_000_000);
    }

    #[test]
    fn late_small_deltas_do_not_measure_capacity() {
        // cl4a B02, before the slow dequeue and full producer queue.
        // Also exercise the second receipt on its own.
        for pair in [false, true] {
            let mut r = open(1);
            r.target = 50_625_000;
            let t = r.since;
            let ms = Duration::from_millis;
            if pair {
                r.ack(t + ms(42), 15_213, (41, 0), 11, false);
            }
            r.ack(t + ms(237), 14_027, (52, 17), 7, false);
            assert_eq!(r.target, 50_625_000);
            assert_eq!(r.pace_limit(t + ms(237)), u32::MAX);
        }
    }

    #[test]
    fn a_paused_receiver_can_resume_with_sparse_pictures() {
        // pic1 B05 and pic2 B09. Times relative to the last good ACK:
        // expiration, repair write, first delta ACK, next interruption.
        // A compact key starts a new epoch, LTR keeps the current one.
        let pic1 = [
            (250, 531, 612, 1985, false),
            (185, 490, 562, 2007, false),
            (178, 588, 652, 1998, true),
            (180, 431, 504, 2010, false),
            (168, 598, 780, 5780, true),
        ];
        let pic2 = [
            (256, 353, 412, 2005, true),
            (108, 472, 543, 2012, true),
            (164, 512, 589, 1987, false),
            (110, 612, 831, 1999, true),
            (196, 665, 844, 5844, true),
        ];
        for (events, bytes, waited) in [(pic1, 321_962, 143), (pic2, 279_267, 141)] {
            let mut r = open(1);
            r.target = K4.1;
            let ms = Duration::from_millis;
            let mut t = r.since + ms(100);
            r.ack(t, 224_950, (3, 3), 1, false);
            for (i, (expired, repair, first, next, compact)) in events.into_iter().enumerate() {
                if i == 0 {
                    r.stalled(t + ms(waited), bytes, ms(waited));
                }
                r.pressure(t + ms(expired));
                assert_eq!(r.target, K4.1, "at {expired} ms");
                if compact {
                    r.reset(t + ms(repair));
                }
                // Once the receiver runs again, tiny deltas arrive at 60 Hz.
                // This is less than 5 Mbps even on the uncongested path.
                for at in (first..next).step_by(17) {
                    r.ack(t + ms(at), 8_000, (6, 0), 2, false);
                }
                t += ms(next);
            }
            assert!(r.target >= K4.1 / 10 * 9, "{}", r.target);
        }
    }

    #[test]
    fn a_full_queue_after_a_single_late_receipt_is_not_a_second_sample() {
        let mut r = open(1);
        let t = r.since;
        r.target = K4.1;
        let ms = Duration::from_millis;
        r.ack(t + ms(46), 176_000, (43, 3), 3, false);
        assert!(r.pace_limit(t + ms(47)) < K4.1);
        r.queued(t + ms(66));
        assert_eq!(r.target, K4.1);
        r.queued(t + ms(66) + WINDOW);
        assert!(r.target < K4.1);
    }

    #[test]
    fn an_expired_frame_is_not_a_capacity_sample() {
        let ms = Duration::from_millis;
        let mut r = open(1);
        let t = r.since;
        r.target = K4.1;
        // B04 had a 385 ms ACK gap. The expiry was followed by an
        // LTR write at +335 ms. Do not turn either into a speed sample.
        r.ack(t, 180_000, (4, 4), 1, false);
        r.stalled(t + ms(140), 180_000, ms(140));
        assert!(r.pace_limit(t + ms(141)) < K4.1);
        r.pressure(t + ms(182));
        r.queued(t + ms(200));
        assert_eq!(r.pace_limit(t + ms(200)), u32::MAX);
        r.ack(t + ms(385), 8_000, (4, 0), 2, false);
        assert_eq!(r.target, K4.1);
        // One good receipt is insufficient to dismiss another failure.
        r.pressure(t + ms(500));
        assert!(r.target < K4.1);
    }

    #[test]
    fn an_overdue_transfer_needs_independent_transport_delay() {
        let ms = Duration::from_millis;
        for (rtt, delivery, congested) in [(4, 151, false), (37, 90, false), (37, 151, true)] {
            let mut r = open(4);
            let t = r.since;
            r.target = K4.1;
            r.stalled(t + ms(70), 190_000, ms(70));
            r.ack(t + ms(delivery), 190_000, (delivery - 2, 2), rtt, false);
            if congested {
                // 190 KB in 147 ms on the 200 to 12 Mbps step.
                assert!((8_000_000..9_000_000).contains(&r.target));
            } else {
                assert_eq!(r.target, K4.1);
            }
        }
    }

    #[test]
    fn sparse_receipts_can_end_silence_without_proving_a_return() {
        let mut r = open(1);
        r.target = K4.1;
        let t = r.since;
        r.settle(t, 30_000_000);
        for i in 1..=300 {
            r.ack(t + Duration::from_millis(17 * i), 500, (1, 0), 1, false);
        }
        assert_eq!(r.interrupted, None);
        assert_eq!(r.target, 24_000_000);
    }

    #[test]
    fn a_wait_and_its_receipt_are_one_stall() {
        let ms = Duration::from_millis;
        let mut r = open(1);
        let mut path = Path::new(&r, 1000., 1.);
        path.run(&mut r, 10., f64::MAX);
        let now = path.now;
        r.stalled(now + ms(70), 190_000, ms(70));
        r.ack(now + ms(90), 190_000, (85, 5), 1, false);
        assert_eq!(r.target, K4.1);
        // The next slow frame confirms that the path itself is slow.
        r.ack(now + ms(180), 190_000, (85, 5), 1, false);
        assert!(r.target < 20_000_000, "{}", r.target);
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
    fn recommended_auto_start_scales_up_and_down_without_a_fixed_ceiling() {
        // 4K60 recommended start (75 Mbps) starts at 75 Mbps on LAN (not capped at 45 Mbps),
        // then rises freely to the 160 Mbps codec ceiling on a 1 Gbps path.
        let mut r = Rate::new(45_000_000, 2);
        r.set_format(75_000_000, 160_000_000);
        assert_eq!(r.target, 75_000_000);
        assert_eq!(r.effective(), 75_000_000);
        let mut fast = Path::new(&r, 1000., 2.);
        fast.run(&mut r, 10., f64::MAX);
        assert_eq!(r.effective(), 160_000_000);

        // Later format/fps changes never drop a climbed 160 Mbps target back to the start.
        r.set_format(114_000_000, 240_000_000);
        assert_eq!(r.effective(), 160_000_000);

        // User-adjusted Auto start hint (60 Mbps) moves the starting point without
        // imposing a ceiling: still rises above 60 Mbps on a fast path and drops on a narrow path.
        r.set_start_hint_at(fast.now, 60_000_000);
        assert_eq!(r.effective(), 60_000_000);
        let mut fast2 = Path::new(&r, 1000., 2.);
        fast2.run(&mut r, 10., f64::MAX);
        assert!(r.effective() > 100_000_000, "expected uncapped rise, got {}", r.effective());

        r.set_start_hint_at(fast2.now, 75_000_000);
        let mut narrow = Path::new(&r, 25., 4.);
        narrow.run(&mut r, 15., f64::MAX);
        let measured_narrow = r.effective();
        assert!(measured_narrow < 30_000_000, "expected congestion drop, got {measured_narrow}");

        // Mid-stream format/fps changes never raise a measured narrow-path target.
        r.set_format(114_000_000, 240_000_000);
        assert_eq!(r.effective(), measured_narrow);

        // High-RTT WAN links still start conservatively even if recommended start is 75 Mbps.
        let mut wan = Rate::new(45_000_000, 100);
        wan.set_format(75_000_000, 160_000_000);
        assert_eq!(wan.effective(), 8_000_000);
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

    #[test]
    fn local_misses_cannot_permanently_suppress_quality_or_pollute_auto() {
        use deskpane_media_win::{pipeline::{quality::Quality, EncodeBudget}, EncoderTier};
        for (windows, sporadic, manual) in [
            (1, false, false), (3, false, false), (3, true, false),
            (10, true, false), (1, false, true),
        ] {
            let mut r = Rate::new(75_000_000, 2);
            r.set_format(75_000_000, 160_000_000);
            if manual {
                r.set_limit(9_500_000);
            }
            let t = r.since;
            let mut quality = Quality::new(60_000_000, t);
            let mut budget = EncodeBudget::new(t, 60, r.effective());
            let mut frame = deskpane_media_win::EncodedVideoFrame {
                recovery: Default::default(),
                codec: deskpane_protocol::VideoCodec::Hevc,
                is_idr: false,
                capture_ts_us: 0,
                width: 3840,
                height: 2160,
                annex_b: Vec::new(),
            };
            let mut sent = 0;
            let mut tail = 0;
            for slot in 0..36_000 {
                if manual && slot == 40 {
                    r.set_limit(u32::MAX);
                    assert_eq!(r.effective(), 75_000_000);
                }
                let now = t + Duration::from_secs_f64(f64::from(slot) / 60.);
                let missed = if slot < windows * 36 {
                    matches!(slot % 36, 4 | 5)
                } else {
                    sporadic && slot % 360 == 4
                };
                if r.effective() != budget.target_bps() {
                    budget.change(now, r.effective());
                }
                let bps = quality.target(r.effective(), 160_000_000, EncoderTier::Amf, now);
                if quality.request(bps, now) {
                    quality.accepted(true);
                }
                r.admission(now, missed);
                r.set_asked(bps);
                if !missed && !budget.blocked(now) {
                    let bytes = (bps / 480) as usize;
                    frame.annex_b.resize(bytes, 0);
                    if let Some(normalized) = budget.record(now, &frame) {
                        quality.observe(normalized);
                    }
                    r.ack(now + Duration::from_millis(4), bytes, (3, 1), 2, false);
                    sent += 1;
                    if slot >= 35_700 {
                        tail += bytes * 8;
                    }
                }
                if slot >= windows * 36 + 600 {
                    assert!(bps >= 75_000_000, "window {windows} slot {slot} rate {bps}");
                }
            }
            assert!(sent >= 35_850 && tail / 5 >= 75_000_000);
        }
    }

    #[test]
    fn local_misses_do_not_compound_a_congestion_cut() {
        let mut r = Rate::new(75_000_000, 2);
        r.set_format(75_000_000, 160_000_000);
        let t = r.since;
        r.admission(t, false);
        assert!(r.packets(t + WINDOW, 1_000, 100));
        r.pressure(t + WINDOW);
        let reduced = r.target;
        assert_eq!(reduced, 45_000_000);
        for slot in 0..=36 {
            r.admission(t + WINDOW + Duration::from_secs_f64(f64::from(slot) / 60.), true);
        }
        assert_eq!(r.target, reduced);
        assert!(!r.can_follow(t + WINDOW * 3, Duration::from_millis(2)));
    }

    #[test]
    fn an_isolated_delayed_ack_cannot_slow_the_next_ordinary_write() {
        for rate in [75_000_000, 112_500_000, 150_000_000] {
            let mut r = Rate::new(rate, 1);
            let now = r.since + Duration::from_millis(46);
            let bytes = (rate / 480) as usize;
            r.admission(r.since, false);
            r.ack(now, bytes, (42, 4), 1, false);
            assert_eq!(r.pace_limit(now), u32::MAX);
            r.ack(now + Duration::from_millis(46), bytes, (42, 4), 1, false);
            assert!(r.effective() < rate / 2);
        }
    }

    #[test]
    fn rising_frame_age_and_a_recent_miss_each_prevent_a_raise() {
        let mut r = Rate::new(75_000_000, 2);
        r.set_format(75_000_000, 160_000_000);
        let t = r.since;
        r.admission(t, false);
        for frame in 1..=54 {
            let now = t + Duration::from_secs_f64(f64::from(frame) / 60.);
            r.admission(now, frame == 37);
            let age = if frame > 18 { 9 } else { 3 };
            r.ack(now, 156_250, (age, 1), 2, false);
        }
        assert_eq!(r.effective(), 75_000_000);
        for frame in 55..=108 {
            let now = t + Duration::from_secs_f64(f64::from(frame) / 60.);
            r.admission(now, false);
            r.ack(now, 156_250, (9, 1), 2, false);
        }
        assert!(r.effective() > 75_000_000);
    }
}
