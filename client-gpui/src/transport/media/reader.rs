//! A live HEVC key may borrow time only as its contiguous prefix grows.
//! Startup and recovery still have separate total and idle budgets.
use super::{Frame, READ_LIMIT, STARTUP_LIMIT};
use deskpane_iroh::{
    RecvStream, VarInt,
    iroh::endpoint::{ReadError, UnorderedRecvStream},
};
use std::future::{Future, poll_fn};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::task::{Context, Poll, Wake, Waker};

use deskpane_protocol::messages::{ReadDeadline, TraceStage, VideoReadTrace, VideoTrace};
use deskpane_protocol::{
    MAX_UNI_VIDEO_FRAME_BYTES, MEDIA_HEADER_LEN, MediaDatagramHeader, MediaKind,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::{Duration, Instant, timeout_at};

const PROGRESS_BYTES: u32 = 64 * 1024;
// Match the host's key write budget, including any time already spent reading.
const LIVE_KEY_LIMIT: Duration = Duration::from_millis(480);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    HeaderTimeout,
    PayloadTimeout,
    Transport,
    Invalid,
}

fn transport(e: std::io::Error, row: &mut VideoTrace) -> Failure {
    if matches!(
        e.get_ref()
            .and_then(|e| e.downcast_ref::<deskpane_iroh::iroh::endpoint::ReadError>()),
        Some(deskpane_iroh::iroh::endpoint::ReadError::Reset(_))
    ) {
        row.stage = TraceStage::PeerReset;
    } else {
        row.stage = TraceStage::ReadFailed;
    }
    Failure::Transport
}

// Read the fixed header in order. Never use an untrusted length as the
// allocation size. A zero length denotes a large frame delimited by FIN.
struct Body {
    h: MediaDatagramHeader,
    start: Instant,
    deadline: Instant,
    max: usize,
}

async fn header(
    stream: &mut (impl AsyncRead + Unpin),
    healthy: Option<u32>,
    row: &mut VideoTrace,
    start: Instant,
) -> Result<Body, Failure> {
    row.deadline_ms = READ_LIMIT.as_millis() as u32;
    let mut header = [0; MEDIA_HEADER_LEN];
    timeout_at(start + READ_LIMIT, stream.read_exact(&mut header))
        .await
        .map_err(|_| {
            let trace = row.read.get_or_insert_default();
            trace.timeout = Some(ReadDeadline::Header);
            trace.deadline_late_us = start.elapsed().saturating_sub(READ_LIMIT).as_micros() as u64;
            Failure::HeaderTimeout
        })?
        .map_err(|e| transport(e, row))?;
    row.open_us = start.elapsed().as_micros() as u64;
    let h = MediaDatagramHeader::decode(&header).map_err(|_| Failure::Invalid)?;
    if h.kind != MediaKind::VideoFrameShard || h.stream_id != 0 || h.video_codec().is_none() {
        return Err(Failure::Invalid);
    }
    row.epoch = h.video_epoch();
    row.seq = Some(h.frame_seq);
    row.bytes = h.payload_len.into();
    let priming = h.uses_ltr() || (h.is_idr() && healthy != Some(h.video_epoch().unwrap_or(0)));
    let deadline = start + if priming { STARTUP_LIMIT } else { READ_LIMIT };

    row.deadline_ms = deadline.duration_since(start).as_millis() as u32;
    let max = if h.payload_len == 0 {
        MAX_UNI_VIDEO_FRAME_BYTES
    } else {
        h.payload_len as usize
    };
    Ok(Body {
        h,
        start,
        deadline,
        max,
    })
}

