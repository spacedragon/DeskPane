use std::{fs, sync::Arc, time::Duration};

use deskpane_gpui::{
    model::{
        state::TransportKind,
        store::{PairedHostRecord, PairingStore},
    },
    transport::{
        DeskPaneTransport, HostClientEvent, HostSessionClient, HostTransport, IrohTransport,
        TransportTarget,
    },
};
use deskpane_host::{
    config::HostStore,
    desktop::{DesktopBackend, mock::MockDesktopBackend},
    iroh_server::IrohServer,
    server::start_tls_server,
    session::HostRuntime,
};
use deskpane_protocol::{
    ClipboardToggle, ClipboardUpdate, Hello, InputEvent, InputEventMessage, MessageBody,
    WireMessage, read_message, write_message,
};
use tokio::time::{sleep, timeout};

#[tokio::test]
async fn ticket_pair_save_reconnect_and_control() {
    #[cfg(target_os = "macos")]
    deskpane_gpui::bridge::NativeBridge::isolate_test_process();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let state = store.load_state().unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let tls = store.load_or_generate_tls("Test").unwrap();
    let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), true, None));
    let tls_server = start_tls_server("127.0.0.1:0", &tls, runtime.clone())
        .await
        .unwrap();
    let server = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let ticket = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(ticket) = server.status().ticket {
                break ticket;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let transport = || {
        Arc::new(DeskPaneTransport(IrohTransport::new(
            dir.path().join("client.key"),
        )))
    };
    let addr = format!("iroh:{ticket}");
    let bad_target = TransportTarget::new(&addr, 0, Some("00".repeat(32)));
    assert!(transport().connect(&bad_target).await.is_err());
    let code = runtime
        .start_pairing_window(None, Duration::from_secs(60))
        .await;
    let outcome = HostSessionClient::pair_async(
        transport(),
        addr.clone(),
        0,
        None,
        "legacy".into(),
        "Mac".into(),
        code,
    )
    .await
    .unwrap();
    assert!(outcome.approved);
    assert_eq!(outcome.cert_fingerprint, server.status().endpoint_id);
    let pair_store = PairingStore::new(dir.path().join("client_hosts.json"));
    pair_store
        .upsert_host(PairedHostRecord {
            host_id: outcome.host_id,
            host_name: outcome.host_name,
            address: addr,
            port: 0,
            cert_fingerprint: outcome.cert_fingerprint,
            auth_token: outcome.auth_token.unwrap(),
            clipboard_enabled: true,
            selected_display_id: None,
            client_id: None,
        }, &pair_store.load())
        .unwrap();
    let record = pair_store.load().hosts.remove(0);
    assert_eq!(
        record.host_id,
        format!("iroh:{}", server.status().endpoint_id)
    );

    // A TLS peer with both a stolen token and the public ID cannot use this binding.
    let target = TransportTarget::new(
        "127.0.0.1",
        tls_server.local_addr.port(),
        Some(tls.fingerprint_sha256),
    );
    let mut tls = transport().connect(&target).await.unwrap();
    let client_id = runtime.state.lock().await.paired_clients[0]
        .client_id
        .clone();
    write_message(
        &mut tls.stream,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id,
            client_name: "Mac".into(),
            auth_token: record.auth_token.clone(),
            capabilities: Default::default(),
            session: None,
        })),
    )
    .await
    .unwrap();
    assert!(matches!(
        read_message(&mut tls.stream).await.unwrap().unwrap().body,
        MessageBody::Error(_)
    ));

    for seq in 1..=2 {
        let (client, rx) = HostSessionClient::new(transport());
        client.connect(record.clone(), "legacy".into(), "Mac".into());
        let receive = || async {
            timeout(Duration::from_secs(15), rx.recv())
                .await
                .unwrap()
                .unwrap()
        };
        assert!(matches!(
            receive().await,
            HostClientEvent::Connecting { .. }
        ));
        let ev = receive().await;
        assert!(
            matches!(
                ev,
                HostClientEvent::Connected {
                    transport: TransportKind::Iroh,
                    ..
                }
            ),
            "{ev:?}"
        );
        let HostClientEvent::Connected { session_id, welcome, .. } = ev else { unreachable!() };
        // A new connection must collect its own baselines before reporting deltas.
        for second in [false, true] {
            let HostClientEvent::RttUpdated { quality, .. } = receive().await else {
                panic!("expected a heartbeat");
            };
            assert!(quality.rtt_ms.is_some());
            assert_eq!(quality.variation_ms.is_some(), second);
            assert_eq!(quality.tx_lost.is_some(), second);
            assert!(!quality.unstable);
        }
        desktop.clear_recorded_inputs();
        client.send(WireMessage::v1(MessageBody::InputEvent(
            InputEventMessage::display(seq, InputEvent::MouseMoveAbs { x: 0.25, y: 0.75 }),
        )));
        client.send(WireMessage::v1(MessageBody::ClipboardToggle(
            ClipboardToggle { enabled: true },
        )));
        // Text is refused until the client says that it is in control.
        let mut input = deskpane_gpui::model::input::InputSessionController::default();
        input.set_host_state(true, welcome.control_enabled);
        input.set_video_signal_active(true);
        let active = input.set_user_control_enabled(true);
        drop(client.queue_control(active, &input, Some((session_id, welcome.capabilities.text_control_epoch.unwrap()))));
        let text = "test ".repeat(12000);
        // A Linux Host shares with a new device only once it has asked. The
        // grant then comes with the policy that answers the switch above.
        if welcome.capabilities.clipboard_policy == Some(0) {
            loop {
                match receive().await {
                    HostClientEvent::ClipboardPolicyChanged(id) if id == session_id => break,
                    // The file switch can report that it is still off while
                    // the Host is saving the text grant.
                    HostClientEvent::FileClipboardState(id, None) if id == session_id => {}
                    HostClientEvent::RttUpdated { .. } => {}
                    other => panic!("{other:?}"),
                }
            }
        }
        let grant = client.grant_clipboard_text().expect("clipboard grant");
        assert!(client.send_clipboard_text(
            &grant,
            WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
                update_id: seq.to_string(),
                source_device_id: "Mac".into(),
                host_seq: None,
                text: text.clone(),
            })),
        ));
        loop {
            match receive().await {
                HostClientEvent::ClipboardAck(source, ack) => {
                    assert_eq!(source, session_id);
                    assert!(ack.applied);
                    break;
                }
                HostClientEvent::RttUpdated { .. }
                | HostClientEvent::FileClipboardState(..) => {}
                other => panic!("{other:?}"),
            }
        }
        assert!(!desktop.recorded_inputs().is_empty());
        assert_eq!(desktop.get_clipboard_text().unwrap(), Some(text));
        client.disconnect();
        timeout(Duration::from_secs(3), async {
            while runtime.active_session_client_id.lock().await.is_some() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    server.shutdown().await;
    tls_server.shutdown().await;
}

#[test]
fn legacy_hosts_with_unknown_fields_still_load() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("client_hosts.json");
    fs::write(
        &path,
        r#"{
        "clientId":"old", "clientName":"Mac", "futureField":true,
        "hosts":[{"hostId":"legacy","hostName":"Host","address":"127.0.0.1",
                  "port":39450,"certFingerprint":"AB:CD","authToken":"legacy-token",
                  "futureSetting":23}]
    }"#,
    )
    .unwrap();
    let store = PairingStore::new(path);
    let data = store.load();
    assert_eq!(data.client_id, "old");
    assert_eq!(data.hosts[0].cert_fingerprint, "abcd");
    assert_eq!(data.hosts[0].route_label(), "127.0.0.1:39450");
    assert_eq!(data.hosts[0].auth_token, "legacy-token");
}

