//! Only a successfully encoded replacement IDR commits a size change.
//! The portal continues sampling and mapping input in the original space.
use deskpane_media_win::pipeline::{quality::Quality, scale::Resolution, EncodeBudget};
use deskpane_media_win::{ColorMatrix, EncoderConfig, EncoderTier};
use deskpane_protocol::{messages::coding_step, VideoCodec};
use std::time::{Duration, Instant};

type Size = (u32, u32);

pub(super) struct Scale {
    desktop: Size,
    steps: bool,
    tier: EncoderTier,
    native_bps: u32,
    fps: u32,
    budget: EncodeBudget,
    quality: Quality,
    resolution: Resolution,
    pending: Option<(Size, bool)>,
    timeout_size: Option<Size>,
    has_headroom: bool,
    overloaded: bool,
    last_update: Instant,
    retry: Option<Instant>,
}

impl Scale {
    pub fn new(
        negotiated: bool,
        steps: bool,
        tier: EncoderTier,
        desktop: Size,
        fps: u32,
        bps: u32,
        now: Instant,
    ) -> Option<Self> {
        let (w, h) = desktop;
        if !negotiated
            || tier == EncoderTier::X264
            || w.min(h) < 720
            || !w.is_multiple_of(4)
            || !h.is_multiple_of(4)
        {
            return None;
        }
        let native_bps =
            EncoderConfig::for_display(VideoCodec::H264, w, h, fps, ColorMatrix::Bt709FullRange)
                .bitrate_bps;
        let mut resolution = Resolution::new(true, w, h);
        resolution.set_fps(fps);
        Some(Self {
            desktop,
            steps,
            tier,
            native_bps,
            fps,
            budget: EncodeBudget::new(now, fps, bps),
            quality: Quality::new(bps, now),
            resolution,
            pending: None,
            timeout_size: None,
            has_headroom: false,
            overloaded: false,
            last_update: now,
            retry: None,
        })
    }

    pub fn output(
        &mut self,
        now: Instant,
        bytes: usize,
        key: bool,
        overloaded: bool,
        sample: Option<(u64, u64)>,
    ) {
        // The shared resolution policy owns the recovery clock. Only an
        // actual miss or insufficient projected native headroom restarts it.
        if let Some((w, h)) = self.timeout_size {
            if let Some((work, period)) = sample {
                let pixels = |(x, y): Size| u128::from(x) * u128::from(y);
                self.has_headroom = work > 0
                    && u128::from(work) * pixels(self.desktop) * 5
                        <= u128::from(period) * pixels((w, h)) * 4;
            }
            if overloaded || (sample.is_some() && !self.has_headroom) {
                self.has_headroom = false;
                self.resolution.interrupt();
            }
        }
        self.overloaded = overloaded;
        if key {
            self.resolution.reset_samples();
            return;
        }
        self.resolution.delta(bytes, self.fps);
        if let Some(rate) = self.budget.charge(now, bytes) {
            self.quality.observe(rate);
        }
    }

