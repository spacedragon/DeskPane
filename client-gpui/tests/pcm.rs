//! Synthetic QUIC media path. No paired host, user preference writes or
//! audible signal. Route negotiation is separately tested and intentionally
//! excludes loopback, so inject framed data directly into the receiver.
#![cfg(any(target_os = "macos", windows, target_os = "linux"))]
use deskpane_gpui::{bridge::NativeBridge, transport::spawn_iroh_media_receiver};
use deskpane_iroh::{
    ALPN_V2, Endpoint, RelayMode, iroh::endpoint::presets, media_transport_config,
    send_media_datagram,
};
use deskpane_media_win::OpusAudioEncoder;
use deskpane_protocol::{AudioCodec, MediaDatagramHeader};
use std::{sync::Arc, time::Duration};

// This binary links the normal library, without cfg(test) on the bridge.
#[test]
fn decoder_never_falls_back_to_local_devices() {
    #[cfg(target_os = "macos")]
    deskpane_gpui::bridge::NativeBridge::isolate_test_process();
    #[cfg(target_os = "macos")]
    assert!(!NativeBridge::supports_hevc_444_decode());
    let (bridge, _, frames, _) = NativeBridge::decode_only();
    assert!(bridge.list_video_devices().is_empty());
    for id in [None, Some("missing")] {
        assert!(bridge.select_video_device(id).is_err());
    }
    bridge.stop_video();
    assert!(frames.try_recv().is_err());

    bridge.start_network_audio(true, 2, 48000, 2, 5).unwrap();
    bridge.set_audio_input_auto();
    bridge.set_audio_output_default();
    bridge.refresh_audio_devices();
    bridge.set_window_active(true);
    bridge
        .push_network_audio_packet(true, 2, 0, 5000, &[0; 960])
        .unwrap();
    let snapshot = bridge.audio_snapshot();
    assert_eq!(snapshot.network_audio.unwrap().decoded_packets, 1);
    assert!(!snapshot.is_running && snapshot.telemetry.is_none());
    assert!(snapshot.inputs.is_empty() && snapshot.outputs.is_empty());
    assert!(snapshot.default_output_device_id.is_none());
    bridge.stop_network_audio();
}

#[tokio::test]
async fn pcm_quic_to_player_reorder_loss_and_stream_fence() {
    #[cfg(target_os = "macos")]
    deskpane_gpui::bridge::NativeBridge::isolate_test_process();
    let endpoint = || {
        let builder = Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .alpns(vec![ALPN_V2.to_vec()]);
        deskpane_iroh::confine(builder, RelayMode::Disabled, 0).unwrap()
    };
    let a = endpoint().bind().await.unwrap();
    let b = endpoint().bind().await.unwrap();
    let (tx, rx) = tokio::join!(a.connect(b.addr(), ALPN_V2), async {
        b.accept().await.unwrap().await.unwrap()
    });
    let tx = tx.unwrap();
    let received = rx.clone();
    assert!(deskpane_iroh::pcm::verified(&tx).await.is_none());
    let (bridge, _, _, _) = NativeBridge::decode_only();
    let bridge = Arc::new(bridge);
    bridge.start_network_audio(true, 2, 48000, 2, 5).unwrap();
    let mut enc = OpusAudioEncoder::for_codec(Default::default(), AudioCodec::PcmS16le).unwrap();
    let mut packets = vec![];
    enc.push_interleaved_pcm(&[0.; 480], 5000, &mut packets)
        .unwrap();
    let pkt = &packets[0];
    let mut stats = Default::default();
    for (stream, seq) in [
        (2, 65535u16),
        (2, 1),
        (2, 0),
        (1, 2),
        (2, 3),
        (2, 4),
        (2, 5),
    ] {
        let h = MediaDatagramHeader::audio_datagram(
            pkt.codec,
            stream,
            seq,
            (seq as u32).wrapping_mul(5000),
            pkt.payload.len(),
        );
        send_media_datagram(&tx, &h, &pkt.payload, &mut stats).unwrap();
    }
    // Let all of them arrive first. A pause between two packets on a busy computer
    // would otherwise outlast the reorder window and turn the late one into a loss.
    tokio::time::timeout(Duration::from_secs(30), async {
        while received.stats().frame_rx.datagram < 7 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("all 7 datagrams arrive");
    let task = spawn_iroh_media_receiver(
        rx,
        bridge.clone(),
        Arc::new(|_| {}),
        Arc::new(|_, _| {}),
        Arc::new(|_| {}),
        || true,
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let snapshot = bridge.audio_snapshot();
            assert_eq!(snapshot.source_kind, "network_pcm");
            let n = snapshot.network_audio.unwrap();
            if n.decoded_packets >= 6 {
                assert_eq!(
                    (n.decoded_packets, n.lost_packets, n.decode_errors),
                    (6, 1, 0)
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    bridge.stop_network_audio();
    a.close().await;
    b.close().await;
}
