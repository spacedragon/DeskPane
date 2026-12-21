//! Game-only de-jittering. A late frame must be usable immediately. A
//! closely following frame can occupy the next refresh instead of replacing
//! it before draw. Retain at most two surfaces, including the one due now.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub struct Pacing<T> {
    mode: Option<(u32, Duration)>,
    last: Option<Instant>,
    late: bool,
    until: Option<Instant>,
    pending: VecDeque<(Instant, T)>,
}

impl<T> Default for Pacing<T> {
    fn default() -> Self {
        Self {
            mode: None,
            last: None,
            late: false,
            until: None,
            pending: VecDeque::new(),
        }
    }
}

impl<T> Pacing<T> {
    pub fn push(&mut self, frame: T, epoch: u32, at: Instant, refresh: Duration) -> Option<T> {
        let gap = self
            .last
            .map(|t| at.saturating_duration_since(t))
            .unwrap_or_default();
        if self.mode != Some((epoch, refresh)) || gap >= refresh * 4 {
            *self = Self::default();
            self.mode = Some((epoch, refresh));
        } else {
            if self.late && gap < refresh * 3 / 4 {
                self.until = Some(at + Duration::from_millis(500));
            }
            self.late = gap > refresh * 3 / 2;
        }
        self.last = Some(at);
        if self.until.is_none_or(|until| at >= until) || self.late {
            self.pending.clear();
            return Some(frame);
        }
        if self.pending.len() >= 2 {
            self.pending.pop_front();
        }
        self.pending.push_back((at, frame));
        None
    }

    pub fn draw(&mut self, now: Instant) -> Option<(T, f64)> {
        let (_, period) = self.mode?;
        let age = now.saturating_duration_since(self.pending.front()?.0);
        if age > period * 3 / 2 && self.pending.len() > 1 {
            self.pending.pop_front();
        } else if self.pending.len() == 1 && age < period / 2 {
            return None;
        }
        let (at, frame) = self.pending.pop_front()?;
        Some((
            frame,
            now.saturating_duration_since(at).as_secs_f64() * 1000.,
        ))
    }

    pub fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bunched_frames_get_distinct_draws_without_delaying_the_late_frame() {
        let start = Instant::now();
        let period = Duration::from_micros(16667);
        let at = |us| start + Duration::from_micros(us);
        let mut p = Pacing::default();
        // Observed game arrivals, including the 38.7 / 7.5 / 5.5 ms burst.
        assert_eq!(p.push(2345, 4, start, period), Some(2345));
        assert_eq!(p.push(2346, 4, at(38700), period), Some(2346));
        assert_eq!(p.push(2347, 4, at(46200), period), None);
        assert_eq!(p.draw(at(50000)), None);
        assert_eq!(p.push(2348, 4, at(51700), period), None);
        assert_eq!(p.draw(at(66667)).unwrap().0, 2347);
        assert_eq!(p.draw(at(83334)).unwrap().0, 2348);
        assert!(!p.waiting());
    }

    #[test]
    fn no_fixed_latency_or_carry_across_recovery() {
        let t = Instant::now();
        let r = Duration::from_millis(16);
        let mut p = Pacing::default();
        for i in 0..60 {
            assert_eq!(p.push(i, 1, t + r * i, r), Some(i));
        }
        assert_eq!(p.push(60, 1, t + r * 62, r), Some(60));
        assert_eq!(p.push(61, 1, t + r * 62 + r / 4, r), None);
        assert_eq!(p.push(62, 2, t + r * 63, r), Some(62));
        assert!(!p.waiting());
        assert_eq!(p.push(63, 2, t + r * 65, r), Some(63));
        assert_eq!(p.push(64, 2, t + r * 65 + r / 4, r), None);
        assert_eq!(p.push(65, 2, t + r * 72, r), Some(65));
        assert!(p.draw(t + r * 73).is_none());
    }

    #[test]
    fn burst_backlog_is_bounded_and_quiet_arrivals_disarm_it() {
        let t = Instant::now();
        let r = Duration::from_millis(16);
        let mut p = Pacing::default();
        p.push(0, 1, t, r);
        p.push(1, 1, t + r * 2, r);
        for i in 2..10 {
            p.push(i, 1, t + r * 2 + Duration::from_millis(i), r);
        }
        assert_eq!(p.pending.len(), 2);
        assert_eq!(p.draw(t + r * 5).unwrap().0, 9);
        for i in 3..40 {
            p.push(i, 1, t + r * i as u32, r);
        }
        assert!(!p.waiting());
    }
}
