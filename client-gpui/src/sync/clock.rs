use parking_lot::Mutex;

/// Bias applied to all unwrapped 64-bit Host QPC timestamps so every valid timestamp is `>= 2^32`.
/// This guarantees `0` is unambiguously reserved for "unknown / missing timestamp" even when the
/// raw 32-bit Host QPC counter crosses `0x0000_0000` every ~71.58 minutes.
pub const UNWRAPPED_QPC_BASE: u64 = 1u64 << 32;

/// Reject a zero raw timestamp as unknown (e.g. MFT `GetSampleTime()` failure) whenever the active
/// timeline is more than 2 seconds away from the 32-bit wrap boundary.
const ZERO_WRAP_GUARD_US: i64 = 2_000_000;

/// Maximum forward jump accepted as continuous progression (60 seconds).
/// Larger jumps indicate a Host capture restart or long sleep and re-anchor cleanly.
const MAX_CONTINUOUS_FORWARD_US: i64 = 60_000_000;

/// Maximum backward skew accepted as cross-stream / out-of-order lag (10 seconds).
const MAX_BACKWARD_SKEW_US: i64 = 10_000_000;

#[derive(Debug, Default)]
struct UnwrapperState {
    /// Latest unwrapped 64-bit Host QPC microsecond timestamp (always >= `UNWRAPPED_QPC_BASE` when `Some`).
    latest: Option<u64>,
    /// Counts how many times a discontinuity/re-anchor occurred.
    discontinuities: u64,
    /// Counts how many wraparound crossings occurred.
    wrap_count: u64,
}

/// Thread-safe 32-bit -> 64-bit Host QPC microsecond unwrapper shared between the video uni-stream
/// receiver and the audio datagram receiver on the same Host connection.
///
/// Sharing one unwrapper across both streams guarantees that when the Host's low-32-bit QPC counter
/// wraps around `0xFFFF_FFFF -> 0x0000_0000` (~71.58 min), audio and video stay locked to the exact
/// same 64-bit epoch even if one stream arrives slightly before and the other slightly after wrap.
#[derive(Debug, Default)]
pub struct SharedQpcUnwrapper {
    inner: Mutex<UnwrapperState>,
}

impl SharedQpcUnwrapper {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the unwrapper (call on reconnect or session teardown).
    pub fn reset(&self) {
        let mut g = self.inner.lock();
        g.latest = None;
        g.discontinuities = 0;
        g.wrap_count = 0;
    }

    pub fn wrap_count(&self) -> u64 {
        self.inner.lock().wrap_count
    }

    pub fn discontinuities(&self) -> u64 {
        self.inner.lock().discontinuities
    }

    /// Unwraps a 32-bit Host QPC microsecond timestamp into the shared monotonic 64-bit timeline.
    ///
    /// Returns `None` when `raw_ts_us` is an invalid zero sentinel (e.g. MFT encoder missing sample
    /// time) or an implausible extreme backward outlier.
    pub fn unwrap(&self, raw_ts_us: u32) -> Option<u64> {
        let mut g = self.inner.lock();
        let Some(prev) = g.latest else {
            if raw_ts_us == 0 {
                // Do not bootstrap the shared clock on a zero sentinel.
                return None;
            }
            let init = UNWRAPPED_QPC_BASE + u64::from(raw_ts_us);
            g.latest = Some(init);
            return Some(init);
        };

        let prev_low = prev as u32;
        // Signed 32-bit modular delta covers +/- ~35.79 minutes cleanly across 0xFFFF_FFFF -> 0.
        let delta = raw_ts_us.wrapping_sub(prev_low) as i32 as i64;

        // Guard against MFT `0` ("unknown") corrupting the timeline when far from wrap boundary.
        if raw_ts_us == 0 && delta.abs() > ZERO_WRAP_GUARD_US {
            return None;
        }

        if delta >= 0 {
            if delta > MAX_CONTINUOUS_FORWARD_US {
                // Long pause / sleep / counter jump: re-anchor cleanly onto a higher epoch.
                g.discontinuities = g.discontinuities.saturating_add(1);
                let next = prev.saturating_add(delta as u64);
                g.latest = Some(next);
                return Some(next);
            }
            let next = prev.wrapping_add(delta as u64);
            if (next >> 32) > (prev >> 32) {
                g.wrap_count = g.wrap_count.saturating_add(1);
            }
            g.latest = Some(next);
            Some(next)
        } else {
            // Backward delta: normal cross-stream skew (e.g. audio vs video) or slightly reordered packet.
            let back = (-delta) as u64;
            if -delta > MAX_BACKWARD_SKEW_US {
                return None;
            }
            // Do not move `g.latest` backward; return the exact aligned 64-bit timestamp.
            prev.checked_sub(back).filter(|&v| v >= UNWRAPPED_QPC_BASE / 2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_32bit_wraparound_across_interleaved_audio_and_video() {
        let u = SharedQpcUnwrapper::new();
        let a1 = u.unwrap(0xFFFF_FE00).unwrap();
        // Video crosses 0x0000_0000 first
        let v1 = u.unwrap(0x0000_0400).unwrap();
        assert_eq!(v1 - a1, 0x600);
        assert_eq!(u.wrap_count(), 1);

        // Slightly delayed audio packet from right BEFORE wraparound arrives AFTER v1
        let a2 = u.unwrap(0xFFFF_FF00).unwrap();
        assert_eq!(a2 - a1, 0x100);
        assert_eq!(v1 - a2, 0x500);

        // Exact zero right at wrap boundary is accepted as valid
        let a_zero = u.unwrap(0).unwrap();
        assert_eq!(a_zero - a1, 0x200);
    }

    #[test]
    fn rejects_zero_sentinel_far_from_wrap_boundary() {
        let u = SharedQpcUnwrapper::new();
        assert_eq!(u.unwrap(0), None);
        let t1 = u.unwrap(50_000_000).unwrap(); // 50s
        assert_eq!(u.unwrap(0), None); // MFT missing sample time rejected
        let t2 = u.unwrap(50_016_667).unwrap();
        assert_eq!(t2 - t1, 16_667);
    }

    #[test]
    fn handles_multi_hour_continuous_wraparounds() {
        let u = SharedQpcUnwrapper::new();
        let step = 5_000u32; // 5ms audio cadence
        let mut raw = 0xFFFF_0000u32;
        let start = u.unwrap(raw).unwrap();
        let mut expected = start;
        // Simulate 3 full wrap cycles (not every 5ms, use 10s steps over 4 hours)
        for _ in 0..1440 {
            raw = raw.wrapping_add(10_000_000);
            expected += 10_000_000;
            let got = u.unwrap(raw).unwrap();
            assert_eq!(got, expected);
        }
        assert!(u.wrap_count() >= 3);
        let _ = step;
    }
}
