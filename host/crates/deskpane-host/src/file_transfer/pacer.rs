//! Video-aware dynamic traffic pacer for file transfers.
//!
//! Ensures control and video (IDR keyframes > normal deltas) always take priority
//! over bulk file transfer chunks. File chunks stay strictly bounded and scale
//! both chunk size and send rate down when video queueing delay rises or a keyframe
//! is in flight, then recover smoothly via AIMD once video drains.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_protocol::FILE_TRANSFER_MAX_CHUNK_BYTES;

pub const MIN_PACED_CHUNK_BYTES: usize = 8 * 1024;
pub const MAX_PACED_CHUNK_BYTES: usize = FILE_TRANSFER_MAX_CHUNK_BYTES;

/// Ceiling when no video stream is active (64 MiB/s).
pub const IDLE_MAX_RATE_BYTES_PER_SEC: u64 = 64 * 1024 * 1024;
/// Baseline ceiling while an active video stream runs with healthy queue delay (8 MiB/s).
pub const VIDEO_HEALTHY_MAX_RATE_BYTES_PER_SEC: u64 = 8 * 1024 * 1024;
/// Minimum progress floor under severe congestion (64 KiB/s) so transfers never livelock.
pub const SEVERE_FLOOR_RATE_BYTES_PER_SEC: u64 = 64 * 1024;

pub const LOW_VIDEO_QUEUE_DELAY_US: u64 = 8_000; // 8 ms
pub const MODERATE_VIDEO_QUEUE_DELAY_US: u64 = 20_000; // 20 ms
pub const SEVERE_VIDEO_QUEUE_DELAY_US: u64 = 40_000; // 40 ms

const STALE_PRESSURE_MS: u64 = 2_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoPressureSnapshot {
    pub video_active: bool,
    pub keyframe_in_flight: bool,
    pub queue_delay_us: u64,
    pub in_flight_bytes: u64,
    pub congestion_events: u64,
    pub updated_age_ms: u64,
}

struct PressureInner {
    origin: Instant,
    video_active: AtomicBool,
    keyframe_in_flight: AtomicBool,
    queue_delay_us: AtomicU64,
    in_flight_bytes: AtomicU64,
    congestion_events: AtomicU64,
    last_update_ms: AtomicU64,
}

/// Lock-free cross-session video queue latency monitor shared between the active
/// video stream and concurrent file transfer sessions.
#[derive(Clone)]
pub struct VideoQueuePressure {
    inner: Arc<PressureInner>,
}

