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
    timeout_fps: Option<u32>,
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
            timeout_fps: None,
            overloaded: false,
            last_update: now,
            retry: None,
        })
    }

    pub fn output(&mut self, now: Instant, bytes: usize, key: bool, overloaded: bool) {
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
        if update {
            self.last_update = now;
        }
        if self.fps != fps {
            self.budget.set_fps(now, fps);
            self.quality.set_fps(self.fps, fps);
            self.resolution.set_fps(fps);
            self.fps = fps;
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
            // More bandwidth cannot make a slow encoder faster. Give it a
            // native trial on idle or a lower cap, with the same relapse backoff.
            let idle = !update && now.duration_since(self.last_update) >= Duration::from_secs(1);
            let eligible = self.timeout_fps.is_none_or(|old| fps < old || idle);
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
        self.timeout_fps = timeout.then_some(self.fps);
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
            s.output(t, 100, false, true);
            assert_eq!(s.poll(t, 16_000_000, fps, true).1, Some(step));
            assert!(s.applied(t, step));
            for i in 1..=120 {
                let now = t + Duration::from_millis(i * 100);
                assert_eq!(s.poll(now, 45_000_000, fps, true).1, None);
                s.output(now, 100, false, false);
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
        s.output(now, 100, false, true);
        let half = (1920, 1080);
        assert_eq!(s.poll(now, 16_000_000, 60, true).1, Some(half));
        assert!(!s.applied(now, (2560, 1440)));
        assert_eq!(s.poll(now, 16_000_000, 60, true).1, None);
        s.failed(now);
        assert!(!s.applied(now, half));
        assert!(!s.resolution.half());
        for i in 1..60 {
            let t = now + Duration::from_secs(i);
            s.output(t, 100, false, true);
            assert_eq!(s.poll(t, 16_000_000, 60, true).1, None);
        }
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
                        s.output(now, bytes, false, false);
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