// A late wake can leave a complete frame and FIN in QUIC. Once the absolute
// deadline has passed never await another byte. Limit even immediately-ready
// work, in addition to the frame size bound.
async fn next<T>(
    read: impl Future<Output = T>,
    deadline: Instant,
    drain: &mut usize,
    row: &mut VideoTrace,
) -> Result<T, Failure> {
    let now = Instant::now();
    let trace = row.read.get_or_insert_default();
    let cutoff = deadline.min(now + READ_LIMIT);
    if now < deadline {
        if let Ok(value) = timeout_at(cutoff, read).await {
            return Ok(value);
        }
    } else if *drain > 0 {
        *drain -= 1;
        tokio::pin!(read);
        let result = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
        trace.deadline_drain = true;
        trace.deadline_late_us = trace
            .deadline_late_us
            .max(now.duration_since(deadline).as_micros() as u64);
        if let Poll::Ready(value) = result {
            return Ok(value);
        }
    }
    trace.timeout = Some(if cutoff == deadline {
        ReadDeadline::Total
    } else {
        ReadDeadline::Idle
    });
    trace.deadline_late_us = Instant::now().saturating_duration_since(cutoff).as_micros() as u64;
    Err(Failure::PayloadTimeout)
}

// QUIC de-duplicates unordered bytes. Coalesce adjacent ranges so tracking
// a single missing packet costs one entry regardless of frame size.
fn note_range(
    trace: &mut VideoReadTrace,
    pending: &mut std::collections::BTreeMap<u32, u32>,
    mut from: u32,
    mut to: u32,
) -> Result<(), Failure> {
    if from < trace.contiguous || from >= to {
        return Err(Failure::Invalid);
    }
    if from > trace.contiguous {
        trace.first_gap.get_or_insert((trace.contiguous, from));
        trace.out_of_order += to - from;
    }
    if let Some((&left, &end)) = pending.range(..=from).next_back() {
        if end > from {
            return Err(Failure::Invalid);
        }
        if end == from {
            pending.remove(&left);
            from = left;
        }
    }
    if let Some((&right, &end)) = pending.range(from..).next() {
        if right < to {
            return Err(Failure::Invalid);
        }
        if right == to {
            pending.remove(&right);
            to = end;
        }
    }
    if from == trace.contiguous {
        trace.contiguous = to;
    } else if pending.len() < 256 {
        pending.insert(from, to);
    } else {
        return Err(Failure::Invalid);
    }
    trace.gap_at_exit = pending
        .first_key_value()
        .map(|(&start, _)| (trace.contiguous, start));
    Ok(())
}

// Check absolute offsets and lengths before reserving any memory.
fn payload_range(
    offset: u64,
    length: usize,
    max: usize,
) -> Result<std::ops::Range<usize>, Failure> {
    let start = usize::try_from(offset)
        .ok()
        .and_then(|n| n.checked_sub(MEDIA_HEADER_LEN))
        .ok_or(Failure::Invalid)?;
    let end = start
        .checked_add(length)
        .filter(|n| *n <= max)
        .ok_or(Failure::Invalid)?;
    Ok(start..end)
}

impl Body {
    // A spontaneous HEVC IDR can take 410 ms at the host's reduced pace.
    // Even at the 4 Mbps minimum pace, 64 KiB takes about 131 ms.
    // Grant at most one read window per new contiguous 64 KiB boundary.
    // Neither isolated bytes beyond a gap nor a late drain can renew it.
    fn live_key_progress(&mut self, before: u32, after: u32, now: Instant) {
        if after / PROGRESS_BYTES == before / PROGRESS_BYTES
            || !self.h.is_idr()
            || self.h.video_codec() != Some(deskpane_protocol::VideoCodec::Hevc)
            || self.deadline >= self.start + LIVE_KEY_LIMIT
            || now >= self.deadline
        {
            return;
        }
        self.deadline = (now + READ_LIMIT).min(self.start + LIVE_KEY_LIMIT);
    }

