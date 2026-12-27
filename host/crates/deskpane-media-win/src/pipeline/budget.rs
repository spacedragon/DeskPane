use super::{key_limit, quality::Quality, RecoveryControl, StreamPipelineEvent};
use crate::{encode::Recovery, EncodedVideoFrame};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Charge actual bytes, including output from a driver that accepts a
/// reconfiguration without changing its bitstream. Never drop a reference
/// after encoding to enforce the average. Repairs bypass the input gate.
pub struct Budget {
    due: Instant,
    credit: Duration,
    last_charge: Instant,
    since: Instant,
    bytes: u64,
    frames: u64,
    charge_seed: bool,
    period: Duration,
    pub(super) target: u32,
}

impl Budget {
    pub fn new(now: Instant, fps: u32, target: u32) -> Self {
        Self {
            due: now,
            credit: Duration::ZERO,
            last_charge: now,
            since: now,
            bytes: 0,
            frames: 0,
            charge_seed: false,
            period: Duration::from_secs_f64(1. / f64::from(fps.max(1))),
            target: target.max(1),
        }
    }

    /// Debt is time on the wire and stays valid. Samples observed at the old
    /// rate do not.
    pub fn set_fps(&mut self, now: Instant, fps: u32) {
        self.credit = Duration::ZERO;
        self.period = Duration::from_secs_f64(1. / f64::from(fps.max(1)));
        self.change(now, self.target);
    }

    pub fn target_bps(&self) -> u32 {
        self.target
    }

    pub fn change(&mut self, now: Instant, target: u32) {
        let target = target.max(1);
        // Outstanding debt is in bits. Reprice it at the new target so a
        // rate increase immediately releases obsolete waiting time.
        let debt = self.due.saturating_duration_since(now);
        self.due = now + debt.mul_f64(f64::from(self.target) / f64::from(target));
        if self.target != target {
            self.credit = Duration::ZERO;
        }
        self.target = target;
        self.since = now;
        self.bytes = 0;
        self.frames = 0;
    }

    /// A frame's worth of outstanding bytes is an early signal to compress
    /// harder. Allow two further frames of jitter before refusing input.
    pub fn under_pressure(&self, now: Instant) -> bool {
        self.due > now + self.period
    }

    pub fn blocked(&self, now: Instant) -> bool {
        self.due > now + (self.period * 3).min(Duration::from_millis(50)).max(self.period)
    }

    pub fn record(&mut self, now: Instant, frame: &EncodedVideoFrame) -> Option<u64> {
        if frame.is_idr || matches!(frame.recovery, Recovery::Ltr(_)) {
            return None;
        }
        self.charge(now, frame.annex_b.len())
    }

    pub(super) fn charge_next_key(&mut self) {
        self.charge_seed = true;
    }

    /// Preflight only frames that cannot fit even an empty maximum flight
    /// window. Once handed to the sender, never refund a sample on timeout,
    /// cancellation or partial write. A cut must reseed the reference chain.
    pub fn stream_event(
        &mut self,
        now: Instant,
        frame: EncodedVideoFrame,
        ctrl: &RecoveryControl,
        quality: &mut Quality,
    ) -> StreamPipelineEvent {
        let bytes = frame.annex_b.len();
        let limit = ctrl.game_delta_limit.load(Ordering::Acquire) as usize;
        let key = frame.is_idr || matches!(frame.recovery, Recovery::Ltr(_));
        // Only previously unused budget can pay for an exceptional frame.
        // Do not turn a large admission into a long pause on the next input.
        let ordinary = (self.target / 80).max(1_048_576) as usize;
        let mut limit = limit;
        if limit == 0 || key || self.target < 20_000_000 {
            self.credit = Duration::ZERO;
        } else {
            if now.saturating_duration_since(self.last_charge) > self.period * 4 {
                self.credit = Duration::ZERO;
            } else {
                self.credit = (self.credit + now.saturating_duration_since(self.due).min(self.period))
                    .min(Duration::from_millis(200));
            }
            let available = (self.credit + self.period * 3).saturating_sub(self.due.saturating_duration_since(now));
            let affordable = (available.as_secs_f64() * f64::from(self.target) / 8.) as usize;
            limit = limit.min(ordinary.max(affordable));
            if bytes <= limit && bytes > 1_048_560 {
                let cost = Duration::from_secs_f64(bytes as f64 * 8. / f64::from(self.target));
                let paid = self.credit.min(cost.saturating_sub(self.period));
                self.credit -= paid;
                self.due = self.due.max(now) + (cost - paid);
                if let Some(normalized) = self.observe_bytes(now, bytes) {
                    quality.observe(normalized);
                }
                self.last_charge = now;
                return StreamPipelineEvent::Frame(frame);
            }
        }
        if !key && limit != 0 && bytes > limit {
            self.charge_next_key();
            return StreamPipelineEvent::OversizeDelta {
                bytes, limit, capture_ts_us: frame.capture_ts_us,
                marked_ltr: matches!(frame.recovery, Recovery::Mark(_)),
            };
        }
        // A forced key may bypass admission, but still occupies the link.
        // Count once, even if a cold switch and a scene cut coincide.
        if (self.charge_seed && frame.is_idr || limit != 0 && key) && bytes <= key_limit(self.target) {
            self.charge_bytes(now, bytes);
            if frame.is_idr {
                self.charge_seed = false;
            }
        }
        if let Some(normalized) = self.record(now, &frame) {
            quality.observe(normalized);
        }
        StreamPipelineEvent::Frame(frame)
    }

