//! High-resolution due-frame wakeup and event-driven frame pacing.
//!
//! When updates arrive at or below the target rate, frames pass straight through
//! with no artificial wait. When a source updates faster than the target rate,
//! the newest surplus frame is parked and woken accurately at its due slot
//! instead of relying on a coarse DXGI timeout that can be preempted by the next
//! frame.
use super::cadence::Sampler;
use std::time::{Duration, Instant};

/// Outcome of feeding one capture poll into [`FramePacer`].
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedFrame<T> {
    pub frame: Option<T>,
    pub surplus: bool,
    pub waited: bool,
}

/// Combines [`Sampler`] with a single parked frame slot so a due waiting frame
/// is woken on time and consumed before it can be silently overwritten.
pub struct FramePacer<T> {
    sampler: Sampler,
    waiting: Option<T>,
}

impl<T> FramePacer<T> {
    pub fn new(fps: u32) -> Self {
        Self {
            sampler: Sampler::new(fps),
            waiting: None,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.sampler.set_fps(fps);
    }

    pub fn has_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Discards any parked frame when the desktop changes or becomes masked.
    pub fn clear_waiting(&mut self) {
        self.waiting = None;
    }

    /// Remaining time until the parked frame becomes due.
    pub fn wait_until_due(&self, now: Instant) -> Option<Duration> {
        self.waiting.as_ref().and_then(|_| self.sampler.wait(now))
    }

    /// Timeout to pass to `CaptureBackend::acquire_frame`.
    ///
    /// When a parked frame is already waiting, callers sleep until due via
    /// [`DueTimer`] and then poll non-blocking (`0 ms`) so desktop validity and
    /// newer high-refresh updates are checked without overshooting the slot.
    pub fn next_acquire_timeout_ms(&self, immediate: bool, target_fps: u32) -> u32 {
        if immediate || self.waiting.is_some() {
            0
        } else {
            (1000 / target_fps.max(1)).clamp(4, 33)
        }
    }

    /// Resolves one capture poll into the frame to encode (if any).
    pub fn resolve<F>(
        &mut self,
        now: Instant,
        immediate: bool,
        fresh: Option<T>,
        present_at: Option<Instant>,
        is_force_idr: F,
    ) -> ResolvedFrame<T>
    where
        F: Fn(&T) -> bool,
    {
        if immediate {
            let frame = self.sampler.repair(now, fresh, &mut self.waiting);
            return ResolvedFrame {
                frame,
                surplus: false,
                waited: false,
            };
        }

        // Consume a due waiting slot first. If a non-blocking poll also returned
        // a newer picture at the due instant (e.g. high-refresh display), emit
        // the newer picture on this slot while advancing the pacing grid on `now`.
        if self.waiting.is_some() && self.sampler.due(now) {
            let waiting = self.waiting.take();
            return match fresh {
                Some(newer) => ResolvedFrame {
                    frame: Some(newer),
                    surplus: false,
                    waited: false,
                },
                None => ResolvedFrame {
                    frame: waiting,
                    surplus: false,
                    waited: true,
                },
            };
        }

        if let Some(frame) = fresh {
            let offer_at = clamp_present_at(now, present_at, self.sampler.period());
            if is_force_idr(&frame) || self.sampler.offer(offer_at) {
                self.waiting = None;
                ResolvedFrame {
                    frame: Some(frame),
                    surplus: false,
                    waited: false,
                }
            } else {
                self.waiting = Some(frame);
                ResolvedFrame {
                    frame: None,
                    surplus: true,
                    waited: false,
                }
            }
        } else {
            ResolvedFrame {
                frame: None,
                surplus: false,
                waited: false,
            }
        }
    }
}

/// Anchors pacing phase to DXGI presentation time when available and plausible,
/// preventing single-frame encode spikes from phase-locking a matching source
/// into permanent waiting lag.
fn clamp_present_at(now: Instant, present_at: Option<Instant>, period: Duration) -> Instant {
    let Some(present) = present_at else {
        return now;
    };
    if present > now {
        return now;
    }
    let max_age = period.saturating_mul(2);
    if now.duration_since(present) > max_age {
        now
    } else {
        present
    }
}

/// High-resolution waitable timer used only when a parked frame waits for its
/// due slot. Never called on the idle/event-driven path.
#[cfg(windows)]
pub struct DueTimer {
    handle: Option<windows::Win32::Foundation::HANDLE>,
}

#[cfg(windows)]
impl DueTimer {
    pub fn new() -> Self {
        use windows::core::PCWSTR;
        use windows::Win32::System::Threading::{
            CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
        };
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
            .ok()
        };
        Self { handle }
    }