    fn finish(self, payload: Vec<u8>, row: &mut VideoTrace) -> Result<Frame, Failure> {
        let trace = row.read.get_or_insert_default();
        trace.fin = true;
        if payload.is_empty()
            || row.progress as usize != payload.len()
            || trace.contiguous != row.progress
            || (self.h.payload_len != 0 && payload.len() != self.max)
        {
            return Err(Failure::Invalid);
        }
        row.bytes = payload.len() as u32;
        Ok((self.h, payload))
    }
    // Priming has an idle deadline as well as a total one. An ordered read
    // hides later ranges behind a missing packet. QUIC's unordered reader
    // yields each byte once and reports EOF only after all ranges and FIN.
    async fn chunks(
        mut self,
        stream: &mut UnorderedRecvStream,
        row: &mut VideoTrace,
    ) -> Result<Frame, Failure> {
        let mut payload = Vec::new();
        let mut drain = 128;
        let mut pending = std::collections::BTreeMap::new();
        loop {
            let chunk = next(stream.read_chunk(65536), self.deadline, &mut drain, row)
                .await?
                .map_err(|e| {
                    row.stage = if matches!(e, ReadError::Reset(_)) {
                        TraceStage::PeerReset
                    } else {
                        TraceStage::ReadFailed
                    };
                    Failure::Transport
                })?;
            let Some(chunk) = chunk else {
                return self.finish(payload, row);
            };
            let std::ops::Range { start: offset, end } =
                payload_range(chunk.offset, chunk.bytes.len(), self.max)?;
            let trace = row.read.get_or_insert_default();
            let before = trace.contiguous;
            note_range(trace, &mut pending, offset as u32, end as u32)?;
            if end > payload.capacity() {
                let capacity = end.next_power_of_two().min(self.max);
                payload.reserve_exact(capacity - payload.len());
            }
            if offset == payload.len() {
                payload.extend_from_slice(&chunk.bytes);
            } else {
                if payload.len() < end {
                    payload.resize(end, 0);
                }
                payload[offset..end].copy_from_slice(&chunk.bytes);
            }
            trace.high_water = payload.len() as u32;
            row.progress += chunk.bytes.len() as u32;
            let now = Instant::now();
            let deadline = self.deadline;
            self.live_key_progress(before, trace.contiguous, now);
            if self.deadline != deadline {
                row.deadline_ms = (self.deadline - self.start).as_millis() as u32;
            }
            row.last_progress_us = (now - self.start).as_micros() as u64;
        }
    }
}

pub(super) async fn quic(
    recv: RecvStream,
    healthy: Option<u32>,
    row: &mut VideoTrace,
) -> Result<Frame, Failure> {
    let start = Instant::now();
    let mut last = start;
    let mut max_poll = 0;
    let mut max_wake = 0;
    let mut observer: Option<Arc<ReadWake>> = None;
    let result = {
        let task = read_frame(recv, healthy, row, start);
        tokio::pin!(task);
        poll_fn(|cx| {
            let now = Instant::now();
            max_poll = max_poll.max((now - last).as_micros() as u64);
            last = now;
            if observer
                .as_ref()
                .is_none_or(|w| !w.parent.will_wake(cx.waker()))
            {
                observer = Some(Arc::new(ReadWake {
                    parent: cx.waker().clone(),
                    start,
                    first: AtomicU64::new(0),
                }));
            }
            let w = observer.as_ref().unwrap();
            let at = w.first.swap(0, Ordering::Relaxed);
            if at > 0 {
                max_wake = max_wake.max(((now - start).as_micros() as u64).saturating_sub(at - 1));
            }
            let waker = Waker::from(w.clone());
            task.as_mut().poll(&mut Context::from_waker(&waker))
        })
        .await
    };
    let t = row.read.get_or_insert_default();
    t.max_poll_interval_us = max_poll;
    t.max_wake_to_poll_us = max_wake;
    result
}

// Time the first notification before a poll, not the entire period in
// which QUIC was waiting for data. Timer and transport can both wake us.
struct ReadWake {
    parent: Waker,
    start: Instant,
    first: AtomicU64,
}
impl Wake for ReadWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        let now = self.start.elapsed().as_micros() as u64 + 1;
        let _ = self
            .first
            .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        self.parent.wake_by_ref();
    }
}

async fn read_frame(
    mut recv: RecvStream,
    healthy: Option<u32>,
    row: &mut VideoTrace,
    start: Instant,
) -> Result<Frame, Failure> {
    let body = match header(&mut recv, healthy, row, start).await {
        Ok(body) => body,
        Err(e) => {
            if row.stage != TraceStage::PeerReset {
                row.stop_sent = recv.stop(VarInt::from_u32(0)).is_ok();
            }
            return Err(e);
        }
    };
    finish_quic(recv, body, row).await
}

