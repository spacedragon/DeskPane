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

#[test]
fn an_unsupported_session_is_named() {
    use SharingUnavailable::*;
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
            "{desktop} {wayland} {session} {gamescope}"
        );
    }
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
        desktop_share: Default::default(),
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
    // The second connection does not ask for the desktop.
    let steps = [(0, true, true), (0, false, false), (0, true, true)];
    tokio::time::timeout(Duration::from_secs(40), on_demand_roundtrip(false, &steps))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Python GI, GStreamer test sources and FFmpeg libx264"]
async fn granted_devices_take_turns() {
    // The second device is refused until it has a grant.
    let steps = [
        (0, true, true),
        (1, true, false),
        (1, true, true),
        (0, true, true),
    ];
    tokio::time::timeout(Duration::from_secs(50), on_demand_roundtrip(true, &steps))
        .await
        .unwrap();
}

// One explicit request per connection, each with its own helper. The first
// picture must arrive intact and the same chain must continue after it.
// Every step names the device, whether it asks for the desktop and gets it.
async fn on_demand_roundtrip(by_grant: bool, steps: &[(usize, bool, bool)]) {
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
    let clients = [
        endpoint().bind().await.unwrap(),
        endpoint().bind().await.unwrap(),
    ];
    let ids = clients.each_ref().map(|client| device_id(client.id()));
    let (_dir, mut rt) = fixture(&ids[0]);
    let state = rt.state.get_mut();
    state.paired_clients.push(PairedClient {
        client_id: ids[1].clone(),
        ..state.paired_clients[0].clone()
    });
    rt.store.save_state(rt.state.get_mut()).unwrap();
    deskpane_iroh::load_secret(&rt.store.dir().join("host_iroh.key")).unwrap();
    let mut policy = if by_grant {
        OnDemand::for_granted(&rt.store).unwrap()
    } else {
        OnDemand::new(&rt.store, rt.state.get_mut(), &ids[0], false, false).unwrap()
    };
    policy.helper = || {
        let mut cmd = helper();
        // GStreamer keeps generated code in a file there. Without them it uses
        // /tmp and crashes if the user has no space left in it.
        cmd.env_clear()
            .env("HOME", std::env::temp_dir())
            .env("XDG_RUNTIME_DIR", std::env::temp_dir())
            .env("PATH", "/usr/bin")
            .arg("synthetic");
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
    for &(device, explicit, served) in steps {
        let (client, id) = (&clients[device], &ids[device]);
        if by_grant && served {
            assert!(rt.set_desktop_view_enabled(id, true).await.unwrap());
        }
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
        if !served {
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
    for client in clients {
        client.close().await;
    }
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

/// Runs twice with the same home, see the script. The dialog of KDE is real but
/// nobody answers it, so a request that needs it does not come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "only through scripts/test-linux-consent.sh"]
async fn isolated_kde_consent() {
    let phase = std::env::var("DESKPANE_ISOLATED_CONSENT").unwrap();
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let first = phase == "first";
    let id = "iroh:consent";
    let store = || HostStore::new(home.join("state")).unwrap();
    if first {
        let (_dir, mut rt) = fixture(id);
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
        let mut policy = OnDemand::for_granted(&rt.store).unwrap();
        policy.kde = always::command;
        rt.on_demand = Some(policy);
        rt
    };
    let hello = Hello {
        client_id: id.into(),
        client_name: "fixture".into(),
        auth_token: "fixture-token".into(),
        session: Some(deskpane_protocol::SessionRequest::Desktop),
        capabilities: Capabilities {
            video_stream: true,
            ..Default::default()
        },
    };
    // Whether the desktop opens without a question.
    let opens = |rt: HostRuntime| {
        let hello = &hello;
        async move {
            let policy = rt.on_demand.as_ref().unwrap();
            let request = policy.request(&rt, hello);
            let result = tokio::time::timeout(Duration::from_secs(6), request).await;
            let share = match result {
                Err(_) => return false,
                Ok(share) => share.unwrap(),
            };
            assert!(share.input && share.live());
            assert_eq!(share.size, (1280, 800));
            policy.stop(None);
            // The portal still ends the session for a moment.
            tokio::time::sleep(Duration::from_millis(500)).await;
            true
        }
    };
    let consent = || std::fs::read_dir(home.join("state/portal")).unwrap().count();
    if first {
        assert!(host().set_desktop_input_enabled(id, true).await.unwrap());
        assert!(!opens(host()).await, "opened without any consent");
        host().set_portal_always(true).await.unwrap();
        for _ in 0..3 {
            assert!(opens(host()).await, "asked again after a reconnect");
        }
        // The saved consent alone is enough as well, and survives an attempt
        // that fails before the portal has seen it.
        let rt = host();
        let policy = rt.on_demand.as_ref().unwrap();
        assert_eq!(policy.ask_kde("deny").await.unwrap().always, Some(false));
        assert_eq!(consent(), 1);
        let mut broken = host_with(rt, || Command::new("/nonexistent"));
        assert!(broken.on_demand.as_ref().unwrap().request(&broken, &hello).await.is_err());
        broken.on_demand.as_mut().unwrap().helper = helper;
        assert!(opens(broken).await, "restored consent was not accepted");
        host().set_portal_always(true).await.unwrap();
        return;
    }
    // Each way on its own, first the consent that was saved before the restart.
    let kde = async |action| {
        let rt = host();
        let answer = rt.on_demand.as_ref().unwrap().ask_kde(action).await;
        answer.unwrap().always
    };
    assert_eq!(kde("status").await, Some(true));
    assert_eq!(kde("deny").await, Some(false));
    assert!(opens(host()).await, "saved consent was lost in the restart");
    assert_eq!(kde("allow").await, Some(true));
    for entry in std::fs::read_dir(home.join("state/portal")).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert!(opens(host()).await, "asked despite the permission of KDE");
    // Only the grant of the device decides who may use it.
    assert!(host().set_desktop_view_enabled(id, false).await.unwrap());
    let rt = host();
    assert!(rt.on_demand.as_ref().unwrap().request(&rt, &hello).await.is_err());
    drop(rt);
    assert!(host().set_desktop_input_enabled(id, true).await.unwrap());
    assert!(opens(host()).await);
    host().set_portal_always(false).await.unwrap();
    assert_eq!(consent(), 0);
    assert!(!opens(host()).await, "opened after the consent was withdrawn");
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), broken);
}

fn host_with(mut rt: HostRuntime, helper: fn() -> Command) -> HostRuntime {
    rt.on_demand.as_mut().unwrap().helper = helper;
    rt
}
