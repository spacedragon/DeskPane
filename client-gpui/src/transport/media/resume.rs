//! Isolated loopback, synthetic payloads only. Hold the *application* task,
//! while QUIC, receipts and the control/audio paths keep running.
use super::*;
use deskpane_iroh::{
    ALPN_V2, Endpoint, EndpointAddr, RelayMode, iroh::endpoint::presets, media_transport_config,
};
use tokio::time::{sleep, timeout};

pub(super) async fn pair() -> (Endpoint, Endpoint, Connection, Connection) {
    deskpane_iroh::keep_com_alive().unwrap();
    let ep = || {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .transport_config(media_transport_config())
            .alpns(vec![ALPN_V2.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
    };
    let (host, mac) = (ep().await.unwrap(), ep().await.unwrap());
    let port = host
        .bound_sockets()
        .into_iter()
        .find(|a| a.is_ipv4())
        .unwrap()
        .port();
    let addr = EndpointAddr::new(host.id()).with_ip_addr(([127, 0, 0, 1], port).into());
    let (rx, tx) = tokio::join!(mac.connect(addr, ALPN_V2), async {
        host.accept().await.unwrap().await.unwrap()
    });
    (host, mac, tx, rx.unwrap())
}

fn video(epoch: u32, seq: u16, len: usize, key: bool) -> MediaDatagramHeader {
    let mut h = MediaDatagramHeader::video_uni_frame(0, seq, 0, VideoCodec::Hevc, len, key, true);
    h.set_video_epoch(epoch);
    h
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_before_deadline_but_reader_rescheduled_late() {
    let (host, mac, tx, rx) = pair().await;
    let mut results = vec![];
    for (epoch, seq, len, key) in [(18, 110, 93757, false), (29, 1, 446307, true)] {
        let h = video(epoch, seq, len, key);
        let bytes = vec![23; len];
        let mut out = tx.open_uni().await.unwrap();
        out.write_all(&h.encode()).await.unwrap();
        out.write_all(&bytes[..48958]).await.unwrap();
        let stream = rx.accept_uni().await.unwrap();
        let mut row = VideoTrace::default();
        let start = Instant::now();
        let result = {
            let read = reader::quic(stream, Some(18), &mut row);
            tokio::pin!(read);
            tokio::select! {
                _ = sleep(Duration::from_millis(15))=>{},
                _ = &mut read=>panic!("no tail or FIN yet"),
            }
            out.write_all(&bytes[48958..]).await.unwrap();
            out.finish().unwrap();
            // Match the reader's real deadline for each frame kind (READ_LIMIT for
            // deltas, STARTUP_LIMIT for recovery keyframes) instead of a fixed
            // 150 ms budget that flakes on the 446 KB keyframe under CI load.
            let limit = if key { STARTUP_LIMIT } else { READ_LIMIT };
            assert_eq!(
                timeout(limit, out.stopped())
                    .await
                    .unwrap()
                    .unwrap(),
                None
            );
            let ack = start.elapsed();
            assert!(ack < limit);
            tokio::time::sleep_until((start + Duration::from_millis(235)).into()).await;
            let result = read.await;
            eprintln!(
                "epoch={epoch} seq={seq} size={len} transport_ack_us={} resumed_us={} result={:?}",
                ack.as_micros(),
                start.elapsed().as_micros(),
                result.as_ref().map(|(_, v)| v.len())
            );
            result
        };
        eprintln!(
            "progress={} last_us={} lost={}",
            row.progress,
            row.last_progress_us,
            tx.stats().lost_packets
        );
        let details = row.read.unwrap();
        eprintln!("late {details:?}");
        assert!(details.fin && !row.stop_sent);
        if !key {
            assert!(details.deadline_drain && details.max_wake_to_poll_us > 20_000);
        }
        results.push(result == Ok((h, bytes)));
    }
    host.close().await;
    mac.close().await;
    assert_eq!(results, [true, true]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_hole_must_not_hide_recovery_progress() {
    timeout(Duration::from_secs(5), gap(true)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn missing_delta_expires_even_with_a_buffered_suffix() {
    timeout(Duration::from_secs(5), gap(false)).await.unwrap();
}

pub(super) async fn gap(key: bool) -> VideoTrace {
    use tokio::net::UdpSocket;
    // Pin the loopback path to this socket. An iroh endpoint can discover
    // additional direct routes around the impairment during the test.
    let bind = "127.0.0.1:0".parse().unwrap();
    let fixture = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = fixture.cert.der().clone();
    let privkey = rustls::pki_types::PrivatePkcs8KeyDer::from(fixture.key_pair.serialize_der());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let config = noq::ServerConfig::with_single_cert(vec![cert], privkey.into()).unwrap();
    let host = noq::Endpoint::server(config, bind).unwrap();
    let mac = noq::Endpoint::client(bind).unwrap();
    mac.set_default_client_config(
        noq::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap(),
    );
    let socket = UdpSocket::bind(bind).await.unwrap();
    let addr = socket.local_addr().unwrap();
    let server = host.local_addr().unwrap();
    let (go, mut start) = tokio::sync::oneshot::channel();
    // Forward only between the two ephemeral loopback endpoints. Reorder
    // opaque packets without touching their contents. Hold retransmits too.
    // The first ones held can be acknowledgements or probes without video, so
    // more are kept back than there can be of those. The rest leaves a hole.
    const HOLE: usize = 8;
    const AFTER: usize = 3;
    let relay = tokio::spawn(async move {
        let mut client = None;
        let mut buf = [0u8; 65536];
        let mut held: Vec<Vec<u8>> = vec![];
        let mut phase = 0;
        let mut at = Instant::now();
        loop {
            tokio::select! {
                _=&mut start,if phase==0=>{phase=1;at=Instant::now();}
                // Only a key frame has a deadline that this progress moves.
                _=tokio::time::sleep_until((at+Duration::from_millis(if key {95} else {0})).into()),
                    if phase==1 && (key || held.len()>=HOLE+AFTER)=>{
                    assert!(held.len()>=HOLE+AFTER,"insufficient flight: {}",held.len());
                    for p in held.drain(HOLE..HOLE+AFTER) {socket.send_to(&p,client.unwrap()).await.unwrap();}
                    phase=2;
                }
                _=tokio::time::sleep_until((at+Duration::from_millis(230)).into()),if phase==2=>{
                    for p in held.drain(..) {socket.send_to(&p,client.unwrap()).await.unwrap();}
                    phase=3;
                }
                r=socket.recv_from(&mut buf)=>{
                    let (n,src)=r.unwrap();
                    if src==server {
                        if (1..=2).contains(&phase) {held.push(buf[..n].to_vec());continue}
                        if let Some(a)=client {socket.send_to(&buf[..n],a).await.unwrap();}
                    } else if src.ip().is_loopback() && *client.get_or_insert(src)==src {
                        socket.send_to(&buf[..n],server).await.unwrap();
                    }
                }
            }
        }
    });
    let (rx, tx) = tokio::join!(mac.connect(addr, "localhost").unwrap(), async {
        host.accept().await.unwrap().await.unwrap()
    });
    let rx = rx.unwrap();
    let (epoch, seq, len) = if key {
        (29, 1, 446307)
    } else {
        (18, 110, 93757)
    };
    let h = video(epoch, seq, len, key);
    let bytes: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
    let mut out = tx.open_uni().await.unwrap();
    out.write_all(&h.encode()).await.unwrap();
    out.write_all(&bytes[..48958]).await.unwrap();
    let stream = rx.accept_uni().await.unwrap();
    let mut row = VideoTrace::default();
    let at = Instant::now();
    let (result, ()) = tokio::join!(reader::quic(stream, Some(18), &mut row), async {
        sleep(Duration::from_millis(35)).await;
        go.send(()).unwrap();
        sleep(Duration::from_millis(5)).await;
        out.write_all(&bytes[48958..]).await.unwrap();
        out.finish().unwrap();
    });
    eprintln!(
        "gap elapsed={}us progress={} last={} stop={} lost={} result={:?}",
        at.elapsed().as_micros(),
        row.progress,
        row.last_progress_us,
        row.stop_sent,
        tx.stats().lost_packets,
        result.as_ref().map(|(_, v)| v.len())
    );
    relay.abort();
    let detail = row.read.unwrap();
    eprintln!("key={key} {detail:?}");
    assert!(detail.first_gap.is_some());
    assert!(detail.out_of_order > 0);
    if key {
        assert!(result == Ok((h, bytes)));
        assert!(detail.fin && !row.stop_sent);
    } else {
        assert!(matches!(result, Err(reader::Failure::PayloadTimeout)));
        assert!(row.stop_sent && !detail.fin);
        assert_eq!(detail.contiguous, 48958);
        assert_eq!(detail.gap_at_exit.unwrap().0, 48958);
        assert_eq!(row.deadline_ms, 200);
        assert_eq!(
            detail.timeout,
            Some(deskpane_protocol::messages::ReadDeadline::Total)
        );
        assert!(row.progress > 48958 && row.progress < len as u32);
    }

    row
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_fin_releases_all_slots_and_reset_is_not_local_stop() {
    let (_host, _mac, tx, rx) = pair().await;
    let mut stalled = vec![];
    let mut reads = JoinSet::new();
    for seq in 1..=6 {
        let mut out = tx.open_uni().await.unwrap();
        out.write_all(&video(29, seq, 0, true).encode())
            .await
            .unwrap();
        out.write_all(&[1; 64]).await.unwrap();
        let stream = rx.accept_uni().await.unwrap();
        reads.spawn(async move {
            let mut row = VideoTrace::default();
            let result = reader::quic(stream, None, &mut row).await;
            assert!(matches!(result, Err(reader::Failure::PayloadTimeout)));
            assert!(row.stop_sent && !row.read.unwrap().fin);
            assert_eq!(
                row.read.unwrap().timeout,
                Some(deskpane_protocol::messages::ReadDeadline::Idle)
            );
        });
        stalled.push(out);
    }
    timeout(Duration::from_secs(1), async {
        while let Some(done) = reads.join_next().await {
            done.unwrap();
        }
        for out in stalled {
            assert!(out.stopped().await.unwrap().is_some());
        }
    })
    .await
    .unwrap();
    let mut out = tx.open_uni().await.unwrap();
    out.write_all(&video(29, 7, 0, false).encode())
        .await
        .unwrap();
    let stream = rx.accept_uni().await.unwrap();
    let mut row = VideoTrace::default();
    let (r, ()) = tokio::join!(reader::quic(stream, None, &mut row), async {
        sleep(Duration::from_millis(12)).await;
        out.reset(deskpane_iroh::VarInt::from_u32(16)).unwrap();
    });
    assert!(matches!(r, Err(reader::Failure::Transport)));
    assert_eq!(row.stage, TraceStage::PeerReset);
    assert!(!row.stop_sent);
}
