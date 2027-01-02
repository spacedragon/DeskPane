//! Opt-in two-machine test. The receiver writes a temporary endpoint ticket.
//! Run the sender with that ticket, first with PCM capability then without.
//! No service, persistent identity, discovery, desktop, or capture device.
use crate::{
    audio_stream::{AudioStreamProducerHandle, AudioStreamProvider},
    config::{HostState, HostStore, PairedClient},
    desktop::mock::MockDesktopBackend,
    session::{handle_peer, HostRuntime},
};
use deskpane_iroh::{
    device_id, iroh::endpoint::presets, media_transport_config, parse_ticket, pcm,
    read_media_datagram, Connection, Endpoint, EndpointAddr, EndpointTicket, RelayMode,
};
use deskpane_media_win::{
    audio::{OpusAudioEncoder, OpusEncoderConfig},
    AudioCaptureConfig, AudioPipelineEvent,
};
use deskpane_protocol::{
    read_message, write_message, AudioCodec, AudioStreamState, Capabilities, Hello, MessageBody,
    StartAudioStream, WireMessage,
};
use std::{env, sync::Arc, time::Duration};
use tokio::time::timeout;

const ALPN: &[u8] = b"deskpane/synthetic-audio-test/1";
const FRAMES: usize = 8;

struct Synthetic;
impl AudioStreamProducerHandle for Synthetic {
    fn stop(&self) {}
}
fn samples() -> Vec<i16> {
    (0..FRAMES * 480)
        .map(|n| (n as i16).wrapping_mul(773).wrapping_add(i16::MIN))
        .collect()
}
impl AudioStreamProvider for Synthetic {
    fn start_stream(
        &self,
        c: AudioCaptureConfig,
        tx: tokio::sync::mpsc::Sender<AudioPipelineEvent>,
    ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
        let mut encoder = OpusAudioEncoder::for_codec(
            OpusEncoderConfig {
                stream_id: c.stream_id,
                bitrate_bps: c.bitrate_bps,
                ..Default::default()
            },
            c.codec,
        )
        .unwrap();
        let mut out = Vec::new();
        let input: Vec<_> = samples()
            .into_iter()
            .map(|s| f32::from(s) / 32768.)
            .collect();
        encoder
            .push_interleaved_pcm(&input, 5000 * FRAMES as u64, &mut out)
            .unwrap();
        assert_eq!(out.len(), FRAMES);
        tx.try_send(AudioPipelineEvent::Started {
            stream_id: c.stream_id,
            codec: c.codec,
            sample_rate: c.sample_rate,
            channels: c.channels,
            frame_duration_ms: c.frame_duration_ms,
            bitrate_bps: c.bitrate_bps,
            device_name: "synthetic".into(),
                    generation: 0,
        })
        .unwrap();
        tokio::spawn(async move {
            for packet in out {
                tokio::time::sleep(Duration::from_millis(5)).await;
                if tx.send(AudioPipelineEvent::Frame(packet)).await.is_err() {
                    break;
                }
            }
        });
        Ok(Box::new(Synthetic))
    }
}

async fn sender(conn: Connection) {
    let dir = tempfile::tempdir().unwrap();
    let mut state = HostState {
        host_name: "test".into(),
        control_enabled: false,
        ..Default::default()
    };
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: device_id(conn.remote_id()),
        client_name: "test".into(),
        auth_token: "synthetic".into(),
        clipboard_enabled: false,
        paired_at_unix: 1,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled: false,
    });
    let store = HostStore::new(dir.path()).unwrap();
    store.save_state(&state).unwrap();
    let mut rt = HostRuntime::new(
        store,
        state,
        Arc::new(MockDesktopBackend::default()),
        None,
    );
    rt.scene_source = None;
    rt.video_stream_provider = None;
    rt.audio_stream_provider = Some(Arc::new(Synthetic));
    let (send, recv) = conn.accept_bi().await.unwrap();
    let started = std::time::Instant::now();
    let verified = pcm::verified(&conn).await.is_some();
    println!(
        "sender direct={} verified={verified} lookup_us={}",
        pcm::candidate(&conn).is_some(),
        started.elapsed().as_micros()
    );
    handle_peer(tokio::io::join(recv, send), Arc::new(rt), Some(conn), None).await;
}

