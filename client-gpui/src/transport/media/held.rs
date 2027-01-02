//! No discovery, remote desktop or OS input. Uses the real sender/gate and
//! reader/order. Control receipts are simulated at delivery (not presentation).
use super::*;
use deskpane_host::video_stream::{
    ActiveVideoStream, VideoSink, VideoStreamProducerHandle, VideoStreamProvider,
};
use deskpane_iroh::{ALPN_V2, Endpoint, EndpointAddr, RelayMode, iroh::endpoint::presets};
use deskpane_media_win::{
    EncodedVideoFrame, EncoderTier, StreamPipelineConfig, StreamPipelineEvent, encode::Recovery,
    pipeline::RecoveryControl,
};
use deskpane_protocol::{CaptureTarget, RequestIdr, StartStream, StreamCursorMode, VideoPresented};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

struct Mock(mpsc::UnboundedSender<(VideoSink, Option<Arc<RecoveryControl>>)>);
struct Handle;
impl VideoStreamProducerHandle for Handle {
    fn stop(&self) {}
    fn request_idr(&self) {}
}
impl VideoStreamProvider for Mock {
    fn start_stream(
        &self,
        c: StreamPipelineConfig,
        s: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        self.0.send((s, c.recovery)).unwrap();
        Ok(Box::new(Handle))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn stalled_reader_cannot_let_deltas_pass_the_repair() {
    let ep = || {
        deskpane_iroh::confine(
            Endpoint::builder(presets::Minimal).alpns(vec![ALPN_V2.to_vec()]),
            RelayMode::Disabled,
            0,
        )
        .unwrap()
        .bind()
    };
    // This asks the system for its network interfaces, which takes seconds on
    // some Windows computers. The limits below are only for the video.
    let (server, client) = (ep().await.unwrap(), ep().await.unwrap());
    for (size, plan) in [
        (1_761_137, Recovery::Normal),
        (1_060_922, Recovery::Normal),
        (130_386, Recovery::Normal),
        (173_435, Recovery::Ltr(3)),
        (130_386, Recovery::Compact),
    ] {
        timeout(Duration::from_secs(5), run(&server, &client, size, plan))
            .await
            .unwrap();
    }
    client.close().await;
    server.close().await;
}

async fn run(server: &Endpoint, client: &Endpoint, size: usize, plan: Recovery) {
    let guarded = plan != Recovery::Normal;
    let port = server
        .bound_sockets()
        .into_iter()
        .find(|a| a.is_ipv4())
        .unwrap()
        .port();
    let addr = EndpointAddr::new(server.id()).with_ip_addr(([127, 0, 0, 1], port).into());
    let (rx, tx) = tokio::join!(client.connect(addr, ALPN_V2), async {
        server.accept().await.unwrap().await.unwrap()
    });
    let rx = rx.unwrap();
    let (video, sink, ctrl) = start_video(&tx, guarded).await;
    let push = |n, bytes, rec, key| {
        assert!(sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
            codec: VideoCodec::Hevc,
            width: 3840,
            height: 2160,
            capture_ts_us: n,
            recovery: rec,
            is_idr: key,
            annex_b: vec![23; bytes]
        })));
    };
    let mut q = Order::default();
    let ack = |h: MediaDatagramHeader| {
        video.ack(VideoPresented {
            epoch: h.video_epoch().unwrap(),
            seq: h.frame_seq,
        })
    };
    for (n, len) in [(1, 294368), (2, 250000), (3, 175000), (4, 143764)] {
        push(
            n,
            len,
            if n == 3 && guarded {
                Recovery::Mark(n)
            } else {
                Recovery::Normal
            },
            n == 1,
        );
        let r = rx.accept_uni().await.unwrap();
        let f = reader::quic(r, q.epoch, &mut VideoTrace::default())
            .await
            .unwrap();
        let ready = q.accept(f, Instant::now());
        ack(ready[0].0);
        // Reading a frame does not mean that the sender knows it. Until it
        // does, it may drop the next one, and nothing would arrive here.
        while !video.settled(n as u16) {
            sleep(Duration::from_millis(1)).await;
        }
    }
    let start = Instant::now();
    if let Some(control) = &ctrl {
        let req = RequestIdr {
            stream_id: 0,
            epoch: q.epoch,
            decoded_ltr: matches!(plan, Recovery::Ltr(_)).then_some(3),
            reason: "test".into(),
        };
        for _ in 0..4 {
            video.resync(&req);
        }
        assert_eq!(std::mem::take(&mut *control.pending.lock().unwrap()), plan);
    }
    push(5, size, plan, !matches!(plan, Recovery::Ltr(_)));
    let slow = rx.accept_uni().await.unwrap();
    let mut control = rx.open_uni().await.unwrap();
    let probe = async {
        let mut reverse = None;
        let mut max = 0;
        for _ in 0..10 {
            let at = Instant::now();
            control.write_all(&[0; 32]).await.unwrap();
            if reverse.is_none() {
                reverse = Some(tx.accept_uni().await.unwrap());
            }
            reverse
                .as_mut()
                .unwrap()
                .read_exact(&mut [0; 32])
                .await
                .unwrap();
            tx.send_datagram(vec![0; 160].into()).unwrap();
            assert_eq!(rx.read_datagram().await.unwrap().len(), 160);
            max = max.max(at.elapsed().as_micros());
            sleep(Duration::from_millis(20)).await;
        }
        max
    };
    // The gate opens when the repair arrives, however late that is on a busy
    // computer. Keep offering frames until one of them has followed it.
    let resumed = AtomicBool::new(!guarded);
    let produce = async {
        let mut held = 0;
        for n in 6.. {
            if n >= 18 && resumed.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep_until((start + Duration::from_micros((n - 5) * 16667)).into()).await;
            if ctrl
                .as_ref()
                .is_some_and(|c| c.hold.load(Ordering::Acquire))
            {
                held += 1;
                continue;
            }
            push(n, 93750, Recovery::Normal, false);
        }
        held
    };
    let deliver = async {
        let mut reads = JoinSet::new();
        let healthy = q.epoch;
        reads.spawn(reader::held(slow, healthy));
        let mut repair_us = None;
        let mut failed = 0;
        let end = tokio::time::Instant::now() + Duration::from_millis(260);
        loop {
            if q.last > Some(5) {
                resumed.store(true, Ordering::Release);
            }
            tokio::select! {
                _=tokio::time::sleep_until(end),if resumed.load(Ordering::Acquire)=>break,
                Ok(stream)=rx.accept_uni(),if reads.len()<6 =>{reads.spawn(async move{reader::quic(stream,healthy,&mut VideoTrace::default()).await});}
                Some(Ok(frame))=reads.join_next(),if !reads.is_empty()=>{
                    if let Ok(frame)=frame {
                        for (h,_) in q.accept(frame,Instant::now()){
                            if h.frame_seq==5 {repair_us=Some(start.elapsed().as_micros());}
                            ack(h);
                        }
                    }else{failed+=1;}
                }
                _=sleep(Duration::from_millis(5))=>q.expire(Instant::now()),
            }
        }
        (repair_us, failed)
    };
    let (held, (us, failed), max) = tokio::join!(produce, deliver, probe);
    tokio::time::sleep_until((start + Duration::from_millis(1010)).into()).await;
    let window = video.health(true).window.unwrap();
    if guarded {
        let trace = video.take_trace().expect("first request captured");
        assert!(
            trace.len() <= 24
                && trace
                    .iter()
                    .any(|t| t.bytes as usize == size && t.uni.is_some() && t.progress == t.bytes)
        );
        assert!(video.take_trace().is_none());
    }
    eprintln!(
        "held queue_us={} full={} timeouts={} plan={plan:?} bytes={size} filtered_slots={held} failed={failed} gaps={} delivery_us={us:?} reverse_audio_max_us={max} quic_lost={}",
        window.queue_max_us,
        window.queue_full,
        window.timeouts,
        q.metrics.sequence_gaps,
        tx.stats().lost_packets
    );
    if guarded {
        assert!(held >= 1);
        assert!(us.is_some());
        assert_eq!(failed, 0);
        assert_eq!(q.metrics.sequence_gaps, 0);
        assert!(q.last.unwrap() > 5);
    }
    video.stop();
}
async fn start_video(
    tx: &Connection,
    guarded: bool,
) -> (ActiveVideoStream, VideoSink, Option<Arc<RecoveryControl>>) {
    let (provider, mut sinks) = mpsc::unbounded_channel();
    let (status, mut updates) = mpsc::unbounded_channel();
    tokio::spawn(async move { while updates.recv().await.is_some() {} });
    let video = ActiveVideoStream::start(
        &Mock(provider),
        &StartStream {
            policy: None,
            stream_id: 0,
            target: CaptureTarget::Display {
                display_id: "mock".into(),
            },
            codec_prefs: vec![VideoCodec::Hevc],
            max_width: 3840,
            max_height: 2160,
            scale_factor: 2.,
            max_fps: 60,
            cursor_mode: StreamCursorMode::RemoteOnly,
        },
        None,
        true,
        tx.clone(),
        status,
        (true, guarded, false, false),
    )
    .unwrap();
    let (sink, ctrl) = sinks.recv().await.unwrap();
    sink.push(StreamPipelineEvent::Started {
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        stream_id: 0,
        codec: VideoCodec::Hevc,
        tier: EncoderTier::MediaFoundationHw,
        width: 3840,
        height: 2160,
        fps: 60,
    });

    (video, sink, ctrl)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn live_gate_recovers_after_the_missing_delta_then_resumes_on_same_connection() {
    // It binds two endpoints, which takes seconds on some Windows computers.
    let (_server, _client, tx, rx) = super::resume::pair().await;
    timeout(Duration::from_secs(10), recovery_cycle(tx, rx))
        .await
        .unwrap();
}

async fn recovery_cycle(tx: Connection, rx: Connection) {
    let (video, sink, ctrl) = start_video(&tx, true).await;
    let ctrl = ctrl.unwrap();
    let push = |seq, size, key, recovery| {
        assert!(sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
            codec: VideoCodec::Hevc,
            width: 3840,
            height: 2160,
            capture_ts_us: seq,
            recovery,
            is_idr: key,
            annex_b: vec![23; size]
        })));
    };
    let mut order = Order::default();
    let start = Instant::now();
    for seq in 1..=140 {
        if seq <= 110 {
            tokio::time::sleep_until((start + Duration::from_micros((seq - 1) * 16667)).into())
                .await;
        }
        let size = match seq {
            1 => 446501,
            111 => 130386,
            _ => 93757,
        };
        push(
            seq,
            size,
            matches!(seq, 1 | 111),
            if seq == 111 {
                Recovery::Compact
            } else {
                Recovery::Normal
            },
        );
        let mut stream = rx.accept_uni().await.unwrap();
        if seq == 110 {
            assert_eq!(stream.id().index(), 109);
            // Reproduce the cutoff on the pinned QUIC path in parallel with
            // control and audio on the live gate connection. Discard this
            // stream at the same offset and replay that failure in its epoch.
            let mut prefix = vec![0; 16 + 48958];
            stream.read_exact(&mut prefix).await.unwrap();
            let h = MediaDatagramHeader::decode(&prefix[..16]).unwrap();
            let (mut fault, ()) = tokio::join!(super::resume::gap(false), async {
                for i in 0..10u8 {
                    let mut reverse = rx.open_uni().await.unwrap();
                    reverse.write_all(&[i; 32]).await.unwrap();
                    reverse.finish().unwrap();
                    let mut received = [0; 32];
                    tx.accept_uni()
                        .await
                        .unwrap()
                        .read_exact(&mut received)
                        .await
                        .unwrap();
                    assert_eq!(received, [i; 32]);
                    tx.send_datagram(vec![i; 160].into()).unwrap();
                    assert_eq!(rx.read_datagram().await.unwrap().as_ref(), &[i; 160]);
                    sleep(Duration::from_millis(12)).await;
                }
            });
            stream.stop(deskpane_iroh::VarInt::from_u32(0)).unwrap();
            assert_eq!(fault.seq, Some(h.frame_seq));
            fault.epoch = h.video_epoch();
            order.incomplete(&fault);
            assert!(order.broken);
            video.resync(&RequestIdr {
                stream_id: 0,
                epoch: order.epoch,
                decoded_ltr: None,
                reason: "video_unavailable".into(),
            });
            assert_eq!(
                std::mem::take(&mut *ctrl.pending.lock().unwrap()),
                Recovery::Compact
            );
            assert!(ctrl.hold.load(Ordering::Acquire));
            continue;
        }
        let frame = reader::quic(stream, order.epoch, &mut VideoTrace::default())
            .await
            .unwrap();
        assert_eq!(frame.1.len(), size);
        let ready = order.accept(frame, Instant::now());
        assert_eq!(ready.len(), 1);
        let h = ready[0].0;
        assert_eq!(h.frame_seq, seq as u16);
        video.ack(VideoPresented {
            epoch: h.video_epoch().unwrap(),
            seq: h.frame_seq,
        });
        assert!(!ctrl.hold.load(Ordering::Acquire));
        if seq == 109 {
            eprintln!(
                "normal frames=109 elapsed_ms={} payload_bytes={} lost={}",
                start.elapsed().as_millis(),
                446501 + 108 * 93757,
                tx.stats().lost_packets
            );
        }
    }
    let window = video.health(true).window.unwrap();
    assert_eq!(window.recovery_small, 1);
    assert_eq!(
        (window.recovery_timeouts, window.queue_full, window.timeouts),
        (0, 0, 0)
    );
    assert_eq!(
        (order.metrics.sequence_gaps, order.metrics.recovered),
        (1, 1)
    );
    eprintln!(
        "gate compact={} feedback_timeout={} subsequent=29 control=10 audio=10",
        window.recovery_small, window.recovery_timeouts
    );
    video.stop();
    // Same transport, fresh producer after a visibility stop.
    let (resumed, producer, control) = start_video(&tx, true).await;
    assert!(producer.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
        codec: VideoCodec::Hevc,
        width: 3840,
        height: 2160,
        capture_ts_us: 1,
        recovery: Recovery::Normal,
        is_idr: true,
        annex_b: vec![42; 446307]
    })));
    let frame = reader::quic(
        rx.accept_uni().await.unwrap(),
        order.epoch,
        &mut VideoTrace::default(),
    )
    .await
    .unwrap();
    let prior = order.epoch;
    let ready = order.accept(frame, Instant::now());
    assert_ne!(prior, order.epoch);
    assert_eq!(ready[0].0.frame_seq, 1);
    resumed.ack(VideoPresented {
        epoch: order.epoch.unwrap(),
        seq: 1,
    });
    assert!(!control.unwrap().hold.load(Ordering::Acquire));
    resumed.stop();
}
