use super::{Duration, Frame, Instant, MediaKind};
use std::collections::VecDeque;

const MAX_PENDING: usize = 32;

#[derive(Default)]
pub(crate) struct WindowAudio {
    pending: VecDeque<(Instant, Frame)>,
    pending_since: Option<Instant>,
    active: Option<(bool, Reorder)>,
}

impl WindowAudio {
    pub fn starting(&mut self) {
        // Count startup loss from the earlier of Starting or the first
        // datagram. Either can arrive before the other over QUIC.
        self.pending_since.get_or_insert_with(Instant::now);
        self.active = None;
    }

    /// Datagram delivery can beat Running on the reliable control stream.
    /// Wait for the player's codec and the Host's sequence boundary before
    /// touching the reorder cursor, even for a single short notification.
    pub fn confirm(&mut self, stream_id: u16, pcm: bool, first_seq: Option<u16>) {
        let mut reorder = Reorder::default();
        reorder.begin_window(stream_id, first_seq, self.pending_since.take());
        self.active = Some((pcm, reorder));
    }

    pub fn drain(&mut self, packet: Option<Frame>, now: Instant) -> (Vec<Frame>, Option<Instant>) {
        const MAX_AGE: Duration = Duration::from_millis(250);
        while self.pending.front().is_some_and(|(at, _)| now.duration_since(*at) > MAX_AGE) {
            self.pending.pop_front();
        }
        let Some((pcm, reorder)) = &mut self.active else {
            if let Some(frame) = packet {
                self.pending_since.get_or_insert(now);
                if self.pending.len() == MAX_PENDING {
                    self.pending.pop_front();
                }
                self.pending.push_back((now, frame));
            }
            return (vec![], None);
        };
        let packet = packet.filter(|(h, _)| (h.kind == MediaKind::PcmAudio) == *pcm);
        if self.pending.is_empty() {
            return (reorder.drain(packet, now), reorder.deadline);
        }
        let mut out = Vec::new();
        for frame in self.pending.drain(..).map(|(_, frame)| frame).chain(packet) {
            if (frame.0.kind == MediaKind::PcmAudio) == *pcm {
                out.extend(reorder.drain(Some(frame), now));
            }
        }
        out.extend(reorder.drain(None, now));
        (out, reorder.deadline)
    }
}

#[derive(Default, PartialEq)]
enum Sequence {
    #[default]
    Desktop,
    Announced,
    LegacyWindow,
}

#[derive(Default)]
pub(super) struct Reorder {
    pub deadline: Option<Instant>,
    pub invalid: u64,
    pub reordered: u64,
    pub late: u64,
    pub missing: u64,
    sequence: Sequence,
    stream: Option<u16>,
    next: u16,
    queue: Vec<Frame>,
    last: Option<Instant>,
}

impl Drop for Reorder {
    fn drop(&mut self) {
        tracing::info!(
            invalid = self.invalid,
            reordered = self.reordered,
            late = self.late,
            missing = self.missing,
            "audio datagram totals"
        );
    }
}

impl Reorder {
    fn begin_window(&mut self, stream_id: u16, first_seq: Option<u16>, pending_since: Option<Instant>) {
        self.stream = Some(stream_id);
        if let Some(first) = first_seq {
            self.sequence = Sequence::Announced;
            self.next = first;
        } else {
            // Older process producers restart at one. A delayed tail must
            // not seed this cursor, even if it arrives before Running.
            self.sequence = Sequence::LegacyWindow;
            self.next = 1;
            self.last = Some(pending_since.unwrap_or_else(Instant::now));
        }
    }

