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

/// Turns the requested rate into one that format and encoder can sustain. It
/// only divides by whole numbers, which keeps frames evenly spaced on the
/// display that asked for the rate. The refresh rate of the source is a plain
/// maximum, because nothing is dropped there.
pub struct Cadence {
    requested: u32,
    limit: u32,
    refresh: u32,
    divisor: u32,
    busy: Duration,
    since: Option<(bool, Instant)>,
    window: Option<Instant>,
    samples: u32,
    /// Eighths of the rate that the last four windows needed.
    needed: [u32; 4],
}

impl Cadence {
    pub fn new(requested: u32, codec: VideoCodec, width: u32, height: u32, refresh: Option<u32>) -> Self {
        let mut cadence = Self {
            requested: 0,
            limit: level_fps(codec, width, height),
            refresh: refresh.unwrap_or(MAX_FPS),
            divisor: 1,
            busy: Duration::ZERO,
            since: None,
            window: None,
            samples: 0,
            needed: [8; 4],
        };
        cadence.request(requested);
        cadence
    }

    pub fn request(&mut self, fps: u32) {
        let fps = fps.clamp(MIN_FPS, MAX_FPS);
        if fps != self.requested {
            self.requested = fps;
            self.divisor = self.allowed();
            self.since = None;
            self.needed = [8; 4];
        }
    }

    fn allowed(&self) -> u32 {
        self.requested.div_ceil(self.limit)
    }

    pub fn fps(&self) -> u32 {
        (self.requested / self.divisor).min(self.refresh).max(MIN_FPS)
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

    /// `busy` is what one sample costs the capture thread. Returns true when
    /// the rate changed. One slow frame never does that.
    pub fn observe(&mut self, now: Instant, busy: Duration) -> bool {
        self.busy = if self.busy.is_zero() { busy } else { (self.busy * 15 + busy) / 16 };
        let slow = self.busy > period(self.fps()).mul_f64(0.95);
        let spare = self.divisor > self.allowed()
            && self.busy < period(self.requested / (self.divisor - 1)).mul_f64(0.75);
        if slow == spare || slow && self.requested / (self.divisor + 1) < MIN_FPS {
            self.since = None;
            return false;
        }
        let since = match self.since {
            Some((was, at)) if was == slow => at,
            _ => now,
        };
        self.since = Some((slow, since));
        if now.duration_since(since) < Duration::from_secs(if slow { 1 } else { 5 }) {
            return false;
        }
        self.divisor = if slow { self.divisor + 1 } else { self.divisor - 1 };
        self.since = None;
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