async fn finish_quic(recv: RecvStream, body: Body, row: &mut VideoTrace) -> Result<Frame, Failure> {
    let mut stream = recv.into_unordered();
    let result = body.chunks(&mut stream, row).await;
    if result.is_err() && row.stage != TraceStage::PeerReset {
        row.stop_sent = stream.stop(VarInt::from_u32(0)).is_ok();
    }
    result
}

#[cfg(test)]
pub(super) async fn held(mut recv: RecvStream, healthy: Option<u32>) -> Result<Frame, Failure> {
    let mut row = VideoTrace::default();
    let body = header(&mut recv, healthy, &mut row, Instant::now()).await?;
    tokio::time::sleep(std::time::Duration::from_millis(135)).await;
    finish_quic(recv, body, &mut row).await
}

#[cfg(test)]
mod tests {
    use super::super::resume::pair;
    use super::*;
    use deskpane_protocol::VideoCodec;
    use std::time::Duration;

    fn header(size: usize, key: bool) -> MediaDatagramHeader {
        let mut h =
            MediaDatagramHeader::video_uni_frame(0, 1, 0, VideoCodec::Hevc, size, key, true);
        h.set_video_epoch(5);
        h
    }

    #[tokio::test]
    async fn delayed_quic_key_survives_with_progress_while_old_reader_loses_it() {
        use deskpane_iroh::read_media_uni_frame;
        let (server, client, tx, rx) = pair().await;
        // Match the observed 446333-byte initial key frame on both streams.
        // Supply the tail after 200ms, with in-budget progress on both streams.
        let mut old = tx.open_uni().await.unwrap();
        let mut new = tx.open_uni().await.unwrap();
        let h = header(446333, true);
        for stream in [&mut old, &mut new] {
            stream.write_all(&h.encode()).await.unwrap();
        }
        let mut a = rx.accept_uni().await.unwrap();
        let b = rx.accept_uni().await.unwrap();
        let mut row = VideoTrace::default();
        let (legacy, current, ()) = tokio::join!(
            tokio::time::timeout(READ_LIMIT, read_media_uni_frame(&mut a)),
            quic(b, Some(4), &mut row),
            async {
                for size in [150000, 150000, 146333] {
                    tokio::time::sleep(Duration::from_millis(90)).await;
                    let bytes = vec![7u8; size];
                    old.write_all(&bytes).await.unwrap();
                    new.write_all(&bytes).await.unwrap();
                }
                old.finish().unwrap();
                new.finish().unwrap();
            }
        );
        assert!(legacy.is_err());
        assert_eq!(current.unwrap(), (h, vec![7u8; 446333]));
        client.close().await;
        server.close().await;
    }

    #[test]
    fn only_substantial_live_hevc_key_progress_can_renew_a_pending_read() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let block = PROGRESS_BYTES;
        let mut body = Body {
            h: header(0, true),
            start,
            deadline: at(200),
            max: MAX_UNI_VIDEO_FRAME_BYTES,
        };
        body.live_key_progress(0, block - 1, at(150));
        assert_eq!(body.deadline, at(200));
        body.live_key_progress(block - 1, block, at(150));
        assert_eq!(body.deadline, at(350));
        body.live_key_progress(block, 2 * block - 1, at(300));
        assert_eq!(body.deadline, at(350));
        body.live_key_progress(2 * block - 1, 2 * block, at(330));
        assert_eq!(body.deadline, at(480));
        body.live_key_progress(2 * block, 3 * block, at(450));
        assert_eq!(body.deadline, at(480));