    /// Takes a packet, if any, and returns those due. Every call also checks the
    /// deadline, so packets that are dropped here cannot postpone it.
    pub fn drain(&mut self, packet: Option<Frame>, now: Instant) -> Vec<Frame> {
        if let Some(frame) = packet {
            self.accept(frame, now);
        }
        let mut out = vec![];
        while !self.queue.is_empty() {
            let (index, delta) = self
                .queue
                .iter()
                .enumerate()
                .map(|(i, (h, _))| (i, h.frame_seq.wrapping_sub(self.next)))
                .min_by_key(|v| v.1)
                .unwrap();
            if delta > 0
                && self.queue.len() < 3
                && *self.deadline.get_or_insert(now + Duration::from_millis(8)) > now
            {
                break;
            }
            self.missing += u64::from(delta);
            self.next = self.next.wrapping_add(delta).wrapping_add(1);
            // Charge the gap only when the cursor advances. Other packets
            // in the same buffered burst may still be waiting behind it.
            if self.sequence == Sequence::LegacyWindow {
                self.last = Some(now);
            }
            out.push(self.queue.swap_remove(index));
        }
        if self.queue.is_empty() {
            self.deadline = None;
        }
        out
    }

    fn accept(&mut self, (h, data): Frame, now: Instant) {
        if self
            .stream
            .is_some_and(|stream| h.stream_id.wrapping_sub(stream) >= 0x8000)
        {
            self.late += 1;
            return;
        }
        if self.stream != Some(h.stream_id)
            || (self.sequence == Sequence::Desktop
                && self.last.is_some_and(|t| now.duration_since(t) > Duration::from_secs(1)))
        {
            self.queue.clear();
            self.deadline = None;
            self.stream = Some(h.stream_id);
            self.next = h.frame_seq;
        }
        let delta = h.frame_seq.wrapping_sub(self.next);
        // A far-ahead tail would otherwise be played after the 8 ms gap
        // timeout, making all subsequent low sequences look late. Allow
        // one buffered burst plus frames lost during a real interruption.
        // With no generation marker, overlapping sequences are ambiguous.
        let implausible_jump = self.sequence == Sequence::LegacyWindow && self.last.is_some_and(|last| {
            let elapsed = now.saturating_duration_since(last).as_millis();
            let frames = elapsed / u128::from(deskpane_protocol::AUDIO_FRAME_DURATION_MS);
            u128::from(delta) > frames + MAX_PENDING as u128
        });
        if delta >= 0x8000 || implausible_jump || self.queue.iter().any(|(v, _)| v.frame_seq == h.frame_seq) {
            self.late += 1;
            return;
        }
        if self.sequence == Sequence::Desktop {
            self.last = Some(now);
        }
        self.reordered += u64::from(delta > 0);
        self.queue.push((h, data));
    }
}

#[test]
fn window_audio_confirm_preserves_a_single_early_packet_and_rejects_unseen_tail() {
    use deskpane_protocol::{AudioCodec, MediaDatagramHeader};
    let packet = |seq| Some((
        MediaDatagramHeader::audio_datagram(AudioCodec::Opus, 53, seq, 0, 48),
        vec![0; 48],
    ));
    let now = Instant::now();
    let mut audio = WindowAudio::default();
    audio.confirm(53, false, Some(999));
    assert_eq!(audio.drain(packet(999), now).0.len(), 1);

    // 1000 was sent by the old producer but never observed. The new
    // notification may beat Running, or the old tail may arrive first.
    let resumed = now + Duration::from_millis(100);
    for early in [true, false] {
        let mut audio = WindowAudio::default();
        if early {
            assert!(audio.drain(packet(1001), now).0.is_empty());
            audio.starting();
        }
        audio.confirm(53, false, Some(1001));
        let frames = if early {
            audio.drain(None, resumed).0
        } else {
            assert!(audio.drain(packet(1000), resumed).0.is_empty());
            audio.drain(packet(1001), resumed).0
        };
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0.frame_seq, 1001);
        assert!(audio.drain(packet(1000), resumed + Duration::from_secs(2)).0.is_empty());
    }

    // A legacy Host restarts at sequence one before the idle timeout.
    audio.confirm(53, false, None);
    assert_eq!(audio.drain(packet(1), resumed).0[0].0.frame_seq, 1);
}

