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
async fn rapid_caps_leave_room_for_input_and_follow_start() {
    let (commands, rx) = mpsc::channel(2);
    let (caps, changes) = watch::channel((0, None));
    let (mut input, mut output) = tokio::io::duplex(64);
    let writer = tokio::spawn(async move { write_commands(&mut output, rx, changes).await });
    commands.try_send("start\n".into()).unwrap();
    for i in 0..1000 {
        caps.send_replace((7, Some(15 + i % 120)));
    }
    caps.send_replace((7, Some(120)));
    commands.try_send("release\n".into()).unwrap();
    let expected = b"start\nrelease\n[\"fps\",7,120]\n";
    let mut bytes = vec![0; expected.len()];
    tokio::time::timeout(Duration::from_secs(2), input.read_exact(&mut bytes))
        .await.unwrap().unwrap();
    assert_eq!(bytes, expected);
    drop(commands);
    writer.await.unwrap();
}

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

#[test]
fn an_unsupported_session_is_named() {
    use SharingSetup::*;
    for (desktop, wayland, session, gamescope, expected) in [
        ("KDE", "wayland-0", "wayland", false, Ok(())),
        ("gamescope", "gamescope-0", "wayland", false, Err(GamingMode)),
        ("KDE", "wayland-0", "wayland", true, Err(GamingMode)),
        ("", ":0", "x11", true, Err(GamingMode)),
        ("KDE", "", "x11", false, Err(X11)),
        ("GNOME", "", "x11", false, Err(X11)),
        ("GNOME", "wayland-0", "wayland", false, Err(OtherDesktop)),
        ("", "", "", false, Err(OtherDesktop)),
        ("", "", "tty", false, Err(OtherDesktop)),
    ] {
        assert_eq!(
            session_support(desktop, wayland, session, gamescope),
            expected,
            "{desktop:?} {wayland:?} {session:?} {gamescope}"
        );
    }
}

