use std::{fs, sync::Arc, time::Duration};

use deskpane_host::{
    config::HostStore, desktop::mock::MockDesktopBackend, iroh_server::IrohServer,
    session::HostRuntime,
};
use deskpane_iroh::{
    browse, device_id, iroh::endpoint::presets, parse_ticket, Endpoint, EndpointAddr, RelayMode,
    ALPN,
};
use deskpane_protocol::{
    read_message, write_message, Capabilities, Hello, MessageBody, PairRequest, WireMessage,
};
use tokio::time::{sleep, timeout};

async fn fixture(relay: bool, paired: Option<&Endpoint>) -> (tempfile::TempDir, Arc<HostRuntime>, IrohServer) {
    let dir = tempfile::tempdir().unwrap();
    if !relay {
        fs::write(
            dir.path().join("iroh.json"),
            r#"{"relay_url":"off","future":true}"#,
        )
        .unwrap();
    }
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.host_name = "DeskPane-Test".into();
    if let Some(peer) = paired {
        state.paired_clients.push(serde_json::from_value(serde_json::json!({
            "client_id": device_id(peer.id()), "client_name": "Test Mac",
            "auth_token": "saved-token", "paired_at_unix": 1, "clipboard_enabled": false
        })).unwrap());
    }
    store.save_state(&state).unwrap();
    let runtime = Arc::new(HostRuntime::new(
        store,
        state,
        Arc::new(MockDesktopBackend::default()),
        None,
    ));
    let server = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    (dir, runtime, server)
}