#[test]
fn window_audio_bounds_unconfirmed_packets_and_handles_wrapping_boundaries() {
    use deskpane_protocol::{AudioCodec, MediaDatagramHeader};
    let mut audio = WindowAudio::default();
    let now = Instant::now();
    let packet = |seq| Some((
        MediaDatagramHeader::audio_datagram(AudioCodec::Opus, 53, seq, 0, 48),
        vec![0; 48],
    ));
    for seq in 1..=1000 {
        assert!(audio.drain(packet(seq), now).0.is_empty());
    }
    assert_eq!(audio.pending.len(), 32);
    audio.confirm(53, false, Some(0));
    let now = now + Duration::from_millis(251);
    assert!(audio.drain(packet(u16::MAX), now).0.is_empty());
    assert!(audio.pending.is_empty());
    assert_eq!(audio.drain(packet(0), now).0[0].0.frame_seq, 0);
}

#[test]
fn quick_process_audio_restart_delivers_first_packets_and_discards_old_ones() {
    use deskpane_protocol::{AudioCodec, MediaDatagramHeader};
    let frame = |seq| Some((
        MediaDatagramHeader::audio_datagram(AudioCodec::Opus, 53, seq, 0, 48),
        vec![0; 48],
    ));
    let mut reorder = Reorder::default();
    let mut now = Instant::now();
    for seq in 1..=1000 {
        now += Duration::from_millis(5);
        assert_eq!(reorder.drain(frame(seq), now).len(), 1);
    }
    // The same window resumes well before the one-second idle reset.
    now += Duration::from_millis(250);
    for seq in 1001..=1003 {
        let delivered = reorder.drain(frame(seq), now);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0.frame_seq, seq);
        assert!(reorder.drain(frame(999), now).is_empty());
        now += Duration::from_millis(5);
    }
    assert_eq!((reorder.late, reorder.missing), (3, 0));
    assert!(reorder.deadline.is_none());
}

