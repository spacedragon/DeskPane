use crate::{iroh::Watcher, Connection};
use deskpane_protocol::messages::{QuicDelta, TraceStage, VideoTrace};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// A single bounded burst per producer / receiving connection. Stop sampling
/// completely after dispatch. No lock or network wait on the encode path.
pub struct TraceRing {
    start: Instant,
    trigger: Option<Instant>,
    previous: Option<(Instant, QuicDelta)>,
    rows: VecDeque<VideoTrace>,
    sent: bool,
}
impl Default for TraceRing {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            trigger: None,
            previous: None,
            rows: VecDeque::with_capacity(24),
            sent: false,
        }
    }
}
impl TraceRing {
    /// A visibility restart may start a new burst on the receiver. Keep
    /// the connection's monotonic origin and discard the previous sample.
    pub fn rearm(&mut self) {
        self.trigger = None;
        self.previous = None;
        self.rows.clear();
        self.sent = false;
    }

    pub fn record(&mut self, mut row: VideoTrace, conn: Option<&Connection>) {
        if self.sent || self.rows.len() >= 24 {
            return;
        }
        let now = Instant::now();
        let anomaly = !matches!(
            row.stage,
            TraceStage::Complete | TraceStage::Reorder | TraceStage::Late | TraceStage::Superseded
        );
        if anomaly {
            self.trigger.get_or_insert(now);
        }
        if self.trigger.is_none() && self.rows.len() >= 10 {
            self.rows.pop_front();
        }
        row.at_us = now.duration_since(self.start).as_micros() as u64;
        if let Some(c) = conn.filter(|_| {
            anomaly
                || self
                    .previous
                    .is_none_or(|(at, _)| now.duration_since(at) >= Duration::from_millis(80))
        }) {
            let s = c.stats();
            let p = c.paths().get();
            let path = p
                .iter()
                .find(|p| p.is_selected() && !p.is_closed())
                .and_then(|p| p.stats());
            let cur = QuicDelta {
                sample_us: row.at_us,
                loss: s.lost_packets,
                lost_bytes: s.lost_bytes,
                blocked: s.frame_tx.data_blocked,
                stream_blocked: s.frame_tx.stream_data_blocked,
                uni_blocked: s.frame_tx.streams_blocked_uni,
                max_stream_data: s.frame_rx.max_stream_data,
                stops: s.frame_rx.stop_sending,
                resets: s.frame_rx.reset_stream,
                cwnd: path.map_or(0, |v| v.cwnd),
            };
            if let Some((_, old)) = self.previous.replace((now, cur)) {
                let mut d = cur;
                macro_rules! delta {($($f:ident),+)=>{$(d.$f=d.$f.saturating_sub(old.$f);)+}}
                delta!(
                    sample_us,
                    loss,
                    lost_bytes,
                    blocked,
                    stream_blocked,
                    uni_blocked,
                    max_stream_data,
                    stops,
                    resets
                );
                row.quic = Some(d);
            }
        }
        self.rows.push_back(row);
    }
    pub fn take(&mut self) -> Option<Vec<VideoTrace>> {
        if self.sent
            || (self.rows.len() < 24 && self.trigger?.elapsed() < Duration::from_millis(350))
        {
            return None;
        }
        self.sent = true;
        Some(self.rows.drain(..).collect())
    }
}
#[test]
fn ring_keeps_context_and_only_the_first_anomaly() {
    let mut ring = TraceRing::default();
    for seq in 0..1000 {
        ring.record(
            VideoTrace {
                seq: Some(seq),
                ..Default::default()
            },
            None,
        );
    }
    assert!(ring.take().is_none());
    ring.record(
        VideoTrace {
            stage: TraceStage::Gap,
            ..Default::default()
        },
        None,
    );
    for _ in 0..1000 {
        ring.record(VideoTrace::default(), None);
    }
    let rows = ring.take().unwrap();
    assert_eq!(rows[0].seq, Some(990));
    assert_eq!(rows[10].stage, TraceStage::Gap);
    assert_eq!(rows.len(), 24);
    assert!(ring.take().is_none());
}
