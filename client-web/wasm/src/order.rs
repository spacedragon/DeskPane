//! Puts complete video frames back in order. Every frame has its own QUIC
//! stream, so a small one can finish before a large one that was sent earlier.
use std::time::Duration;

use deskpane_protocol::MediaDatagramHeader;
use n0_future::time::Instant;

pub type Frame = (MediaDatagramHeader, Vec<u8>);

/// Frames held back while an earlier one is still arriving: two seconds at the
/// highest frame rate.
const MAX_WAITING: usize = 128;

#[derive(Default)]
pub struct Order {
    epoch: Option<u32>,
    /// The next frame the decoder can use. None until a key frame arrives.
    next: Option<u16>,
    waiting: Vec<Frame>,
    since: Option<Instant>,
}

/// How long a missing frame may still arrive. A new key frame takes more than
/// one round trip, so giving up earlier than that never pays off: the picture
/// would stand still for longer, and a key frame loads a slow path even more.
/// The minimum covers a phone that is busy drawing, where nothing is lost.
pub fn patience(rtt: Option<Duration>) -> Duration {
    let rtt = rtt.unwrap_or(Duration::from_millis(200));
    (rtt * 3 / 2 + Duration::from_millis(100)).clamp(Duration::from_millis(250), Duration::from_secs(2))
}

/// Whether `a` comes after `b`, across the wrap.
fn after(a: u16, b: u16) -> bool {
    (1..0x8000).contains(&a.wrapping_sub(b))
}

impl Order {
    pub fn epoch(&self) -> Option<u32> {
        self.epoch
    }

    /// Returns the frames that can be decoded now, oldest first.
    pub fn accept(&mut self, frame: Frame, now: Instant) -> Vec<Frame> {
        let header = &frame.0;
        let (epoch, seq) = (header.video_epoch().unwrap_or(0), header.frame_seq);
        if self.epoch != Some(epoch) {
            // Epochs have 24 bits and wrap too.
            if self.epoch.is_some_and(|old| epoch.wrapping_sub(old) & 0xff_ffff >= 0x80_0000) {
                return Vec::new();
            }
            *self = Self { epoch: Some(epoch), ..Self::default() };
        }
        if self.next.is_some_and(|next| after(next, seq))
            || self.waiting.iter().any(|(h, _)| h.frame_seq == seq)
        {
            return Vec::new();
        }
        if header.is_idr() {
            // Nothing before a key frame matters any more.
            self.waiting.retain(|(h, _)| after(h.frame_seq, seq));
        } else if self.next != Some(seq) {
            if self.waiting.len() == MAX_WAITING {
                self.waiting.remove(0);
            }
            self.waiting.push(frame);
            if self.next.is_some() {
                self.since.get_or_insert(now);
            }
            return Vec::new();
        }
        let mut ready = vec![frame];
        let mut next = seq.wrapping_add(1);
        while let Some(i) = self.waiting.iter().position(|(h, _)| h.frame_seq == next) {
            ready.push(self.waiting.swap_remove(i));
            next = next.wrapping_add(1);
        }
        self.next = Some(next);
        self.since = (!self.waiting.is_empty()).then_some(now);
        ready
    }

    /// When the frame that others wait for counts as lost.
    pub fn deadline(&self, patience: Duration) -> Option<Instant> {
        self.since.map(|since| since + patience)
    }

    /// Gives up on the missing frame. What follows needs a new key frame.
    pub fn give_up(&mut self) {
        self.next = None;
        self.since = None;
        self.waiting.clear();
    }

    /// The Host cancelled this frame. Returns whether that breaks the picture.
    pub fn cancelled(&mut self, epoch: u32, seq: u16) -> bool {
        let needed = self.epoch == Some(epoch) && self.next == Some(seq);
        if needed {
            self.give_up();
        }
        needed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_protocol::VideoCodec;

    fn frame(epoch: u32, seq: u16, key: bool) -> Frame {
        let mut h = MediaDatagramHeader::video_uni_frame(0, seq, 0, VideoCodec::H264, 1, key, false);
        h.set_video_epoch(epoch);
        (h, vec![1])
    }

    fn seqs(frames: Vec<Frame>) -> Vec<u16> {
        frames.iter().map(|(h, _)| h.frame_seq).collect()
    }

    #[test]
    fn frames_that_overtake_each_other_come_out_in_order() {
        let (mut q, now) = (Order::default(), Instant::now());
        assert!(q.accept(frame(1, 65535, false), now).is_empty());
        assert!(q.deadline(Duration::ZERO).is_none(), "a slow first key frame is no loss");
        assert_eq!(seqs(q.accept(frame(1, 65534, true), now)), [65534, 65535]);
        assert!(q.accept(frame(1, 1, false), now).is_empty());
        assert!(q.deadline(Duration::ZERO).is_some());
        assert_eq!(seqs(q.accept(frame(1, 0, false), now)), [0, 1]);
        assert!(q.deadline(Duration::ZERO).is_none());
        assert!(q.accept(frame(1, 0, false), now).is_empty(), "no frame is shown twice");
    }

    #[test]
    fn after_a_loss_only_a_key_frame_continues() {
        let (mut q, now) = (Order::default(), Instant::now());
        q.accept(frame(1, 1, true), now);
        assert!(!q.cancelled(1, 5));
        assert!(!q.cancelled(2, 2));
        assert!(q.cancelled(1, 2));
        assert!(q.accept(frame(1, 3, false), now).is_empty());
        assert!(q.deadline(Duration::ZERO).is_none(), "one loss is reported once");
        assert_eq!(seqs(q.accept(frame(1, 4, true), now)), [4]);
        assert_eq!(seqs(q.accept(frame(1, 5, false), now)), [5]);
    }

    #[test]
    fn a_new_epoch_starts_over_and_an_old_one_never_returns() {
        let (mut q, now) = (Order::default(), Instant::now());
        q.accept(frame(0xff_ffff, 9, true), now);
        assert!(q.accept(frame(1, 1, false), now).is_empty());
        assert!(q.accept(frame(0xff_ffff, 10, false), now).is_empty());
        assert_eq!(q.epoch(), Some(1));
        assert_eq!(seqs(q.accept(frame(1, 0, true), now)), [0, 1]);
    }

    #[test]
    fn a_late_frame_is_awaited_for_longer_than_a_round_trip() {
        for ms in [0, 2, 90, 600, 1200] {
            assert!(patience(Some(Duration::from_millis(ms))) > Duration::from_millis(ms));
        }
        assert!(patience(Some(Duration::from_secs(9))) <= Duration::from_secs(2));
    }

    #[test]
    fn waiting_frames_are_bounded() {
        let (mut q, now) = (Order::default(), Instant::now());
        for seq in 1..=300 {
            assert!(q.accept(frame(1, seq, false), now).is_empty());
        }
        assert_eq!(q.waiting.len(), MAX_WAITING);
        assert_eq!(q.accept(frame(1, 172, true), now).len(), 1 + 128);
    }
}