#[test]
fn wrap_gap_and_late() {
    use deskpane_protocol::{AudioCodec, MediaDatagramHeader};
    let frame = |n| {
        Some((
            MediaDatagramHeader::audio_datagram(AudioCodec::PcmS16le, 1, n, 0, 960),
            vec![0; 960],
        ))
    };
    let mut q = Reorder::default();
    let t = Instant::now();
    assert_eq!(q.drain(frame(65535), t).len(), 1);
    assert!(q.drain(frame(1), t).is_empty());
    assert_eq!(
        q.drain(frame(0), t)
            .iter()
            .map(|v| v.0.frame_seq)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    assert!(q.drain(frame(3), t).is_empty());
    assert_eq!(q.drain(None, t + Duration::from_millis(9)).len(), 1);
    assert!(q.drain(frame(2), t).is_empty());
    assert_eq!((q.late, q.missing), (1, 1));
    let mut replacement = frame(1).unwrap();
    replacement.0.stream_id = 2;
    assert_eq!(q.drain(Some(replacement), t).len(), 1);
    // Packets that play nothing must not hold back one whose wait is over.
    for discarded in [1, 3] {
        let mut q = Reorder::default();
        assert_eq!(q.drain(frame(1), t).len(), 1);
        assert!(q.drain(frame(3), t).is_empty());
        let after = q.drain(frame(discarded), t + Duration::from_millis(9));
        assert_eq!(after.iter().map(|v| v.0.frame_seq).collect::<Vec<_>>(), [3]);
        assert_eq!((q.late, q.missing), (1, 1));
    }
    assert!(q.drain(frame(4), t).is_empty());
    assert_eq!(q.late, 2);
}

#[cfg(test)]
mod legacy {
    use super::*;
    use deskpane_protocol::{AudioCodec, MediaDatagramHeader};

    fn deliver(audio: &mut WindowAudio, seq: Option<u16>, now: Instant) -> Vec<u16> {
        let packet = seq.map(|seq| (
            MediaDatagramHeader::audio_datagram(AudioCodec::Opus, 53, seq, 0, 48),
            vec![0; 48],
        ));
        audio.drain(packet, now).0.into_iter().map(|(h, _)| h.frame_seq).collect()
    }

    fn single_notification(order: [u16; 2]) {
        let mut audio = WindowAudio::default();
        let now = Instant::now();
        for seq in order {
            assert!(deliver(&mut audio, Some(seq), now).is_empty());
        }
        audio.starting();
        audio.confirm(53, false, None);
        let mut played = deliver(&mut audio, None, now);
        played.extend(deliver(&mut audio, None, now + Duration::from_millis(9)));
        assert_eq!(played, [1]);
    }

    #[test]
    fn old_tail_before_notification() {
        single_notification([1000, 1]);
    }

    #[test]
    fn old_tail_after_notification() {
        single_notification([1, 1000]);
    }

    #[test]
    fn stale_tail_cannot_claim_the_cursor_before_continuous_playback() {
        let mut audio = WindowAudio::default();
        audio.confirm(53, false, None);
        let mut now = Instant::now();
        let mut played = deliver(&mut audio, Some(1000), now);
        now += Duration::from_millis(10);
        played.extend(deliver(&mut audio, None, now));
        for seq in 1..=200 {
            now += Duration::from_millis(5);
            played.extend(deliver(&mut audio, Some(seq), now));
        }
        assert_eq!(played, (1..=200).collect::<Vec<_>>());
    }

    #[test]
    fn missing_first_packet_uses_normal_reorder_deadline() {
        let mut audio = WindowAudio::default();
        audio.confirm(53, false, None);
        let now = Instant::now();
        assert!(deliver(&mut audio, Some(2), now).is_empty());
        assert!(deliver(&mut audio, Some(1000), now + Duration::from_millis(7)).is_empty());
        assert_eq!(deliver(&mut audio, None, now + Duration::from_millis(8)), [2]);
        assert_eq!(deliver(&mut audio, Some(3), now + Duration::from_millis(10)), [3]);
    }

    #[test]
    fn legitimate_loss_and_delayed_confirmation_can_exceed_the_burst_limit() {
        let mut audio = WindowAudio::default();
        let start = Instant::now();
        for seq in 1..=100 {
            let now = start + Duration::from_millis(u64::from(seq) * 5);
            assert!(deliver(&mut audio, Some(seq), now).is_empty());
        }
        audio.confirm(53, false, None);
        let now = start + Duration::from_millis(500);
        assert_eq!(deliver(&mut audio, None, now), (69..=100).collect::<Vec<_>>());
        let later = now + Duration::from_millis(500);
        assert!(deliver(&mut audio, Some(201), later).is_empty());
        assert_eq!(deliver(&mut audio, None, later + Duration::from_millis(8)), [201]);
    }

    #[test]
    fn startup_loss_before_the_first_buffered_packet_is_recoverable() {
        let mut audio = WindowAudio::default();
        audio.starting();
        let later = Instant::now() + Duration::from_millis(500);
        assert!(deliver(&mut audio, Some(101), later).is_empty());
        audio.confirm(53, false, None);
        assert!(deliver(&mut audio, None, later).is_empty());
        assert_eq!(deliver(&mut audio, None, later + Duration::from_millis(8)), [101]);
    }

    #[test]
    fn first_packet_can_fill_the_gap_before_timeout() {
        let mut audio = WindowAudio::default();
        audio.confirm(53, false, None);
        let now = Instant::now();
        assert!(deliver(&mut audio, Some(2), now).is_empty());
        assert_eq!(deliver(&mut audio, Some(1), now + Duration::from_millis(5)), [1, 2]);
    }
}
