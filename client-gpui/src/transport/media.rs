use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_iroh::{
    Connection,
    iroh::TransportAddr,
};
use deskpane_protocol::{MediaDatagramHeader, MediaKind, VideoCodec};
use tokio::task::JoinSet;

use crate::bridge::NativeBridge;
use crate::sync::SharedQpcUnwrapper;
use deskpane_protocol::messages::{TraceStage, VideoTrace};
mod audio;
pub(crate) use audio::{WindowAudio, WindowAudioFormat};
#[cfg(test)]
mod held;
mod reader;
#[cfg(test)]
mod resume;

#[derive(Debug, Clone, Copy, Default)]
pub struct NetworkVideoMetrics {
    pub codec: Option<VideoCodec>,
    pub bitrate_mbps: f64,
    pub rx_fps: f64,
    pub frames_received: u64,
    pub sequence_gaps: u64,
    pub idr_requests: u64,
    pub bt601_full_range: bool,
    pub reordered: u64,
    pub late: u64,
    pub incomplete: u64,
    pub header_timeouts: u64,
    pub payload_timeouts: u64,
    pub read_errors: u64,
    pub invalid_frames: u64,
    pub keys_received: u64,
    pub first_key: Option<(u32, u16, Instant)>,
    pub recovered: u64,
    pub pcm_lan: bool,
    pub path: &'static str,
}

// Decoder callbacks return this tag with the actual presentation buffer.
// Preserve the low 48 bits used by the epoch and frame sequence.
pub(crate) const EMBEDDED_CURSOR_TAG: u64 = 1 << 59;

pub(crate) fn decoder_tag(header: MediaDatagramHeader) -> u64 {
    (1u64 << 63) | (u64::from(header.marks_ltr()) << 62)
        | (u64::from(header.uses_ltr()) << 61) | (u64::from(header.is_idr()) << 60)
        | (u64::from(header.has_embedded_cursor()) * EMBEDDED_CURSOR_TAG)
        | (u64::from(header.video_epoch().unwrap_or(0)) << 16) | u64::from(header.frame_seq)
}

pub(crate) type Frame = (MediaDatagramHeader, Vec<u8>);
const REORDER: Duration = Duration::from_millis(22);
const MAX_PENDING: usize = 4;
const READ_LIMIT: Duration = Duration::from_millis(200);
// Leave room for decode and presentation before the 750ms UI watchdog.
const STARTUP_LIMIT: Duration = Duration::from_millis(600);

/// One owner drains complete access units to Swift. The former per-reader
/// dispatch could invert two frames even after the sequence check.
#[derive(Default)]
struct Order {
    epoch: Option<u32>,
    last: Option<u16>,
    waiting: Vec<Frame>,
    dropped_ahead: Option<u16>,
    since: Option<Instant>,
    broken: bool,
    metrics: NetworkVideoMetrics,
}

impl Order {
    // Only a failed read of the exact next frame in the active chain
    // proves a gap on a desktop that may immediately go idle.
    fn incomplete(&mut self, row: &VideoTrace) {
        if row.epoch.is_some() && row.epoch == self.epoch
            && self.last.is_some_and(|n| row.seq == Some(n.wrapping_add(1)))
        {
            self.fail();
        }
    }

    fn fail(&mut self) {
        self.waiting.clear();
        self.dropped_ahead = None;
        self.since = None;
        if !self.broken {
            self.metrics.sequence_gaps += 1;
        }
        self.broken = true;
    }

    fn deadline(&self) -> Option<Instant> {
        self.since.map(|start| {
            start
                + if self.last.is_none() {
                    STARTUP_LIMIT
                } else {
                    REORDER
                }
        })
    }

    fn expire(&mut self, now: Instant) {
        if self.deadline().is_some_and(|end| now >= end) {
            self.fail();
        }
    }