async fn routes(server: &IrohServer, relay: bool) -> EndpointAddr {
    timeout(Duration::from_secs(20), async {
        loop {
            let status = server.status();
            if let Some(ticket) = status.ticket {
                let addr = parse_ticket(&ticket).unwrap();
                if !relay || addr.relay_urls().next().is_some() {
                    return addr;
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("no usable route")
}

async fn roundtrip(client: &Endpoint, addr: &EndpointAddr, msg: MessageBody) -> MessageBody {
    timeout(Duration::from_secs(12), async {
        let conn = client.connect(addr.clone(), ALPN).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_message(&mut send, &WireMessage::v1(msg))
            .await
            .unwrap();
        read_message(&mut recv).await.unwrap().unwrap().body
    })
    .await
    .unwrap()
}

fn pair(client: &Endpoint, code: &str) -> MessageBody {
    MessageBody::PairRequest(PairRequest {
        client_id: device_id(client.id()),
        client_name: "Test Mac".into(),
        pairing_code: code.into(),
    })
}

fn hello(client: &Endpoint, token: &str) -> MessageBody {
    MessageBody::Hello(Hello {
        client_id: device_id(client.id()),
        client_name: "Mac".into(),
        auth_token: token.into(),
        capabilities: Capabilities::default(),
        session: None,
    })
}

#[tokio::test]
async fn saved_pairing_is_bound_to_verified_peer() {
    let mac = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    let (dir, runtime, server) = fixture(false, Some(&mac)).await;
    let addr = routes(&server, false).await;
    assert_eq!(addr.relay_urls().count(), 0);
    let other = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    assert!(matches!(
        roundtrip(&mac, &addr, hello(&mac, "unknown")).await,
        MessageBody::Error(_)
    ));
    let token = "saved-token".to_owned();
    assert_eq!(
        runtime.store.load_state().unwrap().paired_clients[0].client_id,
        device_id(mac.id())
    );
    assert!(matches!(
        roundtrip(&other, &addr, hello(&mac, &token)).await,
        MessageBody::Error(_)
    ));
    assert!(matches!(
        roundtrip(&other, &addr, hello(&other, &token)).await,
        MessageBody::Error(_)
    ));
    assert!(matches!(
        roundtrip(&mac, &addr, hello(&mac, "wrong")).await,
        MessageBody::Error(_)
    ));
    assert!(matches!(
        roundtrip(&mac, &addr, hello(&mac, &token)).await,
        MessageBody::Welcome(_)
    ));

    server.shutdown().await;
    let restarted = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(addr.id.to_string(), restarted.status().endpoint_id);
    restarted.shutdown().await;
    fs::write(dir.path().join("iroh.json"), r#"{"enabled":false}"#).unwrap();
    assert!(IrohServer::start_with_default_port(runtime, 0)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
#[ignore = "requires a multicast-capable local interface"]
async fn mdns_without_relay() {
    let mac = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    let (_dir, runtime, server) = fixture(false, Some(&mac)).await;
    let id = routes(&server, false).await.id;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let browser = tokio::spawn(browse(move |found, host| {
        if found == id {
            if let Some(host) = host {
                let _ = tx.try_send(host);
            }
        }
    }));
    let host = timeout(Duration::from_secs(25), rx.recv())
        .await
        .unwrap()
        .unwrap();
    browser.abort();
    assert_eq!(host.name, "DeskPane-Test");
    let addr = parse_ticket(&host.ticket).unwrap();
    assert!(addr.relay_urls().next().is_none());
    assert!(matches!(
        roundtrip(&mac, &addr, hello(&mac, "unknown")).await,
        MessageBody::Error(_)
    ));
    let token = "saved-token".to_owned();
    let secret = mac.secret_key().clone();
    mac.close().await;
    server.shutdown().await;

    // Keep the old ticket across a Host restart and ephemeral UDP port change.
    let server = IrohServer::start_with_default_port(runtime, 0)
        .await
        .unwrap()
        .unwrap();
    let mac = deskpane_iroh::confine(
        Endpoint::builder(presets::Minimal).secret_key(secret),
        RelayMode::Disabled,
        0,
    )
    .unwrap()
    .bind()
        .await
        .unwrap();
    mac.address_lookup()
        .unwrap()
        .add(deskpane_iroh::mdns(mac.id(), false).unwrap());
    assert!(matches!(
        roundtrip(&mac, &addr, hello(&mac, &token)).await,
        MessageBody::Welcome(_)
    ));
    server.shutdown().await;
}

#[tokio::test]
#[ignore = "requires public relay connectivity"]
async fn relay_only_ticket() {
    let (_dir, runtime, server) = fixture(true, None).await;
    let mut addr = routes(&server, true).await;
    addr.addrs.retain(|a| a.is_relay());
    let client = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::custom(addr.relay_urls().cloned()))
        .bind()
        .await
        .unwrap();
    let code = runtime.offer_session().await.unwrap().redeem_code();
    let MessageBody::PairResponse(resp) = roundtrip(&client, &addr, pair(&client, &code)).await
    else {
        panic!()
    };
    assert!(resp.approved);
    server.shutdown().await;
}

#[tokio::test]
async fn a_session_key_opens_the_desktop_for_one_identity_until_it_leaves() {
    use deskpane_protocol::{session_key::END_CODE, SessionRequest};
    let (dir, runtime, server) = fixture(false, None).await;
    let addr = routes(&server, false).await;
    let bind = || async {
        let builder = Endpoint::builder(presets::Minimal);
        deskpane_iroh::confine(builder, RelayMode::Disabled, 0).unwrap().bind().await.unwrap()
    };
    let (browser, thief) = (bind().await, bind().await);
    let secret = runtime.offer_session().await.unwrap();
    assert!(server.session_key(secret.clone()).is_none(), "useless without a relay");
    let code = secret.redeem_code();
    let token_of = |body| match body {
        MessageBody::PairResponse(reply) => reply.auth_token,
        other => panic!("unexpected answer {other:?}"),
    };
    assert!(matches!(roundtrip(&thief, &addr, pair(&browser, &code)).await, MessageBody::Error(_)));
    let token = token_of(roundtrip(&browser, &addr, pair(&browser, &code)).await).unwrap();
    assert_eq!(token_of(roundtrip(&thief, &addr, pair(&thief, &code)).await), None);
    assert!(matches!(roundtrip(&thief, &addr, hello(&thief, &token)).await, MessageBody::Error(_)));
    assert!(runtime.store.load_state().unwrap().paired_clients.is_empty());
    assert!(!fs::read_to_string(dir.path().join("host_state.json")).unwrap().contains(&token));

    let request = |session| match hello(&browser, &token) {
        MessageBody::Hello(hello) => MessageBody::Hello(Hello { session: Some(session), ..hello }),
        _ => unreachable!(),
    };
    let terminal = SessionRequest::Terminal { cols: 80, rows: 24, resume: None };
    assert!(matches!(roundtrip(&browser, &addr, request(terminal)).await, MessageBody::Error(_)));

    let visit = |leave: u32| {
        let (browser, addr, runtime) = (browser.clone(), addr.clone(), runtime.clone());
        let msg = request(SessionRequest::Desktop);
        async move {
            let conn = browser.connect(addr, ALPN).await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_message(&mut send, &WireMessage::v1(msg)).await.unwrap();
            let answer = read_message(&mut recv).await.unwrap().unwrap().body;
            conn.close(leave.into(), b"");
            while runtime.active_session_client_id.lock().await.is_some() {
                sleep(Duration::from_millis(10)).await;
            }
            answer
        }
    };
    // A page that lost its connection comes back, one that left does not.
    assert!(matches!(timeout(Duration::from_secs(12), visit(0)).await.unwrap(),
        MessageBody::Welcome(w) if !w.capabilities.webrtc_lan && w.capabilities.webrtc_ice.is_none() && !w.capabilities.clipboard_text));
    assert!(matches!(timeout(Duration::from_secs(12), visit(END_CODE)).await.unwrap(), MessageBody::Welcome(_)));
    timeout(Duration::from_secs(5), async {
        while !runtime.state.lock().await.temporary.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the Host noticed that the browser left");
    assert!(matches!(visit(0).await, MessageBody::Error(_)));
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_codes_and_unauthenticated_messages_never_grant_access() {
    use deskpane_host::desktop::DesktopBackend;
    use deskpane_protocol::{ClipboardUpdate, InputEvent, InputEventMessage};
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let state = store.load_state().unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let runtime = Arc::new(HostRuntime::new(
        store,
        state,
        desktop.clone(),
        Some(tx),
    ));
    let server = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let addr = routes(&server, false).await;
    let mac = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    let code = runtime.create_code(deskpane_code::Purpose::LongTerm, false).await.unwrap();
    let response = roundtrip(&mac, &addr, pair(&mac, "000000")).await;
    assert!(rx.try_recv().is_err());
    assert!(
        matches!(response, MessageBody::Error(_))
    );
    assert!(runtime.state.lock().await.paired_clients.is_empty());
    assert!(runtime
        .store
        .load_state()
        .unwrap()
        .paired_clients
        .is_empty());
    for body in [
        MessageBody::RtcOffer { sdp: "not negotiated".into() },
        MessageBody::RtcCandidate { candidate: "not negotiated".into() },
        MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "unpaired".into(),
            source_device_id: device_id(mac.id()),
            host_seq: None,
            text: "denied".into(),
        }),
        MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::MouseMoveAbs { x: 0.1, y: 0.2 },
        )),
    ] {
        assert!(matches!(
            roundtrip(&mac, &addr, body).await,
            MessageBody::Error(_)
        ));
    }
    assert!(desktop.recorded_inputs().is_empty());
    assert_eq!(desktop.get_clipboard_text().unwrap(), None);
    // A current code in the retired message must also fail without consuming the offer.
    assert!(matches!(roundtrip(&mac, &addr, pair(&mac, &code)).await, MessageBody::Error(_)));
    assert!(runtime.store.load_state().unwrap().paired_clients.is_empty());
    assert!(rx.try_recv().is_err());
    server.shutdown().await;
}

#[tokio::test]
async fn service_gate_cancels_active_iroh_session_and_rejects_while_paused() {
    use deskpane_host::desktop::mock::RecordedInput;
    use deskpane_protocol::{InputEvent, InputEventMessage, MouseButton};

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    let mac = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    state
        .paired_clients
        .push(deskpane_host::config::PairedClient {
            kind: Default::default(),
            client_id: device_id(mac.id()),
            client_name: "ServiceTestMac".into(),
            auth_token: "service-iroh-token".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: true,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
    let desktop = Arc::new(MockDesktopBackend::default());
    store.save_state(&state).unwrap();
    let mut rt = HostRuntime::new(store, state, desktop.clone(), None);
    let gate = tokio::sync::watch::channel(true).0;
    rt.service_gate = Some(gate.clone());
    let runtime = Arc::new(rt);
    let server = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let addr = routes(&server, false).await;

    let conn = timeout(Duration::from_secs(12), mac.connect(addr.clone(), ALPN))
        .await
        .unwrap()
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_message(
        &mut send,
        &WireMessage::v1(hello(&mac, "service-iroh-token")),
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), read_message(&mut recv))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .body,
        MessageBody::Welcome(_)
    ));

    // Hold a mouse button, then pause via service_gate -> must drop session & release held button.
    write_message(
        &mut send,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ))),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), async {
        while desktop.recorded_inputs().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    gate.send_replace(false);
    // Stream closes cleanly and held button is released.
    let closed = timeout(Duration::from_secs(5), read_message(&mut recv))
        .await
        .unwrap();
    assert!(matches!(closed, Ok(None) | Err(_)));
    timeout(Duration::from_secs(5), async {
        while !desktop.recorded_inputs().contains(&RecordedInput::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        }) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // While paused, new iroh connection is immediately closed without Welcome.
    let conn2 = timeout(Duration::from_secs(12), mac.connect(addr.clone(), ALPN))
        .await
        .unwrap()
        .unwrap();
    let (mut send2, mut recv2) = conn2.open_bi().await.unwrap();
    let _ = write_message(
        &mut send2,
        &WireMessage::v1(hello(&mac, "service-iroh-token")),
    )
    .await;
    let paused_res = timeout(Duration::from_secs(5), read_message(&mut recv2))
        .await
        .unwrap();
    assert!(matches!(paused_res, Ok(None) | Err(_)));

    // Resume via service_gate -> client can reconnect over iroh.
    gate.send_replace(true);
    timeout(Duration::from_secs(5), async {
        while runtime.active_session_client_id.lock().await.is_some() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        roundtrip(&mac, &addr, hello(&mac, "service-iroh-token")).await,
        MessageBody::Welcome(_)
    ));

    server.shutdown().await;
}

#[tokio::test]
async fn iroh_v2_video_stream_start_idr_stop_and_window_unsupported() {
    check_video_session(false, false,false).await;
}

#[tokio::test]
#[cfg(not(windows))]
async fn independent_input_survives_video_resync_and_fences_desktop_switch() {
    check_video_session(true, false,false).await;
}

#[tokio::test]
async fn video_policy_is_negotiated_applied_and_updated_over_one_connection() {
    check_video_session(true, true,false).await;
}

#[tokio::test]
async fn host_scene_and_manual_lock_over_quic() {
    check_video_session(true,true,true).await;
}

#[tokio::test]
#[cfg(not(windows))]
async fn h264_static_desktop_recovers_for_a_recovery_capable_client() {
    run_video_session(true, false, false, true).await;
}

async fn check_video_session(independent: bool, policy: bool, scene:bool) {
    run_video_session(independent, policy, scene, false).await;
}

async fn run_video_session(independent: bool, policy: bool, scene: bool, static_h264: bool) {
    use deskpane_host::video_stream::{VideoStreamProducerHandle, VideoStreamProvider};
    use deskpane_iroh::{read_media_uni_frame, ALPN_V2};
    use deskpane_media_win::{EncodedVideoFrame, EncoderTier, StreamPipelineConfig, StreamPipelineEvent};
    use deskpane_protocol::{
        CaptureTarget, ErrorCode, MediaKind, RequestIdr, StartStream, StopStream,
        StreamCursorMode, VideoCodec, VideoStreamState,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SyntheticHandle {
        observed: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        force_idr: Arc<AtomicBool>,
    }

    impl VideoStreamProducerHandle for SyntheticHandle {
        fn request_idr(&self) {
            self.force_idr.store(true, Ordering::Release);
        }

        fn stop(&self) {
            self.observed.store(true, Ordering::Release);
            self.stop.store(true, Ordering::Release);
        }
    }

    struct SyntheticProvider {
        static_h264: bool,
        desktop_id: Option<u64>,
        ctrl: tokio::sync::mpsc::UnboundedSender<Arc<deskpane_media_win::pipeline::RecoveryControl>>,
        protected: Arc<AtomicBool>,
        idr_requests: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
    }

    impl VideoStreamProvider for SyntheticProvider {
        fn supports_hevc_recovery(&self) -> bool { !self.static_h264 }
        fn max_fps(&self) -> u32 { if self.static_h264 { 60 } else { 480 } }

        fn start_stream(
            &self,
            config: StreamPipelineConfig,
            event_tx: deskpane_host::video_stream::VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            if let Some(ctrl) = config.recovery.clone() {
                self.ctrl.send(ctrl).unwrap();
            }
            self.stopped.store(false, Ordering::Release);
            let stop = Arc::new(AtomicBool::new(false));
            let force_idr = self.idr_requests.clone();
            let stop_task = stop.clone();
            let idr_task = force_idr.clone();
            let protected = self.protected.clone();
            let desktop_id = self.desktop_id;
            let still = self.static_h264;
            let codec = if still { VideoCodec::H264 } else { VideoCodec::Hevc };
            if still { assert!(config.recovery.is_none()); }
            tokio::spawn(async move {
                let _ = event_tx.push(StreamPipelineEvent::Started {
                    stream_id: config.stream_id,
                    codec,
                    tier: EncoderTier::Nvenc,
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                });
                let mut idx: u64 = 0;
                while !stop_task.load(Ordering::Acquire) {
                    if protected.swap(false, Ordering::AcqRel) {
                        event_tx.push(StreamPipelineEvent::SecureDesktopProtected {
                            stream_id: 0,
                            reason: "test".into(),
                        });
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        event_tx.push(StreamPipelineEvent::Started {
                            stream_id: 0,
                            codec,
                            tier: EncoderTier::Nvenc,
                            width: 1920,
                            height: 1080,
                            fps: 60,
                            cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                        });
                        idr_task.store(true, Ordering::Release);
                    }
                    if still && idx > 0 && !idr_task.load(Ordering::Acquire) {
                        sleep(Duration::from_millis(15)).await;
                        continue;
                    }
                    // Auto detection needs a moving display on every platform.
                    if let Some(desktop_id) = desktop_id {
                        event_tx.push(StreamPipelineEvent::Capture {
                            acquire: Default::default(), polled_at: std::time::Instant::now(),
                            desktop_id, idle: false, reused: false, wait_us: 0, convert_us: 0,
                            encode_us: 0, target_bps: 45_000_000, rate: (true, Some(0)),
                        });
                    }
                    let is_idr = idx == 0 || idr_task.swap(false, Ordering::AcqRel);
                    let annex_b = if still {
                        vec![0, 0, 0, 1, 0x65, 0xAA]
                    } else if is_idr {
                        vec![0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB]
                    } else {
                        vec![0, 0, 0, 1, 0x02, 0x01, 0xCC, 0xDD]
                    };
                    if !event_tx.push(StreamPipelineEvent::CursorFrame(EncodedVideoFrame {
                        recovery: Default::default(),
                        codec: VideoCodec::Hevc,
                        is_idr,
                        capture_ts_us: idx * 16_667,
                        width: 1920,
                        height: 1080,
                        annex_b,
                    }, Default::default(), Some(StreamCursorMode::RemoteOnly))) {
                        break;
                    }
                    idx += 1;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            });
            Ok(Box::new(SyntheticHandle { observed:self.stopped.clone(), stop, force_idr }))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    let mac = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    state
        .paired_clients
        .push(deskpane_host::config::PairedClient {
            kind: Default::default(),
            client_id: device_id(mac.id()),
            client_name: "VideoTestMac".into(),
            auth_token: "video-token".into(),
            clipboard_enabled: false,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: true,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });

    let idr_flag = Arc::new(AtomicBool::new(false));
    let protected = Arc::new(AtomicBool::new(false));
    let desktop = Arc::new(MockDesktopBackend::default());
    state.control_enabled = true;
    let stop_flag = Arc::new(AtomicBool::new(false));
    store.save_state(&state).unwrap();
    let mut rt = HostRuntime::new(store, state, desktop.clone(), None);
    let (ctrl, mut controls) = tokio::sync::mpsc::unbounded_channel();
    if scene {
        rt.scene_source=Some(|| {
            // The first attempt fails, as it can right after logon.
            static READY: AtomicBool = AtomicBool::new(false);
            if !READY.swap(true, Ordering::AcqRel) {
                return Err("not ready".into());
            }
            let s = serde_json::from_str(r#"{"app":1,"fullscreen":true,"gpu_3d":97}"#).unwrap();
            Ok(Box::new(move||s))
        });
    }
    // Windows health checks invalidate the video epoch on a desktop change.
    // Bind synthetic scene captures to the input desktop just like DXGI.
    #[cfg(windows)]
    let desktop_id = scene
        .then(deskpane_media_win::capture::dxgi::current_desktop_id)
        .transpose()
        .expect("scene fixture requires an accessible input desktop");
    #[cfg(not(windows))]
    let desktop_id = Some(7);
    rt.video_stream_provider = Some(Arc::new(SyntheticProvider {
        static_h264,
        desktop_id,
        ctrl,
        protected: protected.clone(),
        idr_requests: idr_flag.clone(),
        stopped: stop_flag.clone(),
    }));
    let runtime = Arc::new(rt);
    let server = IrohServer::start_with_default_port(runtime.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let addr = routes(&server, false).await;

    let connect_video = async || {
        let conn = timeout(Duration::from_secs(12), mac.connect(addr.clone(), ALPN_V2))
            .await
            .unwrap()
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();

        let caps = Capabilities {
            video_stream: true,
            gpui_bt601_surface: true,
            video_visibility: true,
            desktop_input: independent,
            video_policy: true,
            hevc_recovery: policy || static_h264,
            frosted_preview: static_h264,
            host_scene: scene,
            app_scene: scene,
            ..Default::default()
        };
        write_message(
            &mut send,
            &WireMessage::v1(MessageBody::Hello(Hello {
                client_id: device_id(mac.id()),
                client_name: "VideoTestMac".into(),
                auth_token: "video-token".into(),
                capabilities: caps,
                session: None,
            })),
        )
        .await
        .unwrap();

        match timeout(Duration::from_secs(5), read_message(&mut recv))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .body
        {
            MessageBody::Welcome(w) => {
                assert!(w.capabilities.video_stream);
                assert!(w.capabilities.gpui_bt601_surface);
                assert_eq!(w.capabilities.desktop_input, independent);
                assert_eq!(w.capabilities.hevc_recovery, policy);
                assert!(!w.capabilities.frosted_preview);
                assert_eq!(w.capabilities.video_policy, policy);
                assert_eq!(w.capabilities.video_max_mbps, policy.then_some(240));
                assert_eq!(w.capabilities.video_max_fps, policy.then_some(480));
                assert_eq!(w.capabilities.host_scene, scene);
                assert_eq!(w.capabilities.app_scene, scene);
            }
            other => panic!("expected Welcome, got {other:?}"),
        }

        (conn, send, recv)
    };
    let (mut conn, mut send, mut recv) = connect_video().await;

    // 1. CaptureTarget::Window must return clean Unsupported in M1.
    write_message(
        &mut send,
        &WireMessage::v1(MessageBody::StartStream(StartStream {
            policy: None,
            stream_id: 1,
            target: CaptureTarget::Window {
                hwnd: 0x1234,
                pid: 42,
                include_popups: true,
            },
            codec_prefs: vec![VideoCodec::Hevc],
            max_width: 1920,
            max_height: 1080,
            scale_factor: 2.0,
            max_fps: 60,
            cursor_mode: StreamCursorMode::LocalSynced,
        })),
    )
    .await
    .unwrap();
    match timeout(Duration::from_secs(5), read_message(&mut recv))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .body
    {
        MessageBody::VideoStreamStatus(st) => {
            assert_eq!(st.stream_id, 1);
            assert_eq!(st.state, VideoStreamState::Unsupported);
        }
        other => panic!("expected Unsupported VideoStreamStatus, got {other:?}"),
    }
    match timeout(Duration::from_secs(5), read_message(&mut recv))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .body
    {
        MessageBody::Error(err) => {
            assert_eq!(err.code, ErrorCode::Unsupported);
            assert!(!err.fatal);
        }
        other => panic!("expected non-fatal Unsupported Error, got {other:?}"),
    }

    // 2. CaptureTarget::Display starts stream_id = 0 and delivers frames over QUIC Uni-Stream.
    let start_display = WireMessage::v1(MessageBody::StartStream(StartStream {
        policy: policy.then_some(deskpane_protocol::VideoPolicy {
            game: false,
            max_mbps: Some(6), ..Default::default()
        }),
        stream_id: 0,
        target: CaptureTarget::Display {
            display_id: "DISPLAY1".into(),
        },
        codec_prefs: vec![VideoCodec::Hevc, VideoCodec::H264],
        max_width: 3840,
        max_height: 2160,
        scale_factor: 2.0,
        max_fps: 60,
        cursor_mode: StreamCursorMode::RemoteOnly,
    }));
    write_message(&mut send, &start_display).await.unwrap();

    // Receive initial Uni-Stream IDR frame with stream_id = 0 & BT.601 Full-Range flag.
    let mut uni_recv = timeout(Duration::from_secs(5), conn.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let (hdr, payload) = read_media_uni_frame(&mut uni_recv).await.unwrap();
    assert_eq!(hdr.kind, MediaKind::VideoFrameShard);
    assert_eq!(hdr.stream_id, 0);
    assert!(hdr.has_embedded_cursor() && !hdr.has_redundant_prev_audio());
    assert!(hdr.is_idr());
    assert!(hdr.is_bt601_full_range());
    if static_h264 {
        assert_eq!(hdr.video_codec(), Some(VideoCodec::H264));
        assert_eq!(payload, vec![0, 0, 0, 1, 0x65, 0xAA]);
    } else {
        assert_eq!(hdr.video_codec(), Some(VideoCodec::Hevc));
        assert_eq!(payload, vec![0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB]);
    }

    if policy {
        let mut ctrl = timeout(Duration::from_secs(2), controls.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctrl.target_bps.load(Ordering::Acquire), 5_700_000);
        assert!(ctrl.media.load(Ordering::Acquire));
        if scene {
            use deskpane_protocol::Scene;
            let mut app = None;
            for (mode, expected) in [
                (None, Scene::Game),
                (Some(Scene::Media), Scene::Media),
                (None, Scene::Game),
            ] {
                write_message(&mut send, &WireMessage::v1(MessageBody::SceneLock(mode)))
                    .await
                    .unwrap();
                timeout(Duration::from_secs(4), async {
                    loop {
                        match read_message(&mut recv).await.unwrap().unwrap().body {
                            MessageBody::SceneChanged(s) if s == expected => break,
                            MessageBody::AppScene(a) => app = Some(a),
                            _ => {}
                        }
                    }
                })
                .await
                .unwrap();
                assert_eq!(ctrl.media.load(Ordering::Acquire), expected != Scene::Game);
            }
            let mut app = app.unwrap();
            assert_eq!(app.mode, None);
            // Selecting another display does not change the one being captured.
            let select = deskpane_protocol::SelectDisplay {
                display_id: "DISPLAY2".into(),
            };
            write_message(&mut send, &WireMessage::v1(MessageBody::SelectDisplay(select)))
                .await
                .unwrap();
            // Health reports keep arriving, so no read is cancelled halfway.
            let selected = std::time::Instant::now();
            timeout(Duration::from_secs(3), async {
                while selected.elapsed() < Duration::from_millis(500) {
                    if let MessageBody::AppScene(a) =
                        read_message(&mut recv).await.unwrap().unwrap().body
                    {
                        panic!("foreground changed: {a:?}");
                    }
                }
            })
            .await
            .unwrap();
            assert!(!dir.path().join("scene_preferences.json").exists());
            // Save, reconnect, clear, reconnect again. No real pairing or desktop.
            for mode in [Some(Scene::Media), None] {
                app.mode = mode;
                write_message(&mut send, &WireMessage::v1(MessageBody::SetAppScene(app)))
                    .await
                    .unwrap();
                timeout(Duration::from_secs(2), async {
                    loop {
                        match read_message(&mut recv).await.unwrap().unwrap().body {
                            MessageBody::AppScene(a) => {
                                assert_eq!(a, app);
                                break;
                            }
                            MessageBody::Error(e) => panic!("{e:?}"),
                            _ => {}
                        }
                    }
                })
                .await
                .unwrap();
                conn.close(0u32.into(), b"reconnect");
                timeout(Duration::from_secs(3), async {
                    while runtime.active_session_client_id.lock().await.is_some() {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                (conn, send, recv) = connect_video().await;
                write_message(&mut send, &start_display).await.unwrap();
                timeout(Duration::from_secs(4), async {
                    let mut focused = false;
                    loop {
                        match read_message(&mut recv).await.unwrap().unwrap().body {
                            MessageBody::AppScene(a) => {
                                assert_ne!(a.token, app.token);
                                assert_eq!(a.mode, mode);
                                app = a;
                                focused = true;
                            }
                            MessageBody::SceneChanged(s)
                                if focused && s == mode.unwrap_or(Scene::Game) =>
                            {
                                break
                            }
                            MessageBody::Error(e) => panic!("{e:?}"),
                            _ => {}
                        }
                    }
                })
                .await
                .unwrap();
                ctrl = controls.recv().await.unwrap();
            }
        }
        let next = deskpane_protocol::VideoPolicy {
            game: true,
            max_mbps: Some(8), ..Default::default()
        };
        write_message(
            &mut send,
            &WireMessage::v1(MessageBody::SetVideoPolicy(next)),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(2), async {
            while ctrl.target_bps.load(Ordering::Acquire) != 7_600_000
                || ctrl.media.load(Ordering::Acquire)
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // An older client never mentions a frame rate.
        assert_eq!(ctrl.target_fps.load(Ordering::Acquire), 0);
        // A limit above the range and a new frame rate neither end the session
        // nor restart the stream.
        for (max_mbps, max_fps) in [(Some(u16::MAX), Some(120)), (None, Some(90)), (Some(100), None)] {
            let next = deskpane_protocol::VideoPolicy {
                game: true,
                max_mbps,
                max_fps,
                ..Default::default()
            };
            write_message(&mut send, &WireMessage::v1(MessageBody::SetVideoPolicy(next)))
                .await
                .unwrap();
            timeout(Duration::from_secs(3), async {
                loop {
                    if let MessageBody::VideoHealth(h) =
                        read_message(&mut recv).await.unwrap().unwrap().body
                    {
                        if h.window.is_some_and(|w| w.policy == Some(next)) {
                            break;
                        }
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(ctrl.target_fps.load(Ordering::Acquire), max_fps.map_or(0, u32::from));
        }
        assert!(!stop_flag.load(Ordering::Acquire));
        assert!(controls.try_recv().is_err());
        mac.close().await;
        server.shutdown().await;
        return;
    }
    use deskpane_host::desktop::mock::RecordedInput;
    use deskpane_protocol::{InputEvent, InputEventMessage, KeyCode, MouseButton, VideoPresented};
    let ack = |h: deskpane_protocol::MediaDatagramHeader| {
        WireMessage::v1(MessageBody::VideoPresented(VideoPresented {
            epoch: h.video_epoch().unwrap(),
            seq: h.frame_seq,
        }))
    };
    let key = InputEvent::Key {
        key: KeyCode::KeyA,
        pressed: true,
        repeat: false,
    };
    let down = InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    };
    let input = |seq, event, epoch| {
        let mut ev = InputEventMessage::display(seq, event);
        ev.video_epoch = epoch;
        WireMessage::v1(MessageBody::InputEvent(ev))
    };
    let wait_inputs = |n| {
        let desktop = desktop.clone();
        async move {
            timeout(Duration::from_secs(2), async {
                while desktop.recorded_inputs().len() < n {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }
    };
    macro_rules! token {
        ($hdr:expr) => {{
            if independent {
                timeout(Duration::from_secs(2), async {
                    loop {
                        if let MessageBody::VideoHealth(h) = read_message(&mut recv).await.unwrap().unwrap().body {
                            if Some(h.epoch) == $hdr.video_epoch() && h.latest.is_some() {
                                break Some(h.input_epoch.unwrap());
                            }
                        }
                    }
                }).await.unwrap()
            } else { $hdr.video_epoch() }
        }};
    }
    let first = token!(hdr);
    // Before an actual receipt even a correctly tagged mouse event must fail closed.
    write_message(&mut send, &input(1, down.clone(), first))
        .await
        .unwrap();
    write_message(&mut send, &ack(hdr)).await.unwrap();
    write_message(&mut send, &input(2, key.clone(), first))
        .await
        .unwrap();
    write_message(&mut send, &input(3, down.clone(), first))
        .await
        .unwrap();
    wait_inputs(2).await;
    protected.store(true, Ordering::Release);
    wait_inputs(4).await;
    let recorded = desktop.recorded_inputs();
    assert!(matches!(
        recorded[..],
        [
            RecordedInput::Key { pressed: true, .. },
            RecordedInput::MouseButton { pressed: true, .. },
            RecordedInput::MouseButton { pressed: false, .. },
            RecordedInput::Key { pressed: false, .. }
        ]
    ));
    // Both the desktop switch and RequestIdr may expire a queued delta.
    // Accept only this protocol reset, within the original timeout / attempts.
    let expired = format!(
        "stream reset by peer: error {}",
        deskpane_iroh::VIDEO_FRAME_EXPIRED_RESET_CODE
    );
    let fresh = timeout(Duration::from_secs(2), async {
        loop {
            let mut stream = conn.accept_uni().await.unwrap();
            let (fresh, _) = match read_media_uni_frame(&mut stream).await {
                Ok(frame) => frame,
                Err(err) if err.ends_with(&expired) => continue,
                Err(err) => panic!("reading replacement video: {err}"),
            };
            if fresh.video_epoch() != hdr.video_epoch() {
                break fresh;
            }
        }
    })
    .await
    .unwrap();
    assert!(fresh.is_idr());
    write_message(&mut send, &ack(hdr)).await.unwrap();
    let next = token!(fresh);
    assert_ne!(first, next);
    write_message(&mut send, &input(4, down.clone(), next))
        .await
        .unwrap();
    write_message(&mut send, &ack(fresh)).await.unwrap();
    write_message(&mut send, &input(5, down, first))
        .await
        .unwrap();
    write_message(&mut send, &input(6, key, next))
        .await
        .unwrap();
    wait_inputs(5).await;
    assert!(matches!(
        desktop.recorded_inputs()[4],
        RecordedInput::Key { pressed: true, .. }
    ));

    // 3. RequestIdr forces a new IDR frame.
    write_message(
        &mut send,
        &WireMessage::v1(MessageBody::RequestIdr(RequestIdr {
            epoch: fresh.video_epoch(), decoded_ltr: None,
            stream_id: 0,
            reason: "test_loss".into(),
        })),
    )
    .await
    .unwrap();
    let mut saw_forced_idr = false;
    for _ in 0..10 {
        let mut r = timeout(Duration::from_secs(5), conn.accept_uni())
            .await
            .unwrap()
            .unwrap();
        let (h, _) = match read_media_uni_frame(&mut r).await {
            Ok(frame) => frame,
            Err(err) if err.ends_with(&expired) => continue,
            Err(err) => panic!("reading forced IDR: {err}"),
        };
        if h.frame_seq > fresh.frame_seq && h.is_idr() {
            saw_forced_idr = true;
            break;
        }
    }
    assert!(saw_forced_idr, "expected RequestIdr to produce a fresh IDR frame");

    if independent {
        // Never acknowledge the replacement video. The held key must not be
        // auto-released on resync or expiry and a new mouse down/up must pass.
        sleep(Duration::from_millis(1250)).await;
        assert_eq!(desktop.recorded_inputs().len(), 5);
        for (seq, pressed) in [(7, true), (8, false)] {
            write_message(&mut send, &input(seq, InputEvent::MouseButton {
                button: MouseButton::Left, pressed,
            }, next)).await.unwrap();
        }
        wait_inputs(7).await;
        assert!(matches!(desktop.recorded_inputs()[6], RecordedInput::MouseButton { pressed: false, .. }));
    }
    // 4. StopStream cleanly stops producer.
    write_message(
        &mut send,
        &WireMessage::v1(MessageBody::StopStream(StopStream { stream_id: 0 })),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(3), async {
        while !stop_flag.load(Ordering::Acquire) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    mac.close().await;
    server.shutdown().await;
}

/// Holds a free UDP port on the address the Host binds. Windows lets
/// 127.0.0.1 and 0.0.0.0 share a port, so another address would not collide.
fn hold_udp_port() -> std::net::UdpSocket {
    let ip = if deskpane_iroh::loopback_only() {
        std::net::Ipv4Addr::LOCALHOST
    } else {
        std::net::Ipv4Addr::UNSPECIFIED
    };
    std::net::UdpSocket::bind((ip, 0)).unwrap()
}

fn allocate_free_udp_port() -> u16 {
    let sock = hold_udp_port();
    sock.local_addr().unwrap().port()
}

fn make_test_runtime(dir: &std::path::Path) -> Arc<HostRuntime> {
    let store = HostStore::new(dir).unwrap();
    let mut state = store.load_state().unwrap();
    state.host_name = "DeskPane-Port-Test".into();
    store.save_state(&state).unwrap();
    Arc::new(HostRuntime::new(
        store,
        state,
        Arc::new(MockDesktopBackend::default()),
        None,
    ))
}

#[tokio::test]
async fn fixed_udp_port_binds_and_publishes_in_ticket() {
    use deskpane_host::iroh_server::default_udp_port_for_listen;
    use deskpane_iroh::DEFAULT_QUIC_PORT;

    assert_eq!(DEFAULT_QUIC_PORT, 39450);
    assert_eq!(default_udp_port_for_listen("0.0.0.0:39450"), 39450);
    assert_eq!(default_udp_port_for_listen("127.0.0.1:0"), 0);
    assert_eq!(default_udp_port_for_listen("[::1]:0"), 0);
    assert_eq!(default_udp_port_for_listen("localhost:40123"), 40123);
    assert_eq!(default_udp_port_for_listen("invalid"), DEFAULT_QUIC_PORT);

    // 1. Default fixed port passed by caller binds that exact UDP port and advertises it in Ticket.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let runtime = make_test_runtime(dir.path());
    let fixed_port = allocate_free_udp_port();
    let server = IrohServer::start_with_default_port(runtime.clone(), fixed_port)
        .await
        .unwrap()
        .unwrap();

    assert!(
        server
            .bound_sockets()
            .iter()
            .any(|sa| sa.is_ipv4() && sa.port() == fixed_port),
        "expected bound IPv4 socket on port {fixed_port}, got {:?}",
        server.bound_sockets()
    );
    let addr = routes(&server, false).await;
    assert!(
        addr.ip_addrs()
            .any(|sa| sa.is_ipv4() && sa.port() == fixed_port),
        "expected published Ticket direct_addrs to include port {fixed_port}, got {:?}",
        addr.ip_addrs().collect::<Vec<_>>()
    );
    let client = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    assert!(matches!(
        roundtrip(&client, &addr, hello(&client, "unknown")).await,
        MessageBody::Error(_)
    ));
    server.shutdown().await;

    // 2. Explicit `bind_port` in `iroh.json` takes precedence over the caller's default port.
    let override_port = allocate_free_udp_port();
    fs::write(
        dir.path().join("iroh.json"),
        format!(r#"{{"relay_url":"off","bind_port":{override_port}}}"#),
    )
    .unwrap();
    let server2 = IrohServer::start_with_default_port(runtime, 0)
        .await
        .unwrap()
        .unwrap();
    assert!(
        server2
            .bound_sockets()
            .iter()
            .any(|sa| sa.is_ipv4() && sa.port() == override_port),
        "expected iroh.json bind_port {override_port} to win, got {:?}",
        server2.bound_sockets()
    );
    let addr2 = routes(&server2, false).await;
    assert!(
        addr2
            .ip_addrs()
            .any(|sa| sa.is_ipv4() && sa.port() == override_port),
        "expected Ticket direct_addrs to include override port {override_port}"
    );
    assert!(matches!(
        roundtrip(&client, &addr2, hello(&client, "unknown")).await,
        MessageBody::Error(_)
    ));
    client.close().await;
    server2.shutdown().await;
}

#[tokio::test]
async fn ephemeral_port_zero_allows_parallel_endpoints() {
    let dir1 = tempfile::tempdir().unwrap();
    let dir2 = tempfile::tempdir().unwrap();
    let dir3 = tempfile::tempdir().unwrap();
    fs::write(dir1.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    fs::write(dir2.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    // Explicit `bind_port: 0` in iroh.json must also override a fixed default port.
    fs::write(
        dir3.path().join("iroh.json"),
        r#"{"relay_url":"off","bind_port":0}"#,
    )
    .unwrap();

    let rt1 = make_test_runtime(dir1.path());
    let rt2 = make_test_runtime(dir2.path());
    let rt3 = make_test_runtime(dir3.path());

    let (s1, s2, s3) = tokio::join!(
        IrohServer::start_with_default_port(rt1, 0),
        IrohServer::start_with_default_port(rt2, 0),
        IrohServer::start_with_default_port(rt3, 39450),
    );
    let (s1, s2, s3) = (
        s1.unwrap().unwrap(),
        s2.unwrap().unwrap(),
        s3.unwrap().unwrap(),
    );

    let p1 = s1
        .bound_sockets()
        .into_iter()
        .find(|sa| sa.is_ipv4())
        .unwrap()
        .port();
    let p2 = s2
        .bound_sockets()
        .into_iter()
        .find(|sa| sa.is_ipv4())
        .unwrap()
        .port();
    let p3 = s3
        .bound_sockets()
        .into_iter()
        .find(|sa| sa.is_ipv4())
        .unwrap()
        .port();

    assert_ne!(p1, 0);
    assert_ne!(p2, 0);
    assert_ne!(p3, 0);
    assert_ne!(p1, p2);
    assert_ne!(p1, p3);
    assert_ne!(p2, p3);

    s1.shutdown().await;
    s2.shutdown().await;
    s3.shutdown().await;
}

#[tokio::test]
async fn occupied_fixed_udp_port_falls_back_to_ephemeral_port() {
    falls_back_from(hold_udp_port()).await;
}

/// Windows answers "access denied" here, as for a port in a block that it
/// reserved, and not "in use".
#[cfg(windows)]
#[tokio::test]
async fn denied_fixed_udp_port_falls_back_to_ephemeral_port() {
    use std::os::windows::io::FromRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        bind, setsockopt, socket, AF_INET6, INVALID_SOCKET, IPPROTO_IPV6, IPPROTO_UDP, IPV6_V6ONLY,
        SOCKADDR_IN6, SOCK_DGRAM, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
    };
    // Also starts Winsock.
    let free = hold_udp_port();
    let ip = free.local_addr().unwrap().ip();
    // Both address families on every address, for this socket alone.
    let blocker = unsafe {
        let raw = socket(AF_INET6 as i32, SOCK_DGRAM, IPPROTO_UDP);
        assert_ne!(raw, INVALID_SOCKET);
        let owned = std::net::UdpSocket::from_raw_socket(raw as _);
        for (level, option, value) in [(IPPROTO_IPV6, IPV6_V6ONLY, 0i32), (SOL_SOCKET, SO_EXCLUSIVEADDRUSE, 1)] {
            assert_eq!(setsockopt(raw, level, option, (&raw const value).cast(), 4), 0);
        }
        let mut any: SOCKADDR_IN6 = std::mem::zeroed();
        any.sin6_family = AF_INET6;
        assert_eq!(bind(raw, (&raw const any).cast(), size_of::<SOCKADDR_IN6>() as i32), 0);
        owned
    };
    let port = blocker.local_addr().unwrap().port();
    let denied = std::net::UdpSocket::bind((ip, port)).unwrap_err();
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied, "{denied}");
    falls_back_from(blocker).await;
}

async fn falls_back_from(blocker: std::net::UdpSocket) {
    let busy_port = blocker.local_addr().unwrap().port();

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let runtime = make_test_runtime(dir.path());

    let server = IrohServer::start_with_default_port(runtime, busy_port)
        .await
        .expect("a fixed UDP port that cannot be had must gracefully fall back to port 0")
        .unwrap();

    let fallback_port = server
        .bound_sockets()
        .into_iter()
        .find(|sa| sa.is_ipv4())
        .expect("expected bound IPv4 socket after fallback")
        .port();
    assert_ne!(fallback_port, 0);
    assert_ne!(fallback_port, busy_port);

    let addr = routes(&server, false).await;
    assert!(
        addr.ip_addrs()
            .any(|sa| sa.is_ipv4() && sa.port() == fallback_port),
        "expected fallback Ticket direct_addrs to advertise fallback port {fallback_port}"
    );
    let client = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    assert!(matches!(
        roundtrip(&client, &addr, hello(&client, "unknown")).await,
        MessageBody::Error(_)
    ));

    client.close().await;
    server.shutdown().await;
    drop(blocker);
}

#[tokio::test]
async fn office_chroma_444_negotiation_and_fallback() {
    use deskpane_host::video_stream::{
        VideoSink, VideoStreamProducerHandle, VideoStreamProvider,
    };
    use deskpane_iroh::ALPN_V2;
    use deskpane_media_win::{
        pipeline::RecoveryControl, EncodedVideoFrame, EncoderTier, StreamPipelineConfig,
        StreamPipelineEvent,
    };
    use deskpane_protocol::{
        CaptureTarget, StartStream, StreamCursorMode, VideoChroma, VideoCodec, VideoPolicy,
        VideoStreamState,
    };
    use std::sync::atomic::Ordering;

    struct ChromaProbeProvider {
        initial_444: Arc<std::sync::atomic::AtomicBool>,
        controls: tokio::sync::mpsc::UnboundedSender<Arc<RecoveryControl>>,
    }

    impl VideoStreamProvider for ChromaProbeProvider {
        fn start_stream(
            &self,
            config: StreamPipelineConfig,
            sink: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            self.initial_444.store(config.chroma_444, Ordering::Release);
            let ctrl = config.recovery.clone().unwrap();
            let _ = self.controls.send(ctrl.clone());
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_thread = stop.clone();
            std::thread::spawn(move || {
                let mut active = if config.chroma_444 {
                    VideoChroma::Yuv444
                } else {
                    VideoChroma::Yuv420
                };
                let emit_idr = |sink: &VideoSink, chroma: VideoChroma, ts: u64| {
                    let _ = sink.push(StreamPipelineEvent::Chroma {
                        stream_id: config.stream_id,
                        chroma,
                        reason: None,
                    });
                    let _ = sink.push(StreamPipelineEvent::Started {
                        stream_id: config.stream_id,
                        codec: VideoCodec::Hevc,
                        tier: EncoderTier::Nvenc,
                        width: 1920,
                        height: 1080,
                        fps: 60,
                        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
                    });
                    let _ = sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                        recovery: Default::default(),
                        codec: VideoCodec::Hevc,
                        is_idr: true,
                        capture_ts_us: ts,
                        width: 1920,
                        height: 1080,
                        annex_b: vec![0, 0, 0, 1, 0x26, 0x01],
                    }));
                };
                emit_idr(&sink, active, 1000);
                let mut ts = 2000u64;
                while !stop_thread.load(Ordering::Acquire) {
                    let want = if ctrl.want_chroma_444.load(Ordering::Acquire) {
                        VideoChroma::Yuv444
                    } else {
                        VideoChroma::Yuv420
                    };
                    if want != active {
                        active = want;
                        emit_idr(&sink, active, ts);
                        ts += 1000;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            struct StopHandle(Arc<std::sync::atomic::AtomicBool>);
            impl VideoStreamProducerHandle for StopHandle {
                fn request_idr(&self) {}
                fn stop(&self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            Ok(Box::new(StopHandle(stop)))
        }
    }

    for (host_ok, client_ok, diagnostic_ids, expected_ok) in [
        (true, true, true, true),
        (true, true, false, true),
        (false, true, true, false),
        (true, false, false, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        let mac = deskpane_iroh::confine(Endpoint::builder(presets::Minimal), RelayMode::Disabled, 0)
            .unwrap()
            .bind()
            .await
            .unwrap();
        // Negotiate video with a legacy pairing that predates optional device grants.
        let client = serde_json::from_value(serde_json::json!({
            "client_id": device_id(mac.id()),
            "client_name": "ChromaTestMac",
            "auth_token": "chroma-token",
            "clipboard_enabled": false,
            "paired_at_unix": 1
        })).unwrap();
        state.paired_clients.push(client);
        store.save_state(&state).unwrap();

        let initial_444 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut rt = HostRuntime::new(
            store,
            state,
            Arc::new(MockDesktopBackend::default()),
            None,
        );
        rt.office_chroma_444_override = Some(host_ok);
        rt.video_stream_provider = Some(Arc::new(ChromaProbeProvider {
            initial_444: initial_444.clone(),
            controls: ctrl_tx,
        }));
        let server = IrohServer::start_with_default_port(Arc::new(rt), 0)
            .await
            .unwrap()
            .unwrap();
        let addr = routes(&server, false).await;

        let conn = timeout(Duration::from_secs(10), mac.connect(addr, ALPN_V2))
            .await
            .unwrap()
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_message(
            &mut send,
            &WireMessage::v1(MessageBody::Hello(Hello {
                client_id: device_id(mac.id()),
                client_name: "ChromaTestMac".into(),
                auth_token: "chroma-token".into(),
                capabilities: Capabilities {
                    video_stream: true,
                    gpui_bt601_surface: true,
                    video_visibility: true,
                    desktop_input: true,
                    video_policy: true,
                    hevc_recovery: true,
                    diagnostic_ids,
                    office_chroma_444: client_ok,
                    ..Default::default()
                },
                session: None,
            })),
        )
        .await
        .unwrap();

        let welcome = match timeout(Duration::from_secs(5), read_message(&mut recv))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .body
        {
            MessageBody::Welcome(w) => w,
            other => panic!("expected Welcome, got {other:?}"),
        };
        assert_eq!(welcome.capabilities.office_chroma_444, expected_ok);

        write_message(
            &mut send,
            &WireMessage::v1(MessageBody::StartStream(StartStream {
                policy: Some(VideoPolicy {
                    game: false,
                    office_chroma_444: true,
                    ..Default::default()
                }),
                stream_id: 0,
                target: CaptureTarget::Display {
                    display_id: "DISPLAY1".into(),
                },
                codec_prefs: vec![VideoCodec::Hevc],
                max_width: 1920,
                max_height: 1080,
                scale_factor: 2.0,
                max_fps: 60,
                cursor_mode: StreamCursorMode::RemoteOnly,
            })),
        )
        .await
        .unwrap();

        let ctrl = timeout(Duration::from_secs(5), ctrl_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(initial_444.load(Ordering::Acquire), expected_ok);
        assert_eq!(ctrl.want_chroma_444.load(Ordering::Acquire), expected_ok);

        let running = timeout(Duration::from_secs(5), async {
            loop {
                if let MessageBody::VideoStreamStatus(st) =
                    read_message(&mut recv).await.unwrap().unwrap().body
                {
                    if st.state == VideoStreamState::Running {
                        return st;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            running.chroma,
            Some(if expected_ok {
                VideoChroma::Yuv444
            } else {
                VideoChroma::Yuv420
            })
        );

        if expected_ok {
            // Switch Office (4:4:4) -> Game (4:2:0) and verify authoritative VideoStreamStatus reason.
            write_message(
                &mut send,
                &WireMessage::v1(MessageBody::SetVideoPolicy(VideoPolicy {
                    game: true,
                    office_chroma_444: true,
                    ..Default::default()
                })),
            )
            .await
            .unwrap();
            let game_status = timeout(Duration::from_secs(5), async {
                loop {
                    if let MessageBody::VideoStreamStatus(st) =
                        read_message(&mut recv).await.unwrap().unwrap().body
                    {
                        if st.state == VideoStreamState::Running
                            && st.chroma == Some(VideoChroma::Yuv420)
                            && st.chroma_reason.is_some()
                        {
                            return st;
                        }
                    }
                }
            })
            .await
            .unwrap();
            assert!(!ctrl.want_chroma_444.load(Ordering::Acquire));
            let expected_reason = if diagnostic_ids {
                "deskpane:chroma_game_mode"
            } else {
                "Game mode uses 4:2:0 for frame rate"
            };
            assert_eq!(game_status.chroma_reason.as_deref(), Some(expected_reason));

            // Return Game (4:2:0) -> Office (4:4:4) and verify recovery to Yuv444 with no fallback reason.
            write_message(
                &mut send,
                &WireMessage::v1(MessageBody::SetVideoPolicy(VideoPolicy {
                    game: false,
                    office_chroma_444: true,
                    ..Default::default()
                })),
            )
            .await
            .unwrap();
            let office_status = timeout(Duration::from_secs(5), async {
                loop {
                    if let MessageBody::VideoStreamStatus(st) =
                        read_message(&mut recv).await.unwrap().unwrap().body
                    {
                        if st.state == VideoStreamState::Running
                            && st.chroma == Some(VideoChroma::Yuv444)
                        {
                            return st;
                        }
                    }
                }
            })
            .await
            .unwrap();
            assert!(ctrl.want_chroma_444.load(Ordering::Acquire));
            assert_eq!(office_status.chroma_reason, None);
        }

        mac.close().await;
        server.shutdown().await;
    }
}