    // A planned rate switch is not an emergency repair. Debit its seed IDR
    // against the next admissions, but keep it out of normalized delta size.
    pub fn charge_bytes(&mut self, now: Instant, bytes: usize) {
        let cost = Duration::from_secs_f64(bytes as f64 * 8. / f64::from(self.target));
        self.last_charge = now;
        self.due = self.due.max(now) + cost;
    }

    // The normalized rate deliberately excludes IDRs and skipped captures.
    // Actual bytes per encoded sample expose a driver ignoring SetValue even
    // when the input gate is already reducing FPS to meet the network budget.
    pub fn charge(&mut self, now: Instant, bytes: usize) -> Option<u64> {
        // At 2 Mbps a single 278 KB software P frame costs >1 s.
        // Do not silently forgive debt after 500 ms.
        self.charge_bytes(now, bytes);
        self.observe_bytes(now, bytes)
    }

    fn observe_bytes(&mut self, now: Instant, bytes: usize) -> Option<u64> {
        self.bytes += bytes as u64;
        self.frames += 1;
        // Shorten the feedback window when the next slot is already in debt.
        // Keep normal recovery probes on their slower half-second clock.
        let urgent = self.due > now + self.period * 2;
        if self.frames < 4 || (!urgent && now.duration_since(self.since) < Duration::from_millis(500)) {
            return None;
        }
        let rate = (self.bytes as f64 * 8. / self.frames as f64 / self.period.as_secs_f64()) as u64;
        self.change(now, self.target);
        Some(rate)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::KEY_LIMIT, *};

    #[test]
    fn confirming_a_game_rate_change_keeps_charging_each_delta() {
        let t = Instant::now();
        let ctrl = RecoveryControl::default();
        let mut q = Quality::new(45_000_000, t);
        q.request(11_400_000, t);
        q.accepted(true);
        let mut b = Budget::new(t, 60, 11_400_000);
        // Each sample costs 18.53 ms at this cap: above one frame period,
        // even while we defer a synchronous restart for one observation.
        for i in 0..8 {
            let now = t + Duration::from_millis(i * 170);
            let frame = EncodedVideoFrame {
                recovery: Recovery::Normal,
                codec: deskpane_protocol::VideoCodec::Hevc,
                is_idr: false,
                capture_ts_us: 1,
                width: 3840,
                height: 2160,
                annex_b: vec![0; 26_408],
            };
            assert!(matches!(
                b.stream_event(now, frame, &ctrl, &mut q),
                StreamPipelineEvent::Frame(_)
            ));
            assert!(b.under_pressure(now));
            assert!(!b.blocked(now));
            assert!(!b.blocked(now + Duration::from_millis(2)));
            assert_eq!(q.should_reopen(now), i == 7);
        }
    }

    #[test]
    fn impossible_cut_preserves_prior_debt_and_pays_exactly_one_seed() {
        let t = Instant::now();
        let ctrl = RecoveryControl::default();
        let mut q = Quality::new(42_750_000, t);
        let mut b = Budget::new(t, 60, 11_400_000);
        ctrl.game_delta_limit.store(284_984, Ordering::Release);
        let frame = |n, is_idr| EncodedVideoFrame {
            recovery: if is_idr {
                Recovery::Compact
            } else {
                Recovery::Mark(17)
            },
            codec: deskpane_protocol::VideoCodec::Hevc,
            is_idr,
            capture_ts_us: 1,
            width: 3840,
            height: 2160,
            annex_b: vec![0; n],
        };
        b.charge_bytes(t, 14_250);
        let due = b.due;
        for bytes in [1_620_877, 618_171, 284_985] {
            assert!(matches!(
                b.stream_event(t, frame(bytes, false), &ctrl, &mut q),
                StreamPipelineEvent::OversizeDelta { bytes: n, limit: 284_984, .. } if n == bytes
            ));
            assert_eq!(b.due, due);
        }
        assert_eq!(b.frames, 0);
        // Even a policy change cannot erase an outstanding replacement.
        ctrl.game_delta_limit.store(0, Ordering::Release);
        b.stream_event(t, frame(KEY_LIMIT + 1, true), &ctrl, &mut q);
        assert_eq!(b.due, due);
        b.stream_event(t, frame(142_500, true), &ctrl, &mut q);
        assert_eq!(b.due, due + Duration::from_millis(100));
        assert!(b.blocked(t + Duration::from_millis(59)));
        assert!(!b.blocked(t + Duration::from_millis(60)));
        assert!(!b.blocked(t + Duration::from_millis(100)));
        assert_eq!(b.frames, 0);
        // Media deltas still pass through unchanged, including large samples.
        assert!(matches!(
            b.stream_event(t, frame(618_171, false), &ctrl, &mut q),
            StreamPipelineEvent::Frame(_)
        ));
        assert!(b.blocked(t + Duration::from_millis(490)));
        assert!(b.under_pressure(t + Duration::from_millis(500)));

        ctrl.game_delta_limit.store(284_984, Ordering::Release);
        let mut b = Budget::new(t, 60, 11_400_000);
        let mut ltr = frame(427_500, false);
        ltr.recovery = Recovery::Ltr(77);
        assert!(matches!(
            b.stream_event(t, ltr, &ctrl, &mut q),
            StreamPipelineEvent::Frame(_)
        ));
        assert_eq!(b.due, t + Duration::from_millis(300));
        assert_eq!(b.frames, 0);
        // The largest potentially sendable delta must still be charged.
        assert!(matches!(
            b.stream_event(t, frame(284_984, false), &ctrl, &mut q),
            StreamPipelineEvent::Frame(_)
        ));
        assert!(b.blocked(t + Duration::from_millis(449)));
        assert!(b.under_pressure(t + Duration::from_millis(480)));
        assert_eq!(b.frames, 1);
    }

