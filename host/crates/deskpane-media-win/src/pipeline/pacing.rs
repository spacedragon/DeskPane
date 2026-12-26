//! High-resolution due-frame wakeup and event-driven frame pacing.
//!
//! When updates arrive at or below the target rate, frames pass straight through
//! with no artificial wait. When a source updates faster than the target rate,
//! the newest surplus frame is parked and woken accurately at its due slot
//! instead of relying on a coarse DXGI timeout that can be preempted by the next
//! frame. When a high-resolution waitable timer is unavailable, callers never
//! fall back to coarse thread sleep and instead keep using the remaining slot
//! time as the `AcquireNextFrame` timeout.
use super::cadence::Sampler;
use std::time::{Duration, Instant};

/// In game mode, ignore pointer-only DXGI updates while real game frames have
/// arrived within this window (~33 ms). The latest cursor position is read at
/// conversion time (`plan1_cursor_overlay`) and rides on the next game frame.
/// Without one, the newest ignored update is emitted when the window ends, so
/// the position where the pointer came to rest is never lost. Pointer-only
/// updates of a static picture emit immediately.
pub(super) const GAME_POINTER_ONLY_SUPPRESS_WINDOW: Duration = Duration::from_millis(33);

/// Outcome of feeding one capture poll into [`FramePacer`].
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedFrame<T> {
    pub frame: Option<T>,
    pub surplus: bool,
    pub waited: bool,
    pub overwritten: bool,
}

/// Combines [`Sampler`] with a single parked frame slot so a due waiting frame
/// is woken on time and consumed before it can be silently overwritten.
pub struct FramePacer<T> {
    sampler: Sampler,
    waiting: Option<T>,
    retry: bool,
    game: bool,
    last_real_frame_at: Option<Instant>,
    /// Newest pointer-only update that no emitted frame has shown yet.
    held_pointer: Option<T>,
}