    pub fn poll(&mut self, now: Instant, path: u32, fps: u32, update: bool) -> (u32, Option<Size>) {
        // Polling happens before the next encode. Discard stale work even
        // if the first poll after silence already carries a new sample.
        if now.duration_since(self.last_update) >= Duration::from_secs(1) {
            self.overloaded = false;
        }
        if update {
            self.last_update = now;
        }
        if self.fps != fps {
            self.budget.set_fps(now, fps);
            self.quality.set_fps(self.fps, fps);
            self.resolution.set_fps(fps);
            self.fps = fps;
            self.has_headroom = false;
            self.overloaded = false;
        }
        if path != self.budget.target_bps() {
            self.budget.change(now, path);
        }
        let desired = self.quality.target(path, path, self.tier, now);
        let blocked = self.resolution.constrained(&self.budget, now, false);
        if self.budget.under_pressure(now) {
            self.quality.budget_pressure();
        }
        let switch = self.resolution.observe(
            now,
            path,
            self.native_bps,
            self.quality.exhausted(desired),
            update.then_some(blocked),
        );
        let desired = self
            .quality
            .for_overrun(desired, path, self.resolution.overrun_bps());
        if self.quality.request(desired, now) {
            // Both helper backends apply rate changes synchronously or fail.
            self.quality.accepted(true);
        }
        if self.pending.is_some() || self.retry.is_some_and(|at| at > now) {
            return (desired, None);
        }
        let (w, h) = self.desktop;
        let request = if self.resolution.half() {
            // Bandwidth alone cannot clear a compute bottleneck. Require
            // sustained native headroom in addition to shared trial backoff.
            let idle = !update && now.duration_since(self.last_update) >= Duration::from_secs(1);
            let eligible = self.timeout_size.is_none() || idle || self.has_headroom;
            (switch && eligible).then_some((self.desktop, false))
        } else if switch {
            Some(((w / 2, h / 2), false))
        } else if self.overloaded && update {
            let step = if fps > 60 { 1080 } else { 1440 };
            let size = if self.steps {
                coding_step(self.desktop, step)
            } else {
                None
            };
            Some((size.unwrap_or((w / 2, h / 2)), true))
        } else {
            None
        };
        self.pending = request;
        (desired, request.map(|r| r.0))
    }

    pub fn applied(&mut self, now: Instant, size: Size) -> bool {
        let Some((expected, timeout)) = self.pending else {
            return false;
        };
        if expected != size {
            return false;
        }
        self.pending = None;
        self.timeout_size = timeout.then_some(size);
        self.has_headroom = false;
        self.overloaded = false;
        let path = self.budget.target_bps();
        self.resolution.applied(now, path);
        self.budget = EncodeBudget::new(now, self.fps, path);
        self.quality = Quality::new(path, now);
        true
    }