    #[test]
    fn large_software_sample_keeps_its_debt_and_reprices_on_recovery() {
        let start = Instant::now();
        let mut budget = Budget::new(start, 60, 2_000_000);
        budget.charge(start, 278_500);
        let t = start + Duration::from_millis(600);
        assert!(budget.blocked(t));
        assert!(!budget.blocked(start + Duration::from_millis(1114)));
        budget.change(t, 45_000_000);
        assert!(!budget.blocked(t + Duration::from_millis(24)));
        budget.change(t, 2_000_000);
        assert!(budget.blocked(t + Duration::from_millis(463)));
        assert!(budget.under_pressure(t + Duration::from_millis(480)));
    }

    #[test]
    fn repairs_bypass_accounting_but_a_normal_reference_is_charged() {
        let t = Instant::now();
        let mut budget = Budget::new(t, 60, 8_000_000);
        let mut f = EncodedVideoFrame {
            recovery: Recovery::Compact,
            codec: deskpane_protocol::VideoCodec::Hevc,
            is_idr: true,
            capture_ts_us: 1,
            width: 3840,
            height: 2160,
            annex_b: vec![0; 278_500],
        };
        budget.record(t, &f);
        f.is_idr = false;
        f.recovery = Recovery::Ltr(1);
        budget.record(t, &f);
        assert!(!budget.blocked(t));
        f.recovery = Recovery::Mark(77);
        budget.record(t, &f);
        assert!(budget.blocked(t));
    }

    #[test]
    fn switch_key_cost_is_repaid_without_polluting_normalized_rate() {
        let t = Instant::now();
        let mut b = Budget::new(t, 60, 12_000_000);
        b.charge_bytes(t, 450_000);
        assert!(b.blocked(t + Duration::from_millis(240)));
        assert!(!b.blocked(t + Duration::from_millis(300)));
        for i in 1..=3 {
            assert_eq!(
                b.charge(t + Duration::from_millis(300 + i * 20), 25_000),
                None
            );
        }
        let normalized = b.charge(t + Duration::from_millis(501), 25_000).unwrap();
        assert!(normalized.abs_diff(12_000_000) <= 1);
    }

    #[test]
    fn a_new_frame_rate_keeps_the_debt_and_renormalizes_samples() {
        let t = Instant::now();
        let mut b = Budget::new(t, 60, 12_000_000);
        b.charge_bytes(t, 150_000);
        b.set_fps(t, 120);
        assert!(b.blocked(t + Duration::from_millis(70)));
        assert!(!b.blocked(t + Duration::from_millis(100)));
        let mut rate = None;
        for i in 0..70 {
            rate = b.charge(t + Duration::from_secs_f64(f64::from(i) / 120.), 12_500).or(rate);
        }
        assert!(rate.unwrap().abs_diff(12_000_000) < 10);
    }

    #[test]
    fn actual_bytes_throttle_an_encoder_ignoring_reconfiguration() {
        let start = Instant::now();
        for (size, expected, measured) in [(93750, 16, 45_000_000), (25000, 60, 12_000_000)] {
            let mut budget = Budget::new(start, 60, 45_000_000);
            budget.change(start, 12_000_000);
            let mut admitted = 0;
            let mut observed = None;
            for i in 0..60 {
                let now = start + Duration::from_secs_f64(i as f64 / 60.);
                if !budget.blocked(now) {
                    admitted += 1;
                    observed = budget.charge(now, size).or(observed);
                }
            }
            assert!((expected..=expected + 1).contains(&admitted));
            assert!(observed.unwrap().abs_diff(measured) <= 2);
            assert!(!budget.blocked(start + Duration::from_secs(2)));
        }
    }
}