impl<T> FramePacer<T> {
    pub fn new(fps: u32) -> Self {
        Self {
            sampler: Sampler::new(fps),
            waiting: None,
            retry: false,
            game: false,
            last_real_frame_at: None,
            held_pointer: None,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.sampler.set_fps(fps);
    }

    pub fn set_game(&mut self, game: bool) {
        self.game = game;
    }

    pub fn has_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Discards any parked frame when the desktop changes or becomes masked.
    pub fn clear_waiting(&mut self) {
        self.waiting = None;
        self.retry = false;
        self.last_real_frame_at = None;
        self.held_pointer = None;
    }

    /// This slot never reached the encoder. Keep polling DXGI for a newer
    /// image, then consume just one replacement when the sender releases it.
    #[cfg(any(windows, test))]
    pub(super) fn pressure_skip(&mut self) {
        self.retry = true;
    }

    #[cfg(any(windows, test))]
    pub(super) fn release_pressure(&mut self, blocked: bool) -> bool {
        !blocked && std::mem::take(&mut self.retry)
    }

    /// Remaining time until the parked frame becomes due.
    pub fn wait_until_due(&self, now: Instant) -> Option<Duration> {
        self.waiting.as_ref().filter(|_| !self.retry).and_then(|_| self.sampler.wait(now))
    }

    /// Timeout to pass to `CaptureBackend::acquire_frame`.
    ///
    /// When a parked frame is waiting and a high-resolution waitable timer is
    /// available, callers sleep until due via [`DueTimer`] and then poll
    /// non-blocking (`0 ms`) so desktop validity and newer high-refresh updates
    /// are checked without overshooting the slot. Without a high-resolution
    /// timer, callers skip sleeping and pass the remaining slot time directly
    /// to `AcquireNextFrame` so newer updates can still wake the loop promptly.
    pub fn next_acquire_timeout_ms(
        &self,
        now: Instant,
        immediate: bool,
        target_fps: u32,
        high_res_timer: bool,
    ) -> u32 {
        if immediate {
            return 0;
        }
        if self.retry {
            return 2;
        }
        let idle_timeout = (1000 / target_fps.max(1)).clamp(4, 33);
        if self.waiting.is_some() {
            if high_res_timer {
                0
            } else {
                self.wait_until_due(now)
                    .map_or(0, |wait| wait.as_micros().div_ceil(1000) as u32)
                    .min(idle_timeout)
            }
        } else {
            idle_timeout
        }
    }

    fn should_suppress_pointer_only(
        &self,
        now: Instant,
        immediate: bool,
        pointer_only: bool,
        force_idr: bool,
    ) -> bool {
        self.game
            && pointer_only
            && !immediate
            && !force_idr
            && self.last_real_frame_at.is_some_and(|at| {
                now.saturating_duration_since(at) <= GAME_POINTER_ONLY_SUPPRESS_WINDOW
            })
    }

    /// Resolves one capture poll into the frame to encode (if any).
    pub fn resolve<F>(
        &mut self,
        now: Instant,
        immediate: bool,
        fresh: Option<T>,
        present_at: Option<Instant>,
        pointer_only: bool,
        is_force_idr: F,
    ) -> ResolvedFrame<T>
    where
        F: Fn(&T) -> bool,
    {
        if fresh.is_some() && !pointer_only {
            self.last_real_frame_at = Some(now);
        }

        let force_idr = fresh.as_ref().is_some_and(&is_force_idr);
        let fresh = if self.should_suppress_pointer_only(now, immediate, pointer_only, force_idr) {
            self.held_pointer = fresh.or(self.held_pointer.take());
            None
        } else {
            fresh
        };
        let release = fresh.is_none()
            && self.held_pointer.is_some()
            && !self.should_suppress_pointer_only(now, immediate, true, false);
        let fresh = if release {
            self.held_pointer.take()
        } else {
            fresh
        };

        let mut resolved = self.pace(now, immediate, fresh, present_at, is_force_idr);
        if release {
            // Not a new picture, so it must not count as a desktop update.
            resolved.surplus = false;
            resolved.waited = resolved.frame.is_some();
        }
        if resolved.frame.is_some() {
            // Conversion reads the newest cursor position for every frame.
            self.held_pointer = None;
        }
        resolved
    }

    fn pace<F>(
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
                overwritten: false,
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
                    overwritten: false,
                },
                None => ResolvedFrame {
                    frame: waiting,
                    surplus: false,
                    waited: true,
                    overwritten: false,
                },
            };
        }

        if let Some(frame) = fresh {
            let offer_at = clamp_present_at(now, present_at, self.sampler.period());
            if is_force_idr(&frame) || self.sampler.offer(offer_at) {
                let overwritten = self.waiting.take().is_some();
                ResolvedFrame {
                    frame: Some(frame),
                    surplus: false,
                    waited: false,
                    overwritten,
                }
            } else {
                let overwritten = self.waiting.replace(frame).is_some();
                ResolvedFrame {
                    frame: None,
                    surplus: true,
                    waited: false,
                    overwritten,
                }
            }
        } else {
            ResolvedFrame {
                frame: None,
                surplus: false,
                waited: false,
                overwritten: false,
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
/// due slot. Never called on the idle/event-driven path, and never falls back
/// to a coarse 15.6 ms timer or `std::thread::sleep`.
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
            .ok()
        };
        Self { handle }
    }

    pub fn is_high_resolution(&self) -> bool {
        self.handle.is_some()
    }

    pub fn sleep_for(&self, wait: Duration) {
        if wait.is_zero() {
            return;
        }
        let Some(handle) = self.handle else {
            return;
        };
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject, INFINITE};
        // Negative relative time in 100-nanosecond intervals.
        let ticks_100ns = (wait.as_nanos().div_ceil(100) as i64).max(1);
        let due_time = -ticks_100ns;
        let ok = unsafe { SetWaitableTimer(handle, &due_time, 0, None, None, false) }.is_ok();
        if ok {
            unsafe {
                let _ = WaitForSingleObject(handle, INFINITE);
            }
        }
    }

    /// Sleeps until `remaining()` reaches zero or `should_stop()` becomes true.
    /// Does nothing when a high-resolution waitable timer is unavailable.
    pub fn sleep_until_due(
        &self,
        mut remaining: impl FnMut() -> Option<Duration>,
        mut should_stop: impl FnMut() -> bool,
    ) {
        if !self.is_high_resolution() {
            return;
        }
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

    struct SimStats {
        encoded: u32,
        surplus: u32,
        waited: u32,
        overwritten: u32,
        p50_age_ms: f64,
        max_gap_ms: f64,
    }

    #[derive(Clone, Copy)]
    enum PacingMode {
        Legacy,
        PacerHighRes,
        PacerFallbackNoHighRes,
    }

    fn lcg(state: &mut u64) -> f64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((*state >> 33) as f64) / ((1u64 << 31) as f64)
    }

    /// Offline replay comparing naive AcquireNextFrame(timeout), FramePacer with
    /// high-resolution wakeup, and FramePacer falling back to AcquireNextFrame
    /// timeout when no high-resolution waitable timer is available.
    fn replay(
        source_hz: f64,
        target_fps: u32,
        secs: f64,
        mode: PacingMode,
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
        pacer.set_game(true);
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
            let picked = match mode {
                PacingMode::PacerHighRes | PacingMode::PacerFallbackNoHighRes => {
                    let high_res = matches!(mode, PacingMode::PacerHighRes);
                    if high_res {
                        if let Some(wait) = pacer.wait_until_due(to_instant(now_ms)) {
                            if !wait.is_zero() {
                                // High-resolution waitable timer (~0.05-0.35 ms overshoot).
                                now_ms += wait.as_secs_f64() * 1000.0 + 0.05 + lcg(&mut rng) * 0.30;
                            }
                        }
                    }
                    let timeout = pacer.next_acquire_timeout_ms(
                        to_instant(now_ms),
                        false,
                        target_fps,
                        high_res,
                    );
                    let (after, fresh) = acquire(now_ms, timeout, &mut idx, &mut rng);
                    now_ms = after;
                    let present_at = fresh.map(|(_, v)| to_instant(v));
                    let res =
                        pacer.resolve(to_instant(now_ms), false, fresh, present_at, false, |_| {
                            false
                        });
                    surplus += u32::from(res.surplus);
                    waited += u32::from(res.waited);
                    overwritten += u32::from(res.overwritten);
                    res.frame
                }
                PacingMode::Legacy => {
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
            let cadence = Cadence::new(requested);
            assert_eq!(cadence.fps(), requested);
            let stats = replay(
                source_hz,
                cadence.fps(),
                60.0,
                PacingMode::PacerHighRes,
                5.5,
                0.0,
                0.0,
            );
            let expected = source_hz * 60.0;
            let delivered = f64::from(stats.encoded);
            let err_ratio = (delivered - expected).abs() / expected;
            assert!(
                err_ratio < 0.01,
                "source={source_hz} requested={requested}: got {delivered} vs {expected}"
            );
            assert_eq!(stats.surplus, 0);
            assert_eq!(stats.waited, 0);
            assert_eq!(stats.overwritten, 0);
            assert!(stats.p50_age_ms < 2.0, "p50_age_ms={}", stats.p50_age_ms);
        }
    }

    #[test]
    fn sixty_hz_with_encode_spikes_eliminates_waiting_overwrites_and_phase_lag() {
        let legacy = replay(60.0, 60, 120.0, PacingMode::Legacy, 11.0, 0.05, 26.0);
        let fixed = replay(60.0, 60, 120.0, PacingMode::PacerHighRes, 11.0, 0.05, 26.0);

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
            let stats = replay(
                source_hz,
                target_fps,
                60.0,
                PacingMode::PacerHighRes,
                encode_ms,
                0.0,
                0.0,
            );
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
    fn every_mode_immediately_recovers_from_encoder_overload() {
        use super::super::cadence::Cadence;
        for (mode, game) in [("office", false), ("game", true), ("media", false)] {
            let mut cadence = Cadence::new(60);
            let mut pacer = FramePacer::new(cadence.fps());
            pacer.set_game(game);
            let start = Instant::now();
            let mut now = start;
            let mut next = 0u32;
            let mut output = [0u32; 10];
            while now < start + Duration::from_secs(10) {
                // DXGI coalesces presents during the synchronous encode.
                let vsync = |n: u32| start + Duration::from_secs_f64(f64::from(n) / 60.);
                now = now.max(vsync(next));
                while vsync(next + 1) <= now {
                    next += 1;
                }
                let frame = pacer.resolve(now, false, Some(next), Some(vsync(next)), false, |_| false);
                next += 1;
                if frame.frame.is_some() {
                    cadence.sampled(now);
                    pacer.set_fps(cadence.fps());
                    let busy = if now < start + Duration::from_secs(4) { 20 } else { 13 };
                    now += Duration::from_millis(busy);
                    if let Some(count) = output.get_mut((now - start).as_secs() as usize) {
                        *count += 1;
                    }
                }
            }
            for (sec, count) in output.into_iter().enumerate() {
                let expected = if sec < 4 { 48..=51 } else { 58..=61 };
                assert!(expected.contains(&count), "{mode} second {sec}: {output:?}");
            }
        }
    }

    #[test]
    fn coarse_wakeups_keep_the_phase_at_fractional_source_ratios() {
        for (source, cap) in [(90., 75), (120., 75), (120., 90), (144., 120)] {
            let stats = replay(source, cap, 60., PacingMode::PacerFallbackNoHighRes, 4., 0., 0.);
            let rate = f64::from(stats.encoded) / 60.;
            assert!((rate / f64::from(cap) - 1.).abs() < 0.05, "{source} -> {cap}: {rate}");
        }
    }

    #[test]
    fn fallback_without_high_res_timer_uses_acquire_timeout_and_preserves_rate() {
        let mut pacer = FramePacer::new(60);
        let t0 = Instant::now();
        assert_eq!(
            pacer
                .resolve(t0, false, Some(1u32), Some(t0), false, |_| false)
                .frame,
            Some(1)
        );
        let t1 = t0 + Duration::from_millis(5);
        assert_eq!(
            pacer
                .resolve(t1, false, Some(2u32), Some(t1), false, |_| false)
                .frame,
            None
        );
        assert!(pacer.has_waiting());
        // With a high-resolution timer, caller sleeps first and polls 0 ms.
        assert_eq!(pacer.next_acquire_timeout_ms(t1, false, 60, true), 0);
        // Without a high-resolution timer, caller passes the remaining slot time
        // to AcquireNextFrame instead of sleeping on a coarse 15.6 ms timer.
        let rem_ms = pacer.next_acquire_timeout_ms(t1, false, 60, false);
        assert!((11..=12).contains(&rem_ms), "rem_ms={rem_ms}");

        // 144 Hz -> 60 fps fallback must stay near 60 fps (not drop to ~32 fps).
        let fallback = replay(
            144.0,
            60,
            30.0,
            PacingMode::PacerFallbackNoHighRes,
            8.0,
            0.0,
            0.0,
        );
        let fps = f64::from(fallback.encoded) / 30.0;
        assert!(
            (58.0..=61.0).contains(&fps),
            "fallback 144->60 fps={fps:.2} encoded={}",
            fallback.encoded
        );
    }

    #[test]
    fn game_mode_suppresses_pointer_only_during_active_rendering_and_keeps_static_cursor_live() {
        let base = Instant::now();
        // 60 fps and 81 fps games with continuous 250 Hz mouse movement under a 120 fps cap
        // must send at the game frame rate instead of climbing to 120 fps.
        for game_hz in [60.0f64, 81.0f64] {
            let mut pacer = FramePacer::<u32>::new(120);
            pacer.set_game(true);
            let secs = 10.0f64;
            let game_step_ms = 1000.0 / game_hz;
            let mouse_step_ms = 4.0; // 250 Hz pointer-only DXGI events
            let mut next_game_ms = 0.0f64;
            let mut next_mouse_ms = 1.0f64;
            let mut encoded_real = 0u32;
            let mut encoded_pointer = 0u32;
            let mut seq = 0u32;

            while next_game_ms.min(next_mouse_ms) < secs * 1000.0 {
                let is_game = next_game_ms <= next_mouse_ms;
                let t_ms = if is_game {
                    let t = next_game_ms;
                    next_game_ms += game_step_ms;
                    t
                } else {
                    let t = next_mouse_ms;
                    next_mouse_ms += mouse_step_ms;
                    t
                };
                let now = base + Duration::from_secs_f64(t_ms / 1000.0);
                seq += 1;
                let res = pacer.resolve(
                    now,
                    false,
                    Some(seq),
                    is_game.then_some(now),
                    !is_game,
                    |_| false,
                );
                if res.frame.is_some() {
                    if is_game {
                        encoded_real += 1;
                    } else {
                        encoded_pointer += 1;
                    }
                }
            }
            let total_fps = f64::from(encoded_real + encoded_pointer) / secs;
            assert_eq!(
                encoded_pointer, 0,
                "game_hz={game_hz}: expected 0 pointer-only encodes during active game"
            );
            assert!(
                (total_fps - game_hz).abs() / game_hz < 0.02,
                "game_hz={game_hz}: total_fps={total_fps:.2}"
            );
        }

        // Once the screen stops updating (>33 ms since last real frame), pointer-only
        // movement must emit promptly so menus/static scenes remain responsive.
        let mut pacer = FramePacer::<u32>::new(120);
        pacer.set_game(true);
        let t0 = Instant::now();
        assert_eq!(
            pacer
                .resolve(t0, false, Some(1), Some(t0), false, |_| false)
                .frame,
            Some(1)
        );
        // Mouse move 10 ms after real frame is suppressed.
        let t_active = t0 + Duration::from_millis(10);
        assert_eq!(
            pacer
                .resolve(t_active, false, Some(2), None, true, |_| false)
                .frame,
            None
        );
        // Mouse move 40 ms after last real frame (static picture) is emitted.
        let t_static = t0 + Duration::from_millis(40);
        assert_eq!(
            pacer
                .resolve(t_static, false, Some(3), None, true, |_| false)
                .frame,
            Some(3)
        );

        // In Office/Media mode (game = false), pointer-only updates are never suppressed.
        pacer.set_game(false);
        let t_office = t_static + Duration::from_millis(20);
        assert_eq!(
            pacer
                .resolve(t_office, false, Some(4), Some(t_office), false, |_| false)
                .frame,
            Some(4)
        );
        let t_office_mouse = t_office + Duration::from_millis(10);
        assert_eq!(
            pacer
                .resolve(t_office_mouse, false, Some(5), None, true, |_| false)
                .frame,
            Some(5)
        );
    }

    #[test]
    fn last_pointer_position_is_sent_once_after_the_picture_stops() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let game = || {
            let mut pacer = FramePacer::<u32>::new(120);
            pacer.set_game(true);
            let first = pacer.resolve(at(0), false, Some(1), Some(at(0)), false, |_| false);
            assert_eq!(first.frame, Some(1));
            for (ms, id) in [(10, 2), (20, 3)] {
                let held = pacer.resolve(at(ms), false, Some(id), None, true, |_| false);
                assert_eq!((held.frame, held.surplus), (None, false));
            }
            pacer
        };

        // The pointer stops inside the window and the picture never changes
        // again. Its last position goes out once, when the window ends.
        let mut pacer = game();
        assert_eq!(
            pacer
                .resolve(at(33), false, None, None, false, |_| false)
                .frame,
            None
        );
        let last = pacer.resolve(at(34), false, None, None, false, |_| false);
        assert_eq!(
            (last.frame, last.waited, last.surplus),
            (Some(3), true, false)
        );
        for step in 0..100 {
            let idle = pacer.resolve(at(42 + step * 8), false, None, None, false, |_| false);
            assert_eq!(idle.frame, None);
        }

        // A new game frame inside the window already shows that position.
        let mut pacer = game();
        let next = pacer.resolve(at(25), false, Some(4), Some(at(25)), false, |_| false);
        assert_eq!(next.frame, Some(4));
        for step in 0..100 {
            let idle = pacer.resolve(at(33 + step * 8), false, None, None, false, |_| false);
            assert_eq!(idle.frame, None);
        }

        // So does a pointer move after the window, and a forced repair.
        let mut pacer = game();
        let moved = pacer.resolve(at(40), false, Some(5), None, true, |_| false);
        assert_eq!(moved.frame, Some(5));
        assert_eq!(
            pacer
                .resolve(at(80), false, None, None, false, |_| false)
                .frame,
            None
        );
        let mut pacer = game();
        let repair = pacer.resolve(at(22), true, None, None, false, |_| false);
        assert_eq!(repair.frame, Some(3));
        assert_eq!(
            pacer
                .resolve(at(80), false, None, None, false, |_| false)
                .frame,
            None
        );

        // A masked or changed desktop discards it.
        let mut pacer = game();
        pacer.clear_waiting();
        assert_eq!(
            pacer
                .resolve(at(40), false, None, None, false, |_| false)
                .frame,
            None
        );

        // At a target slower than the window it waits for its slot, unlike a
        // desktop update, and is still sent once.
        let mut pacer = FramePacer::<u32>::new(15);
        pacer.set_game(true);
        assert!(pacer
            .resolve(at(0), false, Some(1), Some(at(0)), false, |_| false)
            .frame
            .is_some());
        assert_eq!(
            pacer
                .resolve(at(20), false, Some(2), None, true, |_| false)
                .frame,
            None
        );
        let parked = pacer.resolve(at(40), false, None, None, false, |_| false);
        assert_eq!((parked.frame, parked.surplus), (None, false));
        assert!(pacer.has_waiting());
        assert_eq!(
            pacer
                .resolve(at(67), false, None, None, false, |_| false)
                .frame,
            Some(2)
        );
        assert_eq!(
            pacer
                .resolve(at(200), false, None, None, false, |_| false)
                .frame,
            None
        );
    }

    #[test]
    fn static_screen_emits_no_duplicates_and_resumes_immediately() {
        let mut pacer = FramePacer::new(120);
        let t0 = Instant::now();
        let first = pacer.resolve(t0, false, Some(1u32), Some(t0), false, |_| false);
        assert_eq!(first.frame, Some(1));
        assert!(!pacer.has_waiting());

        // 5 seconds of idle timeouts emit zero duplicate frames.
        for step in 1..=200 {
            let now = t0 + Duration::from_millis(step * 25);
            assert_eq!(pacer.next_acquire_timeout_ms(now, false, 120, true), 8);
            let idle = pacer.resolve(now, false, None, None, false, |_| false);
            assert_eq!(idle.frame, None);
            assert!(!idle.waited);
        }

        // First motion frame after silence is accepted immediately.
        let resume = t0 + Duration::from_secs(5) + Duration::from_millis(7);
        let next = pacer.resolve(resume, false, Some(2u32), Some(resume), false, |_| false);
        assert_eq!(next.frame, Some(2));
        assert!(!next.surplus);
    }

    #[test]
    fn protected_or_desktop_change_discards_parked_frame_and_due_wakeup_picks_fresher() {
        let mut pacer = FramePacer::new(60);
        let t0 = Instant::now();
        assert_eq!(
            pacer
                .resolve(t0, false, Some(1u32), Some(t0), false, |_| false)
                .frame,
            Some(1)
        );

        // Early frame at +5 ms is parked.
        let t1 = t0 + Duration::from_millis(5);
        let parked = pacer.resolve(t1, false, Some(2u32), Some(t1), false, |_| false);
        assert_eq!(parked.frame, None);
        assert!(parked.surplus);
        assert!(!parked.overwritten);
        assert!(pacer.has_waiting());
        assert_eq!(pacer.next_acquire_timeout_ms(t1, false, 60, true), 0);

        // A second surplus frame before due legitimately reports overwritten = true.
        let t1b = t0 + Duration::from_millis(8);
        let replaced = pacer.resolve(t1b, false, Some(20u32), Some(t1b), false, |_| false);
        assert_eq!(replaced.frame, None);
        assert!(replaced.surplus);
        assert!(replaced.overwritten);

        // Clearing waiting on desktop/mask change discards the parked frame completely.
        pacer.clear_waiting();
        assert!(!pacer.has_waiting());
        assert!(pacer
            .wait_until_due(t0 + Duration::from_millis(17))
            .is_none());
        let after_clear = pacer.resolve(
            t0 + Duration::from_millis(17),
            false,
            None,
            None,
            false,
            |_| false,
        );
        assert_eq!(after_clear.frame, None);

        // Park again and verify due wakeup prefers a fresher poll(0) image if available,
        // or emits the parked image if poll(0) returns None.
        let t2 = t0 + Duration::from_millis(20);
        assert_eq!(
            pacer
                .resolve(t2, false, Some(3u32), Some(t2), false, |_| false)
                .frame,
            Some(3)
        );
        let t3 = t2 + Duration::from_millis(6);
        assert_eq!(
            pacer
                .resolve(t3, false, Some(4u32), Some(t3), false, |_| false)
                .frame,
            None
        );
        let due = t2 + Duration::from_millis(17);
        let emitted = pacer.resolve(due, false, None, None, false, |_| false);
        assert_eq!(emitted.frame, Some(4));
        assert!(emitted.waited);

        let t4 = due + Duration::from_millis(5);
        assert_eq!(
            pacer
                .resolve(t4, false, Some(5u32), Some(t4), false, |_| false)
                .frame,
            None
        );
        let due2 = due + Duration::from_millis(17);
        let fresher = pacer.resolve(
            due2,
            false,
            Some(6u32),
            Some(due2 - Duration::from_millis(1)),
            false,
            |_| false,
        );
        assert_eq!(fresher.frame, Some(6));
        assert!(!fresher.waited);
        assert!(!pacer.has_waiting());
    }

    #[test]
    fn a_released_send_slot_consumes_the_latest_image_without_a_full_period_wait() {
        let mut p = FramePacer::new(30);
        let t = Instant::now();
        let ms = Duration::from_millis;
        let resolve = |p: &mut FramePacer<u32>, dt, image, immediate| {
            p.resolve(t + ms(dt), immediate, image, None, false, |_| false).frame
        };
        assert_eq!(resolve(&mut p, 0, Some(1), false), Some(1));
        p.pressure_skip();
        assert!(!p.release_pressure(true));
        assert_eq!(resolve(&mut p, 8, Some(2), false), None);
        assert!(p.next_acquire_timeout_ms(t + ms(9), false, 30, true) <= 2);
        let resume = p.release_pressure(false);
        assert_eq!(resolve(&mut p, 10, Some(3), resume), Some(3));
        assert!(!p.has_waiting());
        assert!(!p.release_pressure(false));
        assert_eq!(resolve(&mut p, 16, Some(4), false), None);
        p.pressure_skip();
        p.clear_waiting();
        assert!(!p.release_pressure(false));
    }

    #[test]
    fn immediate_repair_preempts_waiting_frame_and_resets_slot() {
        let mut pacer = FramePacer::new(60);
        let t0 = Instant::now();
        assert_eq!(
            pacer
                .resolve(t0, false, Some(1u32), Some(t0), false, |_| false)
                .frame,
            Some(1)
        );
        let t1 = t0 + Duration::from_millis(5);
        assert_eq!(
            pacer
                .resolve(t1, false, Some(2u32), Some(t1), false, |_| false)
                .frame,
            None
        );
        assert!(pacer.has_waiting());

        let repair_t = t0 + Duration::from_millis(7);
        let repaired = pacer.resolve(repair_t, true, None, None, false, |_| false);
        assert_eq!(repaired.frame, Some(2));
        assert!(!pacer.has_waiting());
        assert_eq!(
            pacer
                .resolve(
                    t0 + Duration::from_millis(17),
                    false,
                    None,
                    None,
                    false,
                    |_| false
                )
                .frame,
            None
        );
    }
}