    pub fn sleep_for(&self, wait: Duration) {
        if wait.is_zero() {
            return;
        }
        if let Some(handle) = self.handle {
            use windows::Win32::System::Threading::{
                SetWaitableTimer, WaitForSingleObject, INFINITE,
            };
            // Negative relative time in 100-nanosecond intervals.
            let ticks_100ns = (wait.as_nanos().div_ceil(100) as i64).max(1);
            let due_time = -ticks_100ns;
            let ok = unsafe { SetWaitableTimer(handle, &due_time, 0, None, None, false) }.is_ok();
            if ok {
                unsafe {
                    let _ = WaitForSingleObject(handle, INFINITE);
                }
                return;
            }
        }
        std::thread::sleep(wait);
    }

    /// Sleeps until `remaining()` reaches zero or `should_stop()` becomes true.
    pub fn sleep_until_due(
        &self,
        mut remaining: impl FnMut() -> Option<Duration>,
        mut should_stop: impl FnMut() -> bool,
    ) {
        for _ in 0..3 {
            if should_stop() {
                return;
            }
            let Some(wait) = remaining() else {
                return;
            };
            if wait.is_zero() {
                return;
            }
            self.sleep_for(wait);
        }
    }
}

#[cfg(windows)]
impl Default for DueTimer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl Drop for DueTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::cadence::Cadence;
    use deskpane_protocol::VideoCodec;

    struct SimStats {
        encoded: u32,
        surplus: u32,
        waited: u32,
        overwritten: u32,
        p50_age_ms: f64,
        max_gap_ms: f64,
    }

    fn lcg(state: &mut u64) -> f64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((*state >> 33) as f64) / ((1u64 << 31) as f64)
    }

    /// Offline replay comparing naive AcquireNextFrame(timeout) against FramePacer
    /// under Windows 15.625 ms coarse timer granularity and realistic encode spikes.
    fn replay(
        source_hz: f64,
        target_fps: u32,
        secs: f64,
        use_pacer: bool,
        encode_mean_ms: f64,
        spike_prob: f64,
        spike_ms: f64,
    ) -> SimStats {
        let mut rng = 42u64;
        let base = Instant::now();
        let src_period_ms = 1000.0 / source_hz;
        let n_src = (source_hz * secs) as usize + 10;
        let mut vsyncs = Vec::with_capacity(n_src);
        let mut arrivals = Vec::with_capacity(n_src);
        for i in 0..n_src {
            let v = i as f64 * src_period_ms + lcg(&mut rng) * 0.05;
            let a = v + 0.1 + lcg(&mut rng) * 0.7;
            vsyncs.push(v);
            arrivals.push(a);
        }

        let mut pacer = FramePacer::<(usize, f64)>::new(target_fps);
        let mut legacy_sampler = Sampler::new(target_fps);
        let mut legacy_waiting: Option<(usize, f64)> = None;

        let mut now_ms = 0.0f64;
        let mut idx = 0usize;
        let mut encoded = 0u32;
        let mut surplus = 0u32;
        let mut waited = 0u32;
        let mut overwritten = 0u32;
        let mut ages = Vec::new();
        let mut last_enc: Option<f64> = None;
        let mut max_gap = 0.0f64;
        let tick_ms = 15.625f64;
        let end_ms = secs * 1000.0;

        let to_instant = |ms: f64| base + Duration::from_secs_f64(ms.max(0.0) / 1000.0);

        let acquire = |cur: f64,
                       timeout_ms: u32,
                       idx: &mut usize,
                       rng: &mut u64|
         -> (f64, Option<(usize, f64)>) {
            if *idx < arrivals.len() && arrivals[*idx] <= cur {
                while *idx + 1 < arrivals.len() && arrivals[*idx + 1] <= cur {
                    *idx += 1;
                }
                let f = (*idx, vsyncs[*idx]);
                *idx += 1;
                return (cur + 0.15 + lcg(rng) * 0.30, Some(f));
            }
            if timeout_ms == 0 {
                return (cur + 0.03 + lcg(rng) * 0.05, None);
            }
            let req = f64::from(timeout_ms);
            let mut wake = ((cur + req) / tick_ms).ceil() * tick_ms;
            if wake - cur < req {
                wake += tick_ms;
            }
            if *idx < arrivals.len() && arrivals[*idx] <= wake {
                let arr = arrivals[*idx];
                let f = (*idx, vsyncs[*idx]);
                *idx += 1;
                return (arr + 0.15 + lcg(rng) * 0.30, Some(f));
            }
            (wake + 0.05 + lcg(rng) * 0.10, None)
        };

        while now_ms < end_ms && idx < arrivals.len() {
            let picked = if use_pacer {
                if let Some(wait) = pacer.wait_until_due(to_instant(now_ms)) {
                    if !wait.is_zero() {
                        // High-resolution waitable timer (~0.05-0.35 ms overshoot).
                        now_ms += wait.as_secs_f64() * 1000.0 + 0.05 + lcg(&mut rng) * 0.30;
                    }
                }
                let timeout = pacer.next_acquire_timeout_ms(false, target_fps);
                let (after, fresh) = acquire(now_ms, timeout, &mut idx, &mut rng);
                now_ms = after;
                let present_at = fresh.map(|(_, v)| to_instant(v));
                let res = pacer.resolve(to_instant(now_ms), false, fresh, present_at, |_| false);
                surplus += u32::from(res.surplus);
                waited += u32::from(res.waited);
                res.frame
            } else {
                let timeout = legacy_sampler
                    .wait(to_instant(now_ms))
                    .map_or(33, |w| w.as_micros().div_ceil(1000) as u32)
                    .min((1000 / target_fps.max(1)).clamp(4, 33));
                let (after, fresh) = acquire(now_ms, timeout, &mut idx, &mut rng);
                now_ms = after;
                let sampled = to_instant(now_ms);
                if let Some(frame) = fresh {
                    if legacy_sampler.offer(sampled) {
                        if legacy_waiting.take().is_some() {
                            overwritten += 1;
                        }
                        Some(frame)
                    } else {
                        if legacy_waiting.replace(frame).is_some() {
                            overwritten += 1;
                        }
                        surplus += 1;
                        None
                    }
                } else if legacy_sampler.due(sampled) {
                    let f = legacy_waiting.take();
                    waited += u32::from(f.is_some());
                    f
                } else {
                    None
                }
            };

            if let Some((_, present_ms)) = picked {
                let enc = if lcg(&mut rng) < spike_prob {
                    spike_ms
                } else {
                    (encode_mean_ms + (lcg(&mut rng) * 3.0 - 1.5)).max(2.0)
                };
                if now_ms + enc <= end_ms {
                    encoded += 1;
                    ages.push((now_ms - present_ms).max(0.0));
                    if let Some(prev) = last_enc {
                        max_gap = max_gap.max(now_ms - prev);
                    }
                    last_enc = Some(now_ms);
                }
                now_ms += enc;
            }
        }

        ages.sort_by(|a, b| a.total_cmp(b));
        let p50_age_ms = ages.get(ages.len() / 2).copied().unwrap_or(0.0);
        SimStats {
            encoded,
            surplus,
            waited,
            overwritten,
            p50_age_ms,
            max_gap_ms: max_gap,
        }
    }

    #[test]
    fn game_below_requested_fps_follows_source_without_dropping_or_duplicating() {
        for (source_hz, requested) in [(80.0, 120), (81.0, 120), (50.0, 60), (91.0, 120)] {
            let mut cadence = Cadence::new(requested, VideoCodec::Hevc, 3840, 2160, Some(60));
            cadence.set_game(true);
            assert_eq!(cadence.fps(), requested);
            let stats = replay(source_hz, cadence.fps(), 60.0, true, 5.5, 0.0, 0.0);
            let expected = source_hz * 60.0;
            let delivered = f64::from(stats.encoded);
            let err_ratio = (delivered - expected).abs() / expected;
            assert!(
                err_ratio < 0.01,
                "source={source_hz} requested={requested}: got {delivered} vs {expected}"
            );
            assert_eq!(stats.surplus, 0);
            assert_eq!(stats.waited, 0);
            assert!(stats.p50_age_ms < 2.0, "p50_age_ms={}", stats.p50_age_ms);
        }
    }

    #[test]
    fn sixty_hz_with_encode_spikes_eliminates_waiting_overwrites_and_phase_lag() {
        let legacy = replay(60.0, 60, 120.0, false, 11.0, 0.05, 26.0);
        let fixed = replay(60.0, 60, 120.0, true, 11.0, 0.05, 26.0);

        assert!(
            legacy.overwritten > 100 && legacy.encoded < 7000,
            "legacy baseline should reproduce waiting overwrites: encoded={} overwritten={}",
            legacy.encoded,
            legacy.overwritten
        );
        assert!(
            fixed.encoded >= 7140,
            "fixed pacer should sustain >= 59.5 fps (got {} frames)",
            fixed.encoded
        );
        assert_eq!(fixed.overwritten, 0);
        assert!(
            fixed.p50_age_ms < 2.0,
            "fixed p50_age_ms={}",
            fixed.p50_age_ms
        );
        assert!(
            fixed.max_gap_ms < 35.0,
            "fixed max_gap_ms={}",
            fixed.max_gap_ms
        );
    }

    #[test]
    fn high_refresh_sources_are_throttled_cleanly_to_requested_fps() {
        for (source_hz, target_fps, encode_ms) in [
            (144.0, 60, 10.0),
            (240.0, 60, 10.0),
            (144.0, 120, 5.0),
            (165.0, 90, 6.0),
        ] {
            let stats = replay(source_hz, target_fps, 60.0, true, encode_ms, 0.0, 0.0);
            let expected = f64::from(target_fps) * 60.0;
            let delivered = f64::from(stats.encoded);
            let err_ratio = (delivered - expected).abs() / expected;
            assert!(
                err_ratio < 0.01,
                "source={source_hz} target={target_fps}: got {delivered} vs {expected}"
            );
            assert_eq!(stats.overwritten, 0);
            assert!(
                stats.p50_age_ms <= 1000.0 / source_hz + 1.5,
                "source={source_hz} target={target_fps} p50_age_ms={}",
                stats.p50_age_ms
            );
        }
    }

    #[test]
    fn static_screen_emits_no_duplicates_and_resumes_immediately() {
        let mut pacer = FramePacer::new(120);
        let t0 = Instant::now();
        let first = pacer.resolve(t0, false, Some(1u32), Some(t0), |_| false);
        assert_eq!(first.frame, Some(1));
        assert!(!pacer.has_waiting());

        // 5 seconds of idle timeouts emit zero duplicate frames.
        for step in 1..=200 {
            let now = t0 + Duration::from_millis(step * 25);
            assert_eq!(pacer.next_acquire_timeout_ms(false, 120), 8);
            let idle = pacer.resolve(now, false, None, None, |_| false);
            assert_eq!(idle.frame, None);
            assert!(!idle.waited);
        }

        // First motion frame after silence is accepted immediately.
        let resume = t0 + Duration::from_secs(5) + Duration::from_millis(7);
        let next = pacer.resolve(resume, false, Some(2u32), Some(resume), |_| false);
        assert_eq!(next.frame, Some(2));
        assert!(!next.surplus);
    }

    #[test]
    fn protected_or_desktop_change_discards_parked_frame_and_due_wakeup_picks_fresher() {
        let mut pacer = FramePacer::new(60);
        let t0 = Instant::now();
        assert_eq!(
            pacer
                .resolve(t0, false, Some(1u32), Some(t0), |_| false)
                .frame,
            Some(1)
        );

        // Early frame at +5 ms is parked.
        let t1 = t0 + Duration::from_millis(5);
        let parked = pacer.resolve(t1, false, Some(2u32), Some(t1), |_| false);
        assert_eq!(parked.frame, None);
        assert!(parked.surplus);
        assert!(pacer.has_waiting());
        assert_eq!(pacer.next_acquire_timeout_ms(false, 60), 0);

        // Clearing waiting on desktop/mask change discards frame 2 completely.
        pacer.clear_waiting();
        assert!(!pacer.has_waiting());
        assert!(pacer
            .wait_until_due(t0 + Duration::from_millis(17))
            .is_none());
        let after_clear =
            pacer.resolve(t0 + Duration::from_millis(17), false, None, None, |_| false);
        assert_eq!(after_clear.frame, None);

        // Park again and verify due wakeup prefers a fresher poll(0) image if available,
        // or emits the parked image if poll(0) returns None.
        let t2 = t0 + Duration::from_millis(20);
        assert_eq!(
            pacer
                .resolve(t2, false, Some(3u32), Some(t2), |_| false)
                .frame,
            Some(3)
        );
        let t3 = t2 + Duration::from_millis(6);
        assert_eq!(
            pacer
                .resolve(t3, false, Some(4u32), Some(t3), |_| false)
                .frame,
            None
        );
        let due = t2 + Duration::from_millis(17);
        let emitted = pacer.resolve(due, false, None, None, |_| false);
        assert_eq!(emitted.frame, Some(4));
        assert!(emitted.waited);

        let t4 = due + Duration::from_millis(5);
        assert_eq!(
            pacer
                .resolve(t4, false, Some(5u32), Some(t4), |_| false)
                .frame,
            None
        );
        let due2 = due + Duration::from_millis(17);
        let fresher = pacer.resolve(
            due2,
            false,
            Some(6u32),
            Some(due2 - Duration::from_millis(1)),
            |_| false,
        );
        assert_eq!(fresher.frame, Some(6));
        assert!(!fresher.waited);
        assert!(!pacer.has_waiting());
    }

    #[test]
    fn immediate_repair_preempts_waiting_frame_and_resets_slot() {
        let mut pacer = FramePacer::new(60);
        let t0 = Instant::now();
        assert_eq!(
            pacer
                .resolve(t0, false, Some(1u32), Some(t0), |_| false)
                .frame,
            Some(1)
        );
        let t1 = t0 + Duration::from_millis(5);
        assert_eq!(
            pacer
                .resolve(t1, false, Some(2u32), Some(t1), |_| false)
                .frame,
            None
        );
        assert!(pacer.has_waiting());

        let repair_t = t0 + Duration::from_millis(7);
        let repaired = pacer.resolve(repair_t, true, None, None, |_| false);
        assert_eq!(repaired.frame, Some(2));
        assert!(!pacer.has_waiting());
        assert_eq!(
            pacer
                .resolve(t0 + Duration::from_millis(17), false, None, None, |_| false)
                .frame,
            None
        );
    }
}