fn fixture(id: &str) -> (tempfile::TempDir, HostRuntime) {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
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
    assert!(rt
        .share_linux_desktop("tls", true, true, false)
        .await
        .is_err());
    assert!(rt
        .share_linux_desktop("iroh:unknown", true, true, false)
        .await
        .is_err());
    let (_dir, mut rt) = fixture("iroh:paused");
    rt.set_control_enabled(false).await.unwrap();
    assert!(rt
        .share_linux_desktop("iroh:paused", false, false, false)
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
    assert!(matches!(rx.try_recv(),Ok(AudioPipelineEvent::Frame(frame)) if frame.payload == [2]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python GI, GStreamer test sources, FFmpeg libx264 and Opus"]
async fn synthetic_portal_media_over_local_quic() {
    tokio::time::timeout(Duration::from_secs(20), media_roundtrip(false))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "only through scripts/test-linux-clipboard.sh"]
async fn isolated_portal_clipboard() {
    assert_eq!(
        std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
        Ok("1")
    );
    tokio::time::timeout(Duration::from_secs(20), media_roundtrip(true))
        .await
        .unwrap();
}

async fn media_roundtrip(clipboard: bool) {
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
    let mut portal = Portal::start(cmd, &id, true, true).await.unwrap();
    // The synthetic helper never injects input. Simulate the two local
    // permissions in Rust to exercise the real session and native clipboard.
    assert!(!portal.clone().with_clipboard(true).clipboard_supported());
    if clipboard {
        portal.input = true;
        assert!(!portal.clipboard_supported());
        portal.routes.lock().unwrap().ordinary = Some(true);
        rt.state.get_mut().paired_clients[0].clipboard_enabled = true;
        rt.store.save_state(rt.state.get_mut()).unwrap();
    }
    let share = Arc::new(portal.with_clipboard(clipboard));
    assert!(!share.allows("iroh:someone-else"));
    assert_eq!(share.desktop_control_supported(), clipboard);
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
    assert_eq!(w.capabilities.keyboard, clipboard);
    assert_eq!(w.capabilities.mouse_absolute, clipboard);
    assert_eq!(w.capabilities.desktop_input, clipboard);
    assert_eq!(w.capabilities.clipboard_text, clipboard);
    assert!(!w.capabilities.file_clipboard);
    assert!(!w.capabilities.hevc_recovery && w.capabilities.video_policy);
    assert_eq!(w.capabilities.video_max_fps, Some(480));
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
    // Annex B allows either start code length for a slice.
    assert!(frame.windows(4).any(|p| p[..3] == [0, 0, 1] && p[3] & 31 == 5));
    if !clipboard {
        // Keep the QUIC session, portal generation and epoch across live
        // policy updates. The synthetic source runs at 30 Hz.
        // Dropping a partially read stream signals STOP_SENDING, which
        // correctly triggers a new epoch. Keep draining across confirmations.
        let drain = async {
            loop {
                let mut stream = conn.accept_uni().await.unwrap();
                let (next, _) = read_media_uni_frame(&mut stream).await.unwrap();
                assert_eq!(next.video_epoch(), header.video_epoch());
            }
        };
        tokio::pin!(drain);
        for (game, fps) in [(true, 120), (false, 30), (false, 120)] {
            let policy = deskpane_protocol::VideoPolicy {
                game,
                max_fps: Some(fps),
                ..Default::default()
            };
            write_message(&mut tx, &WireMessage::v1(MessageBody::SetVideoPolicy(policy)))
                .await.unwrap();
            let confirmation = async {
                loop {
                    let MessageBody::VideoHealth(health) = read_message(&mut rx).await.unwrap().unwrap().body else {
                        continue;
                    };
                    let Some(window) = health.window else { continue };
                    if window.policy == Some(policy) && window.target_fps == u32::from(fps) {
                        assert!(window.source_updates.is_some_and(|count| count > 0));
                        return;
                    }
                }
            };
            tokio::select! {
                _ = confirmation => (),
                _ = &mut drain => unreachable!(),
            }
        }
    }
    let status = rt.status().await;
    assert!(status.portal_video_active && status.portal_audio_active);
    if clipboard {
        use deskpane_protocol::{ClipboardUpdate, ControlState};
        let peer = clipboard::Clipboard::open().unwrap();
        let mut observed = peer.subscribe();
        let control = |active| {
            WireMessage::v1(MessageBody::ControlState(ControlState {
                text_control_epoch: None,
                active,
                reason: "test".into(),
            }))
        };
        let send = |text: &str| {
            WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
                update_id: uuid::Uuid::new_v4().to_string(),
                source_device_id: id.clone(),
                host_seq: None,
                text: text.into(),
            }))
        };
        async fn ack(rx: &mut (impl AsyncRead + Unpin), expected: bool) {
            loop {
                match read_message(rx).await.unwrap().unwrap().body {
                    MessageBody::ClipboardAck(a) => {
                        assert_eq!(a.applied, expected);
                        break;
                    }
                    MessageBody::ClipboardUpdate(_) => panic!("unexpected copy or echo"),
                    _ => (),
                }
            }
        }
        assert!(peer.write("private baseline"));
        write_message(&mut tx, &send("view only")).await.unwrap();
        ack(&mut rx, false).await;
        write_message(&mut tx, &control(true)).await.unwrap();
        write_message(&mut tx, &send("Remote 🦀")).await.unwrap();
        ack(&mut rx, true).await;
        assert_eq!(observed.recv().await.unwrap(), "Remote 🦀");
        async fn copy(rx: &mut (impl AsyncRead + Unpin), text: &str) -> ClipboardUpdate {
            loop {
                if let MessageBody::ClipboardUpdate(update) =
                    read_message(rx).await.unwrap().unwrap().body
                {
                    assert_eq!(update.text, text);
                    return update;
                }
            }
        }
        assert!(peer.write("Local 😀"));
        let mut template = copy(&mut rx, "Local 😀").await;
        // Build a selection of exactly MAX_FRAME_BYTES including the JSON
        // envelope. The next selection has a single extra encoded byte.
        template.text.clear();
        let envelope = WireMessage::v1(MessageBody::ClipboardUpdate(template));
        let room =
            deskpane_protocol::MAX_FRAME_BYTES - serde_json::to_vec(&envelope).unwrap().len();
        let exact = "\n".repeat(room / 2) + &"x".repeat(room % 2);
        assert!(peer.write(&exact));
        let update = copy(&mut rx, &exact).await;
        assert_eq!(
            serde_json::to_vec(&WireMessage::v1(MessageBody::ClipboardUpdate(update)))
                .unwrap()
                .len(),
            deskpane_protocol::MAX_FRAME_BYTES
        );
        let oversized = exact + "x";
        assert!(peer.write(&oversized));
        // Wait for the native read before confirming the control stream
        // survives. A channel subscription avoids races with the next copy.
        let mut changes = share.subscribe_clipboard_changes();
        if share.get_clipboard_text().unwrap().as_deref() != Some(&oversized) {
            assert_eq!(changes.recv().await.unwrap(), oversized);
        }
        write_message(&mut tx, &send("still controlling"))
            .await
            .unwrap();
        ack(&mut rx, true).await;
        assert_eq!(observed.recv().await.unwrap(), "still controlling");
        // A different owner really copied the same text. The native source
        // marker already filtered the Host's own write.
        assert!(peer.write("still controlling"));
        copy(&mut rx, "still controlling").await;
        write_message(&mut tx, &control(false)).await.unwrap();
        write_message(&mut tx, &send("after release"))
            .await
            .unwrap();
        ack(&mut rx, false).await;
        assert!(peer.write("private while watching"));
        write_message(&mut tx, &control(true)).await.unwrap();
        write_message(&mut tx, &send("takeover")).await.unwrap();
        ack(&mut rx, true).await;
        assert_eq!(observed.recv().await.unwrap(), "takeover");
        share
            .routes
            .lock()
            .unwrap()
            .deliver(b'L', 0, b"1".to_vec(), (320, 200), 0);
        write_message(&mut tx, &send("locked")).await.unwrap();
        ack(&mut rx, false).await;
        assert!(peer.write("private while locked"));
        share
            .routes
            .lock()
            .unwrap()
            .deliver(b'L', 0, b"0".to_vec(), (320, 200), 0);
        write_message(&mut tx, &control(true)).await.unwrap();
        write_message(&mut tx, &send("unlocked")).await.unwrap();
        ack(&mut rx, true).await;
        assert_eq!(observed.recv().await.unwrap(), "unlocked");
        share
            .routes
            .lock()
            .unwrap()
            .deliver(b'L', 0, b"?".to_vec(), (320, 200), 0);
        assert_eq!(share.routes.lock().unwrap().ordinary, None);
        assert!(share.get_clipboard_text().is_err());
        write_message(&mut tx, &send("lost authority"))
            .await
            .unwrap();
        ack(&mut rx, false).await;
        assert!(peer.write("private with no authority"));
        share
            .routes
            .lock()
            .unwrap()
            .deliver(b'L', 0, b"0".to_vec(), (320, 200), 0);
        write_message(&mut tx, &control(true)).await.unwrap();
        write_message(&mut tx, &send("confirmed")).await.unwrap();
        ack(&mut rx, true).await;
        assert_eq!(observed.recv().await.unwrap(), "confirmed");
        rt.set_clipboard_enabled(&id, "fixture-token", false)
            .await
            .unwrap();
        write_message(&mut tx, &send("after withdrawal"))
            .await
            .unwrap();
        ack(&mut rx, false).await;
        assert!(observed.try_recv().is_err());
        assert!(share.get_clipboard_text().is_err());
    }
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

mod clipboard_quic;

fn desktop_hello(id: &str) -> Hello {
    Hello {
        client_id: id.into(),
        client_name: "fixture".into(),
        auth_token: "fixture-token".into(),
        session: Some(deskpane_protocol::SessionRequest::Desktop),
        capabilities: Capabilities {
            video_stream: true,
            video_visibility: true,
            ..Default::default()
        },
    }
}

fn fake_portal_with_input() -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.args(["-I", "-c", r#"
import json, struct, sys
def send(kind, generation, data):
    sys.stdout.buffer.write(struct.pack('!cII', kind, generation, len(data)) + data)
    sys.stdout.buffer.flush()
send(b'H', 0, b'[320,200,320,200,true]')
for line in sys.stdin.buffer:
    action = json.loads(line)
    if action[0] == 'video':
        send(b'I', action[1], b'frame')
"#]);
    cmd
}

fn fake_portal_no_frames() -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.args([
        "-I",
        "-c",
        "import json, struct, sys; p = json.dumps([320, 200, 320, 200, True]).encode(); \
         sys.stdout.buffer.write(struct.pack('!cII', b'H', 0, len(p)) + p); \
         sys.stdout.buffer.flush(); sys.stdin.buffer.read()",
    ]);
    cmd
}

fn fake_portal_without_input() -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.args([
        "-I",
        "-c",
        "import json, struct, sys; p = json.dumps([320, 200, 320, 200, False]).encode(); \
         sys.stdout.buffer.write(struct.pack('!cII', b'H', 0, len(p)) + p); \
         sys.stdout.buffer.flush(); sys.stdin.buffer.read()",
    ]);
    cmd
}

fn fake_portal_preflight_failed() -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.args([
        "-I",
        "-c",
        "import struct, sys; p = b'preflight'; \
         sys.stdout.buffer.write(struct.pack('!cII', b'E', 0, len(p)) + p); \
         sys.stdout.buffer.flush(); sys.exit(1)",
    ]);
    cmd
}

