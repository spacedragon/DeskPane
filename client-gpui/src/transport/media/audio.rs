use super::{Duration, Frame, Instant, MediaKind};
use std::collections::VecDeque;

const MAX_PENDING: usize = 32;
const REORDER_DEPTH: usize = 3;
const MAX_PENDING_AGE: Duration = Duration::from_millis(250);

fn frames_since(start: Instant, now: Instant) -> u128 {
    now.saturating_duration_since(start).as_millis() / u128::from(deskpane_protocol::AUDIO_FRAME_DURATION_MS)
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct WindowAudioFormat {
    pub pcm: bool,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
}

#[derive(Default)]
pub(crate) struct WindowAudio {
    pending: VecDeque<(Instant, Frame)>,
    pending_since: Option<Instant>,
    active: Option<(WindowAudioFormat, Reorder)>,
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
    /// Returns true when the current native player can keep playing.
    pub fn confirm(&mut self, stream_id: u16, format: WindowAudioFormat, first_seq: Option<u16>) -> bool {
        self.confirm_at(stream_id, format, first_seq, Instant::now())
    }

    fn confirm_at(&mut self, stream_id: u16, format: WindowAudioFormat, first_seq: Option<u16>, now: Instant) -> bool {
        // Starting, a new request and loss of isolation all retire active.
        // A repeated Running alone reopens the endpoint in the same sender.
        if let Some((current, reorder)) = &mut self.active
            && *current == format && reorder.stream == Some(stream_id)
        {
            match (&reorder.sequence, first_seq) {
                (Sequence::LegacyWindow, None) => return true,
                (Sequence::Announced { first: previous, .. }, Some(first)) => {
                    if first != *previous {
                        reorder.advance_boundary(first, now);
                    }
                    return true;
                }
                _ => {}
            }
        }
        let mut reorder = Reorder::default();
        reorder.begin_window(stream_id, first_seq, self.pending_since.take().unwrap_or(now));
        self.active = Some((format, reorder));
        false
    }

    pub fn drain(&mut self, packet: Option<Frame>, now: Instant) -> (Vec<Frame>, Option<Instant>) {
        while self.pending.front().is_some_and(|(at, _)| now.duration_since(*at) > MAX_PENDING_AGE) {
            self.pending.pop_front();
        }
        let Some((format, reorder)) = &mut self.active else {
            if let Some(frame) = packet {
                self.pending_since.get_or_insert(now);
                if self.pending.len() == MAX_PENDING {
                    self.pending.pop_front();
                }
                self.pending.push_back((now, frame));
            }
            return (vec![], None);
        };
        let packet = packet.filter(|(h, _)| (h.kind == MediaKind::PcmAudio) == format.pcm);
        if self.pending.is_empty() {
            return (reorder.drain(packet, now), reorder.deadline);
        }
        let mut out = Vec::new();
        for (arrived, frame) in self.pending.drain(..) {
            if (frame.0.kind == MediaKind::PcmAudio) == format.pcm {
                // Judge jump evidence at arrival, but start the playout
                // deadline only once the player is ready.
                out.extend(reorder.drain_at(Some(frame), arrived, now));
            }
        }
        out.extend(reorder.drain(packet, now));
        (out, reorder.deadline)
    }
}

#[derive(Default, PartialEq)]
enum Sequence {
    #[default]
    Desktop,
    Announced { first: u16, before_gap: Option<u16> },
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
    // Unconfirmed jumps never enter the timed playout queue.
    jump: Vec<(Instant, Frame)>,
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
    fn begin_window(&mut self, stream_id: u16, first_seq: Option<u16>, since: Instant) {
        self.stream = Some(stream_id);
        if let Some(first) = first_seq {
            self.sequence = Sequence::Announced { first, before_gap: None };
            self.next = first;
        } else {
            // Older process producers restart at one. A delayed tail must
            // not seed this cursor, even if it arrives before Running.
            self.sequence = Sequence::LegacyWindow;
            self.next = 1;
        }
        self.last = Some(since);
    }

    fn advance_boundary(&mut self, first: u16, now: Instant) {
        let step = first.wrapping_sub(self.next);
        // Running may trail packets already played. Only cross the
        // ambiguous half range if the silence can account for the gap.
        let after_long_gap = step >= 0x8000;
        if after_long_gap {
            if self.last.is_none_or(|last| frames_since(last, now) < u128::from(step)) {
                return;
            }
            self.last = Some(now);
            self.queue.clear();
        } else {
            self.queue.retain(|(h, _)| h.frame_seq.wrapping_sub(first) < 0x8000);
        }
        self.sequence = Sequence::Announced { first, before_gap: after_long_gap.then_some(self.next) };
        self.next = first;
        if self.queue.is_empty() {
            self.deadline = None;
        }
        // A short notification can beat Running and still be waiting
        // for jump confirmation. The explicit boundary confirms it.
        for (at, frame) in self.jump.drain(..) {
            if now.saturating_duration_since(at) <= MAX_PENDING_AGE
                && usize::from(frame.0.frame_seq.wrapping_sub(first)) < MAX_PENDING
            {
                self.queue.push(frame);
            }
        }
    }

    /// Takes a packet, if any, and returns those due. Every call also checks the
    /// deadline, so packets that are dropped here cannot postpone it.
    pub fn drain(&mut self, packet: Option<Frame>, now: Instant) -> Vec<Frame> {
        self.drain_at(packet, now, now)
    }

    fn drain_at(&mut self, packet: Option<Frame>, arrived: Instant, now: Instant) -> Vec<Frame> {
        if let Some(frame) = packet {
            self.accept(frame, arrived);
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
                && self.queue.len() < REORDER_DEPTH
                && *self.deadline.get_or_insert(now + Duration::from_millis(8)) > now
            {
                break;
            }
            self.missing += u64::from(delta);
            self.next = self.next.wrapping_add(delta).wrapping_add(1);
            // Charge the gap only when the cursor advances. Other packets
            // in the same buffered burst may still be waiting behind it.
            if self.sequence != Sequence::Desktop {
                self.last = Some(arrived);
            }
            out.push(self.queue.swap_remove(index));
        }
        // Enqueuing a predecessor does not settle a jump. Running can
        // still confirm the other side of the split until playout.
        if !out.is_empty() {
            self.late += self.jump.len() as u64;
            self.jump.clear();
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
            self.jump.clear();
            self.deadline = None;
            self.stream = Some(h.stream_id);
            self.next = h.frame_seq;
        }
        let delta = h.frame_seq.wrapping_sub(self.next);
        // A far-ahead tail would otherwise be played after the 8 ms gap
        // timeout, making all subsequent low sequences look late. Allow
        // one buffered burst plus frames lost during a real interruption.
        // With no generation marker, overlapping sequences are ambiguous.
        let behind = delta >= 0x8000;
        if self.sequence != Sequence::Desktop && let Some(last) = self.last {
            let elapsed = now.saturating_duration_since(last);
            let frames = frames_since(last, now);
            // After a full second without playout the native player also
            // releases its cursor. A sustained stream can then recover
            // even if a delayed burst previously looked like a valid jump.
            let needs_confirmation = match self.sequence {
                // With an explicit boundary, reject old packets until
                // enough time has passed to lose half the sequence space.
                Sequence::Announced { .. } if behind => frames >= 0x8000,
                Sequence::LegacyWindow if behind => elapsed > Duration::from_secs(1),
                // After a half-range jump the old tail can look forward
                // again. Don't use a burst around the retired cursor as
                // evidence until the sender could have reached it again.
                Sequence::Announced { before_gap: Some(old), .. }
                    if u128::from(delta) > frames + MAX_PENDING as u128 =>
                {
                    if usize::from((h.frame_seq.wrapping_sub(old) as i16).unsigned_abs()) <= MAX_PENDING {
                        self.late += 1;
                        return;
                    }
                    true
                }
                Sequence::LegacyWindow => u128::from(delta) > frames + MAX_PENDING as u128,
                _ => false,
            };
            if needs_confirmation {
                self.observe_jump((h, data), now);
                return;
            }
        }
        if behind || self.queue.iter().any(|(v, _)| v.frame_seq == h.frame_seq) {
            self.late += 1;
            return;
        }
        if self.sequence == Sequence::Desktop {
            self.last = Some(now);
        }
        self.reordered += u64::from(delta > 0);
        self.queue.push((h, data));
    }

    fn observe_jump(&mut self, frame: Frame, now: Instant) {
        // Initial loss can put every packet ahead of the time estimate
        // forever. Require a small cluster of distinct nearby sequences
        // before skipping the gap. A single tail cannot win on timeout.
        // Allow inversions and a few lost frames within a short burst.
        const MAX_SPAN: u16 = 6;
        const MAX_AGE: Duration = Duration::from_millis(100);
        let seq = frame.0.frame_seq;
        let delta = seq.wrapping_sub(self.next);
        // Adjacent packets can straddle the half range. Keep the new
        // side available for Running while its predecessor waits.
        if !self.queue.is_empty()
            && !(matches!(self.sequence, Sequence::Announced { .. })
                && delta >= 0x8000
                && self.queue.iter().all(|(h, _)| delta.abs_diff(h.frame_seq.wrapping_sub(self.next)) <= MAX_SPAN))
        {
            self.late += 1;
            return;
        }
        let before = self.jump.len();
        self.jump.retain(|(at, (h, _))| {
            now.saturating_duration_since(*at) <= MAX_AGE
                && delta.abs_diff(h.frame_seq.wrapping_sub(self.next)) <= MAX_SPAN
        });
        self.late += (before - self.jump.len()) as u64;
        if self.jump.iter().any(|(_, (h, _))| h.frame_seq == seq) {
            self.late += 1;
            return;
        }
        self.jump.push((now, frame));
        if self.jump.len() == REORDER_DEPTH {
            // Let drain sort the burst and account for the missing frames.
            self.queue.extend(self.jump.drain(..).map(|(_, frame)| frame));
        }
    }
}

#[cfg(test)]
const OPUS: WindowAudioFormat = WindowAudioFormat {
    pcm: false,
    sample_rate: 48_000,
    channels: 2,
    frame_duration_ms: 5,
};

#[test]
fn window_audio_confirm_preserves_a_single_early_packet_and_rejects_unseen_tail() {
    use deskpane_protocol::{AudioCodec, MediaDatagramHeader};
    let packet = |seq| Some((
        MediaDatagramHeader::audio_datagram(AudioCodec::Opus, 53, seq, 0, 48),
        vec![0; 48],
    ));
    let now = Instant::now();
    let mut audio = WindowAudio::default();
    audio.confirm(53, OPUS, Some(999));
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
        audio.confirm(53, OPUS, Some(1001));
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
    audio.confirm(53, OPUS, None);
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
    audio.confirm(53, OPUS, Some(0));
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
fn deliver(audio: &mut WindowAudio, seq: Option<u16>, now: Instant) -> Vec<u16> {
    use deskpane_protocol::{AudioCodec, MediaDatagramHeader};
    let packet = seq.map(|seq| (
        MediaDatagramHeader::audio_datagram(AudioCodec::Opus, 53, seq, 0, 48),
        vec![0; 48],
    ));
    audio.drain(packet, now).0.into_iter().map(|(h, _)| h.frame_seq).collect()
}

#[test]
fn player_reuse_requires_same_format_and_uninterrupted_request() {
    let mut audio = WindowAudio::default();
    assert!(!audio.confirm(53, OPUS, Some(1)));
    assert!(audio.confirm(53, OPUS, Some(2)));
    let mono = WindowAudioFormat { channels: 1, ..OPUS };
    assert!(!audio.confirm(53, mono, Some(3)));
    audio.starting();
    assert!(!audio.confirm(53, mono, Some(4)));
}

#[test]
fn announced_reopen_keeps_a_single_queued_notification_without_replaying_it() {
    for duplicate in [false, true] {
        let mut audio = WindowAudio::default();
        audio.confirm(53, OPUS, Some(1000));
        let now = Instant::now();
        assert_eq!(deliver(&mut audio, Some(1000), now), [1000]);
        // 1001 is lost and the only new packet beats Running.
        assert!(deliver(&mut audio, Some(1002), now).is_empty());
        if duplicate {
            assert!(deliver(&mut audio, Some(1002), now).is_empty());
        }
        assert!(audio.confirm(53, OPUS, Some(1002)));
        let ready = now + Duration::from_millis(4);
        assert_eq!(deliver(&mut audio, None, ready), [1002]);
        assert!(audio.confirm(53, OPUS, Some(1002)));
        assert!(deliver(&mut audio, Some(1002), ready).is_empty());
        assert!(deliver(&mut audio, None, ready + Duration::from_millis(9)).is_empty());
        assert_eq!(deliver(&mut audio, Some(1003), ready + Duration::from_millis(10)), [1003]);
    }
}

#[test]
fn announced_reopen_discards_old_pending_packets_across_wrap() {
    let mut audio = WindowAudio::default();
    audio.confirm(53, OPUS, Some(65534));
    let now = Instant::now();
    assert!(deliver(&mut audio, Some(65535), now).is_empty());
    assert!(deliver(&mut audio, Some(1), now).is_empty());
    audio.confirm(53, OPUS, Some(0));
    assert_eq!(deliver(&mut audio, Some(0), now), [0, 1]);
    assert!(deliver(&mut audio, None, now + Duration::from_millis(10)).is_empty());
}

#[test]
fn announced_reopen_after_half_range_delivers_short_notifications_once() {
    for (previous, first) in [(1000, 33_769), (40_000, 7233), (1000, 33_770)] {
        for early in 0..=2 {
            let mut audio = WindowAudio::default();
            let start = Instant::now();
            let now = start + Duration::from_secs(165);
            audio.confirm_at(53, OPUS, Some(previous), start);
            assert_eq!(deliver(&mut audio, Some(previous), start), [previous]);
            for seq in (first..first + early).rev() {
                assert!(deliver(&mut audio, Some(seq), now).is_empty());
            }
            assert!(audio.confirm_at(53, OPUS, Some(first), now));
            let played = deliver(&mut audio, (early == 0).then_some(first), now);
            let next = first + early.max(1);
            assert!(played.into_iter().eq(first..next));
            assert!(audio.confirm_at(53, OPUS, Some(first), now));
            for late in [first, first - 1, previous - 2, previous - 1, previous] {
                assert!(deliver(&mut audio, Some(late), now).is_empty());
            }
            let later = now + Duration::from_millis(9);
            assert!(deliver(&mut audio, None, later).is_empty());
            assert_eq!(deliver(&mut audio, Some(next), later), [next]);
        }
    }
}

#[test]
fn announced_reopen_keeps_the_packet_across_the_half_range_split() {
    let played = [[33_768, 33_769], [33_769, 33_768]].map(|order| {
        let mut audio = WindowAudio::default();
        let start = Instant::now();
        let running = start + Duration::from_secs(165);
        audio.confirm_at(53, OPUS, Some(1000), start);
        assert_eq!(deliver(&mut audio, Some(1000), start), [1000]);
        for (seq, ms) in order.into_iter().zip([6, 4]) {
            assert!(deliver(&mut audio, Some(seq), running - Duration::from_millis(ms)).is_empty());
        }
        assert!(audio.confirm_at(53, OPUS, Some(33_769), running));
        let frames = deliver(&mut audio, None, running);
        assert!(audio.confirm_at(53, OPUS, Some(33_769), running));
        assert!(deliver(&mut audio, None, running + Duration::from_millis(9)).is_empty());
        frames
    });
    assert_eq!(played, [vec![33_769], vec![33_769]]);
}

#[test]
fn announced_reopen_rejects_a_rewind_and_recovers_a_sustained_gap() {
    let mut audio = WindowAudio::default();
    let start = Instant::now();
    audio.confirm_at(53, OPUS, Some(999), start);
    assert_eq!(deliver(&mut audio, Some(999), start), [999]);
    assert_eq!(deliver(&mut audio, Some(1000), start), [1000]);
    let now = start + Duration::from_secs(165);
    // A delayed boundary for a packet already played would need a full wrap.
    assert!(audio.confirm_at(53, OPUS, Some(1000), now));
    assert!(deliver(&mut audio, Some(1000), now).is_empty());
    assert!(audio.confirm_at(53, OPUS, Some(33_769), now));
    assert!(deliver(&mut audio, None, now).is_empty());
    // Lost the first 40 packets before the control message arrived.
    let mut played = vec![];
    for offset in 0..4 {
        let at = now + Duration::from_millis(u64::from(offset) * 5);
        played.extend(deliver(&mut audio, Some(33_809 + offset), at));
    }
    assert_eq!(played, [33_809, 33_810, 33_811, 33_812]);
}

#[test]
fn announced_stream_recovers_after_half_the_sequence_space_was_lost() {
    let mut audio = WindowAudio::default();
    audio.confirm(53, OPUS, Some(1000));
    let now = Instant::now();
    assert_eq!(deliver(&mut audio, Some(1000), now), [1000]);
    let resumed = now + Duration::from_millis(32_769 * 5);
    let mut played = Vec::new();
    for offset in 0..3 {
        let at = resumed + Duration::from_millis(u64::from(offset) * 5);
        played.extend(deliver(&mut audio, Some(33_769 + offset), at));
    }
    assert_eq!(played, [33_769, 33_770, 33_771]);
}

#[cfg(test)]
mod legacy {
    use super::*;

    fn replay(packets: &[(u64, u16)], running_ms: u64) -> Vec<u16> {
        let mut audio = WindowAudio::default();
        audio.starting();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut played = Vec::new();
        let split = packets.partition_point(|&(ms, _)| ms < running_ms);
        for &(ms, seq) in &packets[..split] {
            assert!(deliver(&mut audio, Some(seq), at(ms)).is_empty());
        }
        audio.confirm(53, OPUS, None);
        played.extend(deliver(&mut audio, None, at(running_ms)));
        for &(ms, seq) in &packets[split..] {
            played.extend(deliver(&mut audio, Some(seq), at(ms)));
        }
        let end = running_ms.max(packets.last().unwrap().0);
        played.extend(deliver(&mut audio, None, at(end + 8)));
        played
    }

    #[test]
    fn delayed_running_preserves_elapsed_loss_between_buffered_packets() {
        for running_ms in [0, 225] {
            assert_eq!(replay(&[(0, 1), (205, 42), (210, 43)], running_ms), [1, 42, 43]);
        }
    }

    #[test]
    fn delayed_running_does_not_turn_old_packets_into_a_fresh_jump() {
        let packets = [(0, 1000), (5, 1001), (115, 1002), (120, 1)];
        let played = [0, 110, 125].map(|running_ms| replay(&packets, running_ms));
        assert_eq!(played, [vec![1], vec![1], vec![1]]);
    }

    #[test]
    fn buffered_jump_keeps_the_inclusive_hundred_millisecond_limit() {
        for running_ms in [0, 125] {
            assert_eq!(replay(&[(0, 1000), (5, 1002), (100, 1001)], running_ms), [1000, 1001, 1002]);
            assert!(replay(&[(0, 1000), (5, 1001), (101, 1002)], running_ms).is_empty());
        }
    }

    #[test]
    fn pending_packets_can_fill_a_gap_before_playout_starts() {
        assert_eq!(replay(&[(0, 2), (10, 3), (15, 1)], 125), [1, 2, 3]);
    }

    #[test]
    fn endpoint_reopen_keeps_the_live_cursor_through_wrap() {
        let mut audio = WindowAudio::default();
        audio.starting();
        audio.confirm(53, OPUS, None);
        // End the initial five seconds of playback at the real reopen
        // time. The rest of this trace uses a simulated packet clock.
        let mut now = Instant::now() - Duration::from_millis(5100);
        for seq in 1..=1000 {
            now += Duration::from_millis(5);
            assert_eq!(deliver(&mut audio, Some(seq), now), [seq]);
        }

        // A capture interruption reopens the endpoint in the same sender.
        // Running repeats without Starting and numbering continues.
        now += Duration::from_millis(100);
        audio.confirm(53, OPUS, None);
        let mut first = None;
        let mut played = 0;
        for offset in 1..=64_537u32 {
            now += Duration::from_millis(5);
            let seq = 1000u16.wrapping_add(offset as u16);
            let frames = deliver(&mut audio, Some(seq), now);
            if !frames.is_empty() {
                first.get_or_insert(offset);
                assert_eq!(frames, [seq]);
                played += 1;
            }
        }
        assert_eq!((first, played), (Some(1), 64_537));

        // An explicit request restarts from one, even on the same wire ID.
        audio.starting();
        audio.confirm(53, OPUS, None);
        assert_eq!(deliver(&mut audio, Some(1), now), [1]);
    }

    #[test]
    fn sustained_startup_loss_resynchronizes_within_two_frames() {
        let mut audio = WindowAudio::default();
        let start = Instant::now();
        // Lose 1 through 40. Packet 41 beats both control messages.
        assert!(deliver(&mut audio, Some(41), start).is_empty());
        audio.starting();
        audio.confirm(53, OPUS, None);
        let mut frames = deliver(&mut audio, None, start);
        let mut delay = None;
        for seq in 42..=2041 {
            let elapsed = Duration::from_millis(u64::from(seq - 41) * 5);
            frames.extend(deliver(&mut audio, Some(seq), start + elapsed));
            if !frames.is_empty() {
                delay.get_or_insert(elapsed);
            }
        }
        assert_eq!((delay, frames.len()), (Some(Duration::from_millis(10)), 2001));
        assert!(frames.into_iter().eq(41..=2041));
    }

    #[test]
    fn far_packets_need_fresh_distinct_evidence_and_can_arrive_out_of_order() {
        let mut audio = WindowAudio::default();
        audio.confirm(53, OPUS, None);
        let now = Instant::now();
        for seq in [1000, 1000, 1000, 1001] {
            assert!(deliver(&mut audio, Some(seq), now).is_empty());
        }
        assert!(deliver(&mut audio, None, now + Duration::from_millis(9)).is_empty());
        let later = now + Duration::from_millis(150);
        assert!(deliver(&mut audio, Some(1002), later).is_empty());
        assert!(deliver(&mut audio, Some(43), later).is_empty());
        assert!(deliver(&mut audio, Some(41), later).is_empty());
        assert_eq!(deliver(&mut audio, Some(42), later), [41, 42, 43]);
        assert!(deliver(&mut audio, Some(1003), later).is_empty());
        assert_eq!(deliver(&mut audio, Some(44), later), [44]);
        assert!(deliver(&mut audio, None, later + Duration::from_millis(10)).is_empty());
    }

    #[test]
    fn sustained_low_sequences_can_recover_after_a_misleading_old_burst() {
        let mut audio = WindowAudio::default();
        audio.confirm(53, OPUS, None);
        let now = Instant::now();
        // Several delayed packets can be indistinguishable from a real gap.
        for seq in 1000..=1002 {
            deliver(&mut audio, Some(seq), now);
        }
        for seq in 1..=202 {
            let at = now + Duration::from_millis(u64::from(seq) * 5);
            assert!(deliver(&mut audio, Some(seq), at).is_empty());
        }
        assert_eq!(deliver(&mut audio, Some(203), now + Duration::from_millis(1015)), [201, 202, 203]);
        assert_eq!(deliver(&mut audio, Some(204), now + Duration::from_millis(1020)), [204]);
    }

    fn single_notification(order: [u16; 2]) {
        let mut audio = WindowAudio::default();
        let now = Instant::now();
        for seq in order {
            assert!(deliver(&mut audio, Some(seq), now).is_empty());
        }
        audio.starting();
        audio.confirm(53, OPUS, None);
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
        audio.confirm(53, OPUS, None);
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
        audio.confirm(53, OPUS, None);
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
        audio.confirm(53, OPUS, None);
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
        audio.confirm(53, OPUS, None);
        assert!(deliver(&mut audio, None, later).is_empty());
        assert_eq!(deliver(&mut audio, None, later + Duration::from_millis(8)), [101]);
    }

    #[test]
    fn first_packet_can_fill_the_gap_before_timeout() {
        let mut audio = WindowAudio::default();
        audio.confirm(53, OPUS, None);
        let now = Instant::now();
        assert!(deliver(&mut audio, Some(2), now).is_empty());
        assert_eq!(deliver(&mut audio, Some(1), now + Duration::from_millis(5)), [1, 2]);
    }
}
