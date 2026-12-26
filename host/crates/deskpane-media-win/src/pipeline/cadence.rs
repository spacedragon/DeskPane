//! Which desktop updates are encoded, and how many per second. All of this
//! works on plain times, so that it can be tested without a desktop.
use crate::EncoderConfig;
#[cfg(test)]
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
            Some(slot) if self.waiting && now < slot + self.period * 2 => slot + self.period,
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

/// The client sets the only sampling limit. Source demand can change the
/// bytes per sample, but never the schedule for selecting the newest image.
pub struct Cadence {
    requested: u32,
    window: Option<Instant>,
    samples: u32,
    needed: [u32; 4],
    budget: u32,
}

impl Cadence {
    pub fn new(requested: u32) -> Self {
        let requested = requested.clamp(MIN_FPS, MAX_FPS);
        Self { requested, window: None, samples: 0, needed: [requested; 4], budget: requested }
    }

    pub fn request(&mut self, fps: u32) {
        if fps.clamp(MIN_FPS, MAX_FPS) != self.requested {
            *self = Self::new(fps);
        }
    }

    pub fn fps(&self) -> u32 {
        self.requested
    }

    /// Rate by which the bitrate is divided. A game at 60 fps on a 144 Hz
    /// desktop leaves half the slots of a 120 fps stream empty. Its frames get
    /// the bits of those slots, but never more than they would get at 60 fps,
    /// so that a nearly still desktop does not save up for one huge frame.
    pub fn budget_fps(&self) -> u32 {
        self.budget
    }

    /// Counts a sample. Demand rises at once and falls after two seconds.
    pub fn sampled(&mut self, now: Instant) {
        let since = *self.window.get_or_insert(now);
        self.samples += 1;
        let elapsed = now.duration_since(since).as_secs_f64();
        if elapsed < 0.5 {
            return;
        }
        let demand = (f64::from(self.samples - 1) / elapsed).round() as u32;
        self.needed.rotate_right(1);
        self.needed[0] = demand;
        let fps = self.fps();
        let next = self.needed.into_iter().max().unwrap_or(fps).clamp(fps.min(60), fps);
        // A single update on either side of a half-second boundary is
        // measurement noise. Never reprogram the encoder just for that.
        if next.abs_diff(self.budget) > 2 || next == fps {
            self.budget = next;
        }
        self.window = Some(now);
        self.samples = 1;
    }
}

/// Refinement belongs to one submitted image. Compare bits per sample so
/// changes in the measured frame rate alone cannot manufacture an upgrade.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct StillRefresh {
    valid: bool,
    compressed: Option<(Instant, u32)>,
    pending: Option<u64>,
}

#[cfg(any(windows, test))]
impl StillRefresh {
    pub(super) fn invalidate(&mut self) {
        *self = Self::default();
    }

    pub(super) fn converted(&mut self) {
        self.invalidate();
        self.valid = true;
    }

    pub(super) fn can_reuse(&self, waiting: bool) -> bool {
        self.valid && !waiting
    }

    pub(super) fn submitted(&mut self, now: Instant, bits: u32, native: u32) {
        self.converted();
        self.compressed = (bits < native).then_some((now, bits));
    }

    pub(super) fn ready(&self, now: Instant, bits: u32) -> bool {
        self.pending.is_none() && self.compressed.is_some_and(|(at, previous)| {
            now.duration_since(at) >= Duration::from_millis(400) && bits > previous
        })
    }

    pub(super) fn refining(&mut self, capture_ts_us: u64) {
        self.pending = Some(capture_ts_us);
    }

    pub(super) fn output(&mut self, capture_ts_us: u64) {
        if self.pending == Some(capture_ts_us) {
            self.compressed = None;
            self.pending = None;
        }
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
    fn client_limits_apply_to_every_source() {
        let mut cadence = Cadence::new(0);
        assert_eq!(cadence.fps(), MIN_FPS);
        for fps in [30, 60, 75, 90, 120, 144, 240, 480] {
            cadence.request(fps);
            assert_eq!(cadence.fps(), fps);
            assert_eq!(cadence.budget_fps(), fps);
            for source in [45., 80., 120.] {
                let frames = capture(source, 30., &[(0., fps)], 400);
                let expected = source.min(f64::from(fps)) * 30.;
                assert!((frames.len() as f64 - expected).abs() < expected * 0.01);
                assert!(frames.windows(2).all(|w| w[0].1 < w[1].1));
            }
        }
        cadence.request(u32::MAX);
        assert_eq!(cadence.fps(), MAX_FPS);
    }

    #[test]
    fn empty_slots_give_their_bits_to_real_frames() {
        let mut c = Cadence::new(120);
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
        assert_eq!(run(&mut c, 60, 3), 60);
        assert_eq!(run(&mut c, 120, 1), 120);
        assert_eq!(run(&mut c, 2, 10), 60);
        assert_eq!(c.fps(), 120);
        // At 60 fps and below nothing changes.
        for asked in [30, 60] {
            let mut c = Cadence::new(asked);
            run(&mut c, 10, 5);
            assert_eq!(c.budget_fps(), asked);
        }
    }

    #[test]
    fn slow_encoding_idle_and_resume_never_change_the_limit() {
        for requested in [60, 75, 120] {
            let mut c = Cadence::new(requested);
            let mut s = Sampler::new(c.fps());
            let mut now = Instant::now();
            // Overloaded encoder (20 ms/frame) takes every newest frame immediately without halving.
            for _ in 0..150 {
                now += Duration::from_millis(20);
                assert!(s.offer(now));
                c.sampled(now);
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
    fn low_bandwidth_preserves_every_compliant_sample() {
        use super::super::{budget::Budget, quality::Quality};
        for fps in [30, 60, 75, 90, 120] {
            let mut now = Instant::now();
            let native = 45_000_000;
            let mut budget = Budget::new(now, fps, native);
            let mut quality = Quality::new(native, now).with_native(native);
            for path in [native / 2, native / 4, native / 10, native] {
                budget.change(now, path);
                for _ in 0..fps * 30 {
                    let desired = quality.target(path, native, crate::EncoderTier::Amf, now);
                    assert!(desired <= path);
                    if quality.request(desired, now) {
                        quality.accepted(true);
                    }
                    assert!(!budget.blocked(now));
                    budget.charge_bytes(now, (desired / 8 / fps) as usize);
                    now += period(fps);
                }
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

#[test]
fn still_refresh_tracks_the_last_submission_and_waits_for_improvement() {
    let t = Instant::now();
    let late = t + Duration::from_secs(3);
    let mut still = StillRefresh::default();
    still.submitted(t, 36, 45);
    assert!(!still.ready(t, 45));
    assert!(!still.ready(late, 36));
    assert!(still.ready(late, 45));
    still.refining(73);
    assert!(!still.ready(late, 45));
    still.output(72);
    assert!(!still.ready(late, 45));
    still.output(73);
    assert!(!still.ready(late, 45));
    still.submitted(t, 45, 45);
    assert!(!still.ready(late, 90));
    still.submitted(t, 10, 45);
    still.invalidate();
    assert!(!still.ready(late, 45));
    assert!(!still.can_reuse(false));
    still.submitted(t, 15, 45);
    assert!(!still.can_reuse(true));
    assert!(still.can_reuse(false));
}
