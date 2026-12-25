//! Which desktop updates are encoded, and how many per second. All of this
//! works on plain times, so that it can be tested without a desktop.
use crate::EncoderConfig;
use deskpane_protocol::VideoCodec;
use std::time::{Duration, Instant};

pub const MIN_FPS: u32 = 15;
/// Twice the refresh rate of a 240 Hz display.
pub const MAX_FPS: u32 = 480;

/// Thins desktop updates to the target rate. An update is taken at once while
/// the desktop is no faster than the target. Otherwise the newest one is taken
/// at evenly spaced slots. The last update of a movement waits for its slot,
/// but is never lost.
pub struct Sampler {
    period: Duration,
    /// Slot of the last sample. Slots follow each other without drift.
    slot: Option<Instant>,
    waiting: bool,
}

impl Sampler {
    pub fn new(fps: u32) -> Self {
        Self { period: period(fps), slot: None, waiting: false }
    }

    /// Keeps the phase, so a change causes neither a burst nor a gap.
    pub fn set_fps(&mut self, fps: u32) {
        self.period = period(fps);
    }

    pub(super) fn period(&self) -> Duration {
        self.period
    }

    /// A new image arrived. False means that it has to wait for `due`.
    pub fn offer(&mut self, now: Instant) -> bool {
        // A source nominally at the target rate jitters and is never exact.
        // Waiting for the slot would delay it, and drop one every few seconds.
        let early = self.period.mul_f64(0.97);
        if self.slot.is_none_or(|slot| now.duration_since(slot) >= early) {
            self.take(now);
            return true;
        }
        self.waiting = true;
        false
    }

    /// Whether the waiting image has to be sampled now.
    pub fn due(&mut self, now: Instant) -> bool {
        let due = self.wait(now).is_some_and(|wait| wait.is_zero());
        if due {
            self.take(now);
        }
        due
    }

    /// Time until the waiting image is due.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let slot = self.slot.filter(|_| self.waiting)?;
        Some((slot + self.period).saturating_duration_since(now))
    }

    /// Never leave an older timestamp pending behind a forced repair.
    pub(super) fn repair<T>(&mut self, now: Instant, fresh: Option<T>, waiting: &mut Option<T>) -> Option<T> {
        self.take(now);
        fresh.or(waiting.take())
    }

    fn take(&mut self, now: Instant) {
        // A late wake-up keeps the grid. A slower source starts a new one.
        self.slot = Some(match self.slot {
            Some(slot) if now < slot + self.period => now,
            Some(slot) if now < slot + self.period.mul_f64(1.5) => slot + self.period,
            _ => now,
        });
        self.waiting = false;
    }
}

#[test]
fn immediate_repair_consumes_the_newest_picture_and_clears_the_old_slot() {
    let t = Instant::now();
    for (fresh, waiting, expected) in [(Some(3), Some(2), Some(3)), (None, Some(2), Some(2)), (None, None, None)] {
        let mut sampler = Sampler::new(60);
        assert!(sampler.offer(t));
        let mut pending = waiting;
        if pending.is_some() {
            assert!(!sampler.offer(t + Duration::from_millis(5)));
        }
        assert_eq!(sampler.repair(t + Duration::from_millis(7), fresh, &mut pending), expected);
        assert!(pending.is_none());
        assert!(!sampler.due(t + Duration::from_millis(17)));
        assert!(sampler.offer(t + Duration::from_millis(24)));
    }
}

fn period(fps: u32) -> Duration {
    Duration::from_secs(1) / fps.max(1)
}

/// Whether the picture the client has may be called unmasked. The desktop can
/// change while its new image waits for a slot or for bandwidth, and a repeat
/// of the last converted image says nothing about the newest one.
#[cfg(any(windows, test))]
#[derive(Default)]
pub struct PictureMask {
    converted: bool,
    encoded: bool,
}

#[cfg(any(windows, test))]
impl PictureMask {
    /// The newest image was converted while the desktop was `masked` or not.
    pub fn converted(&mut self, masked: bool) {
        self.converted = masked;
    }

    /// The last converted image goes to the client.
    pub fn encoded(&mut self) {
        self.encoded = self.converted;
    }

    /// Both the desktop now and the picture sent last must be free of masks.
    pub fn clear(&self, masked: bool) -> bool {
        !masked && !self.encoded
    }
}

/// Highest rate at this size in the highest level that consumer decoders
/// support: 5.2 for both codecs (H.265 table A.9, H.264 table A-1).
fn level_fps(codec: VideoCodec, width: u32, height: u32) -> u32 {
    let (rate, size) = if codec == VideoCodec::H264 {
        (2_073_600, u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16)))
    } else {
        (1_069_547_520, u64::from(width) * u64::from(height))
    };
    ((rate / size.max(1)) as u32).max(MIN_FPS)
}

const SLOW_HOLD: Duration = Duration::from_secs(2);
const SPARE_HOLD: Duration = Duration::from_secs(3);
const SLOW_GAP: Duration = Duration::from_millis(500);
const MIN_HOLD_FRAMES: u32 = 10;
const SLOW_DUTY_NUM: u128 = 60;
const SLOW_DUTY_DEN: u128 = 100;

