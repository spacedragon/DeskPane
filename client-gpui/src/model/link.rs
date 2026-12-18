//! One independent observation per control heartbeat, scoped to one connection.
//! Video cadence, decoder repairs and audio playout are deliberately not inputs.
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkQuality {
    pub rtt_ms: Option<u64>,
    /// Absolute change between adjacent successful heartbeat RTTs.
    pub variation_ms: Option<u64>,
    /// Newly declared losses on this client's QUIC sender, not video loss.
    pub tx_lost: Option<u64>,
    pub unstable: bool,
}

#[derive(Default)]
pub(crate) struct Heartbeats {
    pending: Option<(u64, Instant)>,
    last_lost: Option<u64>,
    quality: LinkQuality,
    poor: u8,
    variable: u8,
    healthy: u8,
}

impl Heartbeats {
    pub fn sent(&mut self, seq: u64, now: Instant, lost: Option<u64>) -> Option<LinkQuality> {
        // A missing reply is a failed probe, not proof of a lost packet.
        self.pending
            .replace((seq, now))
            .map(|_| self.observe(None, lost))
    }

    pub fn pong(&mut self, seq: u64, now: Instant, lost: Option<u64>) -> Option<LinkQuality> {
        let (_, sent) = self.pending.take_if(|(id, _)| *id == seq)?;
        Some(self.observe(Some(now.duration_since(sent).as_millis() as u64), lost))
    }

    fn observe(&mut self, rtt_ms: Option<u64>, lost: Option<u64>) -> LinkQuality {
        let variation_ms = rtt_ms.zip(self.quality.rtt_ms).map(|(a, b)| a.abs_diff(b));
        let tx_lost = lost
            .zip(self.last_lost)
            .and_then(|(n, old)| n.checked_sub(old));
        self.last_lost = lost;

        // Default cadence is 2 s. Avoid counting a single spike and its falling
        // edge as sustained jitter. Never divide QUIC losses by UDP datagrams.
        let poor = rtt_ms.is_none_or(|ms| ms >= 150) || tx_lost.is_some_and(|n| n >= 3);
        let variable = variation_ms.is_some_and(|ms| ms >= 50);
        let streak = |count: u8, yes| if yes { count.saturating_add(1) } else { 0 };
        self.poor = streak(self.poor, poor);
        self.variable = streak(self.variable, variable);
        self.healthy = streak(self.healthy, !poor && !variable);
        self.quality = LinkQuality {
            rtt_ms,
            variation_ms,
            tx_lost,
            unstable: self.poor >= 3
                || self.variable >= 3
                || (self.quality.unstable && self.healthy < 3),
        };
        self.quality
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn reply(probes: &mut Heartbeats, seq: u64, ms: u64, lost: Option<u64>) -> LinkQuality {
        let now = Instant::now();
        assert_eq!(probes.sent(seq, now, lost), None);
        probes
            .pong(seq, now + Duration::from_millis(ms), lost)
            .unwrap()
    }

    #[test]
    fn isolated_spike_in_a_fast_lan_and_duplicate_replies_do_not_trip_the_badge() {
        let mut probes = Heartbeats::default();
        for (seq, ms) in [1, 0, 3, 164, 1, 1, 0].into_iter().enumerate() {
            let seq = seq as u64;
            let q = reply(&mut probes, seq, ms, None);
            assert!(!q.unstable);
            assert_eq!(q.tx_lost, None);
            for _ in 0..5 {
                assert_eq!(probes.pong(seq, Instant::now(), None), None);
            }
        }
    }

    #[test]
    fn sustained_latency_and_stable_recovery_need_fresh_probes() {
        let mut probes = Heartbeats::default();
        for seq in 1..=3 {
            assert_eq!(reply(&mut probes, seq, 150, None).unstable, seq == 3);
        }
        // A fresh failure breaks a partial recovery.
        for seq in 4..=5 {
            assert!(reply(&mut probes, seq, 120, None).unstable);
        }
        assert!(reply(&mut probes, 6, 150, None).unstable);
        for seq in 7..=9 {
            assert_eq!(reply(&mut probes, seq, 110, None).unstable, seq != 9);
        }
    }

    #[test]
    fn repeated_variation_below_the_rtt_limit_is_detected() {
        let mut probes = Heartbeats::default();
        assert_eq!(reply(&mut probes, 1, 5, None).variation_ms, None);
        for (seq, ms) in [(2, 55), (3, 5), (4, 55)] {
            let q = reply(&mut probes, seq, ms, None);
            assert_eq!(q.variation_ms, Some(50));
            assert_eq!(q.unstable, seq == 4);
        }
    }

    #[test]
    fn quic_uses_only_new_sender_losses_and_rebases_on_reset() {
        let mut probes = Heartbeats::default();
        assert_eq!(reply(&mut probes, 1, 1, Some(900)).tx_lost, None);
        for seq in 2..=4 {
            let q = reply(&mut probes, seq, 1, Some(900 + (seq - 1) * 3));
            assert_eq!(q.tx_lost, Some(3));
            assert_eq!(q.unstable, seq == 4);
        }
        for seq in 5..=7 {
            let q = reply(&mut probes, seq, 1, Some(909));
            assert_eq!(q.tx_lost, Some(0));
            assert_eq!(q.unstable, seq != 7);
        }
        assert_eq!(reply(&mut probes, 8, 1, Some(0)).tx_lost, None);
    }

    #[test]
    fn missed_pongs_do_not_invent_latency_or_consume_the_next_reply() {
        let mut probes = Heartbeats::default();
        let now = Instant::now();
        assert_eq!(probes.sent(1, now, None), None);
        for seq in 2..=4 {
            let q = probes.sent(seq, now, None).unwrap();
            assert_eq!(q.rtt_ms, None);
            assert_eq!(q.unstable, seq == 4);
            assert_eq!(probes.pong(seq - 1, now, None), None);
        }
        assert!(probes.pong(4, now, None).unwrap().unstable);
        let fresh = reply(&mut Heartbeats::default(), 1, 1, Some(15));
        assert_eq!(
            fresh,
            LinkQuality {
                rtt_ms: Some(1),
                ..Default::default()
            }
        );
    }
}