/// Codec and size of the first phase, and the pixel format decoded frames have.
/// Linux decodes H.264 only, so both phases use it there.
#[cfg(not(target_os = "linux"))]
const FIRST_VIDEO: (deskpane_protocol::VideoCodec, u32, u32, &str) =
    (deskpane_protocol::VideoCodec::Hevc, 640, 360, "420f");
#[cfg(target_os = "linux")]
const FIRST_VIDEO: (deskpane_protocol::VideoCodec, u32, u32, &str) =
    (deskpane_protocol::VideoCodec::H264, 960, 540, "BGRA");

#[tokio::test]
async fn end_to_end_iroh_uni_stream_video_decodes_via_real_videotoolbox_to_420f_slot() {
    #[cfg(target_os = "macos")]
    deskpane_gpui::bridge::NativeBridge::isolate_test_process();
    use deskpane_gpui::bridge::{NativeBridge, format_fourcc};
    use deskpane_host::video_stream::{VideoStreamProducerHandle, VideoStreamProvider};
    use deskpane_media_win::{
        EncodedVideoFrame, EncoderTier, StreamPipelineConfig, StreamPipelineEvent,
    };
    use deskpane_protocol::{
        CaptureTarget, StartStream, StopStream, StreamCursorMode, VideoCodec, VideoStreamState,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    // Generate synthetic Annex-B keyframes for HEVC & H.264.
    let (first_codec, first_w, first_h, fourcc) = FIRST_VIDEO;
    let hevc_idr = if first_codec == VideoCodec::Hevc {
        NativeBridge::encode_synthetic_annex_b_for_test(VideoCodec::Hevc, 640, 360)
            .expect("VideoToolbox synthetic HEVC encode")
    } else {
        Vec::new()
    };
    let h264_idr = NativeBridge::encode_synthetic_annex_b_for_test(VideoCodec::H264, 960, 540)
        .expect("VideoToolbox synthetic H.264 encode");
    assert!(first_codec != VideoCodec::Hevc || !hevc_idr.is_empty());
    assert!(!h264_idr.is_empty());

    struct TestProducerHandle(Arc<AtomicBool>);
    impl VideoStreamProducerHandle for TestProducerHandle {
        fn request_idr(&self) {}
        fn stop(&self) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct TestVideoProvider {
        #[cfg(target_os = "macos")]
        shade: Arc<std::sync::atomic::AtomicU8>,
        hevc_frame: Vec<u8>,
        h264_frame: Vec<u8>,
    }

    impl VideoStreamProvider for TestVideoProvider {
        fn start_stream(
            &self,
            config: StreamPipelineConfig,
            event_tx: deskpane_host::video_stream::VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            let codec = config
                .codec_prefs
                .first()
                .copied()
                .unwrap_or(VideoCodec::Hevc);
            #[cfg(target_os = "macos")]
            let shade = self.shade.clone();
            let (bytes, w, h) = match codec {
                VideoCodec::H264 => (self.h264_frame.clone(), 960, 540),
                _ => (self.hevc_frame.clone(), 640, 360),
            };
            let stop = Arc::new(AtomicBool::new(false));
            let stop_task = stop.clone();
            tokio::spawn(async move {
                let _ = event_tx
                    .push(StreamPipelineEvent::Started {
                        stream_id: config.stream_id,
                        codec,
                        tier: EncoderTier::Nvenc,
                        width: w,
                        height: h,
                        fps: 60,
                    });
                let mut seq = 0u64;
                while !stop_task.load(Ordering::Acquire) {
                    // Synthetic desktop only. The real decoder continues to
                    // receive the original, full-resolution bitstream.
                    #[cfg(target_os = "macos")]
                    if let Some(control) = &config.recovery {
                        let level = shade.load(Ordering::Acquire);
                        event_tx.push(StreamPipelineEvent::Capture {
                            acquire: deskpane_media_win::pipeline::AcquireSample {
                                ordinary: Some(level != 0),
                                protected: level == 0,
                                ..Default::default()
                            },
                            polled_at: std::time::Instant::now(),
                            desktop_id: 1,
                            idle: false, reused: false, wait_us: 0, convert_us: 0, encode_us: 0,
                            target_bps: 0, rate: (false, None),
                        });
                        if level != 0 && let Some(ticket) = control.preview.begin() {
                            control.preview.sample(ticket, || {
                                deskpane_host::preview::frost_bgra(128, 80, 512, &vec![level; 512*80])
                            });
                        }
                    }
                    if !event_tx
                        .push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                    recovery: Default::default(),
                            codec,
                            is_idr: true,
                            capture_ts_us: seq * 16_667,
                            width: w,
                            height: h,
                            annex_b: bytes.clone(),
                        }))
                    {
                        break;
                    }
                    seq += 1;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            Ok(Box::new(TestProducerHandle(stop)))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let state = store.load_state().unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, desktop, true, None);
    #[cfg(target_os = "macos")]
    let shade = Arc::new(std::sync::atomic::AtomicU8::new(51));
    rt.audio_stream_provider = None;
    rt.video_stream_provider = Some(Arc::new(TestVideoProvider {
        #[cfg(target_os = "macos")]
        shade: shade.clone(),
        hevc_frame: hevc_idr,
        h264_frame: h264_idr,
    }));
    let runtime = Arc::new(rt);
    let server = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let ticket = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(t) = server.status().ticket {
                break t;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let transport = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.path().join("client_media.key"),
    )));
    let addr = format!("iroh:{ticket}");
    let code = runtime
        .start_pairing_window(None, Duration::from_secs(60))
        .await;
    let outcome = HostSessionClient::pair_async(
        transport.clone(),
        addr.clone(),
        0,
        None,
        "legacy".into(),
        "MacMediaTest".into(),
        code,
    )
    .await
    .unwrap();
    assert!(outcome.approved);

    let (bridge, shared_video, frame_wakeup_rx, _bridge_ev_rx) = NativeBridge::decode_only();
    let bridge = Arc::new(bridge);
    let (client, event_rx) = HostSessionClient::new(transport);
    client.set_media_bridge(bridge.clone());

    client.connect(
        PairedHostRecord {
            host_id: outcome.host_id,
            host_name: outcome.host_name,
            address: addr,
            port: 0,
            cert_fingerprint: outcome.cert_fingerprint,
            auth_token: outcome.auth_token.unwrap(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
        },
        "legacy".into(),
        "MacMediaTest".into(),
    );

    // Wait for Connected with negotiated video_stream + gpui_bt601_surface capabilities.
    loop {
        match timeout(Duration::from_secs(10), event_rx.recv())
            .await
            .unwrap()
            .unwrap()
        {
            HostClientEvent::Connected {
                transport: TransportKind::Iroh,
                welcome,
                ..
            } => {
                assert!(welcome.capabilities.video_stream);
                assert!(welcome.capabilities.gpui_bt601_surface);
                break;
            }
            HostClientEvent::Connecting { .. } => {}
            other => panic!("unexpected event before Connected: {other:?}"),
        }
    }

    #[cfg(target_os = "macos")]
    let mode = |active, reason: &str| {
        client.send(WireMessage::v1(MessageBody::ControlState(
            deskpane_protocol::ControlState { text_control_epoch: None, active, reason: reason.into() },
        )));
    };
    #[cfg(target_os = "macos")]
    mode(false, "user_toggle");

    // 1. Open NetworkVideoSource on stream_id = 0 and start HEVC 640x360 stream over iroh Uni-Streams.
    bridge
        .open_network_video(0, first_codec, Some("Test first codec iroh"))
        .unwrap();
    client.send(WireMessage::v1(MessageBody::StartStream(StartStream {
        policy: None,
        stream_id: 0,
        target: CaptureTarget::Display {
            display_id: "DISPLAY1".into(),
        },
        codec_prefs: vec![first_codec],
        max_width: 640,
        max_height: 360,
        scale_factor: 2.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::RemoteOnly,
    })));

    // Wait for a decoded 420f IOSurface frame in slot 0.
    let decoded_hevc = timeout(Duration::from_secs(8), async {
        loop {
            let _ = frame_wakeup_rx.recv().await;
            let slot_arc = shared_video.primary_slot();
            if let Some(frame) = slot_arc.lock().pending.pop_back() {
                if frame.width == first_w && frame.height == first_h {
                    return frame;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for real VideoToolbox HEVC frame in SharedBridgeState slot 0");
    assert_eq!(decoded_hevc.stream_id, 0);
    assert_eq!(format_fourcc(decoded_hevc.pixel_format), fourcc);
    // Windows decodes on the GPU only once a window has created a device.
    #[cfg(target_os = "macos")]
    assert!(decoded_hevc.has_iosurface);
    let old_epoch = (decoded_hevc.sequence >> 16) as u32;
    assert_ne!(old_epoch, 0);
    drop(decoded_hevc);

    #[cfg(target_os = "macos")]
    {
        // Simulate presentation receipts. Exercise the real ordered control
        // stream, saved pairing, pause switch and a same-epoch mask.
        let next = || async {
            loop {
                if let HostClientEvent::VideoHealth(h, _, _, _) = event_rx.recv().await.unwrap()
                    && let Some(seq) = h.latest
                {
                    client.send(WireMessage::v1(MessageBody::VideoPresented(
                        deskpane_protocol::VideoPresented {epoch: h.epoch, seq},
                    )));
                    assert_ne!(h.ordinary, Some(true));
                    return h.preview.map(|p| p.rgb().next().unwrap());
                }
            }
        };
        timeout(Duration::from_secs(10), async {
            // Viewing an authorized picture does not require sending input.
            while next().await != Some(51) {}
            mode(true, "user_toggle");
            assert_eq!(next().await, Some(51));
            runtime.set_control_enabled(false).await.unwrap();
            while next().await.is_some() {}
            mode(false, "user_toggle");
            mode(true, "user_toggle");
            assert!(next().await.is_none());
            mode(false, "user_toggle");
            shade.store(102, Ordering::Release);
            runtime.set_control_enabled(true).await.unwrap();
            loop {
                if let Some(level) = next().await { assert_eq!(level,102); break; }
            }
            shade.store(0, Ordering::Release);
            while next().await.is_some() {}
            assert!(next().await.is_none());
            shade.store(153, Ordering::Release);
            loop {
                if let Some(level) = next().await { assert_eq!(level,153); break; }
            }
            // Lose the picture and take control again inside one interval.
            // A new input mode must not restore a pre-loss sample.
            shade.store(204, Ordering::Release);
            mode(false, "signal_lost");
            mode(true, "ready");
            // Earlier reports may already be in transit on the ordered stream.
            while let Some(level) = next().await {
                assert_eq!(level, 153, "missing blank report at signal loss");
            }
            loop {
                if let Some(level) = next().await {
                    assert_eq!(level, 204);
                    break;
                }
            }
        }).await.expect("no fresh frosted preview after permission change");
    }

    // Occlusion pauses only video. The stop acknowledgement fences old
    // control events. New media may arrive before the matching health pulse.
    bridge.discard_video(None);
    client.send(WireMessage::v1(MessageBody::StopStream(StopStream {
        stream_id: 0,
    })));
    timeout(Duration::from_secs(5), async {
        while let Ok(event) = event_rx.recv().await {
            if let HostClientEvent::VideoStreamStatus(status) = event
                && status.state == VideoStreamState::Stopped
                && status.reason.as_deref() == Some("stopped_by_client")
            {
                return;
            }
        }
        panic!("connection lost while suspending video");
    })
    .await
    .expect("missing ordered stop acknowledgement");
    bridge.discard_video(None);
    shared_video.primary_slot().lock().pending.clear();
    client.send(WireMessage::v1(MessageBody::StartStream(StartStream {
        policy: None,
        stream_id: 0,
        target: CaptureTarget::Display { display_id: "DISPLAY1".into() },
        codec_prefs: vec![first_codec],
        max_width: 640,
        max_height: 360,
        scale_factor: 2.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::RemoteOnly,
    })));
    let epoch = timeout(Duration::from_secs(5), async {
        loop {
            if let HostClientEvent::VideoHealth(h, _, _, _) = event_rx.recv().await.unwrap()
                && h.latest.is_some()
            {
                break h.epoch;
            }
        }
    }).await.expect("missing new stream health");
    assert_ne!(epoch, old_epoch);
    timeout(Duration::from_secs(5), async {
        loop {
            frame_wakeup_rx.recv().await.unwrap();
            if let Some(frame) = shared_video.primary_slot().lock().pending.pop_back()
                && (frame.sequence >> 16) as u32 == epoch
            {
                #[cfg(target_os = "macos")]
                assert!(frame.has_iosurface);
                break;
            }
        }
    }).await.expect("no decoded frame from the resumed generation");

    // 2. Switch seamlessly to H.264 960x540 over the same iroh connection & stream_id = 0.
    client.send(WireMessage::v1(MessageBody::StartStream(StartStream {
        policy: None,
        stream_id: 0,
        target: CaptureTarget::Display {
            display_id: "DISPLAY1".into(),
        },
        codec_prefs: vec![VideoCodec::H264],
        max_width: 960,
        max_height: 540,
        scale_factor: 2.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::RemoteOnly,
    })));

    let switched_epoch = timeout(Duration::from_secs(8), async {
        loop {
            if let HostClientEvent::VideoHealth(h, _, _, _) = event_rx.recv().await.unwrap()
                && h.latest.is_some() && h.epoch != epoch && h.epoch != old_epoch
            {
                break h.epoch;
            }
        }
    }).await.expect("missing health for the switched stream");
    let decoded_h264 = timeout(Duration::from_secs(8), async {
        loop {
            let _ = frame_wakeup_rx.recv().await;
            let slot_arc = shared_video.primary_slot();
            if let Some(frame) = slot_arc.lock().pending.pop_back() {
                if frame.width == 960 && frame.height == 540 && (frame.sequence >> 16) as u32 == switched_epoch {
                    return frame;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for real VideoToolbox H.264 frame in SharedBridgeState slot 0");
    assert_eq!(decoded_h264.stream_id, 0);
    assert_eq!(format_fourcc(decoded_h264.pixel_format), fourcc);
    #[cfg(target_os = "macos")]
    assert!(decoded_h264.has_iosurface);
    drop(decoded_h264);

    // 3. Cleanly stop stream and verify Stopped status arrives.
    client.send(WireMessage::v1(MessageBody::StopStream(StopStream {
        stream_id: 0,
    })));
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(HostClientEvent::VideoStreamStatus(st)) = event_rx.recv().await {
                if st.state == VideoStreamState::Stopped {
                    break;
                }
            }
        }
    })
    .await
    .expect("expected VideoStreamStatus::Stopped");

    bridge.close_network_video(0);
    client.disconnect();
    server.shutdown().await;
}

/// Live end-to-end LAN 4K probe against a real Windows Host (e.g. Parallels Windows 11 VM).
/// Invoke with:
///   DESKPANE_LIVE_TICKET=endpoint... DESKPANE_LIVE_CODE=246810 \
///     cargo test --test iroh live_vm_4k_stream_probe -- --ignored --nocapture
#[tokio::test]
#[ignore]
async fn live_vm_4k_stream_probe() {
    use deskpane_gpui::bridge::{NativeBridge, format_fourcc};
    use deskpane_protocol::{
        CaptureTarget, InputEvent, InputEventMessage, StartStream, StopStream, StreamCursorMode,
        VideoCodec, VideoStreamState,
    };

    let ticket = std::env::var("DESKPANE_LIVE_TICKET").expect("DESKPANE_LIVE_TICKET required");
    let code = std::env::var("DESKPANE_LIVE_CODE").unwrap_or_else(|_| "246810".to_string());
    let codec_env = std::env::var("DESKPANE_LIVE_CODECS").unwrap_or_else(|_| "hevc,h264".to_string());
    let duration_secs: u64 = std::env::var("DESKPANE_LIVE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(6);

    let codec_prefs: Vec<VideoCodec> = codec_env
        .split(',')
        .filter_map(|s| match s.trim().to_ascii_lowercase().as_str() {
            "hevc" | "h265" => Some(VideoCodec::Hevc),
            "h264" | "avc" => Some(VideoCodec::H264),
            _ => None,
        })
        .collect();

    let save_home = std::env::var("DESKPANE_SAVE_HOME").ok().map(std::path::PathBuf::from);
    let tmp_dir = tempfile::tempdir().unwrap();
    let key_dir = match &save_home {
        Some(home) => {
            let p = home.join(".deskpane");
            fs::create_dir_all(&p).unwrap();
            p
        }
        None => tmp_dir.path().to_path_buf(),
    };
    let transport = Arc::new(DeskPaneTransport(IrohTransport::new(
        key_dir.join("client_iroh.key"),
    )));
    let addr = if ticket.starts_with("iroh:") {
        ticket
    } else {
        format!("iroh:{ticket}")
    };

    eprintln!("[probe] pairing with {addr} code={code} ...");
    let outcome = HostSessionClient::pair_async(
        transport.clone(),
        addr.clone(),
        0,
        None,
        "legacy".into(),
        "MacLiveProbe".into(),
        code,
    )
    .await
    .expect("pair_async failed");
    eprintln!(
        "[probe] paired! approved={} host_name={} host_id={}",
        outcome.approved, outcome.host_name, outcome.host_id
    );
    assert!(outcome.approved, "pairing rejected: {:?}", outcome.reason);

    let paired_record = PairedHostRecord {
        host_id: outcome.host_id,
        host_name: outcome.host_name,
        address: addr,
        port: 0,
        cert_fingerprint: outcome.cert_fingerprint,
        auth_token: outcome.auth_token.unwrap(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
    };
    if save_home.is_some() {
        let store = PairingStore::new(key_dir.join("client_hosts.json"));
        store.upsert_host(paired_record.clone(), &store.load()).unwrap();
        eprintln!("[probe] saved paired host to {}", store.path().display());
    }

    let (bridge, shared_video, frame_wakeup_rx, bridge_ev_rx) = NativeBridge::decode_only();
    let bridge = Arc::new(bridge);
    let (client, event_rx) = HostSessionClient::new(transport);
    client.set_media_bridge(bridge.clone());

    client.connect(paired_record, "legacy".into(), "MacLiveProbe".into());

    let welcome = loop {
        match timeout(Duration::from_secs(15), event_rx.recv())
            .await
            .expect("connect timeout")
            .unwrap()
        {
            HostClientEvent::Connected {
                transport: TransportKind::Iroh,
                welcome,
                ..
            } => {
                eprintln!(
                    "[probe] connected! host={} video_stream={} bt601={} displays={:?}",
                    welcome.host_name,
                    welcome.capabilities.video_stream,
                    welcome.capabilities.gpui_bt601_surface,
                    welcome.displays
                );
                break welcome;
            }
            HostClientEvent::Connecting { address, .. } => {
                eprintln!("[probe] connecting to {address}...");
            }
            other => panic!("unexpected event before Connected: {other:?}"),
        }
    };
    assert!(welcome.capabilities.video_stream);

    let initial_codec = codec_prefs.first().copied().unwrap_or(VideoCodec::Hevc);
    bridge
        .open_network_video(0, initial_codec, Some("VM Live Probe"))
        .unwrap();
    let display_id = welcome
        .displays
        .first()
        .map(|d| d.id.clone())
        .unwrap_or_else(|| "DISPLAY1".to_string());

    client.send(WireMessage::v1(MessageBody::StartStream(StartStream {
        policy: None,
        stream_id: 0,
        target: CaptureTarget::Display { display_id },
        codec_prefs,
        max_width: 3840,
        max_height: 2160,
        scale_factor: 2.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::RemoteOnly,
    })));

    let start = std::time::Instant::now();
    let mut decoded_frames = 0u64;
    let mut last_dims = (0u32, 0u32);
    let mut last_fourcc = String::new();
    let mut last_iosurface = false;
    let mut mouse_seq = 0u64;

    let deadline = start + Duration::from_secs(duration_secs);
    let mut move_tick = tokio::time::interval(Duration::from_millis(50));

    while std::time::Instant::now() < deadline {
        tokio::select! {
            _ = move_tick.tick() => {
                mouse_seq += 1;
                let t = (mouse_seq as f64) * 0.15;
                let x = 0.5 + 0.25 * t.cos();
                let y = 0.5 + 0.20 * t.sin();
                client.send(WireMessage::v1(MessageBody::InputEvent(
                    InputEventMessage::display(mouse_seq, InputEvent::MouseMoveAbs { x, y }),
                )));
            }
            Ok(()) = frame_wakeup_rx.recv() => {
                let slot_arc = shared_video.primary_slot();
                if let Some(frame) = slot_arc.lock().pending.pop_back() {
                    decoded_frames += 1;
                    last_dims = (frame.width, frame.height);
                    last_fourcc = format_fourcc(frame.pixel_format);
                    last_iosurface = frame.has_iosurface;
                    if decoded_frames <= 3 || decoded_frames % 30 == 0 {
                        eprintln!(
                            "[probe] DECODED frame #{decoded_frames}: {}x{} fourcc={} iosurface={}",
                            frame.width, frame.height, last_fourcc, last_iosurface
                        );
                    }
                }
            }
            Ok(ev) = event_rx.recv() => {
                match ev {
                    HostClientEvent::VideoStreamStatus(st) => {
                        eprintln!("[probe] VideoStreamStatus: {st:?}");
                        if st.state == VideoStreamState::Error || st.state == VideoStreamState::Unsupported {
                            panic!("Host video stream failed: {st:?}");
                        }
                    }
                    HostClientEvent::NetworkVideoMetrics { stream_id, metrics } => {
                        eprintln!("[probe] Metrics(s{stream_id}): {metrics:?}");
                    }
                    HostClientEvent::RttUpdated { quality, .. } => {
                        eprintln!("[probe] {quality:?}");
                    }
                    HostClientEvent::Disconnected { reason, .. } => {
                        panic!("[probe] Disconnected: {reason}");
                    }
                    other => {
                        eprintln!("[probe] HostEvent: {other:?}");
                    }
                }
            }
            Ok(bev) = bridge_ev_rx.recv() => {
                if let deskpane_gpui::bridge::BridgeEvent::NetworkNeedIdr(req) = bev {
                    eprintln!("[probe] Bridge NetworkNeedIdr: {req:?}");
                    client.send(WireMessage::v1(MessageBody::RequestIdr(
                        deskpane_protocol::RequestIdr {
            epoch: None, decoded_ltr: None,
                            stream_id: req.stream_id,
                            reason: req.reason,
                        },
                    )));
                }
            }
        }
    }

    let elapsed = start.elapsed().as_secs_f64();
    let slot_stats = {
        let s = shared_video.primary_slot();
        let g = s.lock();
        (g.received_frames, g.dropped_frames, g.capture_fps)
    };
    eprintln!(
        "[probe] SUMMARY: elapsed={elapsed:.2}s decoded_frames={decoded_frames} slot_rx={} slot_drop={} slot_fps={:.1} dims={}x{} fourcc={} iosurface={}",
        slot_stats.0, slot_stats.1, slot_stats.2, last_dims.0, last_dims.1, last_fourcc, last_iosurface
    );

    client.send(WireMessage::v1(MessageBody::StopStream(StopStream {
        stream_id: 0,
    })));
    sleep(Duration::from_millis(200)).await;
    bridge.close_network_video(0);
    client.disconnect();

    assert!(decoded_frames > 0, "expected at least 1 decoded 4K frame from VM");
    assert_eq!(last_dims, (3840, 2160), "expected 3840x2160 decoded frame");
    assert_eq!(last_fourcc, "420f");
    assert!(last_iosurface);
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
#[tokio::test]
async fn end_to_end_iroh_datagram_opus_decodes_via_native_bridge() {
    #[cfg(target_os = "macos")]
    deskpane_gpui::bridge::NativeBridge::isolate_test_process();
    use deskpane_gpui::bridge::NativeBridge;
    use deskpane_host::audio_stream::{AudioStreamProducerHandle, AudioStreamProvider};
    use deskpane_media_win::{
        AudioCaptureConfig, AudioPipelineEvent, OpusAudioEncoder, OpusEncoderConfig,
    };
    use deskpane_protocol::{
        AUDIO_CHANNELS, AUDIO_FRAME_DURATION_MS, AUDIO_SAMPLE_RATE_HZ, AudioCodec,
        AudioStreamState, BROADCAST_STREAM_ID, StartAudioStream, StopAudioStream,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct TestAudioProducerHandle(Arc<AtomicBool>);
    impl AudioStreamProducerHandle for TestAudioProducerHandle {
        fn stop(&self) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct TestOpusAudioProvider;
    impl AudioStreamProvider for TestOpusAudioProvider {
        fn start_stream(
            &self,
            config: AudioCaptureConfig,
            event_tx: tokio::sync::mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_task = stop.clone();
            tokio::spawn(async move {
                let mut encoder = OpusAudioEncoder::new(OpusEncoderConfig {
                    stream_id: config.stream_id,
                    sample_rate: config.sample_rate,
                    channels: config.channels,
                    frame_duration_ms: config.frame_duration_ms,
                    bitrate_bps: config.bitrate_bps,
                })
                .expect("mousiki encoder init");

                let _ = event_tx
                    .send(AudioPipelineEvent::Started {
                        stream_id: config.stream_id,
                        codec: AudioCodec::Opus,
                        sample_rate: config.sample_rate,
                        channels: config.channels,
                        frame_duration_ms: config.frame_duration_ms,
                        bitrate_bps: config.bitrate_bps,
                        device_name: "Synthetic 440Hz Loopback".into(),
                    })
                    .await;

                // Stream 5ms 48kHz stereo 440Hz sine wave at -6 dBFS over real QUIC Datagrams.
                let mut sample_idx = 0u64;
                let mut pcm = vec![0.0f32; 240 * 2];
                let mut encoded = Vec::new();
                let mut ticker = tokio::time::interval(Duration::from_millis(5));
                while !stop_task.load(Ordering::Acquire) {
                    ticker.tick().await;
                    for i in 0..240usize {
                        let phase = 2.0
                            * std::f32::consts::PI
                            * 440.0
                            * ((sample_idx + i as u64) as f32)
                            / 48_000.0;
                        let s = 0.5 * phase.sin();
                        pcm[i * 2] = s;
                        pcm[i * 2 + 1] = s;
                    }
                    sample_idx += 240;
                    encoded.clear();
                    encoder
                        .push_interleaved_pcm(&pcm, sample_idx * 1_000_000 / 48_000, &mut encoded)
                        .expect("encode 5ms opus");
                    for frame in encoded.drain(..) {
                        if event_tx.send(AudioPipelineEvent::Frame(frame)).await.is_err() {
                            return;
                        }
                    }
                }
            });
            Ok(Box::new(TestAudioProducerHandle(stop)))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let state = store.load_state().unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, desktop, true, None);
    rt.video_stream_provider = None;
    rt.audio_stream_provider = Some(Arc::new(TestOpusAudioProvider));
    let runtime = Arc::new(rt);
    let server = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let ticket = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(ticket) = server.status().ticket {
                break ticket;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let transport = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.path().join("client.key"),
    )));
    let addr = format!("iroh:{ticket}");
    let code = runtime
        .start_pairing_window(None, Duration::from_secs(60))
        .await;
    let outcome = HostSessionClient::pair_async(
        transport.clone(),
        addr.clone(),
        0,
        None,
        "legacy".into(),
        "Mac".into(),
        code,
    )
    .await
    .unwrap();
    assert!(outcome.approved);

    let record = PairedHostRecord {
        host_id: outcome.host_id,
        host_name: outcome.host_name,
        address: addr,
        port: 0,
        cert_fingerprint: outcome.cert_fingerprint,
        auth_token: outcome.auth_token.unwrap(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
    };

    let (bridge, _shared_video, _frame_wakeup_rx, _bridge_ev_rx) = NativeBridge::decode_only();
    let bridge = Arc::new(bridge);

    let (client, event_rx) = HostSessionClient::new(transport);
    client.set_media_bridge(bridge.clone());
    client.connect(record, "legacy".into(), "Mac".into());

    // Wait for Connected and verify audio_stream capability negotiation.
    timeout(Duration::from_secs(10), async {
        loop {
            match event_rx.recv().await.unwrap() {
                HostClientEvent::Connected { welcome, .. } => {
                    assert!(
                        welcome.capabilities.audio_stream,
                        "expected negotiated audio_stream capability"
                    );
                    break;
                }
                HostClientEvent::Connecting { .. } => {}
                other => panic!("unexpected event before Connected: {other:?}"),
            }
        }
    })
    .await
    .unwrap();

    bridge
        .start_network_audio(
            false,
            BROADCAST_STREAM_ID,
            AUDIO_SAMPLE_RATE_HZ,
            AUDIO_CHANNELS,
            AUDIO_FRAME_DURATION_MS,
        )
        .expect("start network audio");
    client.send(WireMessage::v1(MessageBody::StartAudioStream(
        StartAudioStream::default_low_latency(),
    )));

    // Wait for Running status from Host.
    timeout(Duration::from_secs(5), async {
        loop {
            if let HostClientEvent::AudioStreamStatus(st) = event_rx.recv().await.unwrap() {
                if st.state == AudioStreamState::Running {
                    assert_eq!(st.codec, Some(AudioCodec::Opus));
                    assert_eq!(st.sample_rate, Some(48_000));
                    assert_eq!(st.channels, Some(2));
                    assert_eq!(st.frame_duration_ms, Some(5));
                    break;
                }
            }
        }
    })
    .await
    .unwrap();

    // Wait until at least 30 real 5ms Opus QUIC Datagrams have been decoded by Apple AudioToolbox.
    let snap = timeout(Duration::from_secs(5), async {
        loop {
            let s = bridge.audio_snapshot();
            if let Some(net) = &s.network_audio {
                if net.rx_packets >= 30 && net.decoded_packets >= 25 {
                    break s;
                }
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("timed out waiting for decoded Opus datagrams");

    assert_eq!(snap.source_kind, "network_opus");
    let net = snap.network_audio.as_ref().expect("network_audio telemetry");
    assert_eq!(net.decode_errors, 0, "expected zero audio decode errors");
    assert_eq!(net.lost_packets, 0, "expected zero lost datagrams on loopback");
    if let Some(t) = &snap.telemetry {
        assert!(
            t.input_frames_written >= 6_000,
            "expected >= 6000 decoded PCM frames written, got {}",
            t.input_frames_written
        );
        assert!(
            t.input_peak_dbfs > -20.0 && t.input_peak_dbfs < 0.0,
            "expected decoded 440Hz sine inputPeakDBFS in (-20, 0), got {}",
            t.input_peak_dbfs
        );
    }

    client.send(WireMessage::v1(MessageBody::StopAudioStream(
        StopAudioStream {
            stream_id: BROADCAST_STREAM_ID,
        },
    )));
    sleep(Duration::from_millis(100)).await;
    bridge.stop_network_audio();
    client.disconnect();
    server.shutdown().await;
}
