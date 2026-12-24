use super::*;
use crate::config::{HostStore, PairedClient};
use crate::desktop::create_default_backend;
use deskpane_iroh::{
    device_id, iroh::endpoint::presets, media_transport_config, read_media_datagram,
    read_media_uni_frame, Endpoint, RelayMode, ALPN_V2,
};
use deskpane_protocol::{
    read_message, write_message, Capabilities, Hello, MediaKind, MessageBody, StartAudioStream,
    StartStream, WireMessage,
};

#[tokio::test]
async fn startup_packet_classifies_failures_without_echoing_payloads() {
    fn frame(kind: u8, bytes: &[u8]) -> Vec<u8> {
        let mut data = vec![kind, 0, 0, 0, 0];
        data.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        data.extend_from_slice(bytes);
        data
    }
    let valid = frame(b'H', b"[1280,800,1280,800,false]");
    assert_eq!(
        handshake(&mut valid.as_slice()).await,
        Ok((1280, 800, 1280, 800, false))
    );
    for (data, reason) in [
        (vec![], "portal_helper_no_packet"),
        (valid[..6].to_vec(), "portal_header_truncated"),
        (valid[..11].to_vec(), "portal_payload_truncated"),
        (frame(b'V', b"private"), "portal_header_invalid"),
        (frame(b'H', &[0; 257]), "portal_header_invalid"),
        (frame(b'H', br#"["private"]"#), "portal_payload_invalid"),
        (
            frame(b'H', b"[0,800,1280,800,true]"),
            "portal_geometry_invalid",
        ),
        (frame(b'E', b"cancelled"), "portal_cancelled"),
        (frame(b'E', b"closed"), "portal_session_closed"),
        (frame(b'E', b"ended"), "portal_request_ended"),
        (frame(b'E', b"request"), "portal_request_failed"),
        (frame(b'E', b"stream"), "portal_stream_invalid"),
        (frame(b'E', b"missing_streams"), "portal_streams_missing"),
        (frame(b'E', b"stream_count"), "portal_stream_count_invalid"),
        (frame(b'E', b"source_type"), "portal_source_type_invalid"),
        (frame(b'E', b"geometry"), "portal_geometry_invalid"),
        (
            frame(b'H', b"[3,800,3,800,true]"),
            "portal_geometry_invalid",
        ),
        (
            frame(b'H', b"[2,800,1,800,true]"),
            "portal_geometry_invalid",
        ),
        (frame(b'E', b"preflight"), "portal_media_preflight_failed"),
        (frame(b'E', b"private"), "portal_helper_failed"),
    ] {
        assert_eq!(handshake(&mut data.as_slice()).await, Err(reason));
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "exit 3"]);
    assert!(matches!(Portal::start(cmd, "fixture", false, false).await,
                     Err(e) if e == "portal_helper_no_packet"));
}

#[test]
fn sharing_is_restricted_to_kde_wayland_desktop_mode() {
    assert!(desktop_mode("KDE", "wayland-0", "wayland", false));
    assert!(!desktop_mode("", "", "", false));
    assert!(!desktop_mode(
        "gamescope:KDE",
        "wayland-0",
        "wayland",
        false
    ));
    assert!(!desktop_mode("KDE", "gamescope-0", "wayland", false));
    assert!(!desktop_mode("KDE", "wayland-0", "wayland", true));
    assert!(!desktop_mode("KDE", "wayland-0", "x11", false));
}

fn fixture(id: &str) -> (tempfile::TempDir, HostRuntime) {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        client_id: id.into(),
        client_name: "fixture".into(),
        paired_at_unix: 1,
        auth_token: "fixture-token".into(),
        clipboard_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled: false,
    });
    store.save_state(&state).unwrap();
    (
        dir,
        HostRuntime::new(store, state, create_default_backend(false), false, None),
    )
}

#[tokio::test]
async fn reject_unpaired_tls_and_paused_requests_before_launching_portal() {
    let (_dir, mut rt) = fixture("tls");
    assert!(rt.share_linux_desktop("tls", true, true).await.is_err());
    assert!(rt
        .share_linux_desktop("iroh:unknown", true, true)
        .await
        .is_err());
    let (_dir, mut rt) = fixture("iroh:paused");
    rt.set_control_enabled(false).await.unwrap();
    assert!(rt
        .share_linux_desktop("iroh:paused", false, false)
        .await
        .is_err());
    assert!(rt.linux_share.is_none());
}

