use super::{Duration, Frame, Instant, MediaKind};
use std::collections::VecDeque;

#[derive(Default)]
pub(crate) struct WindowAudio {
    pending: VecDeque<(Instant, Frame)>,
    active: Option<(bool, Reorder)>,
}

impl WindowAudio {
    pub fn starting(&mut self) {
        // Keep packets that beat Starting as well as Running.
        self.active = None;
    }

    /// Datagram delivery can beat Running on the reliable control stream.
    /// Wait for the player's codec and the Host's sequence boundary before
    /// touching the reorder cursor, even for a single short notification.
    pub fn confirm(&mut self, stream_id: u16, pcm: bool, first_seq: Option<u16>) {
        // Without a boundary, learn the first packet afresh. This also
        // supports legacy Hosts restarting at one well before idle reset.
        let mut reorder = Reorder::default();
        if let Some(first_seq) = first_seq {
            reorder.begin_window(stream_id, first_seq);
        }
        self.active = Some((pcm, reorder));
    }

    pub fn drain(&mut self, packet: Option<Frame>, now: Instant) -> (Vec<Frame>, Option<Instant>) {
        const MAX_PENDING: usize = 32;
        const MAX_AGE: Duration = Duration::from_millis(250);
        while self.pending.front().is_some_and(|(at, _)| now.duration_since(*at) > MAX_AGE) {
            self.pending.pop_front();
        }
        let Some((pcm, reorder)) = &mut self.active else {
            if let Some(frame) = packet {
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

#[derive(Default)]
pub(super) struct Reorder {
    pub deadline: Option<Instant>,
    pub invalid: u64,
    pub reordered: u64,
    pub late: u64,
    pub missing: u64,
    window: bool,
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
    fn begin_window(&mut self, stream_id: u16, first_seq: u16) {
        self.stream = Some(stream_id);
        self.next = first_seq;
        self.window = true;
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
            || (!self.window && self.last.is_some_and(|t| now.duration_since(t) > Duration::from_secs(1)))
        {
            self.queue.clear();
            self.deadline = None;
            self.stream = Some(h.stream_id);
            self.next = h.frame_seq;
        }
        let delta = h.frame_seq.wrapping_sub(self.next);
        if delta >= 0x8000 || self.queue.iter().any(|(v, _)| v.frame_seq == h.frame_seq) {
            self.late += 1;
            return;
        }
        self.last = Some(now);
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