/// Turns the requested rate into one that format and encoder can sustain. It
/// only divides by whole numbers, which keeps frames evenly spaced on the
/// display that asked for the rate. The refresh rate of the source is a plain
/// maximum, because nothing is dropped there.
pub struct Cadence {
    requested: u32,
    limit: u32,
    refresh: u32,
    divisor: u32,
    game: bool,
    busy: Duration,
    hold: Option<Hold>,
    window: Option<Instant>,
    samples: u32,
    /// Eighths of the rate that the last four windows needed.
    needed: [u32; 4],
}

#[derive(Clone, Copy)]
struct Hold {
    slow: bool,
    since: Instant,
    last: Instant,
    frames: u32,
    busy: Duration,
}

impl Cadence {
    pub fn new(requested: u32, codec: VideoCodec, width: u32, height: u32, refresh: Option<u32>) -> Self {
        let mut cadence = Self {
            requested: 0,
            limit: level_fps(codec, width, height),
            refresh: refresh.unwrap_or(MAX_FPS),
            divisor: 1,
            game: false,
            busy: Duration::ZERO,
            hold: None,
            window: None,
            samples: 0,
            needed: [8; 4],
        };
        cadence.request(requested);
        cadence
    }

    /// Game mode follows actual updates up to the client's requested rate,
    /// without clamping to host display refresh or integer-dividing by codec
    /// level, and never soft-downshifts for slow encoding. Entering game mode
    /// restores the requested target immediately without waiting for step-up.
    pub fn set_game(&mut self, game: bool) {
        if self.game != game {
            self.game = game;
            self.hold = None;
            if game {
                self.divisor = self.allowed();
            }
        }
    }

    pub fn request(&mut self, fps: u32) {
        let fps = fps.clamp(MIN_FPS, MAX_FPS);
        if fps != self.requested {
            self.requested = fps;
            self.divisor = self.allowed();
            self.hold = None;
            self.needed = [8; 4];
        }
    }

    fn allowed(&self) -> u32 {
        let by_level = self.requested.div_ceil(self.limit);
        let by_refresh = (self.requested / self.refresh.max(1)).max(1);
        by_level.max(by_refresh)
    }

    fn fps_for(&self, divisor: u32) -> u32 {
        (self.requested / divisor.max(1)).min(self.refresh).max(MIN_FPS)
    }

    pub fn fps(&self) -> u32 {
        if self.game {
            self.requested
        } else {
            self.fps_for(self.divisor)
        }
    }

    /// Rate by which the bitrate is divided. A game at 60 fps on a 144 Hz
    /// desktop leaves half the slots of a 120 fps stream empty. Its frames get
    /// the bits of those slots, but never more than they would get at 60 fps,
    /// so that a nearly still desktop does not save up for one huge frame.
    pub fn budget_fps(&self) -> u32 {
        let fps = self.fps();
        let eighths = self.needed.into_iter().max().unwrap_or(8);
        (fps * eighths).div_ceil(8).max(fps.min(60))
    }

    /// Counts a sample. Demand rises at once and falls after two seconds.
    pub fn sampled(&mut self, now: Instant) {
        let since = *self.window.get_or_insert(now);
        self.samples += 1;
        let elapsed = now.duration_since(since).as_secs_f64();
        if elapsed < 0.5 {
            return;
        }
        let share = f64::from(self.samples - 1) / elapsed / f64::from(self.fps());
        self.needed.rotate_right(1);
        self.needed[0] = ((share * 1.02 * 8.).ceil() as u32).clamp(1, 8);
        self.window = Some(now);
        self.samples = 1;
    }

    /// `now` is sample completion, `busy` is its capture thread cost. Returns true when
    /// the rate changed. Single spikes and sparse desktop updates never do that.
    /// In game mode, `fps()` stays at the client-requested target and never soft-downshifts.
    pub fn observe(&mut self, now: Instant, busy: Duration) -> bool {
        let frame_period = period(self.fps());
        let sample = busy.min(frame_period * 2);
        self.busy = if self.busy.is_zero() { sample } else { (self.busy * 15 + sample) / 16 };
        if self.game {
            self.hold = None;
            return false;
        }
        let slow = self.busy > frame_period.mul_f64(0.98);
        let spare = self.divisor > self.allowed()
            && self.busy < period(self.fps_for(self.divisor - 1)).mul_f64(0.80);
        if slow == spare || (slow && self.requested / (self.divisor + 1) < MIN_FPS) {
            self.hold = None;
            return false;
        }
        let hold = match self.hold {
            Some(prev)
                if prev.slow == slow
                    && (!slow || now.saturating_duration_since(prev.last) <= SLOW_GAP) =>
            {
                Hold {
                    slow,
                    since: prev.since,
                    last: now,
                    frames: prev.frames.saturating_add(1),
                    // Cap spikes only in the moving average. For duty, count
                    // the actual work inside this observation interval.
                    busy: prev.busy.saturating_add(busy.min(now.saturating_duration_since(prev.last))),
                }
            }
            _ => Hold { slow, since: now, last: now, frames: 1, busy: Duration::ZERO },
        };
        self.hold = Some(hold);
        let elapsed = now.saturating_duration_since(hold.since);
        let needed = if slow { SLOW_HOLD } else { SPARE_HOLD };
        if elapsed < needed || hold.frames < MIN_HOLD_FRAMES {
            return false;
        }
        if slow && hold.busy.as_micros() * SLOW_DUTY_DEN < elapsed.as_micros() * SLOW_DUTY_NUM {
            self.hold = Some(Hold { slow: true, since: now, last: now, frames: 1, busy: Duration::ZERO });
            return false;
        }
        self.divisor = if slow { self.divisor + 1 } else { self.divisor - 1 };
        self.hold = None;
        true
    }
}