    fn accept(&mut self, frame: Frame, now: Instant) -> Vec<Frame> {
        let h = frame.0;
        let epoch = h.video_epoch().unwrap_or(0);
        if self.epoch != Some(epoch) {
            if self
                .epoch
                .is_some_and(|old| (epoch.wrapping_sub(old) & 0xff_ffff) >= 0x80_0000)
            {
                self.metrics.late += 1;
                return vec![];
            }
            self.epoch = Some(epoch);
            self.last = None;
            self.since = None;
            self.dropped_ahead = None;
            self.waiting.clear();
        }
        let seq = h.frame_seq;
        let distance = self.last.map(|prev| seq.wrapping_sub(prev));
        if let Some(end) = self.deadline().filter(|end| now >= *end) {
            // The completed read can win select! in the timer's own tick. Drain
            // only a fully contiguous chain already in hand. Never wait longer,
            // revive a fired timer or admit a stale frame after a long stall.
            let ready = now - end < Duration::from_millis(1)
                && distance == Some(1)
                && !h.is_idr()
                && !h.uses_ltr()
                && self.dropped_ahead.is_none()
                && !self.waiting.is_empty()
                && (1..=self.waiting.len()).all(|i| {
                    self.waiting.iter().any(|(p, _)| p.frame_seq == seq.wrapping_add(i as u16))
                });
            if !ready {
                self.fail();
            }
        }
        if distance.is_some_and(|n| n == 0 || n >= 0x8000)
            || self.waiting.iter().any(|(p, _)| p.frame_seq == seq)
        {
            self.metrics.late += 1;
            return vec![];
        }
        // LTR is a P slice in an existing decoder, never a cold start.
        if h.uses_ltr()
            && (h.is_idr()
                || h.marks_ltr()
                || epoch == 0
                || h.video_codec() != Some(VideoCodec::Hevc)
                || !distance.is_some_and(|n| n <= 7))
        {
            self.fail();
            return vec![];
        }
        if h.is_idr() || h.uses_ltr() {
            if self.last.is_none() {
                self.metrics.first_key = Some((epoch, seq, now));
                self.since = self.since.map(|_| now);
            }
            if distance.is_some_and(|n| n > 1) && !self.broken {
                self.metrics.sequence_gaps += 1;
            }
            if self.broken {
                self.metrics.recovered += 1;
            }
            self.broken = false;
            self.waiting
                .retain(|(p, _)| (1..0x8000).contains(&p.frame_seq.wrapping_sub(seq)));
        } else if self.broken && self.last.is_some() {
            return vec![];
        } else if distance != Some(1) {
            self.metrics.reordered += 1;
            // A fifth delta cannot force a new epoch while the first
            // key is still arriving. Keep only the bounded leading chain.
            if self.last.is_none() && self.waiting.len() >= MAX_PENDING {
                if self
                    .dropped_ahead
                    .is_none_or(|s| seq.wrapping_sub(s) < 0x8000)
                {
                    self.dropped_ahead = Some(seq);
                }
                self.metrics.late += 1;
                return vec![];
            }
            if self.waiting.len() >= MAX_PENDING
                || distance.is_some_and(|n| n as usize > MAX_PENDING + 1)
            {
                self.fail();
            } else {
                self.waiting.push(frame);
                self.since.get_or_insert(now);
            }
            return vec![];
        }
        let mut ready = vec![frame];
        let mut last = seq;
        while let Some(i) = self
            .waiting
            .iter()
            .position(|(p, _)| p.frame_seq == last.wrapping_add(1))
        {
            ready.push(self.waiting.swap_remove(i));
            last = last.wrapping_add(1);
        }
        self.last = Some(last);
        // Even if the desktop stops changing after overflow, a missing
        // tail still expires on the normal deadline once the key arrives.
        self.dropped_ahead = self
            .dropped_ahead
            .filter(|s| (1..0x8000).contains(&s.wrapping_sub(last)));
        if self.waiting.is_empty() && self.dropped_ahead.is_none() {
            self.since = None;
        }
        ready
    }
}

pub fn spawn_iroh_media_receiver(
    conn: Connection,
    bridge: Arc<NativeBridge>,
    on_need_idr: Arc<dyn Fn(u32) + Send + Sync>,
    on_metrics: Arc<dyn Fn(u16, NetworkVideoMetrics) + Send + Sync>,
    on_trace: Arc<dyn Fn(Vec<VideoTrace>) + Send + Sync>,
    is_current: impl Fn() -> bool + Send + Sync + 'static,
) -> tokio::task::JoinHandle<()> {
    spawn_iroh_stream_media_receiver(
        MediaRoute::Desktop,
        conn,
        bridge,
        on_need_idr,
        on_metrics,
        on_trace,
        is_current,
    )
}