fn fake_kde_json(json: &'static str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", &format!("printf '%s' '{json}'")]);
    cmd
}

#[tokio::test]
async fn stale_permission_and_missing_portal_never_start_a_desktop() {
    let id = "iroh:system-unit";
    let (_dir, rt) = fixture(id);
    let mut hello = desktop_hello(id);
    hello.session = None;
    let mut sharing = Sharing::new(None);
    sharing.helper = || panic!("must not open a session");
    sharing.ask = |_| fake_kde_json(r#"{"identity":"refused","allowed":true}"#);
    assert!(sharing.request(&rt, &hello).await.is_err());
    assert_ne!(sharing.status().setup, SharingSetup::Done);
    sharing.ask = |_| fake_kde_json(r#"{"identity":"unsupported","allowed":true}"#);
    assert_eq!(sharing.request(&rt, &hello).await.err(), Some("deskpane:sharing_old_portal"));
    sharing.ask = |_| Command::new("/nonexistent");
    sharing.refresh().await;
    assert_ne!(sharing.status().setup, SharingSetup::Unknown);
    assert!(sharing.status().problem.is_some());
    assert_eq!(sharing.request(&rt, &hello).await.err(), Some("deskpane:sharing_components"));
}

#[tokio::test]
async fn a_missing_service_and_a_timeout_leave_retryable_statuses() {
    let mut sharing = Sharing::new(None);
    for (exit, message) in [
        (1, deskpane_i18n::sharing_components()),
        (2, deskpane_i18n::sharing_portal_error()),
        (3, deskpane_i18n::sharing_timeout()),
    ] {
        sharing.ask = match exit {
            1 => |_| { let mut c = Command::new("/bin/sh"); c.args(["-c", "exit 1"]); c },
            2 => |_| { let mut c = Command::new("/bin/sh"); c.args(["-c", "exit 2"]); c },
            _ => |_| { let mut c = Command::new("/bin/sh"); c.args(["-c", "exit 3"]); c },
        };
        sharing.refresh().await;
        let status = sharing.status();
        assert_eq!(status.setup, SharingSetup::Missing);
        assert_eq!(status.problem.as_deref(), Some(message));
    }
}

#[tokio::test]
async fn retrying_an_unconfirmed_revocation_never_grants_access() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DENIALS: AtomicUsize = AtomicUsize::new(0);
    fn kde(action: &str) -> Command {
        match action {
            "status" => fake_kde_json(r#"{"identity":"registered","allowed":true}"#),
            "deny" if DENIALS.fetch_add(1, Ordering::SeqCst) == 0 => Command::new("/nonexistent"),
            "deny" => fake_kde_json(r#"{"identity":"registered","allowed":false}"#),
            _ => panic!("retrying revocation must never call allow"),
        }
    }
    async fn revoke(rt: Arc<HostRuntime>) -> SystemSharing {
        rt.clone().change_sharing(false).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = rt.sharing_status().unwrap();
                if !status.busy {
                    return status;
                }
                tokio::task::yield_now().await;
            }
        }).await.unwrap()
    }
    let id = "iroh:retry-deny";
    let (_dir, mut rt) = fixture(id);
    let mut sharing = Sharing::new(None);
    sharing.ask = kde;
    rt.system_sharing = Some(sharing.into());
    let rt = Arc::new(rt);
    let failed = revoke(rt.clone()).await;
    assert!(failed.retry_revoke && failed.problem.is_some());

    let mut restarted = Sharing::new(None);
    restarted.directory = rt.system_sharing.as_ref().unwrap().directory.clone();
    restarted.ask = kde;
    restarted.helper = || panic!("do not open while revocation is unconfirmed");
    restarted.refresh().await;
    assert!(restarted.status().retry_revoke);
    assert!(restarted.request(&rt, &desktop_hello(id)).await.is_err());
    let (_next, mut next) = fixture(id);
    next.system_sharing = Some(restarted.into());
    let done = revoke(Arc::new(next)).await;
    assert!(!done.retry_revoke && done.problem.is_none());
    assert_eq!(done.setup, SharingSetup::Missing);
    assert_eq!(DENIALS.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_interrupted_setup_cannot_reuse_permission_or_race_a_second_setup() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let mut sharing = Sharing::new(None);
    sharing.ask = |action| {
        let n = CALLS.fetch_add(1, Ordering::SeqCst);
        match (n, action) {
            (0, "deny") => fake_kde_json(r#"{"identity":"registered","allowed":false}"#),
            (1, "allow") | (2, "deny") => Command::new("/nonexistent"),
            _ => panic!("unexpected call"),
        }
    };
    assert!(sharing.set_up().await.is_err());
    assert_eq!(CALLS.load(Ordering::SeqCst), 3);
    let mut other = Sharing::new(None);
    other.directory = sharing.directory.clone();
    other.ask = |_| fake_kde_json(r#"{"identity":"registered","allowed":true}"#);
    other.helper = || panic!("must not reuse the old permission");
    other.refresh().await;
    assert_ne!(other.status().setup, SharingSetup::Done);
    let (_dir, rt) = fixture("iroh:system-unit");
    assert!(other.request(&rt, &desktop_hello("iroh:system-unit")).await.is_err());
    let _guard = sharing.lock(true).unwrap();
    other.ask = |_| panic!("concurrent writes");
    assert!(other.set_up().await.is_err());
}

#[tokio::test]
async fn a_transient_query_pauses_input_but_denial_stops_the_share_at_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static QUERIES: AtomicUsize = AtomicUsize::new(0);
    let id = "iroh:refresh";
    let (_dir, rt) = fixture(id);
    let mut sharing = Sharing::new(None);
    sharing.helper = fake_portal_with_input;
    sharing.ask = |action| {
        assert_eq!(action, "status");
        match QUERIES.fetch_add(1, Ordering::SeqCst) {
            2 | 4 | 5 => Command::new("/nonexistent"),
            8 => fake_kde_json(r#"{"identity":"registered","allowed":false}"#),
            _ => fake_kde_json(r#"{"identity":"registered","allowed":true}"#),
        }
    };
    let portal = sharing.request(&rt, &desktop_hello(id)).await.unwrap();
    let check = sharing.refresh();
    tokio::pin!(check);
    tokio::select! {
        () = &mut check => panic!("expected a retry"),
        () = async {
            while !portal.routes.lock().unwrap().input_paused {
                tokio::task::yield_now().await;
            }
        } => (),
    }
    assert!(portal.live());
    check.await;
    assert!(portal.live() && !portal.routes.lock().unwrap().input_paused);
    sharing.refresh().await;
    assert!(!portal.live());
    assert_eq!(QUERIES.load(Ordering::SeqCst), 6);
    let portal = sharing.request(&rt, &desktop_hello(id)).await.unwrap();
    sharing.refresh().await;
    assert!(!portal.live());
    assert_eq!(QUERIES.load(Ordering::SeqCst), 9);
}

#[tokio::test]
async fn a_stalled_handshake_does_not_blame_pipewire() {
    let mut sharing = Sharing::new(None);
    sharing.ask = |action| fake_kde_json(if action == "deny" {
        r#"{"identity":"registered","allowed":false}"#
    } else {
        r#"{"identity":"registered","allowed":true}"#
    });
    sharing.helper = || {
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.args(["-I", "-c", "import sys; sys.stdin.buffer.read()"]);
        cmd
    };
    assert_eq!(sharing.set_up().await.unwrap_err(), deskpane_i18n::sharing_timeout());
    let id = "iroh:stall";
    let (_dir, rt) = fixture(id);
    assert_eq!(sharing.request(&rt, &desktop_hello(id)).await.err(), Some("deskpane:sharing_timeout"));
}

#[tokio::test]
async fn a_handshake_without_frames_does_not_complete_setup() {
    let mut sharing = Sharing::new(None);
    sharing.ask = |action| fake_kde_json(if action == "deny" {
        r#"{"identity":"registered","allowed":false}"#
    } else {
        r#"{"identity":"registered","allowed":true}"#
    });
    sharing.helper = fake_portal_no_frames;
    assert_eq!(sharing.set_up().await.unwrap_err(), deskpane_i18n::sharing_no_frame());
    assert_ne!(sharing.status().setup, SharingSetup::Done);
}

#[tokio::test]
async fn system_sharing_lifecycle_refusals_and_setup() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static KDE_ALLOWED: AtomicBool = AtomicBool::new(false);
    static KDE_ACTIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn kde_stateful(action: &str) -> Command {
        KDE_ACTIONS.lock().unwrap().push(action.into());
        match action {
            "allow" => KDE_ALLOWED.store(true, Ordering::SeqCst),
            "deny" => KDE_ALLOWED.store(false, Ordering::SeqCst),
            _ => (),
        }
        fake_kde_json(if KDE_ALLOWED.load(Ordering::SeqCst) {
            r#"{"identity":"registered","allowed":true}"#
        } else {
            r#"{"identity":"registered","allowed":false}"#
        })
    }

    let id = "iroh:system-unit";
    let hello = desktop_hello(id);

    // Refusal classification before touching KDE.
    let unavailable = Sharing::new(Some(SharingSetup::X11));
    assert_eq!(unavailable.status().setup, SharingSetup::X11);
    assert_eq!(
        unavailable.refusal(&hello, true),
        Some("deskpane:system_sharing_unsupported")
    );
    let mut sharing = Sharing::new(None);
    assert_eq!(
        sharing.refusal(&hello, false),
        Some("deskpane:system_sharing_connection_code")
    );
    let mut no_video = hello.clone();
    no_video.capabilities.video_stream = false;
    assert_eq!(
        sharing.refusal(&no_video, true),
        Some("deskpane:network_video_required")
    );
    let mut no_desktop = hello.clone();
    no_desktop.session = None;
    // Automatic reconnects have video but deliberately omit explicit consent.
    assert_eq!(sharing.refusal(&no_desktop, true), None);
    assert_eq!(sharing.refusal(&hello, true), None);

    // Missing KDE permission sets `wanted` and never spawns the portal helper.
    KDE_ALLOWED.store(false, Ordering::SeqCst);
    KDE_ACTIONS.lock().unwrap().clear();
    let (_dir, mut rt) = fixture(id);
    sharing.ask = kde_stateful;
    sharing.helper = || Command::new("/nonexistent");
    rt.system_sharing = Some(sharing.into());
    let rt = Arc::new(rt);
    assert_eq!(
        rt.system_sharing
            .as_ref()
            .unwrap()
            .request(&rt, &hello)
            .await
            .err(),
        Some("deskpane:system_sharing_required")
    );
    let status = rt.sharing_status().unwrap();
    assert_eq!(status.setup, SharingSetup::Missing);
    assert!(status.wanted && !status.failed);
    assert_eq!(rt.system_sharing.as_ref().unwrap().request(&rt, &no_desktop).await.err(),
               Some("deskpane:system_sharing_required"));

    // Setup rolls back KDE permission when portal preflight fails.
    let mut sharing = Sharing::new(None);
    sharing.ask = kde_stateful;
    sharing.helper = fake_portal_preflight_failed;
    KDE_ACTIONS.lock().unwrap().clear();
    let err = sharing.set_up().await.unwrap_err();
    assert_eq!(err, deskpane_i18n::sharing_components());
    assert_eq!(KDE_ACTIONS.lock().unwrap().as_slice(), ["deny", "allow", "deny"]);
    assert_eq!(sharing.status().setup, SharingSetup::Missing);

    // Setup rolls back when the portal grants no input.
    sharing.helper = fake_portal_without_input;
    KDE_ACTIONS.lock().unwrap().clear();
    let err = sharing.set_up().await.unwrap_err();
    assert_eq!(err, deskpane_i18n::sharing_setup_failed());
    assert_eq!(KDE_ACTIONS.lock().unwrap().as_slice(), ["deny", "allow", "deny"]);
    assert_eq!(sharing.status().setup, SharingSetup::Missing);

    // Old portal and refused desktop entry report clear causes.
    sharing.ask = |_| fake_kde_json(r#"{"identity":"unsupported","allowed":false}"#);
    assert_eq!(
        sharing.set_up().await.unwrap_err(),
        deskpane_i18n::sharing_old_portal()
    );
    assert_eq!(sharing.status().setup, SharingSetup::OldPortal);
    sharing.ask = |_| fake_kde_json(r#"{"identity":"refused","allowed":false}"#);
    assert!(!sharing.set_up().await.unwrap_err().is_empty());

    // Successful setup clears `wanted`/`failed` and allows requests.
    let (_dir, mut rt) = fixture(id);
    let mut sharing = Sharing::new(None);
    sharing.ask = kde_stateful;
    sharing.helper = fake_portal_with_input;
    rt.system_sharing = Some(sharing.into());
    let rt = Arc::new(rt);
    KDE_ALLOWED.store(false, Ordering::SeqCst);
    assert_eq!(
        rt.system_sharing
            .as_ref()
            .unwrap()
            .request(&rt, &hello)
            .await
            .err(),
        Some("deskpane:system_sharing_required")
    );
    assert!(rt.sharing_status().unwrap().wanted);
    rt.clone().set_up_system_sharing().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while rt.sharing_status().unwrap().busy {
        assert!(Instant::now() < deadline, "setup did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let status = rt.sharing_status().unwrap();
    assert_eq!(status.setup, SharingSetup::Done);
    assert!(!status.wanted && !status.failed && status.problem.is_none());

    let portal = rt
        .system_sharing
        .as_ref()
        .unwrap()
        .request(&rt, &hello)
        .await
        .unwrap();
    assert!(portal.input && portal.live());
    rt.end_linux_share(None);
    assert!(!portal.live());

    // Paused host and revoked device are refused before opening a portal.
    rt.set_control_enabled(false).await.unwrap();
    assert_eq!(
        rt.system_sharing
            .as_ref()
            .unwrap()
            .request(&rt, &hello)
            .await
            .err(),
        Some("host_paused")
    );
    rt.set_control_enabled(true).await.unwrap();
    rt.revoke_client(id).await.unwrap();
    assert_eq!(
        rt.system_sharing
            .as_ref()
            .unwrap()
            .request(&rt, &hello)
            .await
            .err(),
        Some("deskpane:revoked")
    );

    // Unavailable desktop rejects set_up_system_sharing immediately.
    let (_dir, mut rt_x11) = fixture(id);
    rt_x11.system_sharing = Some(Arc::new(Sharing::new(Some(SharingSetup::X11))));
    assert!(Arc::new(rt_x11).set_up_system_sharing().await.is_err());

    // Helper failure when KDE allows it marks `failed`.
    let (_dir, mut rt_fail) = fixture(id);
    let mut sharing = Sharing::new(None);
    sharing.ask = |_| fake_kde_json(r#"{"identity":"registered","allowed":true}"#);
    sharing.helper = fake_portal_preflight_failed;
    rt_fail.system_sharing = Some(sharing.into());
    let rt_fail = Arc::new(rt_fail);
    assert_eq!(
        rt_fail
            .system_sharing
            .as_ref()
            .unwrap()
            .request(&rt_fail, &hello)
            .await
            .err(),
        Some("deskpane:sharing_components")
    );
    assert!(rt_fail.sharing_status().unwrap().failed);
    assert_eq!(rt_fail.system_sharing.as_ref().unwrap().request(&rt_fail, &hello).await.err(),
               Some("deskpane:sharing_components"));
}

#[tokio::test]
async fn system_sharing_refusal_messages_are_plain_english_for_older_clients() {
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
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(
        host.bound_sockets()
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .unwrap(),
    );

    // 1. Over iroh with system sharing not yet set up -> plain English message.
    let (_dir, mut rt) = fixture(&id);
    let mut sharing = Sharing::new(None);
    sharing.ask = |_| fake_kde_json(r#"{"identity":"registered","allowed":false}"#);
    rt.system_sharing = Some(sharing.into());
    let rt = Arc::new(rt);
    let server = host.clone();
    let runtime = rt.clone();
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
        connection.closed().await;
    });
    let conn = client.connect(addr.clone(), ALPN_V2).await.unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    let mut hello = desktop_hello(&id);
    hello.capabilities.diagnostic_ids = true;
    write_message(&mut tx, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .unwrap();
    let reply = loop {
        match read_message(&mut rx).await.unwrap().unwrap().body {
            MessageBody::Ping(_) => continue,
            body => break body,
        }
    };
    let MessageBody::Error(err) = reply else {
        panic!("expected refusal error")
    };
    assert!(err.fatal);
    assert!(!err.message.starts_with("deskpane:"));
    assert_eq!(
        err.message,
        deskpane_i18n::plain_diagnostic("deskpane:system_sharing_required")
    );
    assert!(rt.sharing_status().unwrap().wanted);
    conn.close(0u32.into(), b"done");
    task.await.unwrap();

    // 2. Over plain TLS (address-paired) -> connection code required message.
    let (_dir, mut rt_tls) = fixture("tls-device");
    rt_tls.system_sharing = Some(Arc::new(Sharing::new(None)));
    let (a, b) = tokio::io::duplex(4096);
    let runtime = Arc::new(rt_tls);
    let tls_task = tokio::spawn(async move {
        crate::session::handle_peer(a, runtime, None, None).await;
    });
    let (mut rx, mut tx) = tokio::io::split(b);
    write_message(
        &mut tx,
        &WireMessage::v1(MessageBody::Hello(desktop_hello("tls-device"))),
    )
    .await
    .unwrap();
    let MessageBody::Error(err) = read_message(&mut rx).await.unwrap().unwrap().body else {
        panic!("expected TLS refusal")
    };
    assert_eq!(
        err.message,
        deskpane_i18n::plain_diagnostic("deskpane:system_sharing_connection_code")
    );
    drop(tx);
    tls_task.await.unwrap();

    // 3. Unsupported desktop -> plain English unsupported message.
    let (_dir, mut rt_unsup) = fixture("tls-device");
    rt_unsup.system_sharing = Some(Arc::new(Sharing::new(Some(SharingSetup::GamingMode))));
    let (a, b) = tokio::io::duplex(4096);
    let runtime = Arc::new(rt_unsup);
    let unsup_task = tokio::spawn(async move {
        crate::session::handle_peer(a, runtime, None, None).await;
    });
    let (mut rx, mut tx) = tokio::io::split(b);
    write_message(
        &mut tx,
        &WireMessage::v1(MessageBody::Hello(desktop_hello("tls-device"))),
    )
    .await
    .unwrap();
    let MessageBody::Error(err) = read_message(&mut rx).await.unwrap().unwrap().body else {
        panic!("expected unsupported refusal")
    };
    assert_eq!(
        err.message,
        deskpane_i18n::plain_diagnostic("deskpane:system_sharing_unsupported")
    );
    drop(tx);
    unsup_task.await.unwrap();

    client.close().await;
    host.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python GI, GStreamer test sources and FFmpeg libx264"]
async fn system_sharing_serves_multiple_paired_devices_in_turn() {
    tokio::time::timeout(Duration::from_secs(40), system_sharing_turns())
        .await
        .unwrap();
}

async fn system_sharing_turns() {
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
    let clients = [endpoint().bind().await.unwrap(), endpoint().bind().await.unwrap()];
    let ids: Vec<String> = clients.iter().map(|c| device_id(c.id())).collect();
    let (_dir, mut rt) = fixture(&ids[0]);
    rt.state.get_mut().paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: ids[1].clone(),
        client_name: "second".into(),
        paired_at_unix: 2,
        auth_token: "fixture-token".into(),
        clipboard_enabled: false,
        gamepad_enabled: true,
        gamepad_revision: 0,
        terminal_enabled: true,
        file_transfer_enabled: true,
    });
    rt.store.save_state(rt.state.get_mut()).unwrap();
    deskpane_iroh::load_secret(&rt.store.dir().join("host_iroh.key")).unwrap();
    let mut sharing = Sharing::new(None);
    sharing.ask = |_| fake_kde_json(r#"{"identity":"registered","allowed":true}"#);
    sharing.helper = || {
        let mut cmd = helper();
        cmd.env_clear().env("PATH", "/usr/bin").arg("synthetic");
        cmd
    };
    sharing.accept_synthetic_input = true;
    rt.system_sharing = Some(sharing.into());
    let rt = Arc::new(rt);
    let addr = deskpane_iroh::EndpointAddr::new(host.id()).with_ip_addr(
        host.bound_sockets()
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .unwrap(),
    );
    for (client, id) in clients.iter().zip(&ids) {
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
            connection.closed().await;
        });
        let conn = client.connect(addr.clone(), ALPN_V2).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let mut hello = desktop_hello(id);
        if id == &ids[1] {
            // A background reconnect never requests interactive consent.
            hello.session = None;
        }
        write_message(&mut tx, &WireMessage::v1(MessageBody::Hello(hello)))
            .await
            .unwrap();
        let reply = loop {
            match read_message(&mut rx).await.unwrap().unwrap().body {
                MessageBody::Ping(_) => continue,
                body => break body,
            }
        };
        let MessageBody::Welcome(w) = reply else {
            panic!("missing welcome for {id}")
        };
        assert!(w.capabilities.video_stream && w.capabilities.keyboard && w.capabilities.mouse_absolute);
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
        let share = rt.system_sharing.as_ref().unwrap().current().unwrap();
        conn.close(0u32.into(), b"done");
        task.await.unwrap();
        assert!(!share.live());
        while rt.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    for client in clients {
        client.close().await;
    }
    host.close().await;
}

/// Runs twice with the same home, see `scripts/test-linux-consent.sh`. The
/// dialog of KDE is real but nobody answers it, so a request that needs it
/// never completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "only through scripts/test-linux-consent.sh"]
async fn isolated_kde_consent() {
    let phase = std::env::var("DESKPANE_ISOLATED_CONSENT").unwrap();
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let first = phase == "first";
    let (id1, id2) = ("iroh:consent1", "iroh:consent2");
    let store = || HostStore::new(home.join("state")).unwrap();
    if first {
        let (_dir, mut rt) = fixture(id1);
        rt.state.get_mut().paired_clients.push(PairedClient {
            kind: Default::default(),
            client_id: id2.into(),
            client_name: "second".into(),
            paired_at_unix: 2,
            auth_token: "fixture-token".into(),
            clipboard_enabled: false,
            gamepad_enabled: true,
            gamepad_revision: 0,
            terminal_enabled: true,
            file_transfer_enabled: true,
        });
        store().save_state(rt.state.get_mut()).unwrap();
        deskpane_iroh::load_secret(&store().dir().join("host_iroh.key")).unwrap();
    }
    // The entry of the user names a program that is gone, as after an update.
    let theirs = home.join(".local/share/applications/deskpane.desktop");
    std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    let broken = "[Desktop Entry]\nType=Application\nName=Mine\nExec=/gone/deskpane\n";
    std::fs::write(&theirs, broken).unwrap();
    always::provide_identity();

    // A new Host each time, as after a restart of the application.
    let host = || {
        let state = store().load_state().unwrap();
        let mut rt = HostRuntime::new(store(), state, create_default_backend(false), false, None);
        let mut sharing = Sharing::new(None);
        sharing.directory = Some(home.join(".local/state/deskpane"));
        sharing.helper = helper;
        sharing.ask = always::command;
        let sharing = Arc::new(sharing);
        sharing.look();
        rt.system_sharing = Some(sharing);
        Arc::new(rt)
    };
    let wait_known = |rt: Arc<HostRuntime>| async move {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let status = rt.sharing_status().unwrap();
            if status.setup != SharingSetup::Unknown {
                return status;
            }
            assert!(Instant::now() < deadline, "KDE status timed out");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let set_up = |rt: Arc<HostRuntime>| async move {
        rt.clone().set_up_system_sharing().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = rt.sharing_status().unwrap();
            if !status.busy {
                return status;
            }
            assert!(Instant::now() < deadline, "system sharing setup timed out");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let opens = |rt: Arc<HostRuntime>, id: &'static str| async move {
        let hello = desktop_hello(id);
        let sharing = rt.system_sharing.as_ref().unwrap();
        let share = sharing.request(&rt, &hello).await?;
        assert!(share.input && share.live());
        assert_eq!(share.size, (1280, 800));
        rt.end_linux_share(None);
        // The portal still ends the session for a moment.
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok::<(), &'static str>(())
    };

    if first {
        let rt = host();
        assert_eq!(wait_known(rt.clone()).await.setup, SharingSetup::Missing);
        assert_eq!(
            opens(rt.clone(), id1).await,
            Err("deskpane:system_sharing_required")
        );
        assert!(rt.sharing_status().unwrap().wanted);
        let status = set_up(rt.clone()).await;
        assert_eq!(status.setup, SharingSetup::Done, "{:?}", status.problem);
        assert!(status.problem.is_none() && !status.wanted && !status.failed);
        for _ in 0..3 {
            opens(rt.clone(), id1).await.expect("reconnect asked again");
        }
        opens(rt, id2).await.expect("second paired device failed");
        // App restart before system reboot.
        let restarted = host();
        assert_eq!(wait_known(restarted.clone()).await.setup, SharingSetup::Done);
        opens(restarted, id1).await.expect("app restart asked again");
        return;
    }

    // Fresh bus, compositor and portal, as after a reboot of the computer.
    let rt = host();
    assert_eq!(wait_known(rt.clone()).await.setup, SharingSetup::Done);
    opens(rt.clone(), id1)
        .await
        .expect("system restart asked again");
    opens(host(), id2)
        .await
        .expect("second device after restart failed");

    // Revoke while sharing. No reconnect or new Host is needed to notice.
    let live = host();
    let active = live.system_sharing.as_ref().unwrap()
        .request(&live, &desktop_hello(id1)).await.unwrap();
    assert!(active.live());
    let denied = always::run(always::command("deny")).await.unwrap();
    assert!(!denied.allowed);
    tokio::time::timeout(Duration::from_secs(10), async {
        // Session closure can beat the Host's periodic status refresh.
        while active.live() || live.sharing_status().unwrap().setup != SharingSetup::Missing {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.expect("revocation did not end the share and update the panel");
    let after_revoke = live;
    assert_eq!(
        wait_known(after_revoke.clone()).await.setup,
        SharingSetup::Missing
    );
    assert_eq!(
        opens(after_revoke.clone(), id1).await,
        Err("deskpane:system_sharing_required")
    );
    let restored = set_up(after_revoke.clone()).await;
    assert_eq!(restored.setup, SharingSetup::Done, "{:?}", restored.problem);
    opens(after_revoke, id1).await.expect("re-setup failed");
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), broken);
}

#[tokio::test]
async fn browser_audio_is_bound_to_the_redeemed_session() {
    let (_dir, rt) = fixture("iroh:paired");
    let rt = Arc::new(rt);
    let allowed = |hello: Hello| {
        let rt = rt.clone();
        async move {
            let state = rt.state.lock().await;
            let audio = rt.temporary.lock().unwrap().allows_audio(&state, &hello);
            audio
        }
    };
    let mut browser = desktop_hello("iroh:browser");
    let secret = rt.offer_session_with_audio(true).await.unwrap();
    rt.withdraw_session_key();
    assert!(rt.redeem_session(&browser.client_id, "Browser", &secret).await.is_err());
    let secret = rt.offer_session_with_audio(true).await.unwrap();
    browser.auth_token = rt.redeem_session(&browser.client_id, "Browser", &secret)
        .await.unwrap().auth_token.unwrap();
    assert!(allowed(browser.clone()).await);
    assert!(!allowed(desktop_hello("iroh:paired")).await);
    assert!(!allowed(desktop_hello(&browser.client_id)).await);
    let silent = rt.offer_session().await.unwrap();
    assert!(allowed(browser.clone()).await, "offering does not replace the visitor");
    let mut replacement = browser.clone();
    replacement.auth_token = rt.redeem_session(&browser.client_id, "Browser", &silent)
        .await.unwrap().auth_token.unwrap();
    assert!(!allowed(browser).await);
    assert!(!allowed(replacement.clone()).await);
    let unused = rt.offer_session_with_audio(true).await.unwrap();
    assert!(!allowed(replacement).await);
    let mut other = desktop_hello("iroh:other");
    other.auth_token = rt.redeem_session(&other.client_id, "Other", &unused)
        .await.unwrap().auth_token.unwrap();
    assert!(allowed(other.clone()).await);
    rt.end_session(None).await;
    assert!(!allowed(other).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python GI, GStreamer test sources and FFmpeg libx264"]
async fn browser_audio_starts_on_request_and_stops_with_the_share() {
    let (_dir, mut rt) = fixture("iroh:paired");
    let mut sharing = Sharing::new(None);
    sharing.ask = |_| fake_kde_json(r#"{"identity":"registered","allowed":true}"#);
    sharing.helper = || {
        let mut cmd = helper();
        cmd.env_clear().env("PATH", "/usr/bin").arg("synthetic");
        cmd
    };
    sharing.accept_synthetic_input = true;
    rt.system_sharing = Some(sharing.into());
    let rt = Arc::new(rt);
    let sharing = rt.system_sharing.as_ref().unwrap();
    let mut browser = desktop_hello("iroh:browser");
    let key = rt.offer_session_with_audio(true).await.unwrap();
    browser.auth_token = rt.redeem_session(&browser.client_id, "Browser", &key)
        .await.unwrap().auth_token.unwrap();
    let mut paired = desktop_hello("iroh:paired");
    paired.capabilities.audio_stream = true;
    for hello in [&paired, &browser] {
        let portal = sharing.request(&rt, hello).await.unwrap();
        assert!(portal.live() && !portal.audio);
        assert!(AudioStreamProvider::start_stream(&*portal, Default::default(), mpsc::channel(4).0).is_err());
        rt.end_linux_share(None);
    }
    browser.capabilities.audio_stream = true;
    for disconnect in [true, false] {
        let portal = sharing.request(&rt, &browser).await.unwrap();
        assert!(portal.audio && !rt.status().await.portal_audio_active);
        let (tx, mut rx) = mpsc::channel(16);
        let producer = AudioStreamProvider::start_stream(&*portal, Default::default(), tx).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(matches!(rx.recv().await, Some(AudioPipelineEvent::Started { codec: AudioCodec::Opus, .. })));
            assert!(matches!(rx.recv().await, Some(AudioPipelineEvent::Frame(f)) if !f.payload.is_empty()));
        }).await.unwrap();
        assert!(rt.status().await.portal_audio_active);
        if disconnect {
            producer.stop();
            assert!(portal.live() && !rt.status().await.portal_audio_active);
            let (tx, mut rx) = mpsc::channel(16);
            let _resumed = AudioStreamProvider::start_stream(&*portal, Default::default(), tx).unwrap();
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap(),
                Some(AudioPipelineEvent::Started { .. })
            ));
            rt.end_linux_share(None);
        } else {
            rt.end_session(None).await;
        }
        assert!(!portal.live());
        assert!(!rt.status().await.portal_audio_active);
    }
    assert!(sharing.request(&rt, &browser).await.is_err());
}

#[tokio::test]
async fn missing_audio_dependencies_leave_the_browser_desktop_available() {
    let (_dir, mut rt) = fixture("iroh:paired");
    let mut sharing = Sharing::new(None);
    sharing.ask = |_| fake_kde_json(r#"{"identity":"registered","allowed":true}"#);
    sharing.helper = || {
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.args(["-I", "-c", r#"
import struct, sys
audio = 'audio' in sys.argv
body = b'preflight' if audio else b'[320,200,320,200,true]'
sys.stdout.buffer.write(struct.pack('!cII', b'E' if audio else b'H', 0, len(body)) + body)
sys.stdout.buffer.flush()
sys.stdin.buffer.read()
"#]);
        cmd
    };
    rt.system_sharing = Some(sharing.into());
    let rt = Arc::new(rt);
    let mut browser = desktop_hello("iroh:browser");
    browser.capabilities.audio_stream = true;
    let key = rt.offer_session_with_audio(true).await.unwrap();
    browser.auth_token = rt.redeem_session(&browser.client_id, "Browser", &key)
        .await.unwrap().auth_token.unwrap();
    let portal = rt.system_sharing.as_ref().unwrap().request(&rt, &browser).await.unwrap();
    assert!(portal.live() && portal.input && !portal.audio);
    rt.end_session(None).await;
    assert!(!portal.live());
}