#[tokio::test]
async fn stale_and_ungranted_media_cannot_reach_new_audio_stream() {
    let (tx, mut rx) = mpsc::channel(1);
    let mut routes = Routes {
        audio: Some((2, 5, tx)),
        ..Default::default()
    };
    routes.deliver(b'A', 1, vec![1], (320, 200), 1);
    assert!(rx.try_recv().is_err());
    routes.deliver(b'A', 2, vec![2], (320, 200), 2);
    assert_eq!(routes.ordinary, None);
    for (locked, ordinary) in [(b"1", false), (b"0", true)] {
        routes.deliver(b'L', 0, locked.to_vec(), (320, 200), 3);
        assert_eq!(routes.ordinary, Some(ordinary));
    }
    assert!(
        matches!(rx.try_recv(),Ok(AudioPipelineEvent::Frame(frame)) if frame.payload == [2])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python GI, GStreamer test sources, FFmpeg libx264 and Opus"]
async fn synthetic_portal_media_over_local_quic() {
    tokio::time::timeout(Duration::from_secs(20), media_roundtrip())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python GI, GStreamer test sources and FFmpeg libx264"]
async fn on_demand_reconnects_show_a_first_picture_each_time() {
    tokio::time::timeout(Duration::from_secs(40), on_demand_roundtrip())
        .await
        .unwrap();
}

// One explicit request per connection, each with its own helper. The first
// picture must arrive intact and the same chain must continue after it.
async fn on_demand_roundtrip() {
    let endpoint = || {
        Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .relay_mode(RelayMode::Disabled)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
    };
    let host = endpoint()
        .alpns(vec![ALPN_V2.to_vec()])
        .bind()
        .await
        .unwrap();
    let client = endpoint().bind().await.unwrap();
    let id = device_id(client.id());
    let (_dir, mut rt) = fixture(&id);
    rt.store.save_state(rt.state.get_mut()).unwrap();
    deskpane_iroh::load_secret(&rt.store.dir().join("host_iroh.key")).unwrap();
    let mut policy = OnDemand::new(&rt.store, rt.state.get_mut(), &id, false, false).unwrap();
    policy.helper = || {
        let mut cmd = helper();
        cmd.env_clear().env("PATH", "/usr/bin").arg("synthetic");
        cmd
    };
    rt.on_demand = Some(policy);
    let rt = Arc::new(rt);
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(
        host.bound_sockets()
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .unwrap(),
    );
    for explicit in [true, false, true] {
        let (runtime, server) = (rt.clone(), host.clone());
        let task = tokio::spawn(async move {
            let connection = server.accept().await.unwrap().await.unwrap();
            let (send, recv) = connection.accept_bi().await.unwrap();
            crate::session::handle_peer(
                tokio::io::join(recv, send),
                runtime,
                Some(connection.clone()),
                None,
            )
            .await;
            // Keep a refusal readable until the peer has closed.
            connection.closed().await;
        });
        let conn = client.connect(addr.clone(), ALPN_V2).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let hello = Hello {
            client_id: id.clone(),
            client_name: "fixture".into(),
            auth_token: "fixture-token".into(),
            session: explicit.then_some(deskpane_protocol::SessionRequest::Desktop),
            capabilities: Capabilities {
                video_stream: true,
                video_visibility: true,
                ..Default::default()
            },
        };
        write_message(&mut tx, &WireMessage::v1(MessageBody::Hello(hello)))
            .await
            .unwrap();
        let reply = loop {
            match read_message(&mut rx).await.unwrap().unwrap().body {
                MessageBody::Ping(_) => continue,
                body => break body,
            }
        };
        if !explicit {
            assert!(matches!(reply, MessageBody::Error(e) if e.fatal));
            assert!(rt.on_demand.as_ref().unwrap().current().is_none());
            conn.close(0u32.into(), b"done");
            task.await.unwrap();
            continue;
        }
        let MessageBody::Welcome(w) = reply else {
            panic!("missing welcome")
        };
        assert!(w.capabilities.video_stream && !w.capabilities.keyboard);
        let start = StartStream {
            policy: None,
            stream_id: 0,
            target: CaptureTarget::Display {
                display_id: DISPLAY.into(),
            },
            codec_prefs: vec![VideoCodec::H264],
            max_width: 320,
            max_height: 200,
            scale_factor: 1.,
            max_fps: 20,
            cursor_mode: Default::default(),
        };
        write_message(&mut tx, &WireMessage::v1(MessageBody::StartStream(start)))
            .await
            .unwrap();
        let mut epoch = None;
        for n in 0..10 {
            let mut uni = conn.accept_uni().await.unwrap();
            let (header, frame) = read_media_uni_frame(&mut uni).await.unwrap();
            assert!(!frame.is_empty() && (n > 0 || header.is_idr()));
            assert_eq!(
                *epoch.get_or_insert(header.video_epoch()),
                header.video_epoch()
            );
        }
        assert!(rt.status().await.portal_video_active);
        assert_eq!(rt.current_desktop().list_displays().unwrap().len(), 1);
        assert_eq!(rt.select_display(DISPLAY).await.unwrap().id, DISPLAY);
        let share = rt.on_demand.as_ref().unwrap().current().unwrap();
        conn.close(0u32.into(), b"done");
        task.await.unwrap();
        assert!(!share.live());
        assert!(rt.current_desktop().list_displays().unwrap().is_empty());
        assert!(rt.select_display(DISPLAY).await.is_err());
        while rt.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    client.close().await;
    host.close().await;
}

async fn media_roundtrip() {
    let endpoint = || {
        Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .relay_mode(RelayMode::Disabled)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
    };
    let host = endpoint()
        .alpns(vec![ALPN_V2.to_vec()])
        .bind()
        .await
        .unwrap();
    let client = endpoint().bind().await.unwrap();
    let id = device_id(client.id());
    let (dir, mut rt) = fixture(&id);
    let mut cmd = helper();
    cmd.env_clear()
        .env("HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("PATH", "/usr/bin")
        .args(["synthetic", "audio"]);
    let share = Arc::new(Portal::start(cmd, &id, true, true).await.unwrap());
    assert!(!share.allows("iroh:someone-else"));
    assert!(!share.desktop_control_supported());
    assert!(share.inject_key(KeyCode::KeyA, true, false).is_err());
    rt.install_share(share.clone());
    let rt = Arc::new(rt);
    let runtime = rt.clone();
    let server = host.clone();
    let task = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        let (send, recv) = connection.accept_bi().await.unwrap();
        crate::session::handle_peer(tokio::io::join(recv, send), runtime, Some(connection), None)
            .await;
    });
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(
        host.bound_sockets()
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .unwrap(),
    );
    let conn = client.connect(addr, ALPN_V2).await.unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    let hello = Hello {
        client_id: id.clone(),
        client_name: "fixture".into(),
        auth_token: "fixture-token".into(),
        session: None,
        capabilities: Capabilities {
            keyboard: true,
            mouse_absolute: true,
            video_stream: true,
            audio_stream: true,
            video_visibility: true,
            desktop_input: true,
            hevc_recovery: true,
            video_policy: true,
            gpui_bt601_surface: true,
            ..Default::default()
        },
    };
    write_message(&mut tx, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .unwrap();
    let MessageBody::Welcome(w) = read_message(&mut rx).await.unwrap().unwrap().body else {
        panic!("missing welcome")
    };
    assert!(w.capabilities.video_stream && w.capabilities.audio_stream);
    assert!(
        !w.capabilities.keyboard && !w.capabilities.mouse_absolute && !w.capabilities.desktop_input
    );
    assert!(!w.capabilities.hevc_recovery && !w.capabilities.video_policy);
    assert_eq!(w.displays.len(), 1);
    let start = StartStream {
        policy: None,
        stream_id: 0,
        target: CaptureTarget::Display {
            display_id: DISPLAY.into(),
        },
        codec_prefs: vec![VideoCodec::H264],
        max_width: 320,
        max_height: 200,
        scale_factor: 1.,
        max_fps: 20,
        cursor_mode: Default::default(),
    };
    write_message(&mut tx, &WireMessage::v1(MessageBody::StartStream(start)))
        .await
        .unwrap();
    write_message(
        &mut tx,
        &WireMessage::v1(MessageBody::StartAudioStream(
            StartAudioStream::default_low_latency(),
        )),
    )
    .await
    .unwrap();
    let (header, audio) = read_media_datagram(&conn).await.unwrap();
    assert_eq!(header.kind, MediaKind::OpusAudio);
    assert!(!audio.is_empty());
    let mut uni = conn.accept_uni().await.unwrap();
    let (header, frame) = read_media_uni_frame(&mut uni).await.unwrap();
    assert_eq!(header.video_codec(), Some(VideoCodec::H264));
    assert!(header.is_idr() && header.is_bt601_full_range());
    assert!(frame
        .windows(5)
        .any(|p| p[..4] == [0, 0, 0, 1] && p[4] & 31 == 7));
    assert!(frame
        .windows(5)
        .any(|p| p[..4] == [0, 0, 0, 1] && p[4] & 31 == 5));
    let status = rt.status().await;
    assert!(status.portal_video_active && status.portal_audio_active);
    rt.revoke_client(&id).await.unwrap();
    assert!(!share.live());
    let status = rt.status().await;
    assert!(!status.capabilities.audio_stream);
    assert!(!status.portal_video_active && !status.portal_audio_active);
    assert!(share.list_displays().unwrap().is_empty());
    task.await.unwrap();
    client.close().await;
    host.close().await;
}