    pub fn failed(&mut self, now: Instant) {
        self.pending = None;
        self.resolution.failed(now);
        self.retry = Some(now + Duration::from_secs(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scale(size: Size, fps: u32, now: Instant) -> Scale {
        Scale::new(true, true, EncoderTier::Vaapi, size, fps, 16_000_000, now).unwrap()
    }

    #[test]
    fn consent_and_timeout_steps_do_not_change_fps() {
        let t = Instant::now();
        for (enabled, tier) in [
            (false, EncoderTier::Vaapi),
            (false, EncoderTier::OpenH264),
            (true, EncoderTier::X264),
        ] {
            assert!(Scale::new(enabled, true, tier, (3840, 2160), 60, 16_000_000, t).is_none());
        }
        for (size, fps, step) in [
            ((3840, 2160), 60, (2560, 1440)),
            ((2560, 1440), 120, (1920, 1080)),
        ] {
            let mut s = scale(size, fps, t);
            s.output(t, 100, false, true, None);
            assert_eq!(s.poll(t, 16_000_000, fps, true).1, Some(step));
            assert!(s.applied(t, step));
            for i in 1..=120 {
                let now = t + Duration::from_millis(i * 100);
                assert_eq!(s.poll(now, 45_000_000, fps, true).1, None);
                s.output(now, 100, false, false, None);
            }
            let mut restored = None;
            for i in 121..=135 {
                restored = restored.or(s
                    .poll(t + Duration::from_millis(i * 100), 45_000_000, fps, false)
                    .1);
            }
            assert_eq!(restored, Some(size));
            assert_eq!(s.fps, fps);
        }
    }

    #[test]
    fn half_only_peer_and_failed_trial_keep_the_previous_chain() {
        let now = Instant::now();
        let mut s = scale((3840, 2160), 60, now);
        s.steps = false;
        s.output(now, 100, false, true, None);
        let half = (1920, 1080);
        assert_eq!(s.poll(now, 16_000_000, 60, true).1, Some(half));
        assert!(!s.applied(now, (2560, 1440)));
        assert_eq!(s.poll(now, 16_000_000, 60, true).1, None);
        s.failed(now);
        assert!(!s.applied(now, half));
        assert!(!s.resolution.half());
        for i in 1..60 {
            let t = now + Duration::from_secs(i);
            s.output(t, 100, false, true, None);
            assert_eq!(s.poll(t, 16_000_000, 60, true).1, None);
        }
    }

    #[test]
    fn active_recovery_needs_sustained_projected_native_headroom() {
        let desktop = (2560, 1440);
        for (period, work) in [(100_000, 7_000), (8_333, 3_000)] {
            let mut t = Instant::now();
            let mut s = scale(desktop, 120, t);
            s.output(t, 100, false, true, None);
            assert_eq!(s.poll(t, 16_000_000, 120, true).1, Some((1920, 1080)));
            assert!(s.applied(t, (1920, 1080)));
            // Seven ms fits 1080p at 120 fps but not the native area.
            for _ in 0..1200 {
                t += Duration::from_micros(8333);
                assert_eq!(s.poll(t, 100_000_000, 120, true).1, None);
                s.output(t, 100, false, false, Some((7000, 8333)));
            }
            let start = t;
            let mut changes = Vec::new();
            while t.duration_since(start) < Duration::from_secs(20) {
                t += Duration::from_micros(period);
                if let Some(size) = s.poll(t, 100_000_000, 120, true).1 {
                    assert!(t.duration_since(start) >= Duration::from_secs(4));
                    assert!(s.applied(t, size));
                    changes.push(size);
                }
                s.output(t, 100, false, false, Some((work, period)));
            }
            assert_eq!(changes, [desktop]);
        }
    }

    #[test]
    fn sparse_updates_recover_after_relapse_at_the_shared_backoff() {
        use super::super::encode_load::EncodeLoad;

        let desktop = (2560, 1440);
        let reduced = (1920, 1080);
        let path = 100_000_000;
        for interval in [1400_u64, 200, 800, 1000, 1900, 2500, 10_000] {
            let mut t = Instant::now();
            let mut s = scale(desktop, 120, t);
            for (round, wait) in [5000, 9000, 17_000].into_iter().enumerate() {
                // Relapse three seconds after a successful native trial.
                for _ in 0..if round == 0 { 0 } else { 30 } {
                    t += Duration::from_millis(100);
                    assert_eq!(s.poll(t, path, 120, true).1, None);
                }
                s.output(t, 100, false, true, None);
                assert_eq!(s.poll(t, path, 120, true).1, Some(reduced));
                assert!(s.applied(t, reduced));
                let mut load = EncodeLoad::default();
                load.record(t, 120, 7000, 0, true);
                let cadence = if round == 0 { 100 } else { interval };
                let start = t;
                let mut elapsed = 0_u64;
                loop {
                    elapsed += 100;
                    let update = elapsed.is_multiple_of(cadence);
                    if !update && !elapsed.is_multiple_of(200) {
                        continue;
                    }
                    t = start + Duration::from_millis(elapsed);
                    if update {
                        load.arrival(t);
                    }
                    let request = s.poll(t, path, 120, update).1;
                    // Truly idle gaps retain the shared 1/2/4 second shortcut.
                    let idle = 1000 << round;
                    let earliest = if cadence > idle { idle } else { wait };
                    if let Some(size) = request {
                        assert_eq!(size, desktop);
                        assert!(
                            (earliest..earliest + cadence).contains(&elapsed),
                            "interval {cadence}, round {round}, restored at {elapsed}"
                        );
                        assert!(s.applied(t, size));
                        break;
                    }
                    assert!(
                        elapsed < earliest + cadence,
                        "interval {cadence}, round {round}, no native trial"
                    );
                    if update {
                        let slow = load.record(t, 120, 7000, 0, false);
                        s.output(t, 100, false, slow, load.sample);
                    }
                }
            }
        }
    }

    #[test]
    fn a_costly_sparse_sample_restarts_the_recovery_window() {
        let mut t = Instant::now();
        let mut s = scale((2560, 1440), 120, t);
        let path = 100_000_000;
        s.output(t, 100, false, true, None);
        assert!(s.poll(t, path, 120, true).1.is_some());
        assert!(s.applied(t, (1920, 1080)));
        for _ in 0..25 {
            t += Duration::from_millis(200);
            s.poll(t, path, 120, true);
            s.output(t, 100, false, false, Some((7000, 200_000)));
        }
        assert!(s.applied(t, (2560, 1440)));
        s.output(t, 100, false, true, None);
        assert!(s.poll(t, path, 120, true).1.is_some());
        assert!(s.applied(t, (1920, 1080)));
        for i in 1..=90 {
            t += Duration::from_millis(200);
            let trial = s.poll(t, path, 120, true).1;
            if trial.is_some() {
                assert!(i >= 80, "restored after only {} ms", (i - 40) * 200);
                return;
            }
            // One frame fits the reduced picture but would miss at native size.
            let work = if i == 40 { 150_000 } else { 7000 };
            s.output(t, 100, false, false, Some((work, 200_000)));
        }
        panic!("a single slow frame must not veto future trials");
    }

    #[test]
    fn idle_discards_the_last_overload_before_the_next_selection() {
        let t = Instant::now();
        for keepalive in [false, true] {
            let mut s = scale((2560, 1440), 120, t);
            s.output(t, 100, false, true, None);
            if keepalive {
                for i in 1..100 {
                    assert_eq!(
                        s.poll(t + Duration::from_millis(100 * i), 16_000_000, 120, false)
                            .1,
                        None
                    );
                }
            }
            let now = t + Duration::from_secs(10);
            assert_eq!(s.poll(now, 16_000_000, 120, true).1, None);
            s.output(now, 100, false, true, None);
            assert_eq!(
                s.poll(now + Duration::from_millis(10), 16_000_000, 120, true)
                    .1,
                Some((1920, 1080))
            );
        }
    }

    #[test]
    fn sustained_debt_cannot_skip_available_quality_cuts() {
        let mut t = Instant::now();
        let mut s = Scale::new(
            true,
            true,
            EncoderTier::Vaapi,
            (1920, 1080),
            60,
            10_000_000,
            t,
        )
        .unwrap();
        let mut blocked = 0;
        for _ in 0..110 {
            t += Duration::from_micros(16667);
            let (bps, change) = s.poll(t, 10_000_000, 60, true);
            assert!(bps > 1_000_000 && !s.quality.exhausted(bps));
            assert_eq!(change, None);
            blocked += u32::from(s.budget.blocked(t));
            s.output(t, 25_000, false, false, None);
        }
        assert!(blocked >= 80);
    }

    #[test]
    fn pressure_first_reduces_quality_then_size_and_restores() {
        for tier in [EncoderTier::Vaapi, EncoderTier::OpenH264] {
            for noisy in [false, true] {
                let mut now = Instant::now();
                let mut s = scale((1920, 1080), 60, now);
                s.tier = tier;
                let mut transitions = Vec::new();
                let mut minimum = u32::MAX;
                for mbps in [16, 4, 2, 4, 16] {
                    for _ in 0..360 {
                        now += Duration::from_micros(16667);
                        let (bps, change) = s.poll(now, mbps * 1_000_000, 60, true);
                        if let Some(size) = change {
                            if size == (960, 540) {
                                assert_eq!(minimum, 1_000_000);
                            }
                            assert!(s.applied(now, size));
                            transitions.push(size);
                        }
                        minimum = minimum.min(bps);
                        let bytes = if noisy && !s.resolution.half() {
                            22_000
                        } else {
                            2000
                        };
                        s.output(now, bytes, false, false, None);
                    }
                }
                if noisy {
                    assert_eq!(transitions, [(960, 540), (1920, 1080)], "minimum {minimum}");
                } else {
                    assert!(transitions.is_empty());
                }
            }
        }
    }
}