async fn receiver(ep: &Endpoint, conn: Connection, capable: bool) {
    let selected = pcm::candidate(&conn).unwrap();
    let mixed = EndpointAddr::new(conn.remote_id())
        .with_ip_addr(selected)
        .with_ip_addr("127.0.0.1:9876".parse().unwrap());
    let preferred = pcm::preferred(mixed).await.expect("LAN candidate");
    assert_eq!(preferred.ip_addrs().count(), 1);
    assert!(preferred.ip_addrs().any(|addr| *addr == selected));
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_message(
        &mut send,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: device_id(ep.id()),
            client_name: "test".into(),
            auth_token: "synthetic".into(),
            capabilities: Capabilities {
                audio_stream: true,
                pcm_s16le: capable,
                ..Default::default()
            },
            session: None,
        })),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = read_message(&mut recv).await.unwrap().unwrap().body else {
        panic!("welcome")
    };
    assert_eq!(w.capabilities.pcm_s16le, capable);
    let local = pcm::verified(&conn).await.is_some();
    let remote = capable
        && timeout(Duration::from_secs(2), async {
            loop {
                if let MessageBody::PcmAvailable(true) =
                    read_message(&mut recv).await.unwrap().unwrap().body
                {
                    break;
                }
            }
        })
        .await
        .is_ok();
    let (codec, bitrate_bps) = StartAudioStream::auto_format(local, remote);
    println!("capable={capable} receiver={local} sender={remote} codec={codec:?}");
    write_message(
        &mut send,
        &WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
            codec,
            bitrate_bps,
            ..Default::default()
        })),
    )
    .await
    .unwrap();
    loop {
        if let MessageBody::AudioStreamStatus(s) =
            read_message(&mut recv).await.unwrap().unwrap().body
        {
            if s.state == AudioStreamState::Running {
                assert_eq!(
                    (s.codec, s.bitrate_bps, s.sample_rate, s.channels),
                    (Some(codec), Some(bitrate_bps), Some(48000), Some(2))
                );
                break;
            }
        }
    }
    let expected = samples();
    let mut seen = [false; FRAMES];
    for _ in 0..FRAMES {
        let (h, bytes) = read_media_datagram(&conn).await.unwrap();
        assert!(h.valid_audio(bytes.len()));
        assert_eq!(h.audio_codec(), Some(codec));
        let index = usize::from(h.frame_seq) - 1;
        assert!(!std::mem::replace(&mut seen[index], true));
        assert_eq!(h.capture_ts_us, u32::from(h.frame_seq) * 5000);
        if codec == AudioCodec::PcmS16le {
            for (pair, x) in bytes.as_chunks::<2>().0.iter().zip(&expected[index * 480..]) {
                assert_eq!(i16::from_le_bytes([pair[0], pair[1]]), *x);
            }
        }
    }
    println!("validated {FRAMES} datagrams at {bitrate_bps} bps");
    assert_eq!(
        codec == AudioCodec::PcmS16le,
        capable,
        "expected physical LAN"
    );
    conn.close(0u32.into(), b"done");
}

#[tokio::test]
#[ignore = "requires an isolated LAN peer and a temporary ticket"]
async fn synthetic_lan() {
    timeout(Duration::from_secs(60), async {
        let target = env::var("DESKPANE_TEST_TICKET")
            .ok()
            .map(|s| parse_ticket(&s).unwrap());
        let ip = match &target {
            Some(addr) => addr.ip_addrs().next().unwrap().ip(),
            None => env::var("DESKPANE_TEST_IP").unwrap().parse().unwrap(),
        };
        // Iroh can discover another address family and reuse it on reconnect.
        // Restrict only this test endpoint so each family is exercised twice.
        let ep = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr(if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })
            .unwrap()
            .transport_config(media_transport_config())
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        if let Some(target) = target {
            assert_eq!(target.ip_addrs().count(), 1);
            assert!(target.relay_urls().next().is_none());
            for _ in 0..2 {
                let conn = ep.connect(target.clone(), ALPN).await.unwrap();
                sender(conn).await;
            }
        } else {
            let sa = timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(sa) = ep.addr().ip_addrs().find(|a| a.ip() == ip) {
                        break *sa;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("missing physical interface");
            let ticket = EndpointTicket::new(EndpointAddr::new(ep.id()).with_ip_addr(sa));
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(env::var("DESKPANE_TEST_OUT").unwrap())
                .and_then(|mut f| std::io::Write::write_all(&mut f, ticket.to_string().as_bytes()))
                .unwrap();
            for capable in [true, false] {
                let conn = ep.accept().await.unwrap().await.unwrap();
                assert_eq!(pcm::candidate(&conn).unwrap().is_ipv4(), ip.is_ipv4());
                receiver(&ep, conn, capable).await;
            }
        }
        ep.close().await;
    })
    .await
    .expect("probe timeout");
}