impl Default for VideoQueuePressure {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoQueuePressure {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(PressureInner {
                origin: Instant::now(),
                video_active: AtomicBool::new(false),
                keyframe_in_flight: AtomicBool::new(false),
                queue_delay_us: AtomicU64::new(0),
                in_flight_bytes: AtomicU64::new(0),
                congestion_events: AtomicU64::new(0),
                last_update_ms: AtomicU64::new(0),
            }),
        }
    }

    fn now_ms(&self) -> u64 {
        self.inner.origin.elapsed().as_millis() as u64
    }

    /// Records the latest video frame queueing delay and in-flight state.
    /// Uses relaxed/release atomics so the video hot path never contends on a lock.
    pub fn record_video_sample(
        &self,
        queue_delay_us: u64,
        in_flight_bytes: u64,
        keyframe_in_flight: bool,
    ) {
        self.inner
            .queue_delay_us
            .store(queue_delay_us, Ordering::Relaxed);
        self.inner
            .in_flight_bytes
            .store(in_flight_bytes, Ordering::Relaxed);
        self.inner
            .keyframe_in_flight
            .store(keyframe_in_flight, Ordering::Relaxed);
        self.inner
            .last_update_ms
            .store(self.now_ms(), Ordering::Relaxed);
        self.inner.video_active.store(true, Ordering::Release);
    }

    /// Signals a video congestion or expiry event so file transfers back off immediately.
    pub fn record_video_congestion(&self) {
        self.inner.congestion_events.fetch_add(1, Ordering::Relaxed);
        self.inner
            .last_update_ms
            .store(self.now_ms(), Ordering::Relaxed);
        self.inner.video_active.store(true, Ordering::Release);
    }

    /// Clears active video pressure when streaming stops.
    pub fn set_video_inactive(&self) {
        self.inner.video_active.store(false, Ordering::Release);
        self.inner
            .keyframe_in_flight
            .store(false, Ordering::Relaxed);
        self.inner.queue_delay_us.store(0, Ordering::Relaxed);
        self.inner.in_flight_bytes.store(0, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> VideoPressureSnapshot {
        let active = self.inner.video_active.load(Ordering::Acquire);
        let now = self.now_ms();
        let last = self.inner.last_update_ms.load(Ordering::Relaxed);
        let age = now.saturating_sub(last);
        if !active || age > STALE_PRESSURE_MS {
            return VideoPressureSnapshot {
                video_active: false,
                keyframe_in_flight: false,
                queue_delay_us: 0,
                in_flight_bytes: 0,
                congestion_events: self.inner.congestion_events.load(Ordering::Relaxed),
                updated_age_ms: age,
            };
        }
        VideoPressureSnapshot {
            video_active: true,
            keyframe_in_flight: self.inner.keyframe_in_flight.load(Ordering::Relaxed),
            queue_delay_us: self.inner.queue_delay_us.load(Ordering::Relaxed),
            in_flight_bytes: self.inner.in_flight_bytes.load(Ordering::Relaxed),
            congestion_events: self.inner.congestion_events.load(Ordering::Relaxed),
            updated_age_ms: age,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacingDecision {
    pub chunk_bytes: usize,
    pub rate_bytes_per_sec: u64,
    pub yield_before_send: Duration,
}

/// Per-transfer AIMD pacer driven by `VideoPressureSnapshot`.
#[derive(Debug, Clone)]
pub struct FileTrafficPacer {
    current_rate_bps: u64,
    last_congestion_events: u64,
}

impl Default for FileTrafficPacer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileTrafficPacer {
    pub fn new() -> Self {
        Self {
            current_rate_bps: IDLE_MAX_RATE_BYTES_PER_SEC,
            last_congestion_events: 0,
        }
    }

    pub fn current_rate_bytes_per_sec(&self) -> u64 {
        self.current_rate_bps
    }

    /// Computes bounded chunk size, target rate, and optional pre-send yield from current video state.
    pub fn next_step(&mut self, pressure: VideoPressureSnapshot) -> PacingDecision {
        let saw_congestion = pressure.congestion_events > self.last_congestion_events;
        self.last_congestion_events = pressure.congestion_events;

        if !pressure.video_active {
            // No active video stream: recover rapidly to full bounded throughput.
            self.current_rate_bps = self
                .current_rate_bps
                .saturating_add(4 * 1024 * 1024)
                .min(IDLE_MAX_RATE_BYTES_PER_SEC);
            return PacingDecision {
                chunk_bytes: MAX_PACED_CHUNK_BYTES,
                rate_bytes_per_sec: self.current_rate_bps,
                yield_before_send: Duration::ZERO,
            };
        }

        // Video is active: keep ceiling conservative so bulk file transfers never starve frames.
        self.current_rate_bps = self
            .current_rate_bps
            .min(VIDEO_HEALTHY_MAX_RATE_BYTES_PER_SEC);

        if pressure.keyframe_in_flight {
            self.current_rate_bps =
                (self.current_rate_bps / 2).max(SEVERE_FLOOR_RATE_BYTES_PER_SEC);
            return PacingDecision {
                chunk_bytes: MIN_PACED_CHUNK_BYTES,
                rate_bytes_per_sec: self.current_rate_bps,
                yield_before_send: Duration::from_millis(25),
            };
        }

        if saw_congestion || pressure.queue_delay_us >= SEVERE_VIDEO_QUEUE_DELAY_US {
            self.current_rate_bps =
                (self.current_rate_bps / 2).max(SEVERE_FLOOR_RATE_BYTES_PER_SEC);
            return PacingDecision {
                chunk_bytes: MIN_PACED_CHUNK_BYTES,
                rate_bytes_per_sec: self.current_rate_bps,
                yield_before_send: Duration::from_millis(30),
            };
        }

        if pressure.queue_delay_us >= MODERATE_VIDEO_QUEUE_DELAY_US
            || pressure.in_flight_bytes >= 512 * 1024
        {
            self.current_rate_bps = (self.current_rate_bps * 3 / 4).max(256 * 1024);
            return PacingDecision {
                chunk_bytes: 16 * 1024,
                rate_bytes_per_sec: self.current_rate_bps,
                yield_before_send: Duration::from_millis(10),
            };
        }

        if pressure.queue_delay_us >= LOW_VIDEO_QUEUE_DELAY_US {
            self.current_rate_bps = (self.current_rate_bps * 7 / 8).max(1024 * 1024);
            return PacingDecision {
                chunk_bytes: 24 * 1024,
                rate_bytes_per_sec: self.current_rate_bps,
                yield_before_send: Duration::from_millis(2),
            };
        }

        // Healthy active video (< 8 ms queue delay): smooth additive increase.
        self.current_rate_bps = self
            .current_rate_bps
            .saturating_add(256 * 1024)
            .min(VIDEO_HEALTHY_MAX_RATE_BYTES_PER_SEC);
        PacingDecision {
            chunk_bytes: 32 * 1024,
            rate_bytes_per_sec: self.current_rate_bps,
            yield_before_send: Duration::ZERO,
        }
    }

    /// Computes pacing sleep duration after transmitting `bytes` at `decision.rate_bytes_per_sec`.
    pub fn delay_for_sent_bytes(bytes: usize, decision: &PacingDecision) -> Duration {
        if bytes == 0 || decision.rate_bytes_per_sec == 0 {
            return Duration::ZERO;
        }
        let secs = bytes as f64 / decision.rate_bytes_per_sec as f64;
        Duration::from_secs_f64(secs.min(1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacer_throttles_on_video_delay_and_keyframes_then_recovers() {
        let mut pacer = FileTrafficPacer::new();

        // Idle (no video): full chunk size, no yield.
        let idle = pacer.next_step(VideoPressureSnapshot::default());
        assert_eq!(idle.chunk_bytes, MAX_PACED_CHUNK_BYTES);
        assert_eq!(idle.yield_before_send, Duration::ZERO);
        assert_eq!(idle.rate_bytes_per_sec, IDLE_MAX_RATE_BYTES_PER_SEC);

        // Video starts healthy: bounded to video-safe rate and 32 KiB chunks.
        let healthy = pacer.next_step(VideoPressureSnapshot {
            video_active: true,
            queue_delay_us: 3_000,
            ..Default::default()
        });
        assert_eq!(healthy.chunk_bytes, 32 * 1024);
        assert!(healthy.rate_bytes_per_sec <= VIDEO_HEALTHY_MAX_RATE_BYTES_PER_SEC);

        // Keyframe in flight: yields and cuts chunk size to 8 KiB.
        let keyframe = pacer.next_step(VideoPressureSnapshot {
            video_active: true,
            keyframe_in_flight: true,
            queue_delay_us: 5_000,
            ..Default::default()
        });
        assert_eq!(keyframe.chunk_bytes, MIN_PACED_CHUNK_BYTES);
        assert!(keyframe.yield_before_send >= Duration::from_millis(20));
        assert!(keyframe.rate_bytes_per_sec < healthy.rate_bytes_per_sec);

        // Severe video queueing delay: continues multiplicative backoff down to floor.
        let mut rate = keyframe.rate_bytes_per_sec;
        for _ in 0..8 {
            let d = pacer.next_step(VideoPressureSnapshot {
                video_active: true,
                queue_delay_us: 50_000,
                ..Default::default()
            });
            assert_eq!(d.chunk_bytes, MIN_PACED_CHUNK_BYTES);
            assert!(d.rate_bytes_per_sec <= rate);
            assert!(d.rate_bytes_per_sec >= SEVERE_FLOOR_RATE_BYTES_PER_SEC);
            rate = d.rate_bytes_per_sec;
        }
        assert_eq!(rate, SEVERE_FLOOR_RATE_BYTES_PER_SEC);

        // Recovery when video drains.
        let recovered = pacer.next_step(VideoPressureSnapshot {
            video_active: true,
            queue_delay_us: 2_000,
            ..Default::default()
        });
        assert!(recovered.rate_bytes_per_sec > SEVERE_FLOOR_RATE_BYTES_PER_SEC);
        assert_eq!(recovered.chunk_bytes, 32 * 1024);
    }

    #[test]
    fn pressure_monitor_publishes_and_clears_lock_free() {
        let pressure = VideoQueuePressure::new();
        assert!(!pressure.snapshot().video_active);

        pressure.record_video_sample(25_000, 120_000, true);
        let snap = pressure.snapshot();
        assert!(snap.video_active);
        assert!(snap.keyframe_in_flight);
        assert_eq!(snap.queue_delay_us, 25_000);
        assert_eq!(snap.in_flight_bytes, 120_000);

        pressure.record_video_congestion();
        assert_eq!(pressure.snapshot().congestion_events, 1);

        pressure.set_video_inactive();
        assert!(!pressure.snapshot().video_active);
    }
}
