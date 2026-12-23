//! Tracks finished-but-unacknowledged QUIC video uni-streams so the Host can:
//! 1. Immediately `reset()` streams when the peer sends `STOP_SENDING` (eliminating
//!    `noq-proto` zombie retransmissions after `finish()` + drop),
//! 2. Cancel stale/superseded streams on epoch change or `StopStream`,
//! 3. Bound total in-flight video bytes and stream age on the wire, and
//! 4. Observe actual peer ACK delivery timing for closed-loop ABR.

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, Notify};

use crate::{selected_path_rtt, Connection, SendStream, VarInt, VIDEO_FRAME_EXPIRED_RESET_CODE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryEvent {
    Acked {
        epoch: u32,
        seq: u16,
        bytes: usize,
        is_idr: bool,
        delivery_ms: u64,
        quic_rtt_ms: u64,
    },
    PeerStopped {
        epoch: u32,
        seq: u16,
        bytes: usize,
        is_idr: bool,
        code: u32,
        elapsed_ms: u64,
    },
    Expired {
        epoch: u32,
        seq: u16,
        bytes: usize,
        is_idr: bool,
        elapsed_ms: u64,
    },
}

struct Entry {
    epoch: u32,
    is_idr: bool,
    cancel: Option<oneshot::Sender<u32>>,
}

struct Inner {
    entries: Mutex<HashMap<u64, Entry>>,
    in_flight_bytes: AtomicU64,
    in_flight_frames: AtomicUsize,
    freed: Notify,
}

#[derive(Clone)]
pub struct InFlightVideoTracker {
    inner: Arc<Inner>,
}

impl Default for InFlightVideoTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl InFlightVideoTracker {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                entries: Mutex::new(HashMap::new()),
                in_flight_bytes: AtomicU64::new(0),
                in_flight_frames: AtomicUsize::new(0),
                freed: Notify::new(),
            }),
        }
    }

    pub fn in_flight_bytes(&self) -> u64 {
        self.inner.in_flight_bytes.load(Ordering::Acquire)
    }

    pub fn in_flight_frames(&self) -> usize {
        self.inner.in_flight_frames.load(Ordering::Acquire)
    }

    /// Wait until at least one in-flight stream settles (ACKed, stopped, or reset), or `timeout` elapses.
    pub async fn wait_for_capacity(&self, timeout: Duration) {
        let notified = self.inner.freed.notified();
        let _ = tokio::time::timeout(timeout, notified).await;
    }

    /// Register a `finish()`ed video `SendStream` so it stays alive until ACKed, `STOP_SENDING`ed,
    /// expired, or explicitly cancelled.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        mut stream: SendStream,
        epoch: u32,
        seq: u16,
        bytes: usize,
        is_idr: bool,
        sent_at: Instant,
        max_age: Duration,
        conn: Connection,
        events_tx: Option<mpsc::UnboundedSender<DeliveryEvent>>,
    ) {
        let id = stream.id().index();
        let (cancel_tx, cancel_rx) = oneshot::channel::<u32>();

        self.inner
            .in_flight_bytes
            .fetch_add(bytes as u64, Ordering::AcqRel);
        self.inner.in_flight_frames.fetch_add(1, Ordering::AcqRel);
        {
            let mut map = self.inner.entries.lock().unwrap();
            map.insert(
                id,
                Entry {
                    epoch,
                    is_idr,
                    cancel: Some(cancel_tx),
                },
            );
        }

        let inner = self.inner.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::from_std(sent_at + max_age);
            let event = tokio::select! {
                res = stream.stopped() => {
                    match res {
                        Ok(Some(code)) => {
                            let _ = stream.reset(code);
                            Some(DeliveryEvent::PeerStopped {
                                epoch,
                                seq,
                                bytes,
                                is_idr,
                                code: code.into_inner().min(u64::from(u32::MAX)) as u32,
                                elapsed_ms: sent_at.elapsed().as_millis() as u64,
                            })
                        }
                        Ok(None) => {
                            let delivery_ms = sent_at.elapsed().as_millis() as u64;
                            let quic_rtt_ms = selected_path_rtt(&conn)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(delivery_ms);
                            Some(DeliveryEvent::Acked {
                                epoch,
                                seq,
                                bytes,
                                is_idr,
                                delivery_ms,
                                quic_rtt_ms,
                            })
                        }
                        Err(_) => None,
                    }
                }
                res = cancel_rx => {
                    let code = res.unwrap_or(VIDEO_FRAME_EXPIRED_RESET_CODE);
                    let _ = stream.reset(VarInt::from_u32(code));
                    None
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = stream.reset(VarInt::from_u32(VIDEO_FRAME_EXPIRED_RESET_CODE));
                    Some(DeliveryEvent::Expired {
                        epoch,
                        seq,
                        bytes,
                        is_idr,
                        elapsed_ms: sent_at.elapsed().as_millis() as u64,
                    })
                }
            };

            {
                let mut map = inner.entries.lock().unwrap();
                map.remove(&id);
            }
            inner
                .in_flight_bytes
                .fetch_sub(bytes as u64, Ordering::AcqRel);
            inner.in_flight_frames.fetch_sub(1, Ordering::AcqRel);
            inner.freed.notify_waiters();

            if let (Some(tx), Some(ev)) = (events_tx, event) {
                let _ = tx.send(ev);
            }
        });
    }

    /// Immediately resets every tracked stream whose epoch does not match `keep_epoch`.
    pub fn cancel_except_epoch(&self, keep_epoch: u32) -> usize {
        let mut cancelled = 0usize;
        let mut map = self.inner.entries.lock().unwrap();
        for entry in map.values_mut() {
            if entry.epoch != keep_epoch {
                if let Some(tx) = entry.cancel.take() {
                    let _ = tx.send(VIDEO_FRAME_EXPIRED_RESET_CODE);
                    cancelled += 1;
                }
            }
        }
        cancelled
    }

    /// Immediately resets all non-IDR streams (useful before sending an urgent LTR/compact repair).
    pub fn cancel_non_key(&self) -> usize {
        let mut cancelled = 0usize;
        let mut map = self.inner.entries.lock().unwrap();
        for entry in map.values_mut() {
            if !entry.is_idr {
                if let Some(tx) = entry.cancel.take() {
                    let _ = tx.send(VIDEO_FRAME_EXPIRED_RESET_CODE);
                    cancelled += 1;
                }
            }
        }
        cancelled
    }

    /// Immediately resets every tracked in-flight video stream (e.g. on `StopStream` or session drop).
    pub fn cancel_all(&self) -> usize {
        let mut cancelled = 0usize;
        let mut map = self.inner.entries.lock().unwrap();
        for entry in map.values_mut() {
            if let Some(tx) = entry.cancel.take() {
                let _ = tx.send(VIDEO_FRAME_EXPIRED_RESET_CODE);
                cancelled += 1;
            }
        }
        cancelled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        media_transport_config, send_media_uni_frame_tracked, Endpoint, PacedUniSendConfig,
        RelayMode, TrackedUniSendOutcome, UniMediaSendStats, ALPN_V2,
    };
    use deskpane_protocol::{MediaDatagramHeader, VideoCodec};
    use iroh::endpoint::presets;

    async fn loopback_pair() -> (Endpoint, Endpoint, Connection, Connection) {
        let server = crate::confine(Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .alpns(vec![ALPN_V2.to_vec()]), RelayMode::Disabled, 0).unwrap().bind()
            .await
            .unwrap();
        let client = crate::confine(Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config()), RelayMode::Disabled, 0).unwrap().bind()
            .await
            .unwrap();
        let addr = server.addr();
        let (c, s) = tokio::join!(
            async { client.connect(addr, ALPN_V2).await.unwrap() },
            async { server.accept().await.unwrap().await.unwrap() }
        );
        (server, client, s, c)
    }

    #[tokio::test]
    async fn queued_video_frames_use_non_incremental_streams_below_control() {
        let (_server, _client, tx, rx) = loopback_pair().await;
        let mut stats = UniMediaSendStats::default();
        let mut streams = Vec::new();
        // Queue both frames before yielding to the connection driver. Check the
        // scheduler inputs directly: QUIC does not guarantee delivery order.
        for seq in [1, 2] {
            let payload = vec![seq as u8; 256 * 1024];
            let header = MediaDatagramHeader::video_uni_frame(
                0, seq, 1000, VideoCodec::Hevc, payload.len(), seq == 1, true,
            );
            let outcome = send_media_uni_frame_tracked(
                &tx, &header, &payload,
                PacedUniSendConfig {
                    frame_timeout: Duration::from_secs(2),
                    ..Default::default()
                },
                None, &mut stats,
            ).await.unwrap();
            let TrackedUniSendOutcome::Sent { stream, .. } = outcome else {
                panic!("frame was not queued");
            };
            let priority = stream.priority().unwrap();
            let expected = crate::video_frame_stream_priority(seq == 1);
            assert_eq!(priority, expected);
            const {
                assert!(crate::CONTROL_STREAM_PRIORITY > crate::VIDEO_KEYFRAME_STREAM_PRIORITY);
                assert!(crate::VIDEO_KEYFRAME_STREAM_PRIORITY > crate::VIDEO_STREAM_PRIORITY);
                assert!(crate::VIDEO_STREAM_PRIORITY > crate::FILE_STREAM_PRIORITY);
            }
            assert!(priority < crate::CONTROL_STREAM_PRIORITY);
            assert!(!stream.incremental().unwrap());
            streams.push(stream);
        }
        assert!(streams[0].id().index() < streams[1].id().index());
        tokio::time::timeout(Duration::from_secs(5), async {
            for seq in [1, 2] {
                let mut recv = rx.accept_uni().await.unwrap();
                let (header, payload) = crate::read_media_uni_frame(&mut recv).await.unwrap();
                assert_eq!(header.frame_seq, seq);
                assert_eq!(payload, vec![seq as u8; 256 * 1024]);
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_resets_a_partly_written_frame() {
        let (_server, _client, tx, rx) = loopback_pair().await;
        let (cancel, mut cancelled) = oneshot::channel();
        let payload = vec![0x55; 64 * 1024];
        let header = MediaDatagramHeader::video_uni_frame(
            0, 1, 1000, VideoCodec::Hevc, payload.len(), true, true,
        );
        let mut stats = UniMediaSendStats::default();
        let send = send_media_uni_frame_tracked(
            &tx, &header, &payload,
            PacedUniSendConfig {
                frame_timeout: Duration::from_secs(2),
                pacing_bps: Some(100_000),
                chunk_bytes: 4096,
            },
            Some(&mut cancelled), &mut stats,
        );
        let read = async {
            let mut stream = rx.accept_uni().await.unwrap();
            let mut buf = [0; 16];
            stream.read_exact(&mut buf).await.unwrap();
            cancel.send(()).unwrap();
            assert!(stream.read_to_end(128 * 1024).await.is_err());
        };
        let (outcome, ()) = tokio::join!(send, read);
        assert!(matches!(outcome.unwrap(), TrackedUniSendOutcome::Cancelled));
        assert!(stats.last.reset_sent);
        assert!(stats.last.progress < payload.len() as u32);
    }

    #[tokio::test]
    async fn stop_sending_triggers_immediate_reset_and_frees_in_flight() {
        let (s_ep, c_ep, s_conn, c_conn) = loopback_pair().await;
        let tracker = InFlightVideoTracker::new();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

        let payload = vec![0xABu8; 256 * 1024];
        let mut hdr =
            MediaDatagramHeader::video_uni_frame(0, 1, 1000, VideoCodec::Hevc, payload.len(), true, true);
        hdr.set_video_epoch(7);
        let mut stats = UniMediaSendStats::default();

        let rx_task = tokio::spawn(async move {
            let mut recv = c_conn.accept_uni().await.unwrap();
            let mut head = [0u8; 16];
            recv.read_exact(&mut head).await.unwrap();
            recv.stop(VarInt::from_u32(0)).unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
            c_conn
        });

        let outcome = send_media_uni_frame_tracked(
            &s_conn,
            &hdr,
            &payload,
            PacedUniSendConfig {
                frame_timeout: Duration::from_millis(300),
                pacing_bps: None,
                chunk_bytes: 32 * 1024,
            },
            None,
            &mut stats,
        )
        .await
        .unwrap();

        if let TrackedUniSendOutcome::Sent {
            stream,
            bytes,
            sent_at,
        } = outcome
        {
            tracker.register(
                stream,
                7,
                1,
                bytes,
                true,
                sent_at,
                Duration::from_millis(500),
                s_conn.clone(),
                Some(ev_tx),
            );
            let ev = tokio::time::timeout(Duration::from_millis(400), ev_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    ev,
                    DeliveryEvent::PeerStopped { epoch: 7, seq: 1, .. }
                        | DeliveryEvent::Acked { epoch: 7, seq: 1, .. }
                ),
                "unexpected event: {ev:?}"
            );
        }
        assert_eq!(tracker.in_flight_frames(), 0);
        assert_eq!(tracker.in_flight_bytes(), 0);

        let _c_conn = rx_task.await.unwrap();
        c_ep.close().await;
        s_ep.close().await;
    }

    #[tokio::test]
    async fn acked_frame_reports_delivery_and_clears_accounting() {
        let (s_ep, c_ep, s_conn, c_conn) = loopback_pair().await;
        let tracker = InFlightVideoTracker::new();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

        let payload = vec![0xCDu8; 64 * 1024];
        let mut hdr = MediaDatagramHeader::video_uni_frame(
            0,
            2,
            2000,
            VideoCodec::Hevc,
            payload.len(),
            false,
            true,
        );
        hdr.set_video_epoch(9);
        let mut stats = UniMediaSendStats::default();

        let rx_task = tokio::spawn(async move {
            let mut recv = c_conn.accept_uni().await.unwrap();
            let _ = recv.read_to_end(1024 * 1024).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            c_conn
        });

        let outcome = send_media_uni_frame_tracked(
            &s_conn,
            &hdr,
            &payload,
            PacedUniSendConfig {
                frame_timeout: Duration::from_millis(300),
                pacing_bps: Some(60_000_000),
                chunk_bytes: 16 * 1024,
            },
            None,
            &mut stats,
        )
        .await
        .unwrap();

        match outcome {
            TrackedUniSendOutcome::Sent {
                stream,
                bytes,
                sent_at,
            } => {
                tracker.register(
                    stream,
                    9,
                    2,
                    bytes,
                    false,
                    sent_at,
                    Duration::from_millis(500),
                    s_conn.clone(),
                    Some(ev_tx),
                );
            }
            other => panic!("expected Sent, got {other:?}"),
        }

        let ev = tokio::time::timeout(Duration::from_millis(500), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, DeliveryEvent::Acked { epoch: 9, seq: 2, .. }));
        assert_eq!(tracker.in_flight_frames(), 0);
        assert_eq!(tracker.in_flight_bytes(), 0);

        let _c_conn = rx_task.await.unwrap();
        c_ep.close().await;
        s_ep.close().await;
    }
}