        body.deadline = at(200);
        body.live_key_progress(0, block, at(200));
        assert_eq!(body.deadline, at(200)); // No revival during the late drain.
        body.deadline = at(600);
        body.live_key_progress(0, block, at(100));
        assert_eq!(body.deadline, at(600)); // Priming keeps its own budget.
        body.deadline = at(200);
        body.h = header(0, false);
        body.live_key_progress(0, block, at(150));
        assert_eq!(body.deadline, at(200));
        body.h = MediaDatagramHeader::video_uni_frame(0, 1, 0, VideoCodec::H264, 0, true, true);
        body.live_key_progress(0, block, at(150));
        assert_eq!(body.deadline, at(200));
    }

    #[tokio::test]
    async fn live_hevc_anchor_completes_without_changing_epoch() {
        let (_server, _client, source, sink) = pair().await;
        let mut tx = source.open_uni().await.unwrap();
        let h = header(701_587, true);
        tx.write_all(&h.encode()).await.unwrap();
        let stream = sink.accept_uni().await.unwrap();
        let mut row = VideoTrace::default();
        // A hardware encoder emitted a spontaneous IDR at 28.704 Mbps.
        // 439530 bytes had arrived at the old live deadline.
        let (got, ()) = tokio::join!(quic(stream, Some(5), &mut row), async {
            for n in [146_510, 146_510, 146_510, 131_028, 131_029] {
                tokio::time::sleep(Duration::from_millis(52)).await;
                if tx.write_all(&vec![7; n]).await.is_err() {
                    return;
                }
            }
            let _ = tx.finish();
        });
        let (received, bytes) =
            got.unwrap_or_else(|error| panic!("{error:?} after {} bytes", row.progress));
        assert_eq!(received, h);
        assert_eq!(bytes, vec![7; 701_587]);
    }

    #[tokio::test]
    async fn a_live_key_that_stalls_or_trickles_still_ends_on_time() {
        let (_server, _client, source, sink) = pair().await;
        // Blocks sent 60 ms apart before the stall, and the earliest end in ms.
        // The last case never stalls, so only the total budget ends it.
        for (blocks, earliest) in [(2, 300), (4, 400), (60, 480)] {
            let mut tx = source.open_uni().await.unwrap();
            tx.write_all(&header(0, true).encode()).await.unwrap();
            let stream = sink.accept_uni().await.unwrap();
            let mut row = VideoTrace::default();
            let start = Instant::now();
            let writer = tokio::spawn(async move {
                for _ in 0..blocks {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    if tx.write_all(&[7; PROGRESS_BYTES as usize]).await.is_err() {
                        return;
                    }
                }
                std::future::pending::<()>().await;
            });
            let result = quic(stream, Some(5), &mut row).await;
            let elapsed = start.elapsed();
            writer.abort();
            assert_eq!(result, Err(Failure::PayloadTimeout), "{blocks} blocks");
            assert!(row.stop_sent);
            assert!(
                elapsed >= Duration::from_millis(earliest),
                "{blocks}: {elapsed:?}"
            );
            // At most one read window after the last progress, 480 ms in total.
            let window = row.last_progress_us.div_ceil(1000) + READ_LIMIT.as_millis() as u64;
            assert!(
                u64::from(row.deadline_ms) <= window.min(480),
                "{blocks} blocks"
            );
            // Leave room for a busy test machine.
            assert!(
                elapsed < Duration::from_millis(480 + 250),
                "{blocks}: {elapsed:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_extended_key_cannot_replace_a_newer_epoch() {
        use super::super::Order;
        let (_server, _client, source, sink) = pair().await;
        let mut order = Order::default();
        let mut first = header(1, true);
        first.frame_seq = 0;
        assert_eq!(
            order
                .accept((first, vec![1]), std::time::Instant::now())
                .len(),
            1
        );

        let mut old = source.open_uni().await.unwrap();
        let size = 4 * PROGRESS_BYTES as usize;
        old.write_all(&header(size, true).encode()).await.unwrap();
        let stream = sink.accept_uni().await.unwrap();
        let mut row = VideoTrace::default();
        let (late, ()) = tokio::join!(quic(stream, Some(5), &mut row), async {
            for _ in 0..4 {
                tokio::time::sleep(Duration::from_millis(60)).await;
                old.write_all(&[7; PROGRESS_BYTES as usize]).await.unwrap();
            }
            old.finish().unwrap();
            // The repair in the next epoch overtakes the slow key.
            let mut repair = header(1, true);
            repair.set_video_epoch(6);
            let ready = order.accept((repair, vec![2]), std::time::Instant::now());
            assert_eq!(ready.len(), 1);
        });
        let late = late.expect("past 200 ms, but within its own budget");
        assert!(row.deadline_ms > READ_LIMIT.as_millis() as u32);
        assert!(order.accept(late, std::time::Instant::now()).is_empty());
        assert_eq!(
            (order.epoch, order.last, order.broken),
            (Some(6), Some(1), false)
        );
        assert_eq!(order.metrics.late, 1);
    }

    #[tokio::test]
    async fn startup_has_a_hard_deadline_even_with_continuous_progress() {
        let (_server, _client, source, sink) = pair().await;
        let mut tx = source.open_uni().await.unwrap();
        let mut row = VideoTrace::default();
        tx.write_all(&header(0, true).encode()).await.unwrap();
        let slow = async {
            loop {
                tx.write_all(&[1]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(75)).await;
            }
        };
        let result = tokio::select! {
            read = quic(sink.accept_uni().await.unwrap(),None,&mut row) => read,
            _ = slow => unreachable!(),
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("no absolute deadline"),
        };
        assert_eq!(result, Err(Failure::PayloadTimeout));
    }

    #[tokio::test]
    async fn no_extra_wait_on_stall_or_delta_and_invalid_payload_never_decodes() {
        let (_server, _client, source, sink) = pair().await;
        for (key, healthy) in [(true, None), (false, None), (true, Some(5))] {
            let mut tx = source.open_uni().await.unwrap();
            tx.write_all(&header(2, key).encode()).await.unwrap();
            let mut row = VideoTrace::default();
            let stream = sink.accept_uni().await.unwrap();
            let (result, ()) = tokio::join!(quic(stream, healthy, &mut row), async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if !key || healthy.is_some() {
                    tx.write_all(&[1]).await.unwrap();
                }
            });
            assert_eq!(result, Err(Failure::PayloadTimeout));
            assert_eq!(
                row.read.unwrap().timeout,
                Some(if key && healthy.is_none() {
                    ReadDeadline::Idle
                } else {
                    ReadDeadline::Total
                })
            );
            assert!(row.stop_sent);
        }
        for n in [0, 2, 4] {
            let mut tx = source.open_uni().await.unwrap();
            tx.write_all(&header(3, true).encode()).await.unwrap();
            tx.write_all(&vec![1; n]).await.unwrap();
            tx.finish().unwrap();
            assert_eq!(
                quic(
                    sink.accept_uni().await.unwrap(),
                    None,
                    &mut VideoTrace::default()
                )
                .await,
                Err(Failure::Invalid)
            );
        }
    }

    #[test]
    fn sparse_or_oversized_payload_cannot_grow_beyond_the_limit() {
        let base = MEDIA_HEADER_LEN as u64;
        let max = MAX_UNI_VIDEO_FRAME_BYTES;
        assert_eq!(payload_range(base, max, max), Ok(0..max));
        for (off, n) in [
            (base - 1, 1),
            (base, max + 1),
            (base + max as u64, 1),
            (u64::MAX, 32),
        ] {
            assert_eq!(payload_range(off, n, max), Err(Failure::Invalid));
        }
    }
    #[test]
    fn fragmented_ranges_are_bounded_and_cannot_overlap() {
        let mut trace = VideoReadTrace::default();
        let mut pending = std::collections::BTreeMap::new();
        for i in 0..256 {
            note_range(&mut trace, &mut pending, 2 * i + 1, 2 * i + 2).unwrap();
        }
        assert_eq!(
            note_range(&mut trace, &mut pending, 513, 514),
            Err(Failure::Invalid)
        );
        assert_eq!(
            note_range(&mut trace, &mut pending, 1, 2),
            Err(Failure::Invalid)
        );
        for i in 0..256 {
            note_range(&mut trace, &mut pending, 2 * i, 2 * i + 1).unwrap();
        }
        assert_eq!(trace.contiguous, 512);
        assert_eq!(trace.gap_at_exit, None);
        assert!(pending.is_empty());
    }
}