/// Encoders divide the bitrate by the frame rate they were opened with, and
/// few can change that rate later. Scaling the bitrate instead gives each
/// sample the bits it should have at `fps`, without a new key frame.
pub fn programmed_bps(bps: u32, opened_fps: u32, fps: u32) -> u32 {
    (u64::from(bps) * u64::from(opened_fps) / u64::from(fps.max(1)))
        .min(u64::from(crate::encode::MAX_BITRATE_BPS)) as u32
}

/// Native quality and ceiling of `format` at the effective rate.
pub fn rates(format: &EncoderConfig, tier: crate::EncoderTier) -> (u32, u32) {
    let ceiling = format.max_bitrate_bps(tier);
    // Media keeps the quality of each sample, also above 60 fps.
    let native = u64::from(format.bitrate_bps) * u64::from(format.fps.max(60)) / 60;
    ((native as u32).min(ceiling), ceiling)
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: Duration = Duration::from_micros(1);

    /// Runs the capture loop against updates at `source` per second. Returns
    /// when each sample was taken and the time of the update it shows.
    fn capture(source: f64, secs: f64, fps: &[(f64, u32)], jitter: u64) -> Vec<(f64, f64)> {
        let start = Instant::now();
        let mut sampler = Sampler::new(fps[0].1);
        let mut out = Vec::new();
        let mut held = 0.;
        let mut random = 1u64;
        let mut late = |max: u64| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            US * ((random >> 33) % (max + 1)) as u32
        };
        let mut next_fps = 1;
        for n in 0..(source * secs) as u32 {
            let update = f64::from(n) / source;
            if next_fps < fps.len() && update >= fps[next_fps].0 {
                sampler.set_fps(fps[next_fps].1);
                next_fps += 1;
            }
            let at = start + Duration::from_secs_f64(update) + late(jitter);
            // The wait for the next update ends when a slot is due.
            while let Some(wait) = sampler.wait(at).filter(|w| w.is_zero()) {
                let _ = wait;
                let slot = sampler.slot.unwrap() + sampler.period + late(1000);
                let now = slot.min(at);
                if sampler.due(now.max(sampler.slot.unwrap() + sampler.period)) {
                    out.push(((now - start).as_secs_f64(), held));
                }
            }
            held = update;
            if sampler.offer(at) {
                out.push(((at - start).as_secs_f64(), update));
            }
        }
        if let Some(wait) = sampler.wait(start) {
            let now = start + wait;
            assert!(sampler.due(now));
            out.push(((now - start).as_secs_f64(), held));
        }
        assert!(sampler.wait(start).is_none());
        out
    }

    /// Mean rate and the largest deviation from the mean interval in ms.
    fn shape(samples: &[(f64, f64)]) -> (f64, f64) {
        let steps: Vec<_> = samples.windows(2).map(|w| w[1].0 - w[0].0).collect();
        let mean = steps.iter().sum::<f64>() / steps.len() as f64;
        let worst = steps.iter().map(|s| (s - mean).abs()).fold(0., f64::max);
        (1. / mean, worst * 1e3)
    }

    #[test]
    fn surplus_updates_are_dropped_evenly() {
        println!("| source | target | jitter ms | samples/s | interval jitter max ms | image age max ms |");
        for (source, target, jitter) in [
            (144., 60, 0),
            (144., 120, 0),
            (144., 60, 500),
            (144., 120, 500),
            (240., 60, 0),
            (165., 90, 0),
            (120., 60, 0),
        ] {
            let out = capture(source, 20., &[(0., target)], jitter);
            let (rate, worst) = shape(&out);
            let age = out.iter().map(|s| s.0 - s.1).fold(0., f64::max) * 1e3;
            println!("| {source} | {target} | {} | {rate:.2} | {worst:.2} | {age:.2} |", jitter as f64 / 1e3);
            assert!((rate - f64::from(target)).abs() < f64::from(target) * 0.01, "{source}>{target}: {rate}");
            assert!(worst < 1.7, "{source}>{target}: {worst}");
            // The newest image is at most one update old.
            assert!(age < 1e3 / source + 1.6, "{source}>{target}: {age}");
            assert!(out.windows(2).all(|w| w[1].1 > w[0].1));
        }
    }

    #[test]
    fn a_source_at_or_below_the_target_passes_untouched() {
        for (source, target) in [(60., 120), (60., 60), (59.94, 60), (60.3, 60), (30., 60), (90., 144)] {
            let out = capture(source, 30., &[(0., target)], 400);
            assert_eq!(out.len(), (source * 30.) as usize, "{source}>{target}");
            let age = out.iter().map(|s| s.0 - s.1).fold(0., f64::max);
            assert!(age < 0.0005, "{source}>{target}: {age}");
        }
    }

    #[test]
    fn the_last_image_of_a_movement_is_sampled_at_its_slot() {
        let t = Instant::now();
        let mut s = Sampler::new(60);
        assert!(s.offer(t) && s.wait(t).is_none());
        assert!(!s.offer(t + US * 6944));
        assert!(!s.offer(t + US * 13888));
        assert_eq!(s.wait(t + US * 13888).unwrap().as_millis(), 2);
        assert!(!s.due(t + US * 16000));
        assert!(s.due(t + US * 16667));
        assert!(!s.due(t + US * 40000) && s.wait(t + US * 40000).is_none());
        // Motion after a pause starts at once.
        assert!(s.offer(t + Duration::from_secs(9)));
    }

    #[test]
    fn a_waiting_image_neither_confirms_nor_outlives_a_masked_picture() {
        let t = Instant::now();
        let mut sampler = Sampler::new(60);
        let mut picture = PictureMask::default();
        // Masked content is shown and sent.
        assert!(sampler.offer(t));
        picture.converted(true);
        picture.encoded();
        assert!(!picture.clear(true));
        // The mask goes away, but that image is surplus and still waits.
        assert!(!sampler.offer(t + US * 6944));
        assert!(!picture.clear(false));
        // A forced key repeats the masked image.
        picture.encoded();
        assert!(!picture.clear(false));
        // Its slot comes. Only what is really encoded counts.
        assert!(sampler.due(t + US * 16667));
        picture.converted(false);
        assert!(!picture.clear(false));
        picture.encoded();
        assert!(picture.clear(false));
        // A new mask counts at once, even if its image is dropped.
        assert!(!sampler.offer(t + US * 20000));
        assert!(!picture.clear(true));
    }

    #[test]
    fn a_change_takes_effect_without_a_burst_or_a_gap() {
        let out = capture(144., 12., &[(0., 60), (4., 120), (8., 60)], 0);
        for (from, to, fps) in [(0.1, 3.9, 60.), (4.1, 7.9, 120.), (8.1, 11.9, 60.)] {
            let part: Vec<_> = out.iter().copied().filter(|s| (from..to).contains(&s.0)).collect();
            assert!((shape(&part).0 - fps).abs() < 1.);
        }
        let gap = out.windows(2).map(|w| w[1].0 - w[0].0).fold(0., f64::max);
        let burst = out.windows(2).map(|w| w[1].0 - w[0].0).fold(1., f64::min);
        assert!(gap < 0.019 && burst > 0.006, "{gap} {burst}");
    }

    #[test]
    fn unreachable_rates_fall_back_to_a_whole_fraction() {
        use VideoCodec::*;
        for (codec, w, h, asked, got) in [
            (Hevc, 3840, 2160, 60, 60),
            (Hevc, 3840, 2160, 120, 120),
            (Hevc, 3840, 2160, 240, 120),
            (Hevc, 3840, 2160, 144, 72),
            (Hevc, 3840, 2160, 288, 96),
            (Hevc, 2560, 1440, 240, 240),
            (Hevc, 1920, 1080, 480, 480),
            (H264, 3840, 2160, 60, 60),
            (H264, 3840, 2160, 120, 60),
            (H264, 1920, 1080, 240, 240),
            (Hevc, 1920, 1080, 1, 15),
            (Hevc, 1920, 1080, 9999, 480),
        ] {
            assert_eq!(Cadence::new(asked, codec, w, h, None).fps(), got, "{codec:?} {w} {asked}");
        }
    }

    #[test]
    fn the_source_limits_the_rate_and_empty_slots_give_their_bits_to_real_frames() {
        let cadence = |asked, refresh| Cadence::new(asked, VideoCodec::Hevc, 2560, 1440, refresh);
        assert_eq!(cadence(120, Some(60)).fps(), 60);
        assert_eq!(cadence(90, Some(144)).fps(), 90);
        let mut c = cadence(120, Some(144));
        let mut now = Instant::now();
        let mut run = |c: &mut Cadence, fps: u32, secs: u32| {
            for _ in 0..fps * secs {
                now += period(fps);
                c.sampled(now);
            }
            c.budget_fps()
        };
        assert_eq!(run(&mut c, 120, 3), 120);
        assert_eq!(run(&mut c, 60, 1), 120);
        assert_eq!(run(&mut c, 60, 3), 75);
        assert_eq!(run(&mut c, 120, 1), 120);
        assert_eq!(run(&mut c, 2, 10), 60);
        assert_eq!(c.fps(), 120);
        // At 60 fps and below nothing changes.
        for asked in [30, 60] {
            let mut c = cadence(asked, Some(144));
            run(&mut c, 10, 5);
            assert_eq!(c.budget_fps(), asked);
        }
    }

    #[test]
    fn a_slow_encoder_lowers_the_rate_until_it_has_spare_time() {
        let mut c = Cadence::new(120, VideoCodec::Hevc, 2560, 1440, None);
        let mut now = Instant::now();
        let mut run = |c: &mut Cadence, ms: u64, frames: u32| {
            let mut changes = 0;
            for _ in 0..frames {
                now += period(c.fps()).max(Duration::from_millis(ms));
                changes += u32::from(c.observe(now, Duration::from_millis(ms)));
            }
            changes
        };
        assert_eq!((run(&mut c, 4, 600), c.fps()), (0, 120));
        // One stall is not a lack of speed.
        assert_eq!((run(&mut c, 60, 1), run(&mut c, 4, 60), c.fps()), (0, 0, 120));
        assert_eq!((run(&mut c, 11, 400), c.fps()), (1, 60));
        // 7 ms would be too tight at 120 fps. 4 ms is not.
        assert_eq!((run(&mut c, 7, 600), c.fps()), (0, 60));
        assert_eq!((run(&mut c, 4, 600), c.fps()), (1, 120));
        c.request(60);
        assert_eq!(c.fps(), 60);
    }

    #[test]
    fn sixty_fps_steady_state_and_short_spikes_do_not_downshift() {
        let mut c = Cadence::new(60, VideoCodec::Hevc, 3840, 2160, Some(60));
        let mut now = Instant::now();
        // Steady 60 fps around 15.0 ms with periodic 17.5 ms frames (still sustains 60 fps).
        for i in 0..600 {
            let ms = if i % 6 == 0 { 17_500 } else { 15_000 };
            now += period(60);
            assert!(!c.observe(now, Duration::from_micros(ms)));
        }
        assert_eq!(c.fps(), 60);
        // Single large IDR/stall spike (75 ms) followed by steady 60 fps.
        now += Duration::from_millis(75);
        assert!(!c.observe(now, Duration::from_millis(75)));
        for _ in 0..120 {
            now += period(60);
            assert!(!c.observe(now, Duration::from_millis(14)));
        }
        assert_eq!(c.fps(), 60);
        // Short 1-second 22 ms burst followed by normal 12 ms frames.
        for _ in 0..45 {
            now += Duration::from_millis(22);
            assert!(!c.observe(now, Duration::from_millis(22)));
        }
        for _ in 0..180 {
            now += period(60);
            assert!(!c.observe(now, Duration::from_millis(12)));
        }
        assert_eq!(c.fps(), 60);
    }

    #[test]
    fn sparse_desktop_updates_never_trigger_overload() {
        for (requested, refresh) in [(60, Some(60)), (240, Some(60))] {
            let mut c = Cadence::new(requested, VideoCodec::Hevc, 3840, 2160, refresh);
            let mut now = Instant::now();
            // 2 fps idle desktop with cold-GPU 25 ms encode latency (5% thread utilization).
            for _ in 0..30 {
                now += Duration::from_millis(500);
                assert!(!c.observe(now, Duration::from_millis(25)));
            }
            assert_eq!(c.fps(), 60, "requested={requested}");
            // 10 fps casual desktop with 20 ms encode latency (20% thread utilization).
            for _ in 0..60 {
                now += Duration::from_millis(100);
                assert!(!c.observe(now, Duration::from_millis(20)));
            }
            assert_eq!(c.fps(), 60, "requested={requested}");
        }
    }

    #[test]
    fn severe_overload_counts_actual_busy_time_and_recovers() {
        let mut c = Cadence::new(120, VideoCodec::Hevc, 3840, 2160, Some(120));
        let mut now = Instant::now();
        let busy = Duration::from_millis(40);
        // The same expensive frames at low duty should not lower the target.
        for _ in 0..60 {
            now += Duration::from_millis(100);
            assert!(!c.observe(now, busy));
        }
        for _ in 0..60 {
            now += busy;
            c.observe(now, busy);
        }
        assert_eq!(c.fps(), 60);
        for _ in 0..240 {
            now += period(c.fps());
            c.observe(now, Duration::from_millis(4));
        }
        assert_eq!(c.fps(), 120);
    }

    #[test]
    fn sixty_fps_sustained_overload_downshifts_and_recovers_cleanly() {
        let mut c = Cadence::new(60, VideoCodec::Hevc, 3840, 2160, Some(60));
        let mut now = Instant::now();
        // Sustained 20 ms/frame at 60 fps demand (~100% duty) drops 60 -> 30 after ~2s.
        let mut changes = 0;
        for _ in 0..200 {
            now += period(c.fps()).max(Duration::from_millis(20));
            changes += u32::from(c.observe(now, Duration::from_millis(20)));
        }
        assert_eq!((changes, c.fps()), (1, 30));
        // Marginal 15 ms/frame stays safely at 30 without oscillating.
        for _ in 0..180 {
            now += period(c.fps());
            assert!(!c.observe(now, Duration::from_millis(15)));
        }
        assert_eq!(c.fps(), 30);
        // Once encoder time drops to 12 ms (< 80% of 16.67 ms), recovers 30 -> 60 in ~3s.
        let mut recovered = 0;
        for _ in 0..180 {
            now += period(c.fps());
            recovered += u32::from(c.observe(now, Duration::from_millis(12)));
        }
        assert_eq!((recovered, c.fps()), (1, 60));
    }

    #[test]
    fn requests_above_refresh_step_down_immediately_and_recover_to_refresh() {
        for (requested, refresh, overloaded_fps, overload_ms, recover_ms) in [
            (120, 60, 40, 20, 12),
            (240, 60, 48, 20, 12),
            (90, 60, 45, 20, 12),
            (120, 100, 60, 13, 7),
        ] {
            let mut c = Cadence::new(requested, VideoCodec::Hevc, 3840, 2160, Some(refresh));
            assert_eq!(c.fps(), refresh);
            let mut now = Instant::now();
            let mut down = 0;
            for _ in 0..250 {
                let step = period(c.fps()).max(Duration::from_millis(overload_ms));
                now += step;
                if c.observe(now, Duration::from_millis(overload_ms)) {
                    down += 1;
                    break;
                }
            }
            assert_eq!(
                (down, c.fps()),
                (1, overloaded_fps),
                "downshift requested={requested} refresh={refresh}"
            );
            let mut up = 0;
            for _ in 0..300 {
                now += period(c.fps());
                up += u32::from(c.observe(now, Duration::from_millis(recover_ms)));
            }
            assert_eq!(
                (up, c.fps()),
                (1, refresh),
                "recovery requested={requested} refresh={refresh}"
            );
        }
    }

    #[test]
    fn sixty_hz_capture_windows_distinguish_peak_cost_from_sustained_load() {
        // Measured 4K HEVC windows around the first reported target change:
        // (duration in ms, encoded frames, peak encode time in us, target).
        // The logs contain no per-frame timings. Compare two possible cost
        // profiles with the same peak and count, without any byte gate.
        for (request, windows) in [
            (60, &[(1249, 73, 18_917, 60), (1250, 51, 18_850, 30)][..]),
            (120, &[(1000, 53, 19_693, 60), (1000, 57, 19_811, 60), (1000, 55, 19_086, 40)][..]),
        ] {
            for (game, typical_us) in [(false, 12_000), (false, 16_500), (true, 16_500)] {
                let mut c = Cadence::new(60, VideoCodec::Hevc, 3840, 2160, Some(60));
                let mut now = Instant::now();
                c.set_game(game);
                c.request(request);
                let start_fps = if game { request } else { 60 };
                assert_eq!(c.fps(), start_fps);
                for &(ms, frames, peak_us, reported) in windows {
                    let peak = Duration::from_micros(peak_us);
                    let step = (Duration::from_millis(ms) - peak) / (frames - 1);
                    let typical = Duration::from_micros(typical_us);
                    assert!(typical <= step && typical <= peak);
                    for i in 0..frames {
                        now += if i == 0 { peak } else { step };
                        c.observe(now, if i == 0 { peak } else { typical });
                    }
                    let expected = if game {
                        request
                    } else if typical_us == 12_000 {
                        60
                    } else {
                        reported
                    };
                    assert_eq!(c.fps(), expected, "{request} {game} {typical_us}");
                }
            }
        }
    }

    #[test]
    fn entering_game_restores_the_next_sixty_hz_slot_without_a_burst_or_gap() {
        for (request, reduced) in [(60, 30), (120, 40)] {
            let mut c = Cadence::new(request, VideoCodec::Hevc, 3840, 2160, Some(60));
            let mut now = Instant::now();
            for _ in 0..120 {
                now += Duration::from_millis(19);
                c.observe(now, Duration::from_millis(19));
            }
            assert_eq!(c.fps(), reduced);
            let mut sampler = Sampler::new(c.fps());
            assert!(sampler.offer(now));
            now += period(60);
            assert!(!sampler.offer(now));
            // A pending update becomes due immediately on the original grid.
            c.set_game(true);
            sampler.set_fps(c.fps());
            assert!(sampler.due(now));
            assert!(!sampler.due(now));
            for fps in [request, 60, 120, 60] {
                c.request(fps);
                assert_eq!(c.fps(), fps);
                assert_eq!(c.budget_fps(), fps);
                sampler.set_fps(c.fps());
                for _ in 0..60 {
                    now += period(60);
                    assert!(sampler.offer(now));
                    assert!(!sampler.due(now));
                    c.sampled(now);
                    assert!(!c.observe(now, Duration::from_micros(16_500)));
                }
            }
        }
    }

    #[test]
    fn game_mode_preserves_target_across_60_90_120_and_enforces_hard_caps() {
        for requested in [60u32, 90, 120] {
            let mut c = Cadence::new(requested, VideoCodec::Hevc, 3840, 2160, Some(144));
            c.set_game(true);
            let mut now = Instant::now();
            // Single 75 ms spike followed by 6 seconds of sustained 22 ms overload.
            now += Duration::from_millis(75);
            assert!(!c.observe(now, Duration::from_millis(75)));
            for _ in 0..300 {
                now += Duration::from_millis(22);
                assert!(!c.observe(now, Duration::from_millis(22)));
            }
            assert_eq!(c.fps(), requested, "game mode must not auto-downshift {requested} fps");
        }
        // Game mode caps only by the client-requested frame rate (clamped to
        // MIN_FPS..=MAX_FPS), not by host display refresh or integer level division.
        for (requested, refresh, expected) in [
            (240, Some(60), 240),
            (120, Some(60), 120),
            (240, None, 240),
            (144, Some(144), 144),
            (75, Some(60), 75),
        ] {
            let mut c = Cadence::new(requested, VideoCodec::Hevc, 3840, 2160, refresh);
            c.set_game(true);
            assert_eq!(c.fps(), expected, "game cap requested={requested} refresh={refresh:?}");
            // Leaving game mode restores non-game refresh/level limits cleanly.
            c.set_game(false);
            assert!(c.fps() <= refresh.unwrap_or(MAX_FPS));
        }
    }

    #[test]
    fn game_mode_immediately_restores_target_and_other_modes_keep_overload_protection() {
        let mut c = Cadence::new(60, VideoCodec::Hevc, 3840, 2160, Some(60));
        let mut now = Instant::now();
        // In non-game mode, sustained overload downshifts 60 -> 30.
        let mut down = 0;
        for _ in 0..200 {
            now += period(c.fps()).max(Duration::from_millis(20));
            down += u32::from(c.observe(now, Duration::from_millis(20)));
        }
        assert_eq!((down, c.fps()), (1, 30));
        // Entering game mode restores the hard-capped 60 fps immediately (no step-up wait).
        c.set_game(true);
        assert_eq!(c.fps(), 60);
        for _ in 0..200 {
            now += Duration::from_millis(20);
            assert!(!c.observe(now, Duration::from_millis(20)));
        }
        assert_eq!(c.fps(), 60);
        // Leaving game mode restores non-game overload protection cleanly.
        c.set_game(false);
        assert_eq!(c.fps(), 60);
        // Short 1s burst does not drop.
        for _ in 0..45 {
            now += Duration::from_millis(20);
            assert!(!c.observe(now, Duration::from_millis(20)));
        }
        assert_eq!(c.fps(), 60);
        // Sustained overload in non-game mode drops 60 -> 30 again, then recovers when fast.
        let mut down2 = 0;
        for _ in 0..160 {
            now += period(c.fps()).max(Duration::from_millis(20));
            down2 += u32::from(c.observe(now, Duration::from_millis(20)));
        }
        assert_eq!((down2, c.fps()), (1, 30));
        let mut up = 0;
        for _ in 0..180 {
            now += period(c.fps());
            up += u32::from(c.observe(now, Duration::from_millis(10)));
        }
        assert_eq!((up, c.fps()), (1, 60));
    }

    #[test]
    fn game_mode_idle_and_resume_delivers_latest_without_duplication() {
        for (requested, refresh) in [(60u32, 60u32), (120, 144)] {
            let mut c = Cadence::new(requested, VideoCodec::Hevc, 3840, 2160, Some(refresh));
            c.set_game(true);
            let mut s = Sampler::new(c.fps());
            let mut now = Instant::now();
            // Overloaded encoder (20 ms/frame) takes every newest frame immediately without halving.
            for _ in 0..150 {
                now += Duration::from_millis(20);
                assert!(s.offer(now));
                assert!(!c.observe(now, Duration::from_millis(20)));
            }
            assert_eq!(c.fps(), requested);
            // Idle period emits zero duplicate frames.
            for _ in 0..100 {
                now += Duration::from_millis(50);
                assert!(!s.due(now));
            }
            // Motion resumes: first frame is accepted immediately at full target rate.
            now += Duration::from_millis(16);
            assert!(s.offer(now));
            assert_eq!(c.fps(), requested);
        }
    }

    #[test]
    fn game_mode_low_bandwidth_lowers_bits_per_frame_without_lowering_target_fps() {
        use super::super::{budget::Budget, quality::encoder_target};
        let t = Instant::now();
        for requested in [60u32, 90, 120] {
            let mut c = Cadence::new(requested, VideoCodec::Hevc, 3840, 2160, Some(144));
            c.set_game(true);
            let cfg = EncoderConfig::for_display(
                VideoCodec::Hevc,
                3840,
                2160,
                c.fps(),
                crate::ColorMatrix::Bt601FullRange,
            );
            let (native, ceiling) = rates(&cfg, crate::EncoderTier::MediaFoundationHw);
            for path_bps in [12_000_000u32, 6_000_000] {
                let game_enc = encoder_target(path_bps, native, ceiling, false);
                let media_enc = encoder_target(path_bps, native, ceiling, true);
                assert_eq!(game_enc, path_bps);
                assert!(media_enc > game_enc);
                let mut budget = Budget::new(t, c.budget_fps(), path_bps);
                let bytes_per_frame = (game_enc / 8 / c.fps()) as usize;
                let mut admitted = 0u32;
                let mut now = t;
                for _ in 0..c.fps() {
                    if !budget.blocked(now) {
                        admitted += 1;
                        budget.charge_bytes(now, bytes_per_frame);
                    }
                    now += period(c.fps());
                }
                assert_eq!(c.fps(), requested);
                assert_eq!(admitted, requested, "compliant game frames keep {requested} fps at {path_bps} bps");
            }
        }
    }

    #[test]
    fn game_mode_60hz_20ms_overload_and_13ms_recovery_schedule() {
        // Models DXGI Desktop Duplication on a 60 Hz display (VSync every 16.667 ms)
        // with latest-frame collapse, Sampler, and Cadence across:
        //   0..4 s: sustained 20 ms encode (overload)
        //   4..10 s: encoder recovers to 13 ms (below 16.667 ms)
        let simulate = |game: bool| -> Vec<(u32, u32)> {
            let mut cadence = Cadence::new(60, VideoCodec::Hevc, 3840, 2160, Some(60));
            cadence.set_game(game);
            let mut sampler = Sampler::new(cadence.fps());
            let start = Instant::now();
            let mut now = start;
            let mut last_vsync = 0u64;
            let mut waiting: Option<u64> = None;
            let mut per_sec = vec![(0u32, 0u32); 10];
            let vsync_at = |idx: u64| start + Duration::from_secs_f64(idx as f64 / 60.);
            while now < start + Duration::from_secs(10) {
                let elapsed_s = now.duration_since(start).as_secs_f64();
                let current_vsync = (elapsed_s * 60.).floor() as u64;
                let fresh = if current_vsync > last_vsync {
                    // DXGI collapses intermediate VSyncs to the latest presented frame.
                    last_vsync = current_vsync;
                    Some(current_vsync)
                } else {
                    let next_vsync = vsync_at(last_vsync + 1);
                    let wait_due = sampler.wait(now).map(|w| now + w);
                    if let Some(due_at) = wait_due.filter(|&d| d < next_vsync) {
                        now = due_at;
                        None
                    } else {
                        now = next_vsync;
                        last_vsync += 1;
                        Some(last_vsync)
                    }
                };
                if now >= start + Duration::from_secs(10) {
                    break;
                }
                let picked = if let Some(frame) = fresh {
                    if sampler.offer(now) {
                        waiting = None;
                        Some(frame)
                    } else {
                        waiting = Some(frame);
                        None
                    }
                } else if sampler.due(now) {
                    waiting.take()
                } else {
                    None
                };
                if picked.is_some() {
                    let busy = if now < start + Duration::from_secs(4) {
                        Duration::from_millis(20)
                    } else {
                        Duration::from_millis(13)
                    };
                    now += busy;
                    cadence.observe(now, busy);
                    sampler.set_fps(cadence.fps());
                    let sec = (now.duration_since(start).as_secs() as usize).min(per_sec.len() - 1);
                    per_sec[sec].0 += 1;
                    per_sec[sec].1 = cadence.fps();
                }
            }
            per_sec
        };

        let non_game = simulate(false);
        let game = simulate(true);
        println!("non_game (out_fps, target_fps) by sec: {non_game:?}");
        println!("game     (out_fps, target_fps) by sec: {game:?}");

        // Non-game: downshifts to fixed 30 fps during 20 ms overload and waits >3 s to recover at 13 ms.
        assert_eq!(non_game[3].1, 30);
        assert!(non_game[3].0 <= 31, "non-game overloaded sec3={:?}", non_game[3]);
        assert_eq!(non_game[4].1, 30);
        assert!(non_game[4].0 <= 31, "non-game recovery sec4 should still wait: {:?}", non_game[4]);
        assert_eq!(non_game[9].1, 60);
        assert!(non_game[9].0 >= 58, "non-game should eventually recover: {:?}", non_game[9]);

        // Game: keeps target_fps = 60 throughout, delivers ~50 fps (not fixed 30) during 20 ms overload,
        // and immediately jumps back to ~60 fps in the very first recovery second (sec 4) with zero wait.
        for (sec, &(out, target)) in game.iter().enumerate() {
            assert_eq!(target, 60, "game sec {sec} target must stay 60");
            if sec < 4 {
                assert!(out >= 48, "game overloaded sec {sec} delivered only {out} fps (must not halve to 30)");
            } else {
                assert!(out >= 58, "game recovery sec {sec} delivered only {out} fps (must recover immediately)");
            }
        }
    }

    #[test]
    fn bits_per_sample_follow_the_rate_without_reopening_the_encoder() {
        for (bps, opened, fps, expected) in [
            (45_000_000, 60, 60, 45_000_000),
            (90_000_000, 60, 120, 45_000_000),
            (45_000_000, 120, 60, 90_000_000),
            (160_000_000, 120, 60, 240_000_000),
        ] {
            assert_eq!(programmed_bps(bps, opened, fps), expected);
        }
        let format = |fps| {
            EncoderConfig::for_display(VideoCodec::Hevc, 3840, 2160, fps, crate::ColorMatrix::Bt601FullRange)
        };
        let tier = crate::EncoderTier::Nvenc;
        assert_eq!(rates(&format(60), tier), (45_000_000, 160_000_000));
        assert_eq!(rates(&format(120), tier), (90_000_000, 240_000_000));
        assert_eq!(rates(&format(30), tier), (45_000_000, 100_000_000));
    }
}