pub(crate) enum MediaRoute {
    Desktop,
    Window {
        wire_id: u16,
        slot: u16,
        audio: Box<WindowAudioSink>,
        audio_ready: Arc<tokio::sync::Notify>,
    },
}

type WindowAudioSink = dyn Fn(Option<Frame>, &SharedQpcUnwrapper) -> Option<Instant> + Send + Sync;

/// The Host may reassign a requested stream ID. Demultiplex using its
/// assigned ID and decode into a separate local slot across all Hosts.
pub(crate) fn spawn_iroh_stream_media_receiver(
    route: MediaRoute,
    conn: Connection,
    bridge: Arc<NativeBridge>,
    on_need_idr: Arc<dyn Fn(u32) + Send + Sync>,
    on_metrics: Arc<dyn Fn(u16, NetworkVideoMetrics) + Send + Sync>,
    on_trace: Arc<dyn Fn(Vec<VideoTrace>) + Send + Sync>,
    is_current: impl Fn() -> bool + Send + Sync + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let qpc = Arc::new(SharedQpcUnwrapper::new());
        let (wire_id, target_stream_id) = match &route {
            MediaRoute::Desktop => (0, 0),
            MediaRoute::Window { wire_id, slot, .. } => (*wire_id, *slot),
        };
        let qpc_audio = qpc.clone();
        let datagram_loop = async {
            let mut audio = audio::Reorder::default();
            let mut reorder_deadline: Option<Instant> = None;
            loop {
                let packet = tokio::select! {
                    // After a late wake-up the missing packet may already be here.
                    // Read it before its deadline gives it up.
                    biased;
                    () = async {
                        match &route {
                            MediaRoute::Window { audio_ready, .. } => audio_ready.notified().await,
                            MediaRoute::Desktop => std::future::pending().await,
                        }
                    } => None,
                    bytes = conn.read_datagram() => {
                        let Ok(bytes) = bytes else { break };
                        match MediaDatagramHeader::decode_packet(&bytes) {
                            Ok((h, payload)) if h.valid_audio(payload.len())
                                && (target_stream_id == 0 || h.stream_id == wire_id) => {
                                Some((h, payload.to_vec()))
                            }
                            _ => {
                                audio.invalid += 1;
                                None
                            }
                        }
                    }
                    () = async {
                        if let Some(at) = reorder_deadline {
                            tokio::time::sleep_until(at.into()).await;
                        }
                    }, if reorder_deadline.is_some() => None,
                };
                if let MediaRoute::Window { audio, .. } = &route {
                    reorder_deadline = audio(packet, &qpc_audio);
                    continue;
                }
                for (h, payload) in audio.drain(packet, Instant::now()) {
                    let ts_us = qpc_audio.unwrap(h.capture_ts_us).unwrap_or(0);
                    if !is_current() { return; }
                    let pcm = h.kind == MediaKind::PcmAudio;
                    let _ = bridge.push_network_audio_packet(
                        pcm, h.stream_id, h.frame_seq, ts_us, &payload,
                    );
                }
                reorder_deadline = audio.deadline;
            }
        };
        let verified = deskpane_iroh::pcm::monitor(conn.clone());
        let uni_loop = async {
            let mut reads = JoinSet::new();
            let mut trace = deskpane_iroh::trace::TraceRing::default();
            let mut bursts = 0;
            let mut order = Order::default();
            let mut window = Instant::now();
            let (mut bytes, mut count) = (0u64, 0u64);
            let mut timer = tokio::time::interval(Duration::from_millis(500));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let broken = order.broken;
                let deadline = order.deadline();
                tokio::select! {
                    incoming = conn.accept_uni(), if reads.len() < 6 => {
                        let Ok(recv) = incoming else {break};
                        let healthy = order.epoch.filter(|_| order.last.is_some() && !order.broken);
                        let accepted=Instant::now();
                        let slots_at_accept = (reads.len()+1) as u8;
                        reads.spawn(async move {
                            let start=Instant::now();
                            let mut row=VideoTrace{
                                uni:Some(recv.id().index()),
                                queue_us:accepted.elapsed().as_micros() as u64,
                                read:Some(deskpane_protocol::messages::VideoReadTrace{slots_at_accept,..Default::default()}),
                                ..Default::default()
                            };
                            let result=reader::quic_for_stream(wire_id,recv,healthy,&mut row).await;
                            row.elapsed_us=start.elapsed().as_micros() as u64;
                            if let Err(ref failure)=result{
                                use reader::Failure;
                                row.stage=match failure{
                                    Failure::HeaderTimeout=>TraceStage::HeaderTimeout,
                                    Failure::PayloadTimeout=>TraceStage::PayloadTimeout,
                                    Failure::Transport=>row.stage,
                                    Failure::Invalid=>TraceStage::Invalid,
                                };
                            }
                            (result,row)
                        });
                    }
                    result = reads.join_next(), if !reads.is_empty() => {
                        let (result,mut row)=match result{
                            Some(Ok((out,row)))=>(Some(Ok::<_,()>(out)),row),
                            _=>(None,VideoTrace{stage:TraceStage::ReadFailed,..Default::default()}),
                        };
                        let before=(order.metrics.reordered,order.metrics.late);
                        match result {
                            Some(Ok(Ok((h,payload)))) => {
                                order.metrics.keys_received += u64::from(h.is_idr());
                                bytes += payload.len() as u64;
                                count += 1;
                                order.metrics.frames_received += 1;
                                order.metrics.codec = h.video_codec();
                                order.metrics.bt601_full_range = h.is_bt601_full_range();
                                for (header, data) in order.accept((h,payload),Instant::now()) {
                                    let tag = decoder_tag(header);
                                    let ts_us = qpc.unwrap(header.capture_ts_us).unwrap_or(0);
                                    if !is_current() { return; }
                                    if bridge.push_network_video_au(target_stream_id, header.video_codec().unwrap_or(VideoCodec::Hevc),
                                        &data, ts_us, tag, header.is_idr()).is_err() {
                                        order.fail();
                                        break;
                                    }
                                }
                            }
                            failure => {
                                use reader::Failure;
                                order.metrics.incomplete += 1;
                                order.incomplete(&row);
                                match failure {
                                    Some(Ok(Err(Failure::HeaderTimeout))) => order.metrics.header_timeouts += 1,
                                    Some(Ok(Err(Failure::PayloadTimeout))) => order.metrics.payload_timeouts += 1,
                                    Some(Ok(Err(Failure::Invalid))) => order.metrics.invalid_frames += 1,
                                    _ => order.metrics.read_errors += 1,
                                }
                            }
                        }
                        if order.metrics.reordered>before.0 {row.stage=TraceStage::Reorder;}
                        if order.metrics.late>before.1 {row.stage=TraceStage::Late;}
                        trace.record(row,Some(&conn));
                    }
                    _ = async { if let Some(d) = deadline { tokio::time::sleep_until(d.into()).await; } }, if deadline.is_some() => order.expire(Instant::now()),
                    _ = timer.tick() => {
                        let secs = window.elapsed().as_secs_f64();
                        if secs >= 0.4 {
                            order.metrics.rx_fps = count as f64 / secs;
                            order.metrics.bitrate_mbps = bytes as f64 * 8e-6 / secs;
                            order.metrics.path = conn.paths().iter().find(|p|p.is_selected())
                                .map(|p| match p.remote_addr(){
                                    TransportAddr::Ip(ip) if ip.is_ipv4() => "direct_ipv4",
                                    TransportAddr::Ip(_) => "direct_ipv6",
                                    TransportAddr::Relay(_) => "relay",
                                    _ => "other",
                                }).unwrap_or("unknown");
                            order.metrics.pcm_lan = verified
                                .borrow()
                                .is_some_and(|sa| Some(sa) == deskpane_iroh::pcm::candidate(&conn));
                            on_metrics(target_stream_id, order.metrics);
                            bytes = 0; count = 0; window = Instant::now();
                        }
                    }
                }
                if order.broken && !broken {
                    order.metrics.idr_requests += 1;
                    trace.record(
                        VideoTrace {
                            stage: TraceStage::Gap,
                            epoch: order.epoch,
                            seq: order.last.map(|v| v.wrapping_add(1)),
                            ..Default::default()
                        },
                        Some(&conn),
                    );
                    on_need_idr(order.epoch.unwrap_or(0));
                }
                if let Some(rows) = trace.take() {
                    on_trace(rows);
                    // Each visibility restart creates a new host producer
                    // on this same connection. Bound follow-up evidence.
                    bursts += 1;
                    if bursts < 8 {
                        trace.rearm();
                    }
                }
            }
        };
        tokio::select! { _ = datagram_loop => {}, _ = uni_loop => {} }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame(seq: u16, key: bool, epoch: u32) -> Frame {
        let mut h = MediaDatagramHeader::video_uni_frame(0, seq, 0, VideoCodec::Hevc, 1, key, true);
        h.set_video_epoch(epoch);
        (h, vec![1])
    }

    #[test]
    fn window_cursor_tag_follows_the_frame_across_sequence_wrap() {
        let mut old = frame(u16::MAX, true, 18).0;
        old.stream_id = 52;
        let mut new = frame(0, false, 18).0;
        new.stream_id = 52;
        new.set_embedded_cursor();
        assert_eq!(decoder_tag(old) & EMBEDDED_CURSOR_TAG, 0);
        assert_ne!(decoder_tag(new) & EMBEDDED_CURSOR_TAG, 0);
        assert_eq!((decoder_tag(new) >> 16) as u32, 18);
        assert_eq!(decoder_tag(new) as u16, 0);
    }

    #[test]
    fn only_the_current_next_missing_frame_can_break_an_idle_chain() {
        let mut q = Order::default();
        q.accept(frame(109, true, 18), Instant::now());
        let missing = VideoTrace { epoch: Some(18), seq: Some(110), ..Default::default() };
        q.incomplete(&VideoTrace { epoch: Some(17), ..missing });
        q.incomplete(&VideoTrace { seq: Some(109), ..missing });
        q.incomplete(&VideoTrace { seq: None, ..missing });
        assert!(!q.broken);
        q.incomplete(&missing);
        q.incomplete(&missing);
        assert!(q.broken);
        assert_eq!(q.metrics.sequence_gaps, 1);
        assert_eq!(q.accept(frame(1, true, 19), Instant::now()).len(), 1);
        q.incomplete(&missing);
        assert!(!q.broken);
    }

    #[test]
    fn long_term_recovery_bridges_a_gap_only_in_the_existing_decoder() {
        let mut q = Order::default();
        let now = Instant::now();
        let repair = |s, e| {
            let mut f = frame(s, false, e);
            f.0.set_ltr(false, true);
            f
        };
        assert!(q.accept(repair(3, 1), now).is_empty());
        assert_eq!(q.accept(frame(4, true, 1), now).len(), 1);
        q.fail();
        assert_eq!(q.accept(repair(8, 1), now).len(), 1);
        assert_eq!(q.accept(frame(9, false, 1), now).len(), 1);
        assert!(q.accept(repair(18, 1), now).is_empty());
        assert!(q.accept(repair(19, 2), now).is_empty());
        assert!(q.accept(repair(10, 1), now).is_empty());
    }

    #[test]
    fn startup_waits_for_a_slow_key_before_declaring_a_gap() {
        let start = Instant::now();
        let mut q = Order::default();
        assert!(q.accept(frame(2, false, 5), start).is_empty());
        q.expire(start + REORDER);
        assert!(!q.broken, "a slow initial key is not a broken decoder");
        let ready = q.accept(frame(1, true, 5), start + Duration::from_millis(290));
        assert_eq!(ready.len(), 2);
        assert_eq!(q.metrics.sequence_gaps, 0);
        assert!(
            q.accept(frame(4, false, 5), start + Duration::from_millis(310))
                .is_empty()
        );
        q.expire(start + Duration::from_millis(350));
        assert!(q.broken, "real loss after startup keeps the short deadline");
    }

    #[test]
    fn startup_overflow_and_loss_are_bounded_across_desktop_switches() {
        let now = Instant::now();
        let mut q = Order::default();
        for seq in 2..20 {
            assert!(q.accept(frame(seq, false, 1), now).is_empty());
            assert!(q.waiting.len() <= MAX_PENDING);
        }
        assert!(!q.broken);
        let late = now + Duration::from_millis(270);
        assert_eq!(q.accept(frame(1, true, 1), late).len(), MAX_PENDING + 1);
        q.expire(late + REORDER);
        assert!(q.broken);
        assert!(q.accept(frame(2, false, 2), late).is_empty());
        assert!(q.accept(frame(20, true, 1), late).is_empty());
        assert_eq!(q.accept(frame(1, true, 2), late).len(), 2);
        assert!(!q.broken);
        assert!(q.accept(frame(2, false, 3), late).is_empty());
        q.expire(late + STARTUP_LIMIT);
        assert!(q.broken && q.waiting.is_empty());
    }

    #[test]
    fn inversion_wrap_and_stale_idr() {
        let mut q = Order::default();
        let now = Instant::now();
        assert!(q.accept(frame(0, false, 1), now).is_empty());
        assert_eq!(q.accept(frame(65535, true, 1), now).len(), 2);
        assert!(q.accept(frame(2, false, 1), now).is_empty());
        let got = q.accept(frame(1, false, 1), now);
        assert_eq!((got[0].0.frame_seq, got[1].0.frame_seq), (1, 2));
        assert!(q.accept(frame(1, true, 1), now).is_empty());
        assert_eq!(q.metrics.sequence_gaps, 0);
        assert_eq!(q.accept(frame(1, true, 2), now).len(), 1);
        assert!(q.accept(frame(5, true, 1), now).is_empty());
    }

    #[test]
    fn completed_chain_wins_the_deadline_race_without_extending_the_timer() {
        // Loopback trace: 492 at 13.040282, 493 at 13.054472 and 491 at 13.062425.
        let now = Instant::now();
        let setup = |last: u16, second: u16| {
            let mut q = Order::default();
            q.accept(frame(last, true, 7), now);
            q.accept(frame(last.wrapping_add(2), false, 7), now);
            q.accept(frame(second, false, 7), now + Duration::from_micros(14_190));
            assert_eq!(q.deadline(), Some(now + REORDER));
            q
        };
        let arrived = now + Duration::from_micros(22_143);
        for (last, second) in [(490, 493), (65534, 1)] {
            let mut q = setup(last, second);
            let ready = q.accept(frame(last.wrapping_add(1), false, 7), arrived);
            assert_eq!(ready.len(), 3);
            assert_eq!(q.last, Some(second));
            assert!(!q.broken && q.deadline().is_none());
            assert_eq!(q.metrics.sequence_gaps, 0);
        }
        // A missing suffix, stale completion or already-fired timer is still loss.
        let mut hole = setup(490, 494);
        assert!(hole.accept(frame(491, false, 7), arrived).is_empty());
        assert!(hole.broken);
        let mut stale = setup(490, 493);
        let too_late = now + REORDER + Duration::from_millis(2);
        assert!(stale.accept(frame(491, false, 7), too_late).is_empty());
        assert!(stale.broken);
        let mut timer = setup(490, 493);
        timer.expire(now + REORDER);
        assert!(timer.accept(frame(491, false, 7), arrived).is_empty());
        assert!(timer.broken);
    }

    #[test]
    fn expiry_and_capacity_break_dependency_until_key() {
        let mut q = Order::default();
        let now = Instant::now();
        q.accept(frame(1, true, 1), now);
        q.accept(frame(3, false, 1), now);
        q.expire(now + REORDER);
        assert!(q.accept(frame(2, false, 1), now + REORDER).is_empty());
        assert!(q.accept(frame(4, false, 1), now + REORDER).is_empty());
        assert_eq!(q.accept(frame(5, true, 1), now + REORDER).len(), 1);
        assert_eq!(q.metrics.recovered, 1);
        q.accept(frame(17, false, 1), now + REORDER);
        assert!(q.broken && q.waiting.is_empty());
    }
}
