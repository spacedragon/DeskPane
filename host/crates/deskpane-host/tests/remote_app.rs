//! End-to-end tests for remote single-application sessions (P3):
//! catalog listing & frame-size boundary, safe launch by opaque app_id,
//! simultaneous launch + attach, multi-window same-process isolation,
//! owned dialog attach guard, halo composite geometry, occlusion/focus/pointer
//! accuracy, unheld release & pointerless wheel guards, refused/protected video
//! input gating, live QUIC audio with PCM->Opus fallback & immediate stop on
//! shared process, shared desktop/app exclusive control, fragmented frame reads,
//! disconnect vs confirmed quit, manual takeover, and revocation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deskpane_host::audio_stream::{AudioStreamProducerHandle, AudioStreamProvider};
use deskpane_host::config::{HostState, HostStore, PairedClient};
use deskpane_host::desktop::mock::{MockDesktopBackend, RecordedInput};
use deskpane_host::desktop::DesktopBackend;
use deskpane_host::remote_app::{
    handle_remote_app_session, MockRemoteAppBackend, RemoteAppBackend, WindowNode,
};
use deskpane_host::session::{handle_connection, HostRuntime};
use deskpane_host::video_stream::{VideoSink, VideoStreamProducerHandle, VideoStreamProvider};
use deskpane_iroh::{
    iroh::endpoint::presets, media_transport_config, read_media_datagram, Endpoint, RelayMode,
    ALPN_V2,
};
use deskpane_media_win::{
    AudioCaptureConfig, AudioPipelineEvent, EncodedAudioFrame, EncodedVideoFrame, EncoderTier,
    StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::{
    encode_frame, read_message, write_message, AudioCaptureMode, AudioCodec, AudioStreamState,
    Capabilities, CaptureTarget, ControlState, DisplayInfo, ErrorCode, Hello, InputEvent,
    InputEventMessage, InputTarget, KeyCode, MediaDatagramHeader, MessageBody, MouseButton, Ping,
    RemoteAppAudioIsolation, RemoteAppEntry, RemoteAppFocus, RemoteAppLifecycleState,
    RemoteAppMove, RemoteAppQuit, RemoteAppResize, RemoteAppTarget, RemoteWindowRect,
    SessionRequest, StartAudioStream, StartStream, VideoCodec, VideoStreamState, VirtualPoint,
    WireMessage, MAX_FRAME_BYTES, MEDIA_HEADER_LEN,
};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

fn make_runtime() -> (Arc<HostRuntime>, Arc<MockRemoteAppBackend>, Arc<MockDesktopBackend>) {
    make_runtime_with_media(None, None)
}

fn make_runtime_with_media(
    video: Option<Arc<dyn VideoStreamProvider>>,
    audio: Option<Arc<dyn AudioStreamProvider>>,
) -> (Arc<HostRuntime>, Arc<MockRemoteAppBackend>, Arc<MockDesktopBackend>) {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac-a".into(),
        client_name: "Mac A".into(),
        auth_token: "tok-a".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: true,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac-b".into(),
        client_name: "Mac B".into(),
        auth_token: "tok-b".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: true,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::Browser,
        client_id: "browser-1".into(),
        client_name: "Browser".into(),
        auth_token: "tok-browser".into(),
        clipboard_enabled: false,
        terminal_enabled: false,
        file_transfer_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();

    let desktop = Arc::new(MockDesktopBackend::default());
    let mock_apps = Arc::new(MockRemoteAppBackend::with_sample_apps());
    let mut rt = HostRuntime::new(store, state, desktop.clone(), None);
    rt.remote_app_backend = mock_apps.clone();
    rt.video_stream_provider = video;
    rt.audio_stream_provider = audio;
    std::mem::forget(dir);
    (Arc::new(rt), mock_apps, desktop)
}

fn spawn_session(runtime: Arc<HostRuntime>) -> DuplexStream {
    let (client, server) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        handle_connection(server, runtime).await;
    });
    client
}

fn app_hello_struct(client_id: &str, token: &str, session: SessionRequest) -> Hello {
    Hello {
        client_id: client_id.into(),
        client_name: client_id.into(),
        auth_token: token.into(),
        capabilities: Capabilities {
            keyboard: true,
            mouse_absolute: true,
            video_stream: true,
            audio_stream: true,
            pcm_s16le: true,
            remote_apps: true,
            remote_app_audio: true,
            diagnostic_ids: true,
            control_state: true,
            ..Default::default()
        },
        session: Some(session),
    }
}

fn app_hello(client_id: &str, token: &str, session: SessionRequest) -> WireMessage {
    WireMessage::v1(MessageBody::Hello(app_hello_struct(client_id, token, session)))
}

fn desktop_hello(client_id: &str, token: &str) -> WireMessage {
    WireMessage::v1(MessageBody::Hello(Hello {
        client_id: client_id.into(),
        client_name: client_id.into(),
        auth_token: token.into(),
        capabilities: Capabilities {
            keyboard: true,
            mouse_absolute: true,
            diagnostic_ids: true,
            control_state: true,
            ..Default::default()
        },
        session: None,
    }))
}

async fn recv(stream: &mut DuplexStream) -> MessageBody {
    timeout(Duration::from_secs(3), read_message(stream))
        .await
        .expect("timed out reading message")
        .expect("frame error")
        .expect("unexpected EOF")
        .body
}

async fn loopback_iroh_pair() -> (
    Endpoint,
    Endpoint,
    deskpane_iroh::Connection,
    deskpane_iroh::Connection,
) {
    let make_ep = || {
        Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .alpns(vec![ALPN_V2.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
    };
    let a = make_ep().bind().await.unwrap();
    let b = make_ep().bind().await.unwrap();
    let (host_conn, client_conn) = tokio::join!(a.connect(b.addr(), ALPN_V2), async {
        b.accept().await.unwrap().await.unwrap()
    });
    (a, b, host_conn.unwrap(), client_conn)
}

#[tokio::test]
async fn catalog_lists_authorized_apps_and_rejects_browser_clients() {
    let (rt, _, _) = make_runtime();

    // Paired browser must NOT access AppCatalog.
    let mut browser = spawn_session(rt.clone());
    write_message(
        &mut browser,
        &app_hello("browser-1", "tok-browser", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();
    let reply = recv(&mut browser).await;
    assert!(matches!(
        reply,
        MessageBody::Error(e) if e.code == ErrorCode::Unauthorized
    ));

    // Paired app receives initial catalog + windows and can refresh via ListRemoteApps.
    let mut client = spawn_session(rt.clone());
    write_message(
        &mut client,
        &app_hello("mac-a", "tok-a", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(welcome) = recv(&mut client).await else {
        panic!("expected Welcome");
    };
    let catalog = welcome.app_catalog.expect("app_catalog present");
    assert!(catalog.apps.iter().any(|a| a.app_id == "app:notepad"));
    assert!(catalog.apps.iter().any(|a| a.app_id == "app:calculator"));
    assert_eq!(catalog.windows.len(), 1);
    assert_eq!(catalog.windows[0].window_id, "win:00001000:4100:1");

    write_message(&mut client, &WireMessage::v1(MessageBody::ListRemoteApps))
        .await
        .unwrap();
    let MessageBody::RemoteAppsList(list) = recv(&mut client).await else {
        panic!("expected RemoteAppsList");
    };
    assert_eq!(list.apps.len(), catalog.apps.len());
    assert_eq!(list.windows.len(), 1);
}

#[tokio::test]
async fn remote_app_snapshots_skip_minimized_protected_elevated_and_enforce_concurrency() {
    use deskpane_host::remote_app::WindowNode;
    use deskpane_protocol::{RemoteAppSnapshotRequest, RemoteWindowRect};

    let (rt, mock_apps, _) = make_runtime();
    let base_node = |hwnd: u64, pid: u32, title: &str| WindowNode {
        hwnd,
        pid,
        thread_id: 1,
        owner_hwnd: 0,
        root_owner_hwnd: 0,
        class_name: "TestWin".into(),
        is_popup: false,
        is_tool_window: false,
        is_app_window: true,
        is_visible: true,
        is_minimized: false,
        is_cloaked: false,
        is_elevated: false,
        is_protected: false,
        rect: RemoteWindowRect {
            x: 100,
            y: 100,
            width: 800,
            height: 500,
        },
        title: title.into(),
        app_name: title.into(),
        dpi_scale: 1.0,
    };

    let min_id = mock_apps.add_window(
        WindowNode {
            is_minimized: true,
            ..base_node(0x1100, 4101, "MinimizedApp")
        },
        Some("app:calculator".into()),
    );
    let prot_id = mock_apps.add_window(
        WindowNode {
            is_protected: true,
            ..base_node(0x1200, 4102, "ProtectedApp")
        },
        None,
    );
    let elev_id = mock_apps.add_window(
        WindowNode {
            is_elevated: true,
            ..base_node(0x1300, 4103, "ElevatedApp")
        },
        None,
    );

    let mut client = spawn_session(rt.clone());
    write_message(
        &mut client,
        &app_hello("mac-a", "tok-a", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(welcome) = recv(&mut client).await else {
        panic!("expected Welcome");
    };
    assert!(welcome.capabilities.remote_app_snapshots);

    // Request normal, duplicate, minimized, protected, and elevated windows.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
            RemoteAppSnapshotRequest {
                window_ids: vec![
                    "win:00001000:4100:1".into(),
                    "win:00001000:4100:1".into(), // deduplicated
                    min_id.clone(),
                    prot_id.clone(),
                    elev_id.clone(),
                ],
            },
        )),
    )
    .await
    .unwrap();

    let mut got = std::collections::HashMap::new();
    loop {
        match recv(&mut client).await {
            MessageBody::RemoteAppSnapshot(snap) => {
                assert!(
                    got.insert(snap.window_id.clone(), snap.image).is_none(),
                    "duplicate window_id must be deduplicated"
                );
            }
            MessageBody::RemoteAppSnapshotsDone => break,
            other => panic!("unexpected snapshot reply: {other:?}"),
        }
    }
    assert_eq!(got.len(), 4);
    assert!(got["win:00001000:4100:1"].is_some(), "normal window should have snapshot");
    assert!(got[&min_id].is_none(), "minimized window must have no snapshot");
    assert!(got[&prot_id].is_none(), "protected window must have no snapshot");
    assert!(got[&elev_id].is_none(), "elevated window must have no snapshot");

    // Holding the single snapshot concurrency permit causes a second request to
    // return a non-fatal SnapshotUnavailable error rather than piling up captures.
    let held_permit = rt.remote_apps.snapshot_semaphore().acquire_owned().await.unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
            RemoteAppSnapshotRequest {
                window_ids: vec!["win:00001000:4100:1".into()],
            },
        )),
    )
    .await
    .unwrap();
    match recv(&mut client).await {
        MessageBody::Error(err) => {
            assert_eq!(err.code, ErrorCode::SnapshotUnavailable);
            assert!(!err.fatal);
        }
        other => panic!("expected non-fatal SnapshotUnavailable when busy, got {other:?}"),
    }
    drop(held_permit);

    // Revoking the paired client immediately ends the open catalog session and
    // blocks any new catalog/snapshot connection.
    rt.revoke_client("mac-a").await.unwrap();
    let mut after_revoke = spawn_session(rt.clone());
    write_message(
        &mut after_revoke,
        &app_hello("mac-a", "tok-a", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();
    match recv(&mut after_revoke).await {
        MessageBody::Error(err) => {
            assert_eq!(err.code, ErrorCode::Unauthorized);
            assert!(err.fatal);
        }
        other => panic!("expected fatal Unauthorized after revoke, got {other:?}"),
    }
}

#[tokio::test]
async fn hung_window_snapshot_keeps_permit_skips_reentry_and_allows_other_windows() {
    use deskpane_host::remote_app::WindowNode;
    use deskpane_protocol::{RemoteAppSnapshotRequest, RemoteWindowRect};
    use std::sync::{Arc, Condvar, Mutex};

    let (rt, mock_apps, _) = make_runtime();
    let make_node = |hwnd: u64, pid: u32, title: &str| WindowNode {
        hwnd,
        pid,
        thread_id: 1,
        owner_hwnd: 0,
        root_owner_hwnd: 0,
        class_name: "TestWin".into(),
        is_popup: false,
        is_tool_window: false,
        is_app_window: true,
        is_visible: true,
        is_minimized: false,
        is_cloaked: false,
        is_elevated: false,
        is_protected: false,
        rect: RemoteWindowRect {
            x: 100,
            y: 100,
            width: 800,
            height: 500,
        },
        title: title.into(),
        app_name: title.into(),
        dpi_scale: 1.0,
    };

    let hung1 = mock_apps.add_window(make_node(0x2100, 5101, "HungOne"), None);
    let hung2 = mock_apps.add_window(make_node(0x2200, 5102, "HungTwo"), None);
    let healthy = mock_apps.add_window(make_node(0x2300, 5103, "HealthyApp"), None);

    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_hook = release.clone();
    let hung1_match = hung1.clone();
    let hung2_match = hung2.clone();
    *mock_apps.on_snapshot.lock().unwrap() = Some(Arc::new(move |wid: &str| {
        if wid == hung1_match || wid == hung2_match {
            let (lock, cv) = &*release_hook;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cv.wait(released).unwrap();
            }
        }
    }));

    let mut client = spawn_session(rt.clone());
    write_message(
        &mut client,
        &app_hello("mac-a", "tok-a", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();
    assert!(matches!(recv(&mut client).await, MessageBody::Welcome(_)));

    // 1. One hung window times out with `None`, yet the healthy window in the same batch succeeds.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
            RemoteAppSnapshotRequest {
                window_ids: vec![hung1.clone(), healthy.clone()],
            },
        )),
    )
    .await
    .unwrap();
    let mut got = std::collections::HashMap::new();
    loop {
        match recv(&mut client).await {
            MessageBody::RemoteAppSnapshot(snap) => {
                got.insert(snap.window_id, snap.image);
            }
            MessageBody::RemoteAppSnapshotsDone => break,
            other => panic!("unexpected reply: {other:?}"),
        }
    }
    assert!(got[&hung1].is_none(), "hung window must time out cleanly");
    assert!(
        got[&healthy].is_some(),
        "healthy window must still get snapshot while one window is hung"
    );
    assert!(rt.remote_apps.is_snapshot_window_in_flight(&hung1));
    assert_eq!(rt.remote_apps.snapshot_worker_semaphore().available_permits(), 1);

    // 2. Repeated refresh skips the already-stuck window without spawning another blocking call.
    mock_apps.state.lock().unwrap().snapshot_calls.clear();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
            RemoteAppSnapshotRequest {
                window_ids: vec![hung1.clone(), healthy.clone()],
            },
        )),
    )
    .await
    .unwrap();
    got.clear();
    loop {
        match recv(&mut client).await {
            MessageBody::RemoteAppSnapshot(snap) => {
                got.insert(snap.window_id, snap.image);
            }
            MessageBody::RemoteAppSnapshotsDone => break,
            other => panic!("unexpected reply: {other:?}"),
        }
    }
    assert!(got[&hung1].is_none());
    assert!(got[&healthy].is_some());
    assert_eq!(
        mock_apps.state.lock().unwrap().snapshot_calls,
        vec![healthy.clone()],
        "stuck window must not be re-entered while its blocking call is still hung"
    );

    // 3. A second distinct hung window fills the bounded worker cap (2), preventing a 3rd
    //    blocking thread from spawning while both permits are occupied.
    mock_apps.state.lock().unwrap().snapshot_calls.clear();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
            RemoteAppSnapshotRequest {
                window_ids: vec![hung2.clone(), healthy.clone()],
            },
        )),
    )
    .await
    .unwrap();
    got.clear();
    loop {
        match recv(&mut client).await {
            MessageBody::RemoteAppSnapshot(snap) => {
                got.insert(snap.window_id, snap.image);
            }
            MessageBody::RemoteAppSnapshotsDone => break,
            other => panic!("unexpected reply: {other:?}"),
        }
    }
    assert!(got[&hung2].is_none());
    assert!(
        got[&healthy].is_none(),
        "once all bounded worker permits are held by stuck captures, no extra thread is spawned"
    );
    assert_eq!(rt.remote_apps.snapshot_worker_semaphore().available_permits(), 0);
    assert_eq!(mock_apps.state.lock().unwrap().snapshot_calls, vec![hung2.clone()]);

    // 4. Unblock the stuck threads -> permits and stuck markers clean up automatically.
    {
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while rt.remote_apps.snapshot_worker_semaphore().available_permits() < 2
        || rt.remote_apps.is_snapshot_window_in_flight(&hung1)
        || rt.remote_apps.is_snapshot_window_in_flight(&hung2)
    {
        assert!(tokio::time::Instant::now() < deadline, "permits did not clean up");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // 5. After unblock, previously hung windows capture cleanly again on the next refresh.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::CaptureRemoteAppSnapshots(
            RemoteAppSnapshotRequest {
                window_ids: vec![hung1.clone()],
            },
        )),
    )
    .await
    .unwrap();
    got.clear();
    loop {
        match recv(&mut client).await {
            MessageBody::RemoteAppSnapshot(snap) => {
                got.insert(snap.window_id, snap.image);
            }
            MessageBody::RemoteAppSnapshotsDone => break,
            other => panic!("unexpected reply: {other:?}"),
        }
    }
    assert!(
        got[&hung1].is_some(),
        "recovered window must capture cleanly once its worker guard drops"
    );
}

#[tokio::test]
async fn snapshot_worker_guard_drop_at_timeout_race_never_leaks_in_flight_marker() {
    use deskpane_host::remote_app::registry::{REMOTE_APP_MAX_SNAPSHOT_WORKERS, RemoteAppRegistry};

    let registry = RemoteAppRegistry::new();
    let wid = "win:00003000:6000:1".to_string();

    // 1. Registering the guard marks the window in-flight immediately (before spawning),
    //    and a concurrent duplicate registration is rejected while releasing its permit.
    let p1 = registry
        .snapshot_worker_semaphore()
        .acquire_owned()
        .await
        .unwrap();
    let guard = registry
        .try_begin_snapshot_worker(p1, wid.clone())
        .expect("first registration must succeed");
    assert!(registry.is_snapshot_window_in_flight(&wid));
    assert_eq!(
        registry.snapshot_worker_semaphore().available_permits(),
        REMOTE_APP_MAX_SNAPSHOT_WORKERS - 1
    );

    let p2 = registry
        .snapshot_worker_semaphore()
        .acquire_owned()
        .await
        .unwrap();
    assert!(
        registry.try_begin_snapshot_worker(p2, wid.clone()).is_none(),
        "duplicate registration for an in-flight window must be rejected"
    );
    assert_eq!(
        registry.snapshot_worker_semaphore().available_permits(),
        REMOTE_APP_MAX_SNAPSHOT_WORKERS - 1,
        "rejected registration must release its permit immediately"
    );

    // 2. Simulate the blocking task finishing right at the timeout boundary:
    //    the timeout expires just as the blocking task drops its guard.
    //    Because registration is strictly tied to guard creation/Drop (no post-timeout
    //    mark call), the window is immediately clear for subsequent snapshots.
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::task::spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(40));
        drop(guard);
        let _ = done_tx.send(());
    });
    let timed_out = tokio::time::timeout(Duration::from_millis(15), handle)
        .await
        .is_err();
    assert!(timed_out, "caller observed timeout while blocking task was running");
    done_rx.await.unwrap();

    assert!(
        !registry.is_snapshot_window_in_flight(&wid),
        "dropping guard after timeout must leave zero stale in-flight marker"
    );
    assert_eq!(
        registry.snapshot_worker_semaphore().available_permits(),
        REMOTE_APP_MAX_SNAPSHOT_WORKERS
    );

    // 3. Subsequent capture for the same window can begin immediately.
    let p3 = registry
        .snapshot_worker_semaphore()
        .acquire_owned()
        .await
        .unwrap();
    let next_guard = registry
        .try_begin_snapshot_worker(p3, wid.clone())
        .expect("window must be immediately re-capturable after guard drop");
    drop(next_guard);
    assert!(!registry.is_snapshot_window_in_flight(&wid));
}

#[tokio::test]
async fn catalog_512_long_entries_fit_within_max_frame_bytes_without_eof() {
    let (rt, mock_apps, _) = make_runtime();
    {
        let mut st = mock_apps.state.lock().unwrap();
        st.catalog.clear();
        let long_name = "A".repeat(180);
        for i in 0..512u32 {
            st.catalog.push(RemoteAppEntry {
                app_id: format!("app:{i:032x}"),
                name: long_name.clone(),
                publisher: Some("Publisher Inc".into()),
                category: Some("Productivity".into()),
                launchable: true,
            });
        }
    }

    let mut client = spawn_session(rt.clone());
    write_message(
        &mut client,
        &app_hello("mac-a", "tok-a", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();

    let MessageBody::Welcome(welcome) = recv(&mut client).await else {
        panic!("expected Welcome instead of EOF on 512-entry catalog");
    };
    let cat = welcome.app_catalog.as_ref().expect("app_catalog present");
    assert!(!cat.apps.is_empty());
    assert!(cat.apps.len() < 512, "oversize catalog must be trimmed to frame budget");
    assert_eq!(cat.windows.len(), 1, "running windows must be preserved");
    let frame = encode_frame(&WireMessage::v1(MessageBody::Welcome(welcome))).unwrap();
    assert!(frame.len() - 4 <= MAX_FRAME_BYTES);

    // Refresh via ListRemoteApps must also fit within MAX_FRAME_BYTES cleanly.
    write_message(&mut client, &WireMessage::v1(MessageBody::ListRemoteApps))
        .await
        .unwrap();
    let MessageBody::RemoteAppsList(list) = recv(&mut client).await else {
        panic!("expected RemoteAppsList");
    };
    assert!(!list.apps.is_empty());
    assert_eq!(list.windows.len(), 1);
    let list_frame = encode_frame(&WireMessage::v1(MessageBody::RemoteAppsList(list))).unwrap();
    assert!(list_frame.len() - 4 <= MAX_FRAME_BYTES);

    // Session stays healthy for subsequent Ping/Pong.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 1,
            sent_at_ms: 10,
        })),
    )
    .await
    .unwrap();
    assert!(matches!(recv(&mut client).await, MessageBody::Pong(p) if p.seq == 1));
}

#[tokio::test]
async fn simultaneous_launch_and_attach_disconnect_keeps_app_and_quit_requires_confirm() {
    let (rt, mock_apps, _) = make_runtime();

    // Session 1: Launch a new authorized Calculator instance by opaque app_id.
    let mut launched = spawn_session(rt.clone());
    write_message(
        &mut launched,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Launch {
                    app_id: "app:calculator".into(),
                },
                stream_id: Some(11),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w1) = recv(&mut launched).await else {
        panic!("expected Welcome for launched app");
    };
    let app1 = w1.remote_app.expect("remote_app welcome");
    assert_eq!(app1.stream_id, 11);
    assert_eq!(app1.window.app_name, "Calculator");
    assert!(!app1.read_only);
    assert!(!w1.capabilities.clipboard_text);
    assert!(!w1.capabilities.gamepad);
    assert!(!w1.capabilities.virtual_display);
    assert!(app1
        .disabled_features
        .iter()
        .any(|f| f == "deskpane:app_disabled_clipboard"));

    // Session 2: Simultaneously attach the already-running Notepad window on its own connection.
    let mut attached = spawn_session(rt.clone());
    write_message(
        &mut attached,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(12),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w2) = recv(&mut attached).await else {
        panic!("expected Welcome for attached app");
    };
    let app2 = w2.remote_app.expect("remote_app welcome 2");
    assert_eq!(app2.stream_id, 12);
    assert_eq!(app2.window.title, "Existing Document - Notepad");
    assert!(!app2.read_only);
    assert_eq!(rt.remote_apps.active_app_count(), 2);

    // Resize & move the attached window cleanly.
    write_message(
        &mut attached,
        &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
            stream_id: 12,
            width: 1280,
            height: 760,
        })),
    )
    .await
    .unwrap();
    let MessageBody::RemoteAppState(state_resize) = recv(&mut attached).await else {
        panic!("expected RemoteAppState after resize");
    };
    assert_eq!(state_resize.window.as_ref().unwrap().width, 1280);
    assert_eq!(state_resize.window.as_ref().unwrap().height, 760);

    write_message(
        &mut attached,
        &WireMessage::v1(MessageBody::RemoteAppMove(RemoteAppMove {
            stream_id: 12,
            x: 240,
            y: 180,
        })),
    )
    .await
    .unwrap();
    let MessageBody::RemoteAppState(state_move) = recv(&mut attached).await else {
        panic!("expected RemoteAppState after move");
    };
    assert_eq!(state_move.window.as_ref().unwrap().x, 240);
    assert_eq!(state_move.window.as_ref().unwrap().y, 180);

    // Disconnect session 1 -> Calculator MUST remain running on the Host, and session 2 stays live!
    drop(launched);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(rt.remote_apps.active_app_count(), 1);
    assert!(
        mock_apps.inspect_window(&app1.window.window_id).is_some(),
        "disconnect must keep the remote application running"
    );

    // Unconfirmed quit MUST be refused.
    write_message(
        &mut attached,
        &WireMessage::v1(MessageBody::RemoteAppQuit(RemoteAppQuit {
            stream_id: 12,
            confirm: false,
        })),
    )
    .await
    .unwrap();
    let MessageBody::RemoteAppQuitResult(res) = recv(&mut attached).await else {
        panic!("expected RemoteAppQuitResult");
    };
    assert!(!res.accepted);
    assert_eq!(res.reason.as_deref(), Some("deskpane:app_quit_unconfirmed"));
    assert!(mock_apps.inspect_window(&app2.window.window_id).is_some());

    // Confirmed quit with unsaved-work prompt keeps window open (`closed: false`).
    mock_apps
        .state
        .lock()
        .unwrap()
        .quit_prompts_save
        .insert(app2.window.window_id.clone(), true);
    write_message(
        &mut attached,
        &WireMessage::v1(MessageBody::RemoteAppQuit(RemoteAppQuit {
            stream_id: 12,
            confirm: true,
        })),
    )
    .await
    .unwrap();
    let MessageBody::RemoteAppQuitResult(res_save) = recv(&mut attached).await else {
        panic!("expected RemoteAppQuitResult");
    };
    assert!(res_save.accepted);
    assert!(!res_save.closed);

    // Confirmed quit without save prompt closes window cleanly.
    mock_apps
        .state
        .lock()
        .unwrap()
        .quit_prompts_save
        .insert(app2.window.window_id.clone(), false);
    write_message(
        &mut attached,
        &WireMessage::v1(MessageBody::RemoteAppQuit(RemoteAppQuit {
            stream_id: 12,
            confirm: true,
        })),
    )
    .await
    .unwrap();
    let MessageBody::RemoteAppQuitResult(res_closed) = recv(&mut attached).await else {
        panic!("expected RemoteAppQuitResult");
    };
    assert!(res_closed.accepted && res_closed.closed);
    assert!(mock_apps.inspect_window(&app2.window.window_id).is_none());
}

#[tokio::test]
async fn restore_notifies_the_client_even_if_the_window_geometry_is_unchanged() {
    let (rt, apps, _) = make_runtime();
    let mut stream = spawn_session(rt);
    write_message(&mut stream, &app_hello("mac-a", "tok-a", SessionRequest::RemoteApp {
        target: RemoteAppTarget::Attach { window_id: "win:00001000:4100:1".into() },
        stream_id: Some(23),
    })).await.unwrap();
    assert!(matches!(recv(&mut stream).await, MessageBody::Welcome(_)));
    apps.state.lock().unwrap().nodes[0].is_minimized = true;
    while !matches!(recv(&mut stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Minimized) {}
    write_message(&mut stream, &WireMessage::v1(MessageBody::RemoteAppFocus(
        RemoteAppFocus { stream_id: 23, restore: true },
    ))).await.unwrap();
    while !matches!(recv(&mut stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Active && s.stream_id == 23
            && s.window.as_ref().is_some_and(|w| !w.minimized)) {}
}

#[tokio::test]
async fn owned_dialog_cannot_be_directly_attached_even_with_fabricated_window_id() {
    let (rt, mock_apps, _) = make_runtime();
    let dialog_id = mock_apps.add_window(
        WindowNode {
            hwnd: 0x1055,
            pid: 4100,
            thread_id: 100,
            owner_hwnd: 0x1000,
            root_owner_hwnd: 0x1000,
            class_name: "#32770".into(),
            is_popup: true,
            is_tool_window: false,
            is_app_window: false,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x: 200,
                y: 200,
                width: 420,
                height: 260,
            },
            title: "Save As".into(),
            app_name: "Notepad".into(),
            dpi_scale: 1.0,
        },
        None,
    );

    // Catalog MUST NOT list the owned #32770 dialog as an independent main window.
    let mut cat = spawn_session(rt.clone());
    write_message(
        &mut cat,
        &app_hello("mac-a", "tok-a", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = recv(&mut cat).await else {
        panic!("expected catalog Welcome");
    };
    assert!(
        !w.app_catalog
            .unwrap()
            .windows
            .iter()
            .any(|win| win.window_id == dialog_id),
        "owned #32770 dialog must not be enumerated as an attachable main window"
    );

    // Direct Attach using the dialog's window_id MUST be rejected (never Welcome).
    let mut attach = spawn_session(rt.clone());
    write_message(
        &mut attach,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: dialog_id,
                },
                stream_id: Some(15),
            },
        ),
    )
    .await
    .unwrap();
    let reply = recv(&mut attach).await;
    assert!(
        matches!(reply, MessageBody::Error(ref e) if e.code == ErrorCode::RemoteAppNotFound),
        "direct attach to owned #32770 dialog must fail closed, got {reply:?}"
    );
}

#[tokio::test]
async fn isolation_blocks_desktop_fallback_system_audio_and_unfocused_input() {
    let (rt, mock_apps, desktop) = make_runtime();

    // Add a second independent main window sharing Notepad's PID (4100) to test shared-process audio mute!
    let _second_notepad = mock_apps.add_window(
        WindowNode {
            hwnd: 0x1100,
            pid: 4100,
            thread_id: 100,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: "Notepad".into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x: 1100,
                y: 90,
                width: 800,
                height: 600,
            },
            title: "Second Window - Notepad".into(),
            app_name: "Notepad".into(),
            dpi_scale: 1.0,
        },
        Some("app:notepad".into()),
    );

    let mut s = spawn_session(rt.clone());
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(21),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = recv(&mut s).await else {
        panic!("expected Welcome");
    };
    let app = w.remote_app.unwrap();
    assert_eq!(
        app.audio_isolation,
        RemoteAppAudioIsolation::Unavailable {
            reason: "deskpane:app_audio_shared_process".into(),
        }
    );

    // Attempting StartStream with CaptureTarget::Display MUST be refused (no desktop fallback),
    // AND refusing video MUST block subsequent blind input on that session!
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::StartStream(StartStream {
            policy: None,
            stream_id: 21,
            target: CaptureTarget::Display {
                display_id: "DISPLAY1".into(),
            },
            codec_prefs: vec![],
            max_width: 0,
            max_height: 0,
            scale_factor: 1.0,
            max_fps: 60,
            cursor_mode: Default::default(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::VideoStreamStatus(vs) = recv(&mut s).await else {
        panic!("expected VideoStreamStatus refusal");
    };
    assert_eq!(vs.state, VideoStreamState::Unsupported);

    // After StartStream is refused with Unsupported, KeyA Down MUST NOT be injected!
    let before_refused = desktop.recorded_inputs().len();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 21 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        desktop.recorded_inputs().len(),
        before_refused,
        "input must remain blocked after video stream refusal"
    );

    // Attempting SystemAll or ProcessLoopback when process is shared MUST be refused (stay silent).
    for mode in [
        AudioCaptureMode::SystemAll,
        AudioCaptureMode::ProcessLoopback { pid: 4100 },
    ] {
        write_message(
            &mut s,
            &WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
                stream_id: 21,
                capture_mode: mode,
                ..Default::default()
            })),
        )
        .await
        .unwrap();
        let MessageBody::AudioStreamStatus(ast) = recv(&mut s).await else {
            panic!("expected AudioStreamStatus refusal");
        };
        assert_eq!(ast.state, AudioStreamState::Unsupported);
    }
    drop(s);

    // Open a clean non-video session to verify unfocused vs focused input and disconnect release.
    let mut s2 = spawn_session(rt.clone());
    write_message(
        &mut s2,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(22),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut s2).await else {
        panic!("expected Welcome");
    };

    // Move focus to the OTHER Notepad window (0x1100): typing in session 22 must NOT inject keys!
    mock_apps.state.lock().unwrap().foreground_hwnd = 0x1100;
    let before_events = desktop.recorded_inputs().len();
    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 22 },
        })),
    )
    .await
    .unwrap();
    let mut saw_unfocused_reason = false;
    for _ in 0..3 {
        if let MessageBody::RemoteAppState(st) = recv(&mut s2).await {
            if st.reason.as_deref() == Some("deskpane:app_window_unfocused") {
                saw_unfocused_reason = true;
                break;
            }
        }
    }
    assert!(
        saw_unfocused_reason,
        "expected unfocused RemoteAppState reason"
    );
    assert_eq!(
        desktop.recorded_inputs().len(),
        before_events,
        "key must not leak to another window"
    );

    // Focus back to our bound window -> key & mouse input are accepted!
    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::RemoteAppFocus(RemoteAppFocus {
            stream_id: 22,
            restore: true,
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 22 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 22 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 22 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let inputs = desktop.recorded_inputs();
    assert!(inputs.iter().any(|ev| matches!(
        ev,
        RecordedInput::Key {
            key: KeyCode::KeyA,
            pressed: true,
            ..
        }
    )));
    assert!(inputs.iter().any(|ev| matches!(
        ev,
        RecordedInput::MouseButton {
            button: MouseButton::Left,
            pressed: true
        }
    )));

    // Dropping the session releases held keys/buttons automatically!
    drop(s2);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap = desktop.recorded_inputs();
    assert!(snap.iter().any(|ev| matches!(
        ev,
        RecordedInput::Key {
            key: KeyCode::KeyA,
            pressed: false,
            ..
        }
    )));
    assert!(snap.iter().any(|ev| matches!(
        ev,
        RecordedInput::MouseButton {
            button: MouseButton::Left,
            pressed: false
        }
    )));
}

#[tokio::test]
async fn strict_input_guards_block_pointerless_wheel_and_unheld_unfocused_releases_but_clean_held() {
    let (rt, mock_apps, desktop) = make_runtime();
    let mut s = spawn_session(rt.clone());
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(23),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut s).await else {
        panic!("expected Welcome");
    };

    // 1) First event is MouseWheel with NO prior pointer sample -> MUST NOT inject wheel!
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: -120,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        desktop.recorded_inputs().is_empty(),
        "wheel without prior pointer sample must not inject"
    );

    // 2) Unfocused AND unheld -> KeyA Up and Left Up MUST NOT be injected!
    mock_apps.state.lock().unwrap().foreground_hwnd = 0x9999;
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: false,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        desktop.recorded_inputs().is_empty(),
        "unheld key-up/mouse-up while unfocused must not inject"
    );

    // 3) Focus window, press KeyZ Down & Left Down -> lose focus -> explicit KeyZ Up & Left Up
    //    MUST still clean up held inputs, while a second spurious unheld KeyZ Up is ignored!
    mock_apps.state.lock().unwrap().foreground_hwnd = 0x1000;
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 5,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 6,
            event: InputEvent::Key {
                key: KeyCode::KeyZ,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Lose focus before poll_tick runs, then send explicit releases for the held key/button.
    mock_apps.state.lock().unwrap().foreground_hwnd = 0x9999;
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 7,
            event: InputEvent::Key {
                key: KeyCode::KeyZ,
                pressed: false,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 8,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let count_after_release = desktop.recorded_inputs().len();
    let snap = desktop.recorded_inputs();
    assert!(snap.iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyZ,
            pressed: false,
            ..
        }
    )));
    assert!(snap.iter().any(|e| matches!(
        e,
        RecordedInput::MouseButton {
            button: MouseButton::Left,
            pressed: false
        }
    )));

    // Now that KeyZ is NO LONGER held and window is unfocused, another KeyZ Up MUST be dropped.
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 9,
            event: InputEvent::Key {
                key: KeyCode::KeyZ,
                pressed: false,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(desktop.recorded_inputs().len(), count_after_release);

    // 4) With a valid pointer sample inside the focused window, MouseWheel moves pointer & scrolls.
    mock_apps.state.lock().unwrap().foreground_hwnd = 0x1000;
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 10,
            event: InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: 120,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 23 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let final_snap = desktop.recorded_inputs();
    assert!(final_snap
        .iter()
        .any(|e| matches!(e, RecordedInput::MouseWheel { delta_y: 120, .. })));
}

fn cover_until_activation(apps: &MockRemoteAppBackend, next: RemoteWindowRect) {
    let mut state = apps.state.lock().unwrap();
    let mut cover = state.nodes[0].clone();
    cover.hwnd = 0x3333;
    cover.pid = 9001;
    cover.thread_id = 901;
    state.foreground_hwnd = cover.hwnd;
    state.nodes.insert(0, cover);
    state.next_focus_rect = Some(next);
}

async fn pointer_event(s: &mut DuplexStream, stream_id: u16, seq: u64, event: InputEvent, video_epoch: Option<u32>) {
    write_message(s, &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
        seq, event, video_epoch, target: InputTarget::Window { stream_id },
    }))).await.unwrap();
}

#[tokio::test]
async fn activation_and_cursor_callbacks_cannot_redirect_a_click_within_the_same_window() {
    for (next, center) in [
        (RemoteWindowRect { x: 240, y: 180, width: 960, height: 640 }, (720, 500)),
        (RemoteWindowRect { x: 120, y: 90, width: 1280, height: 760 }, (760, 470)),
    ] {
        let (rt, apps, desktop) = make_runtime();
        let mut s = spawn_session(rt);
        write_message(&mut s, &app_hello("mac-a", "tok-a", SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach { window_id: "win:00001000:4100:1".into() },
            stream_id: Some(24),
        })).await.unwrap();
        assert!(matches!(recv(&mut s).await, MessageBody::Welcome(_)));
        cover_until_activation(&apps, next);
        let center_move = || InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 };
        let down = || InputEvent::MouseButton { button: MouseButton::Left, pressed: true };
        pointer_event(&mut s, 24, 1, center_move(), None).await;
        pointer_event(&mut s, 24, 2, down(), None).await;
        while !matches!(recv(&mut s).await, MessageBody::RemoteAppState(st)
            if st.focused && st.window.as_ref().is_some_and(|w| w.main_rect() == next)) {}
        key_barrier(&mut s).await;
        // (600,410) remains inside both rectangles, over a different control.
        assert!(desktop.recorded_inputs().is_empty());
        pointer_event(&mut s, 24, 3, center_move(), None).await;
        key_barrier(&mut s).await;
        assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::MouseMove(p))
            if (p.desktop_x, p.desktop_y) == center));

        let callback_apps = apps.clone();
        desktop.set_on_mouse_move(Some(Box::new(move |_| {
            callback_apps.state.lock().unwrap().nodes[0].rect.x += 10;
        })));
        pointer_event(&mut s, 24, 4, down(), None).await;
        key_barrier(&mut s).await;
        desktop.set_on_mouse_move(None);
        assert!(desktop.recorded_inputs().iter().all(|e| matches!(e, RecordedInput::MouseMove(_))));
        pointer_event(&mut s, 24, 5, center_move(), None).await;
        pointer_event(&mut s, 24, 6, down(), None).await;
        key_barrier(&mut s).await;
        assert!(matches!(desktop.recorded_inputs().last(),
            Some(RecordedInput::MouseButton { pressed: true, .. })));
    }
}

#[tokio::test]
async fn occlusion_recovery_moves_cursor_before_mousedown_and_tracks_window_moves() {
    let (rt, mock_apps, desktop) = make_runtime();

    // Place an unrelated different-PID window directly on top of Notepad with identical rect!
    let _occluder = mock_apps.add_window(
        WindowNode {
            hwnd: 0x3333,
            pid: 9001,
            thread_id: 901,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: "OtherApp".into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x: 120,
                y: 90,
                width: 960,
                height: 640,
            },
            title: "Covering Window".into(),
            app_name: "OtherApp".into(),
            dpi_scale: 1.0,
        },
        None,
    );
    mock_apps.state.lock().unwrap().foreground_hwnd = 0x3333;

    let mut s = spawn_session(rt.clone());
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(24),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut s).await else {
        panic!("expected Welcome");
    };

    // MouseMoveAbs while occluded MUST NOT inject a mouse move onto the covering window.
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 24 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        desktop.recorded_inputs().is_empty(),
        "occluded hover must not move host cursor"
    );

    // Explicit click raises focus AND MUST inject MouseMove strictly inside Notepad BEFORE Left Down!
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 24 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let inputs = desktop.recorded_inputs();
    assert!(
        inputs.len() >= 2,
        "expected MouseMove followed by MouseButton Down, got {inputs:?}"
    );
    match (&inputs[0], &inputs[1]) {
        (
            RecordedInput::MouseMove(pt),
            RecordedInput::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ) => {
            assert!((120..1080).contains(&pt.desktop_x), "pt={pt:?}");
            assert!((90..730).contains(&pt.desktop_y), "pt={pt:?}");
        }
        other => panic!("expected MouseMove immediately before MouseDown, got {other:?}"),
    }

    // Move Notepad to a brand-new location, then click again without a new MouseMoveAbs:
    // the fresh MouseMove MUST land inside the MOVED rect (500..1460, 300..940)!
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 24 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::RemoteAppMove(RemoteAppMove {
            stream_id: 24,
            x: 500,
            y: 300,
        })),
    )
    .await
    .unwrap();
    // A focus notification from the first click can precede the move.
    while !matches!(recv(&mut s).await, MessageBody::RemoteAppState(state)
        if state.focused && state.window.as_ref().is_some_and(|w| w.x == 500 && w.y == 300)) {}

    let before_second_click = desktop.recorded_inputs().len();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 24 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let tail = &desktop.recorded_inputs()[before_second_click..];
    assert!(tail.len() >= 2, "expected fresh MouseMove + MouseDown, got {tail:?}");
    match (&tail[0], &tail[1]) {
        (
            RecordedInput::MouseMove(pt),
            RecordedInput::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ) => {
            assert!((500..1460).contains(&pt.desktop_x), "pt={pt:?}");
            assert!((300..940).contains(&pt.desktop_y), "pt={pt:?}");
        }
        other => panic!("expected moved-rect MouseMove before MouseDown, got {other:?}"),
    }
}

#[tokio::test]
async fn out_of_halo_owned_dialog_does_not_inflate_effective_rect() {
    let (rt, mock_apps, desktop) = make_runtime();

    // Main window is x=120, y=90, w=960, h=640.
    // Owned dialog at x=4200, w=960 is outside WGC MAX_HALO (1920) and excluded from capture.
    let _far_dialog = mock_apps.add_window(
        WindowNode {
            hwnd: 0x1099,
            pid: 4100,
            thread_id: 100,
            owner_hwnd: 0x1000,
            root_owner_hwnd: 0x1000,
            class_name: "#32770".into(),
            is_popup: true,
            is_tool_window: false,
            is_app_window: false,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x: 4200,
                y: 90,
                width: 960,
                height: 640,
            },
            title: "Far Dialog".into(),
            app_name: "Notepad".into(),
            dpi_scale: 1.0,
        },
        None,
    );

    let insp = mock_apps.inspect_window("win:00001000:4100:1").unwrap();
    assert_eq!(
        insp.info.effective_rect().width,
        960,
        "out-of-halo dialog must NOT inflate effective_rect to 5040"
    );

    let mut s = spawn_session(rt.clone());
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(25),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = recv(&mut s).await else {
        panic!("expected Welcome");
    };
    assert_eq!(w.remote_app.unwrap().window.effective_rect().width, 960);

    // Normalized center (0.5, 0.5) must map near x=600 (inside 120..1080), never ~2640!
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 25 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let inputs = desktop.recorded_inputs();
    let RecordedInput::MouseMove(pt) = inputs.last().expect("MouseMove recorded") else {
        panic!("expected MouseMove");
    };
    assert!((590..=610).contains(&pt.desktop_x), "unexpected mapped x: {pt:?}");
}

#[tokio::test]
async fn audio_isolation_degradation_on_start_audio_emits_both_unsupported_and_state_update() {
    let (rt, mock_apps, _) = make_runtime();

    let mut s = spawn_session(rt.clone());
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(26),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = recv(&mut s).await else {
        panic!("expected Welcome");
    };
    assert_eq!(
        w.remote_app.unwrap().audio_isolation,
        RemoteAppAudioIsolation::Available { pid: 4100 }
    );

    // Wait past initial poll + 35ms, add second same-PID main window, immediately request ProcessLoopback.
    tokio::time::sleep(Duration::from_millis(285)).await;
    mock_apps.add_window(
        WindowNode {
            hwnd: 0x1200,
            pid: 4100,
            thread_id: 100,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: "Notepad".into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x: 1100,
                y: 90,
                width: 800,
                height: 600,
            },
            title: "Second Window - Notepad".into(),
            app_name: "Notepad".into(),
            dpi_scale: 1.0,
        },
        Some("app:notepad".into()),
    );
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
            stream_id: 26,
            capture_mode: AudioCaptureMode::ProcessLoopback { pid: 4100 },
            ..Default::default()
        })),
    )
    .await
    .unwrap();

    let mut saw_unsupported = false;
    let mut saw_state_update = false;
    for _ in 0..4 {
        match recv(&mut s).await {
            MessageBody::AudioStreamStatus(st)
                if st.state == AudioStreamState::Unsupported
                    && st.reason.as_deref() == Some("deskpane:app_audio_shared_process") =>
            {
                saw_unsupported = true;
            }
            MessageBody::RemoteAppState(st)
                if st.audio_isolation
                    == RemoteAppAudioIsolation::Unavailable {
                        reason: "deskpane:app_audio_shared_process".into(),
                    } =>
            {
                saw_state_update = true;
            }
            _ => {}
        }
        if saw_unsupported && saw_state_update {
            break;
        }
    }
    assert!(saw_unsupported, "expected AudioStreamStatus::Unsupported");
    assert!(
        saw_state_update,
        "expected RemoteAppStateUpdate notifying audio_isolation degradation"
    );
}

#[tokio::test]
async fn live_quic_audio_delivers_opus_falls_back_from_unverified_pcm_and_stops_on_shared_process() {
    struct SyntheticAudioHandle {
        stop: Arc<AtomicBool>,
    }
    impl AudioStreamProducerHandle for SyntheticAudioHandle {
        fn stop(&self) {
            self.stop.store(true, Ordering::Release);
        }
    }
    struct SyntheticAudioProvider {
        stopped: Arc<AtomicBool>,
    }
    impl AudioStreamProvider for SyntheticAudioProvider {
        fn start_stream(
            &self,
            config: AudioCaptureConfig,
            event_tx: mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_task = stop.clone();
            let stopped_obs = self.stopped.clone();
            tokio::spawn(async move {
                let _ = event_tx
                    .send(AudioPipelineEvent::Started {
                        stream_id: config.stream_id,
                        codec: config.codec,
                        sample_rate: config.sample_rate,
                        channels: config.channels,
                        frame_duration_ms: config.frame_duration_ms,
                        bitrate_bps: config.bitrate_bps,
                        device_name: "MockProcessLoopback".into(),
                                generation: 0,
        })
                    .await;
                let mut ts = 0u64;
                while !stop_task.load(Ordering::Acquire) {
                    let frame = EncodedAudioFrame {
                        stream_id: config.stream_id,
                        codec: config.codec,
                        sample_rate: config.sample_rate,
                        channels: config.channels,
                        payload: vec![0xAA; 48],
                        capture_ts_us: ts,
                        frame_samples_per_channel: 240,
                        input_peak_linear: 0.25,
                    };
                    if event_tx.send(AudioPipelineEvent::Frame(frame)).await.is_err() {
                        break;
                    }
                    ts += 5_000;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                stopped_obs.store(true, Ordering::Release);
                let _ = event_tx
                    .send(AudioPipelineEvent::Stopped {
                        stream_id: config.stream_id,
                    })
                    .await;
            });
            Ok(Box::new(SyntheticAudioHandle { stop }))
        }
    }

    let stopped_flag = Arc::new(AtomicBool::new(false));
    let provider: Arc<dyn AudioStreamProvider> = Arc::new(SyntheticAudioProvider {
        stopped: stopped_flag.clone(),
    });
    let (rt, mock_apps, _) = make_runtime_with_media(None, Some(provider));
    let (ep_a, ep_b, host_conn, client_conn) = loopback_iroh_pair().await;

    let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
    let rt_task = rt.clone();
    let control_rx = rt.control_tx.subscribe();
    let hello = app_hello_struct(
        "mac-a",
        "tok-a",
        SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            stream_id: Some(27),
        },
    );
    tokio::spawn(async move {
        handle_remote_app_session(
            &mut server_stream,
            rt_task,
            hello,
            RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            Some(27),
            Some(host_conn),
            None,
            control_rx,
        )
        .await;
    });

    let MessageBody::Welcome(w) = recv(&mut client_stream).await else {
        panic!("expected Welcome");
    };
    assert!(w.capabilities.audio_stream);
    assert!(w.capabilities.remote_app_audio);

    // Request PCM on an unverified route -> must fall back to Opus (128_000) and deliver datagrams!
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
            stream_id: 27,
            codec: AudioCodec::PcmS16le,
            capture_mode: AudioCaptureMode::ProcessLoopback { pid: 4100 },
            ..StartAudioStream::default_low_latency()
        })),
    )
    .await
    .unwrap();

    let mut saw_opus_starting = false;
    for _ in 0..4 {
        match recv(&mut client_stream).await {
            MessageBody::AudioStreamStatus(st)
                if st.state == AudioStreamState::Starting && st.codec == Some(AudioCodec::Opus) =>
            {
                saw_opus_starting = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        saw_opus_starting,
        "PCM request on unverified route must fall back to Opus"
    );

    // Verify real Opus audio datagrams actually arrive over QUIC!
    let (hdr, payload) = timeout(Duration::from_secs(2), read_media_datagram(&client_conn))
        .await
        .expect("timed out waiting for audio datagram")
        .unwrap();
    assert!(hdr.valid_audio(payload.len()));
    assert_eq!(hdr.stream_id, 27);
    assert_eq!(hdr.audio_codec(), Some(AudioCodec::Opus));

    // Open a second main window sharing PID 4100 -> audio MUST stop immediately!
    mock_apps.add_window(
        WindowNode {
            hwnd: 0x1300,
            pid: 4100,
            thread_id: 100,
            owner_hwnd: 0,
            root_owner_hwnd: 0,
            class_name: "Notepad".into(),
            is_popup: false,
            is_tool_window: false,
            is_app_window: true,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_elevated: false,
            is_protected: false,
            rect: RemoteWindowRect {
                x: 1100,
                y: 90,
                width: 800,
                height: 600,
            },
            title: "Second Window - Notepad".into(),
            app_name: "Notepad".into(),
            dpi_scale: 1.0,
        },
        Some("app:notepad".into()),
    );

    let mut saw_unsupported = false;
    let mut saw_state = false;
    for _ in 0..8 {
        match recv(&mut client_stream).await {
            MessageBody::AudioStreamStatus(st)
                if st.state == AudioStreamState::Unsupported
                    && st.reason.as_deref() == Some("deskpane:app_audio_shared_process") =>
            {
                saw_unsupported = true;
            }
            MessageBody::RemoteAppState(st)
                if st.audio_isolation
                    == RemoteAppAudioIsolation::Unavailable {
                        reason: "deskpane:app_audio_shared_process".into(),
                    } =>
            {
                saw_state = true;
            }
            _ => {}
        }
        if saw_unsupported && saw_state {
            break;
        }
    }
    assert!(saw_unsupported);
    assert!(saw_state);

    // Drain any in-flight datagrams and assert NO further audio datagrams arrive.
    tokio::time::sleep(Duration::from_millis(80)).await;
    while timeout(Duration::from_millis(15), read_media_datagram(&client_conn))
        .await
        .is_ok()
    {}
    assert!(
        timeout(Duration::from_millis(80), read_media_datagram(&client_conn))
            .await
            .is_err(),
        "audio datagrams must stop immediately when shared-process isolation breaks"
    );
    assert!(stopped_flag.load(Ordering::Acquire));

    drop(client_stream);
    ep_a.close().await;
    ep_b.close().await;
}

#[tokio::test]
async fn video_stream_filters_stale_tokens_preserves_composite_rect_and_gates_input() {
    struct ControllableVideoHandle;
    impl VideoStreamProducerHandle for ControllableVideoHandle {
        fn request_idr(&self) {}
        fn stop(&self) {}
    }
    struct ControllableVideoProvider {
        sinks: Arc<Mutex<Vec<VideoSink>>>,
    }
    impl VideoStreamProvider for ControllableVideoProvider {
        fn start_stream(
            &self,
            config: StreamPipelineConfig,
            event_tx: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            assert_eq!(config.cursor_mode, deskpane_protocol::StreamCursorMode::RemoteOnly);
            self.sinks.lock().unwrap().push(event_tx);
            Ok(Box::new(ControllableVideoHandle))
        }
    }

    let sinks = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn VideoStreamProvider> = Arc::new(ControllableVideoProvider {
        sinks: sinks.clone(),
    });
    let (rt, _mock_apps, desktop) = make_runtime_with_media(Some(provider), None);
    let (ep_a, ep_b, host_conn, client_conn) = loopback_iroh_pair().await;

    let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
    let rt_task = rt.clone();
    let control_rx = rt.control_tx.subscribe();
    let mut hello = app_hello_struct(
        "mac-a",
        "tok-a",
        SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            stream_id: Some(28),
        },
    );
    hello.capabilities.local_synced_cursor = true;
    tokio::spawn(async move {
        handle_remote_app_session(
            &mut server_stream,
            rt_task,
            hello,
            RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            Some(28),
            Some(host_conn),
            None,
            control_rx,
        )
        .await;
    });

    let MessageBody::Welcome(w) = recv(&mut client_stream).await else {
        panic!("expected Welcome");
    };
    assert!(w.capabilities.video_stream);
    assert!(!w.capabilities.local_synced_cursor, "provider cannot suppress the cursor");

    // Before video reaches Streaming, input MUST be blocked!
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 28 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        desktop.recorded_inputs().is_empty(),
        "input must wait until video stream is Streaming"
    );

    let start_req = StartStream {
        policy: None,
        stream_id: 28,
        target: CaptureTarget::Window {
            hwnd: 0x1000,
            pid: 4100,
            include_popups: true,
        },
        codec_prefs: vec![VideoCodec::Hevc],
        max_width: 0,
        max_height: 0,
        scale_factor: 1.0,
        max_fps: 60,
        cursor_mode: deskpane_protocol::StreamCursorMode::LocalSynced,
    };

    // Rapidly start stream #1 then replace with stream #2.
    write_message(&mut client_stream, &WireMessage::v1(MessageBody::StartStream(start_req.clone())))
        .await
        .unwrap();
    write_message(&mut client_stream, &WireMessage::v1(MessageBody::StartStream(start_req)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sinks.lock().unwrap().len(), 2);

    // Emit a stale Error on stream #1's sink -> MUST be filtered out and never sent!
    let (old_sink, new_sink) = {
        let mut guard = sinks.lock().unwrap();
        let s2 = guard.pop().unwrap();
        let s1 = guard.pop().unwrap();
        (s1, s2)
    };
    let _ = old_sink.push(StreamPipelineEvent::Error {
        stream_id: 28,
        message: "stale error from replaced stream".into(),
    });

    // Emit Started + CompositeRect (even-aligned 802x602) on stream #2.
    assert!(new_sink.push(StreamPipelineEvent::Started {
        stream_id: 28,
        codec: VideoCodec::Hevc,
        tier: EncoderTier::Nvenc,
        width: 802,
        height: 602,
        fps: 60,
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
    }));
    assert!(new_sink.push(StreamPipelineEvent::CompositeRect {
        stream_id: 28,
        rect: RemoteWindowRect {
            x: 120,
            y: 90,
            width: 802,
            height: 602,
        },
    }));
    // Push an initial IDR frame so `VideoSink` transitions the stream to `Running`.
    assert!(new_sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: true,
        capture_ts_us: 16_667,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB],
    }, new_sink.window_capture_generation().unwrap())));

    let MessageBody::VideoStreamStatus(vs) = recv(&mut client_stream).await else {
        panic!("expected VideoStreamStatus::Streaming from new sink");
    };
    assert_eq!(
        vs.state,
        VideoStreamState::Running,
        "stale Error from old stream token must be filtered out"
    );

    // Wait past poll_tick (300ms) -> poll_tick MUST NOT overwrite captured_composite_rect (802x602)!
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 28 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 28 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let inputs = desktop.recorded_inputs();
    // Center of 802px wide captured rect starting at x=120 is 120 + round(0.5 * 801) = 521 (vs 600 for 960px)!
    assert!(
        inputs.iter().any(|e| matches!(
            e,
            RecordedInput::MouseMove(pt) if (520..=522).contains(&pt.desktop_x)
        )),
        "poll_tick must not clobber captured CompositeRect, inputs={inputs:?}"
    );
    assert!(inputs.iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyA,
            pressed: true,
            ..
        }
    )));

    // Now emit WindowUnavailable -> held KeyA MUST release & input blocks!
    // The wire state is Error (not SecureDesktopProtected): a protected
    // single window is not the lock screen / UAC secure desktop.
    assert!(new_sink.push(StreamPipelineEvent::WindowUnavailable {
        stream_id: 28,
        reason: "deskpane:app_window_protected".into(),
    }));
    let MessageBody::VideoStreamStatus(prot) = recv(&mut client_stream).await else {
        panic!("expected protected VideoStreamStatus");
    };
    assert_eq!(prot.state, VideoStreamState::Error);
    assert_eq!(prot.reason.as_deref(), Some("deskpane:app_window_protected"));

    let after_prot_count = desktop.recorded_inputs().len();
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyA,
            pressed: false,
            ..
        }
    )));
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::Key {
                key: KeyCode::KeyB,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 28 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        desktop.recorded_inputs().len(),
        after_prot_count,
        "input must be blocked after video becomes protected"
    );

    // Drain initial frame #1 on QUIC uni-stream.
    let mut uni1 = timeout(Duration::from_secs(2), client_conn.accept_uni())
        .await
        .expect("expected initial video uni-stream")
        .unwrap();
    let pkt1 = uni1.read_to_end(1024 * 1024).await.unwrap();
    let hdr1 = MediaDatagramHeader::decode(&pkt1[..MEDIA_HEADER_LEN]).unwrap();
    assert_eq!(hdr1.stream_id, 28);

    // Same-dimensions (802x602) recovery after WindowUnavailable(protected):
    // Started + CompositeRect + new 802x602 IDR MUST re-emit Running and re-enable input!
    assert!(new_sink.push(StreamPipelineEvent::Started {
        stream_id: 28,
        codec: VideoCodec::Hevc,
        tier: EncoderTier::Nvenc,
        width: 802,
        height: 602,
        fps: 60,
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
    }));
    assert!(new_sink.push(StreamPipelineEvent::CompositeRect {
        stream_id: 28,
        rect: RemoteWindowRect {
            x: 120,
            y: 90,
            width: 802,
            height: 602,
        },
    }));
    // Before the post-recovery IDR is sent, input must NOT be prematurely unblocked.
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 5,
            event: InputEvent::Key {
                key: KeyCode::KeyC,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 28 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        desktop.recorded_inputs().len(),
        after_prot_count,
        "input must stay blocked until a valid post-recovery frame is emitted"
    );

    assert!(new_sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: true,
        capture_ts_us: 33_334,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0xDD, 0xEE],
    }, new_sink.window_capture_generation().unwrap())));

    // Client receives recovered video frame #2 over QUIC AND VideoStreamStatus::Running!
    let mut uni2 = timeout(Duration::from_secs(2), client_conn.accept_uni())
        .await
        .expect("expected recovered video uni-stream")
        .unwrap();
    let pkt2 = uni2.read_to_end(1024 * 1024).await.unwrap();
    let hdr2 = MediaDatagramHeader::decode(&pkt2[..MEDIA_HEADER_LEN]).unwrap();
    assert_eq!(hdr2.stream_id, 28);
    assert_ne!(hdr2.video_epoch(), hdr1.video_epoch());

    let MessageBody::VideoStreamStatus(recovered) = recv(&mut client_stream).await else {
        panic!("expected VideoStreamStatus::Running after same-size recovery");
    };
    assert_eq!(recovered.state, VideoStreamState::Running);
    assert_eq!(recovered.width, Some(802));
    assert_eq!(recovered.height, Some(602));

    // Now KeyB Down MUST succeed after recovery!
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 6,
            event: InputEvent::Key {
                key: KeyCode::KeyB,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 28 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyB,
                pressed: true,
                ..
            }
        )),
        "KeyB must succeed after same-dimensions 802x602 IDR recovery"
    );

    drop(client_stream);
    ep_a.close().await;
    ep_b.close().await;
}

#[tokio::test]
async fn desktop_and_remote_app_share_exclusive_control_without_split_control() {
    let (rt, _, desktop) = make_runtime();

    // Desktop B connects and holds KeyB.
    let mut desktop_b = spawn_session(rt.clone());
    write_message(&mut desktop_b, &desktop_hello("mac-b", "tok-b"))
        .await
        .unwrap();
    let MessageBody::Welcome(_) = recv(&mut desktop_b).await else {
        panic!("expected desktop Welcome");
    };
    write_message(
        &mut desktop_b,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::Key {
                key: KeyCode::KeyB,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyB,
            pressed: true,
            ..
        }
    )));

    // RemoteApp A connects while Desktop B controls -> A MUST start read-only.
    let mut app_a = spawn_session(rt.clone());
    write_message(
        &mut app_a,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(29),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa) = recv(&mut app_a).await else {
        panic!("expected remote app Welcome");
    };
    assert!(wa.remote_app.unwrap().read_only);

    // RemoteApp A explicitly takes over -> A gets control AND Desktop B IMMEDIATELY releases KeyB
    // and can no longer inject input (zero split control)!
    write_message(&mut app_a, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await
        .unwrap();
    let MessageBody::RemoteAppState(sa) = recv(&mut app_a).await else {
        panic!("expected takeover RemoteAppState");
    };
    assert!(!sa.read_only);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyB,
                pressed: false,
                ..
            }
        )),
        "Desktop B must release held keys immediately on RemoteApp A takeover"
    );

    // Even an in-flight desktop picture confirmation cannot reverse the
    // handoff. The next desktop key must still be rejected, and the app's
    // key must still reach the window.
    write_message(&mut desktop_b, &WireMessage::v1(MessageBody::ControlState(ControlState {
        active: true,
        reason: "ready".into(),
        text_control_epoch: None,
    }))).await.unwrap();

    // Desktop B tries to inject KeyC after takeover -> MUST be rejected!
    let count_before = desktop.recorded_inputs().len();
    write_message(
        &mut desktop_b,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            2,
            InputEvent::Key {
                key: KeyCode::KeyC,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        desktop.recorded_inputs().len(),
        count_before,
        "Desktop B must NOT retain split control after RemoteApp A takeover"
    );

    // Meanwhile RemoteApp A CAN inject KeyA cleanly.
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 29 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyA,
            pressed: true,
            ..
        }
    )));
}

#[tokio::test]
async fn fragmented_frames_survive_650ms_split_across_ticks_on_catalog_and_app_sessions() {
    let (rt, _, _) = make_runtime();

    // 1) AppCatalog session: Ping/Pong, then split Ping (6 bytes -> 650ms -> rest) -> Pong!
    let mut cat = spawn_session(rt.clone());
    write_message(
        &mut cat,
        &app_hello("mac-a", "tok-a", SessionRequest::AppCatalog),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut cat).await else {
        panic!("expected catalog Welcome");
    };
    write_message(
        &mut cat,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 1,
            sent_at_ms: 100,
        })),
    )
    .await
    .unwrap();
    assert!(matches!(recv(&mut cat).await, MessageBody::Pong(p) if p.seq == 1));

    let ping2 = encode_frame(&WireMessage::v1(MessageBody::Ping(Ping {
        seq: 2,
        sent_at_ms: 200,
    })))
    .unwrap();
    cat.write_all(&ping2[..6]).await.unwrap();
    cat.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(650)).await;
    cat.write_all(&ping2[6..]).await.unwrap();
    cat.flush().await.unwrap();
    let cat_reply = recv(&mut cat).await;
    assert!(
        matches!(cat_reply, MessageBody::Pong(ref p) if p.seq == 2),
        "AppCatalog fragmented frame across 650ms ticks must decode cleanly, got {cat_reply:?}"
    );

    // 2) RemoteApp session: Ping/Pong, then split Ping (6 bytes -> 650ms -> rest) -> Pong!
    let mut app = spawn_session(rt.clone());
    write_message(
        &mut app,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(30),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut app).await else {
        panic!("expected remote app Welcome");
    };
    write_message(
        &mut app,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 10,
            sent_at_ms: 300,
        })),
    )
    .await
    .unwrap();
    assert!(matches!(recv(&mut app).await, MessageBody::Pong(p) if p.seq == 10));

    let ping11 = encode_frame(&WireMessage::v1(MessageBody::Ping(Ping {
        seq: 11,
        sent_at_ms: 400,
    })))
    .unwrap();
    app.write_all(&ping11[..6]).await.unwrap();
    app.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(650)).await;
    app.write_all(&ping11[6..]).await.unwrap();
    app.flush().await.unwrap();
    let app_reply = recv(&mut app).await;
    assert!(
        matches!(app_reply, MessageBody::Pong(ref p) if p.seq == 11),
        "RemoteApp fragmented frame across 650ms ticks must decode cleanly, got {app_reply:?}"
    );
}

async fn key_session(
    rt: &Arc<HostRuntime>, client: &str, token: &str, stream_id: u16, read_only: bool,
) -> (DuplexStream, tokio::task::JoinHandle<()>) {
    let (mut stream, server) = tokio::io::duplex(1);
    let task = tokio::spawn(handle_connection(server, rt.clone()));
    write_message(&mut stream, &app_hello(client, token, SessionRequest::RemoteApp {
        target: RemoteAppTarget::Attach { window_id: "win:00001000:4100:1".into() },
        stream_id: Some(stream_id),
    })).await.unwrap();
    let MessageBody::Welcome(welcome) = recv(&mut stream).await else { panic!("expected welcome") };
    assert_eq!(welcome.remote_app.unwrap().read_only, read_only);
    (stream, task)
}

async fn press_key(stream: &mut DuplexStream, stream_id: u16, seq: u64, key: KeyCode) {
    write_message(stream, &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
        seq, event: InputEvent::Key { key, pressed: true, repeat: false },
        video_epoch: None, target: InputTarget::Window { stream_id },
    }))).await.unwrap();
}

async fn key_barrier(stream: &mut DuplexStream) {
    write_message(stream, &WireMessage::v1(MessageBody::Ping(Ping {
        seq: 99, sent_at_ms: 0,
    }))).await.unwrap();
    while !matches!(recv(stream).await, MessageBody::Pong(p) if p.seq == 99) {}
}

#[tokio::test]
async fn stale_fragmented_quit_does_not_revoke_the_current_grant() {
    for stale_quit in [true, false] {
        let (rt, apps, desktop) = make_runtime();
        let (mut a1, _) = key_session(&rt, "mac-a", "tok-a", 31, false).await;
        let (mut a2, _) = key_session(&rt, "mac-a", "tok-a", 32, false).await;
        let (_other, _, _) = rt.remote_apps.register_app(
            "other".into(), "mac-b".into(), "b".into(), None,
        ).unwrap();
        press_key(&mut a1, 31, 1, KeyCode::KeyA).await;
        key_barrier(&mut a1).await;
        let command = if stale_quit {
            MessageBody::RemoteAppQuit(RemoteAppQuit { stream_id: 31, confirm: true })
        } else {
            MessageBody::InputEvent(InputEventMessage {
                seq: 2, event: InputEvent::Key { key: KeyCode::KeyB, pressed: true, repeat: false },
                video_epoch: None, target: InputTarget::Window { stream_id: 31 },
            })
        };
        let frame = deskpane_protocol::encode_frame(&WireMessage::v1(command)).unwrap();
        // One byte of capacity proves the frame began under the original grant.
        a1.write_all(&frame[..6]).await.unwrap();
        let first = rt.remote_apps.control_generation();
        let second = rt.remote_apps.takeover("mac-b").unwrap();
        assert_ne!(first, second);
        for stream in [&mut a1, &mut a2] {
            assert!(matches!(recv(stream).await, MessageBody::RemoteAppState(s) if s.read_only));
        }
        write_message(&mut a2, &WireMessage::v1(MessageBody::RemoteAppTakeover)).await.unwrap();
        for stream in [&mut a1, &mut a2] {
            assert!(matches!(recv(stream).await, MessageBody::RemoteAppState(s) if !s.read_only));
        }
        let third = rt.remote_apps.control_generation();
        assert_ne!(third, second);
        assert!(rt.remote_apps.is_controller("mac-a", third));
        a1.write_all(&frame[6..]).await.unwrap();
        if stale_quit {
            assert!(matches!(recv(&mut a1).await, MessageBody::RemoteAppQuitResult(r) if !r.accepted));
        }
        assert!(apps.state.lock().unwrap().quit_requests.is_empty());
        write_message(&mut a1, &WireMessage::v1(MessageBody::RemoteAppMove(
            RemoteAppMove { stream_id: 31, x: 200, y: 300 },
        ))).await.unwrap();
        assert!(matches!(recv(&mut a1).await, MessageBody::RemoteAppState(s) if !s.read_only));
        press_key(&mut a1, 31, 3, KeyCode::KeyC).await;
        key_barrier(&mut a1).await;
        // A2 sees the move on its next poll. Drain that state before
        // writing to the one-byte duplex so the two writers cannot block.
        assert!(matches!(recv(&mut a2).await, MessageBody::RemoteAppState(s)
            if !s.read_only && s.window.as_ref().is_some_and(|w| w.x == 200 && w.y == 300)));
        press_key(&mut a2, 32, 1, KeyCode::KeyD).await;
        key_barrier(&mut a2).await;
        let keys: Vec<_> = desktop.recorded_inputs().into_iter().filter_map(|event| match event {
            RecordedInput::Key { key, pressed: true, .. } => Some(key),
            _ => None,
        }).collect();
        assert_eq!(keys, [KeyCode::KeyA, KeyCode::KeyC, KeyCode::KeyD]);
    }
}

#[tokio::test]
async fn shell_shortcuts_cannot_switch_or_close_the_bound_window() {
    let (rt, _, desktop) = make_runtime();
    let (mut stream, _) = key_session(&rt, "mac-a", "tok-a", 31, false).await;
    for (seq, key) in [KeyCode::MetaLeft, KeyCode::AltLeft, KeyCode::Tab,
        KeyCode::ControlLeft, KeyCode::Escape, KeyCode::AltRight, KeyCode::F4, KeyCode::KeyB]
        .into_iter().enumerate()
    {
        press_key(&mut stream, 31, seq as u64 + 1, key).await;
    }
    key_barrier(&mut stream).await;
    let inputs = desktop.recorded_inputs();
    assert!(!inputs.iter().any(|e| matches!(e, RecordedInput::Key {
        key: KeyCode::MetaLeft | KeyCode::Tab | KeyCode::Escape | KeyCode::F4, ..
    })));
    assert!(matches!(inputs.last(), Some(RecordedInput::Key { key: KeyCode::KeyB, pressed: true, .. })));
}

#[tokio::test]
async fn delayed_sibling_cleanup_cannot_release_a_key_pressed_by_the_next_holder() {
    use tokio::io::AsyncReadExt;
    let (rt, _, desktop) = make_runtime();
    let (mut a1, task1) = key_session(&rt, "mac-a", "tok-a", 31, false).await;
    let (mut a2, task2) = key_session(&rt, "mac-a", "tok-a", 32, false).await;
    press_key(&mut a1, 31, 1, KeyCode::KeyA).await;
    key_barrier(&mut a1).await;
    press_key(&mut a2, 32, 1, KeyCode::KeyB).await;
    write_message(&mut a2, &WireMessage::v1(MessageBody::Ping(Ping {
        seq: 2, sent_at_ms: 0,
    }))).await.unwrap();
    a2.read_u8().await.unwrap(); // block the sibling inside Pong
    desktop.reject_key_up(true);
    drop(a1);
    task1.await.unwrap();
    assert_eq!(rt.remote_apps.controller_client_id(), None);
    desktop.reject_key_up(false);
    let (mut b, _task) = key_session(&rt, "mac-b", "tok-b", 33, false).await;
    press_key(&mut b, 33, 1, KeyCode::KeyB).await;
    key_barrier(&mut b).await;
    drop(a2);
    task2.await.unwrap();
    let transitions: Vec<_> = desktop.recorded_inputs().into_iter().filter_map(|event| match event {
        RecordedInput::Key { key: KeyCode::KeyB, pressed, .. } => Some(pressed),
        _ => None,
    }).collect();
    assert_eq!(transitions, [true, false, true]);
}

#[tokio::test]
async fn new_connection_grants_existing_read_only_application_without_takeover() {
    let (rt, _, desktop) = make_runtime();
    let (a, task) = key_session(&rt, "mac-a", "tok-a", 31, false).await;
    let (mut b1, _) = key_session(&rt, "mac-b", "tok-b", 32, true).await;
    drop(a);
    task.await.unwrap();
    let (mut b2, _) = key_session(&rt, "mac-b", "tok-b", 33, false).await;
    while !matches!(recv(&mut b1).await, MessageBody::RemoteAppState(s) if !s.read_only) {}
    press_key(&mut b1, 32, 1, KeyCode::KeyC).await;
    key_barrier(&mut b1).await;
    press_key(&mut b2, 33, 1, KeyCode::KeyD).await;
    key_barrier(&mut b2).await;
    write_message(&mut b1, &WireMessage::v1(MessageBody::RemoteAppTakeover)).await.unwrap();
    while !matches!(recv(&mut b1).await, MessageBody::RemoteAppState(s) if !s.read_only) {}
    press_key(&mut b1, 32, 2, KeyCode::KeyB).await;
    key_barrier(&mut b1).await;
    let keys: Vec<_> = desktop.recorded_inputs().into_iter().filter_map(|event| match event {
        RecordedInput::Key { key, pressed: true, .. } => Some(key),
        _ => None,
    }).collect();
    assert_eq!(keys, [KeyCode::KeyC, KeyCode::KeyD, KeyCode::KeyB]);
}

#[tokio::test]
async fn failed_release_survives_disconnect_and_fences_new_desktop_and_app_grants() {
    let (rt, _, desktop) = make_runtime();
    let mut a = spawn_session(rt.clone());
    write_message(&mut a, &desktop_hello("mac-a", "tok-a")).await.unwrap();
    assert!(matches!(recv(&mut a).await, MessageBody::Welcome(_)));
    write_message(&mut a, &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        1, InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false },
    )))).await.unwrap();
    timeout(Duration::from_secs(2), async {
        while desktop.recorded_inputs().is_empty() {
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    desktop.reject_key_up(true);
    let reg = &rt.remote_apps;
    let (_b, grant, _) = reg.register_app("b".into(), "mac-b".into(), "b".into(), None).unwrap();
    assert!(reg.takeover("mac-b").is_none());
    reg.close_client("mac-a");
    drop(a);
    let desk = reg.register_desktop("c", "mac-c");
    assert_eq!(desk.borrow().0, None);
    assert!(reg.desktop_takeover("c", "mac-c").is_none());
    let (_d, other, _) = reg.register_app("d".into(), "mac-d".into(), "d".into(), None).unwrap();
    assert!(grant.borrow().read_only && other.borrow().read_only);
    assert_eq!(desktop.recorded_inputs().len(), 1);
    desktop.reject_key_up(false);
    assert!(reg.takeover("mac-b").is_some());
    assert!(!grant.borrow().read_only);
    assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::Key { pressed: false, .. })));
}

#[tokio::test]
async fn a_paused_desktop_announces_its_reserved_slot_only_to_reporting_clients() {
    for reporting in [false, true] {
        let (rt, _, _) = make_runtime();
        rt.set_control_enabled(false).await.unwrap();
        let mut client = spawn_session(rt.clone());
        let mut hello = desktop_hello("mac-a", "tok-a");
        let MessageBody::Hello(h) = &mut hello.body else { unreachable!() };
        h.capabilities.control_state = reporting;
        write_message(&mut client, &hello).await.unwrap();
        assert!(matches!(recv(&mut client).await, MessageBody::Welcome(w) if !w.control_enabled));
        let ping = WireMessage::v1(MessageBody::Ping(Ping { seq: 1, sent_at_ms: 0 }));
        write_message(&mut client, &ping).await.unwrap();
        if reporting {
            assert!(matches!(recv(&mut client).await, MessageBody::ControlState(s)
                if !s.active && s.reason == "host_paused" && s.text_control_epoch.is_none()));
        }
        assert!(matches!(recv(&mut client).await, MessageBody::Pong(p) if p.seq == 1));
        rt.set_control_enabled(true).await.unwrap();
        assert!(matches!(recv(&mut client).await, MessageBody::ControlState(s)
            if s.active && s.reason == "ready"));
    }
}

#[tokio::test]
async fn resumed_desktop_rejects_a_frame_started_while_paused() {
    use tokio::io::AsyncWriteExt;
    let (rt, _, desktop) = make_runtime();
    // With one byte of capacity, writing a prefix proves that the Host
    // consumed the first byte under the paused generation.
    let (mut a, server) = tokio::io::duplex(1);
    let task = tokio::spawn(handle_connection(server, rt.clone()));
    write_message(&mut a, &desktop_hello("mac-a", "tok-a")).await.unwrap();
    assert!(matches!(recv(&mut a).await, MessageBody::Welcome(_)));
    let key = |seq, key| WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        seq, InputEvent::Key { key, pressed: true, repeat: false },
    )));
    rt.set_control_enabled(false).await.unwrap();
    while !matches!(recv(&mut a).await, MessageBody::ControlState(s) if !s.active) {}
    let frame = deskpane_protocol::encode_frame(&key(1, KeyCode::KeyA)).unwrap();
    timeout(Duration::from_secs(2), a.write_all(&frame[..6])).await.unwrap().unwrap();
    rt.set_control_enabled(true).await.unwrap();
    while !matches!(recv(&mut a).await, MessageBody::ControlState(s) if s.active) {}
    a.write_all(&frame[6..]).await.unwrap();
    write_message(&mut a, &key(2, KeyCode::KeyB)).await.unwrap();
    drop(a);
    task.await.unwrap();
    let inputs = desktop.recorded_inputs();
    assert!(inputs.iter().any(|ev| matches!(ev, RecordedInput::Key { key: KeyCode::KeyB, pressed: true, .. })));
    assert!(!inputs.iter().any(|ev| matches!(ev, RecordedInput::Key { key: KeyCode::KeyA, .. })));
}

#[tokio::test]
async fn desktop_move_can_reenter_takeover_and_resume_does_not_promote_the_viewer() {
    let (rt, _, desktop) = make_runtime();
    let mut a = spawn_session(rt.clone());
    write_message(&mut a, &desktop_hello("mac-a", "tok-a")).await.unwrap();
    assert!(matches!(recv(&mut a).await, MessageBody::Welcome(_)));
    let reg = rt.remote_apps.clone();
    let (_b, grant, _) = reg.register_app("b".into(), "mac-b".into(), "b".into(), None).unwrap();
    desktop.set_on_mouse_move(Some(Box::new(move |_| {
        assert!(reg.takeover("mac-b").is_some());
    })));
    write_message(&mut a, &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
        1, InputEvent::MouseMoveAbs { x: 0.3, y: 0.4 },
    )))).await.unwrap();
    for (policy, reason) in [(None, "taken_over"), (Some(false), "host_paused"), (Some(true), "taken_over")] {
        if let Some(enabled) = policy {
            rt.set_control_enabled(enabled).await.unwrap();
        }
        loop {
            if let MessageBody::ControlState(state) = recv(&mut a).await {
                assert_eq!(state.reason, reason);
                assert!(!state.active);
                break;
            }
        }
        if policy.is_none() {
            assert!(!grant.borrow().read_only);
        }
    }
    desktop.set_on_mouse_move(None);
    let Some(RecordedInput::MouseMove(point)) = desktop.recorded_inputs().last().cloned() else {
        panic!("expected final desktop pointer write");
    };
    assert_eq!(desktop.cursor_position().unwrap(), Some((point.desktop_x, point.desktop_y)));
    assert_eq!(rt.remote_apps.controller_client_id(), None);
}

#[tokio::test]
async fn forced_close_drains_held_input_even_when_the_session_cannot_finish_writing() {
    use tokio::io::AsyncReadExt;
    for (close_all, reject_up) in [(false, false), (true, false), (false, true), (true, true)] {
        let (rt, _, desktop) = make_runtime();
        // A one-byte buffer gives us a deterministic barrier inside write_message.
        let (mut client, server) = tokio::io::duplex(1);
        let task = tokio::spawn(handle_connection(server, rt.clone()));
        write_message(&mut client, &app_hello("mac-a", "tok-a", SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach { window_id: "win:00001000:4100:1".into() },
            stream_id: Some(31),
        })).await.unwrap();
        assert!(matches!(recv(&mut client).await, MessageBody::Welcome(_)));
        write_message(&mut client, &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key { key: KeyCode::KeyA, pressed: true, repeat: false },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 31 },
        }))).await.unwrap();
        write_message(&mut client, &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 2, sent_at_ms: 0,
        }))).await.unwrap();
        timeout(Duration::from_secs(2), client.read_u8()).await.unwrap().unwrap();
        assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::Key { pressed: true, .. })));
        desktop.reject_key_up(reject_up);
        assert_eq!(if close_all { rt.remote_apps.close_all() } else { rt.remote_apps.close_client("mac-a") }, 1);
        let (_b, grant, _) = rt.remote_apps.register_app("next".into(), "mac-b".into(), "b".into(), None).unwrap();
        assert_eq!(grant.borrow().read_only, reject_up);
        if reject_up {
            assert!(rt.remote_apps.takeover("mac-b").is_none());
            desktop.reject_key_up(false);
            assert!(rt.remote_apps.takeover("mac-b").is_some());
        }
        assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::Key { pressed: false, .. })));
        let generation = grant.borrow().generation;
        assert!(matches!(rt.remote_apps.with_app_control("mac-b", generation, || {
            desktop.inject_key(KeyCode::KeyA, true, false).unwrap();
        }), deskpane_host::remote_app::ControlDispatch::Executed(())));
        desktop.clear_recorded_inputs();
        drop(client);
        task.await.unwrap();
        assert!(desktop.recorded_inputs().is_empty(), "late cleanup released the new controller's input");
    }
}

#[tokio::test]
async fn second_client_starts_read_only_and_can_take_over_and_revocation_closes_sessions() {
    let (rt, _, _) = make_runtime();

    let mut a = spawn_session(rt.clone());
    write_message(
        &mut a,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(31),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa) = recv(&mut a).await else {
        panic!("expected Welcome A");
    };
    assert!(!wa.remote_app.unwrap().read_only);

    let mut b = spawn_session(rt.clone());
    write_message(
        &mut b,
        &app_hello(
            "mac-b",
            "tok-b",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(32),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wb) = recv(&mut b).await else {
        panic!("expected Welcome B");
    };
    assert!(wb.remote_app.unwrap().read_only);

    // Explicit manual takeover by B.
    write_message(&mut b, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await
        .unwrap();
    let MessageBody::RemoteAppState(sb) = recv(&mut b).await else {
        panic!("expected takeover state for B");
    };
    assert!(!sb.read_only);
    let MessageBody::RemoteAppState(sa) = recv(&mut a).await else {
        panic!("expected read-only downgrade for A");
    };
    assert!(sa.read_only);

    // Revoking mac-b immediately terminates B's session while A remains connected.
    rt.remote_apps.close_client("mac-b");
    let end_b = recv(&mut b).await;
    assert!(matches!(
        end_b,
        MessageBody::Error(e) if e.code == ErrorCode::Unauthorized
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rt.remote_apps.active_app_count(), 1);
    drop(a);
    let _ = RemoteAppLifecycleState::Closed;
}

#[tokio::test]
async fn desktop_receives_readonly_notice_reclaims_inplace_and_respects_initial_app_controller() {
    let (rt, _, desktop) = make_runtime();

    // 1) Desktop B connects first and holds KeyB.
    let mut desktop_b = spawn_session(rt.clone());
    write_message(&mut desktop_b, &desktop_hello("mac-b", "tok-b"))
        .await
        .unwrap();
    let MessageBody::Welcome(wb) = recv(&mut desktop_b).await else {
        panic!("expected desktop Welcome");
    };
    assert!(wb.control_enabled);

    write_message(
        &mut desktop_b,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::Key {
                key: KeyCode::KeyB,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 2) App A connects (read-only) and takes over -> Desktop B MUST release KeyB AND receive
    //    ControlState { active: false }!
    let mut app_a = spawn_session(rt.clone());
    write_message(
        &mut app_a,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(33),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa) = recv(&mut app_a).await else {
        panic!("expected app Welcome");
    };
    assert!(wa.remote_app.unwrap().read_only);

    write_message(&mut app_a, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await
        .unwrap();
    let MessageBody::RemoteAppState(sa) = recv(&mut app_a).await else {
        panic!("expected takeover RemoteAppState");
    };
    assert!(!sa.read_only);

    // Desktop B MUST receive ControlState { active: false } promptly (within 600ms)!
    let mut desktop_got_readonly = false;
    for _ in 0..4 {
        if let MessageBody::ControlState(cs) = recv(&mut desktop_b).await {
            if !cs.active {
                desktop_got_readonly = true;
                break;
            }
        }
    }
    assert!(
        desktop_got_readonly,
        "Desktop B must receive ControlState(active=false) when App A takes over"
    );
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyB,
            pressed: false,
            ..
        }
    )));

    // 3) Desktop B reclaims control IN PLACE on its existing connection via ControlState(active=true)!
    write_message(
        &mut desktop_b,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "reclaim".into(),
            text_control_epoch: None,
        })),
    )
    .await
    .unwrap();

    // App A MUST be demoted to read_only = true!
    let mut app_demoted = false;
    for _ in 0..4 {
        if let MessageBody::RemoteAppState(st) = recv(&mut app_a).await {
            if st.read_only {
                app_demoted = true;
                break;
            }
        }
    }
    assert!(app_demoted, "App A must become read-only when Desktop B reclaims");

    // Desktop B's KeyC MUST now be injected cleanly, while App A's KeyA is blocked!
    write_message(
        &mut desktop_b,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            2,
            InputEvent::Key {
                key: KeyCode::KeyC,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 33 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let snap = desktop.recorded_inputs();
    assert!(
        snap.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyC,
                pressed: true,
                ..
            }
        )),
        "Desktop B must be able to inject KeyC after in-place reclaim"
    );
    assert!(
        !snap.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyA,
                pressed: true,
                ..
            }
        )),
        "App A must not inject KeyA after Desktop B reclaimed control"
    );

    // 4) Separate runtime: App A connects FIRST -> Desktop B connects AFTER ->
    //    Desktop B MUST receive Welcome.control_enabled == false!
    let (rt2, _, _) = make_runtime();
    let mut app_first = spawn_session(rt2.clone());
    write_message(
        &mut app_first,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(34),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa2) = recv(&mut app_first).await else {
        panic!("expected app Welcome");
    };
    assert!(!wa2.remote_app.unwrap().read_only);

    let mut desk_second = spawn_session(rt2.clone());
    write_message(&mut desk_second, &desktop_hello("mac-b", "tok-b"))
        .await
        .unwrap();
    let MessageBody::Welcome(wb2) = recv(&mut desk_second).await else {
        panic!("expected desktop Welcome");
    };
    assert!(
        !wb2.control_enabled,
        "Desktop B connecting while App A holds control must receive Welcome.control_enabled = false"
    );
}

#[tokio::test]
async fn rapid_synchronous_handoffs_release_held_keys_both_ways_and_void_partial_old_input() {
    let (rt, _, desktop) = make_runtime();

    // Connect App A (controller) and Desktop B (read-only).
    let mut app_a = spawn_session(rt.clone());
    write_message(
        &mut app_a,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(35),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut app_a).await else {
        panic!("expected app Welcome");
    };

    let mut desktop_b = spawn_session(rt.clone());
    write_message(&mut desktop_b, &desktop_hello("mac-b", "tok-b"))
        .await
        .unwrap();
    let MessageBody::Welcome(wb) = recv(&mut desktop_b).await else {
        panic!("expected desktop Welcome");
    };
    assert!(!wb.control_enabled);

    // 1) App A holds KeyA -> synchronous rapid takeover(B) then takeover(A) -> KeyA Up MUST fire!
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 35 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyA,
            pressed: true,
            ..
        }
    )));

    assert!(rt.remote_apps.takeover("mac-b").is_some());
    assert!(rt.remote_apps.takeover("mac-a").is_some());
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyA,
                pressed: false,
                ..
            }
        )),
        "synchronous A->B->A handoff must still release held KeyA"
    );

    // 2) Pre-handoff partial KeyC frame: send first 6 bytes of KeyC Down on App A,
    //    run two rapid handoffs (A -> B -> A), then finish KeyC Down + send Ping + KeyD Down.
    //    Pong must succeed, stale KeyC MUST NOT execute, fresh KeyD MUST execute!
    let key_c_frame = encode_frame(&WireMessage::v1(MessageBody::InputEvent(
        InputEventMessage {
            seq: 2,
            event: InputEvent::Key {
                key: KeyCode::KeyC,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 35 },
        },
    )))
    .unwrap();
    app_a.write_all(&key_c_frame[..6]).await.unwrap();
    app_a.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(rt.remote_apps.takeover("mac-b").is_some());
    assert!(rt.remote_apps.takeover("mac-a").is_some());

    app_a.write_all(&key_c_frame[6..]).await.unwrap();
    app_a.flush().await.unwrap();
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 77,
            sent_at_ms: 100,
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::Key {
                key: KeyCode::KeyD,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 35 },
        })),
    )
    .await
    .unwrap();

    let mut saw_pong = false;
    for _ in 0..5 {
        if matches!(recv(&mut app_a).await, MessageBody::Pong(p) if p.seq == 77) {
            saw_pong = true;
            break;
        }
    }
    assert!(saw_pong, "framing must stay synced and answer Pong");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let snap = desktop.recorded_inputs();
    assert!(
        !snap.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyC,
                pressed: true,
                ..
            }
        )),
        "pre-handoff partial KeyC frame must be voided after handoffs"
    );
    assert!(
        snap.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyD,
                pressed: true,
                ..
            }
        )),
        "fresh post-handoff KeyD must still execute cleanly"
    );

    // 3) Reverse direction: Desktop B reclaims, holds KeyB, synchronous B -> A -> B -> KeyB Up MUST fire!
    write_message(
        &mut desktop_b,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "reclaim".into(),
            text_control_epoch: None,
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    write_message(
        &mut desktop_b,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::Key {
                key: KeyCode::KeyB,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyB,
            pressed: true,
            ..
        }
    )));

    assert!(rt.remote_apps.takeover("mac-a").is_some());
    assert!(rt.remote_apps.takeover("mac-b").is_some());
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyB,
                pressed: false,
                ..
            }
        )),
        "synchronous B->A->B handoff must release held desktop KeyB"
    );
}

#[tokio::test]
async fn pointer_move_failure_aborts_click_and_wheel_dispatch() {
    struct FailingMoveDesktop {
        inner: Arc<MockDesktopBackend>,
        fail_move: Arc<AtomicBool>,
    }

    impl DesktopBackend for FailingMoveDesktop {
        fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
            self.inner.list_displays()
        }
        fn inject_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), String> {
            self.inner.inject_key(key, pressed, repeat)
        }
        fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
            if self.fail_move.load(Ordering::Acquire) {
                return Err("simulated cursor positioning failure".into());
            }
            self.inner.inject_mouse_move(point)
        }
        fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
            self.inner.inject_mouse_button(button, pressed)
        }
        fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String> {
            self.inner.inject_mouse_wheel(delta_x, delta_y)
        }
        fn set_clipboard_text(&self, text: &str) -> Result<(), String> {
            self.inner.set_clipboard_text(text)
        }
        fn get_clipboard_text(&self) -> Result<Option<String>, String> {
            self.inner.get_clipboard_text()
        }
        fn subscribe_clipboard_changes(&self) -> tokio::sync::broadcast::Receiver<String> {
            self.inner.subscribe_clipboard_changes()
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac-a".into(),
        client_name: "Mac A".into(),
        auth_token: "tok-a".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: true,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();

    let inner_desktop = Arc::new(MockDesktopBackend::default());
    let fail_move = Arc::new(AtomicBool::new(false));
    let failing_desktop: Arc<dyn DesktopBackend> = Arc::new(FailingMoveDesktop {
        inner: inner_desktop.clone(),
        fail_move: fail_move.clone(),
    });
    let mock_apps = Arc::new(MockRemoteAppBackend::with_sample_apps());
    let mut rt = HostRuntime::new(store, state, failing_desktop, None);
    rt.remote_app_backend = mock_apps;
    let rt = Arc::new(rt);

    let mut s = spawn_session(rt);
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(36),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut s).await else {
        panic!("expected Welcome");
    };

    // Establish pointer sample first, then arm inject_mouse_move failure.
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 36 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let baseline = inner_desktop.recorded_inputs().len();

    fail_move.store(true, Ordering::Release);
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 36 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: -120,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 36 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        inner_desktop.recorded_inputs().len(),
        baseline,
        "failed pointer move must abort both MouseDown and MouseWheel dispatch"
    );
}

#[tokio::test]
async fn temporarily_hidden_cloaked_or_untitled_window_reports_unavailable_and_recovers() {
    let (rt, mock_apps, desktop) = make_runtime();

    let mut s = spawn_session(rt.clone());
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(37),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut s).await else {
        panic!("expected Welcome");
    };

    // 1) Temporarily hide window -> MUST transition to Unavailable (NOT Closed/EOF!)
    //    and report audio isolation unavailable.
    mock_apps.state.lock().unwrap().nodes[0].is_visible = false;
    let mut saw_hidden_unavailable = false;
    for _ in 0..4 {
        match recv(&mut s).await {
            MessageBody::RemoteAppState(st)
                if st.state == RemoteAppLifecycleState::Unavailable =>
            {
                assert!(matches!(
                    st.audio_isolation,
                    RemoteAppAudioIsolation::Unavailable { .. }
                ));
                saw_hidden_unavailable = true;
                break;
            }
            MessageBody::AudioStreamStatus(ast) => {
                assert_eq!(ast.state, AudioStreamState::Unsupported);
            }
            other => panic!("unexpected message while hiding window: {other:?}"),
        }
    }
    assert!(saw_hidden_unavailable, "expected Unavailable state for hidden window");

    // 2) Restore visibility, then cloak -> remains alive (still Unavailable, Ping -> Pong works!).
    {
        let mut st = mock_apps.state.lock().unwrap();
        st.nodes[0].is_visible = true;
        st.nodes[0].is_cloaked = true;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 1,
            sent_at_ms: 10,
        })),
    )
    .await
    .unwrap();
    let mut saw_pong = false;
    for _ in 0..4 {
        match recv(&mut s).await {
            MessageBody::Pong(p) if p.seq == 1 => {
                saw_pong = true;
                break;
            }
            MessageBody::RemoteAppState(st) => {
                assert_ne!(st.state, RemoteAppLifecycleState::Closed);
            }
            _ => {}
        }
    }
    assert!(saw_pong, "cloaked window must stay alive, not close with EOF");

    // 3) Uncloak, clear title temporarily -> still alive (Unavailable, NOT Closed/EOF!).
    {
        let mut st = mock_apps.state.lock().unwrap();
        st.nodes[0].is_cloaked = false;
        st.nodes[0].title.clear();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 2,
            sent_at_ms: 20,
        })),
    )
    .await
    .unwrap();
    let mut saw_pong2 = false;
    for _ in 0..4 {
        match recv(&mut s).await {
            MessageBody::Pong(p) if p.seq == 2 => {
                saw_pong2 = true;
                break;
            }
            MessageBody::RemoteAppState(st) => {
                assert_ne!(st.state, RemoteAppLifecycleState::Closed);
            }
            _ => {}
        }
    }
    assert!(saw_pong2, "untitled window must stay alive, not close with EOF");

    // 4) Restore title -> recovers seamlessly back to Active and accepts input again!
    mock_apps.state.lock().unwrap().nodes[0].title = "Existing Document - Notepad".into();
    let mut recovered_active = false;
    for _ in 0..5 {
        if let MessageBody::RemoteAppState(st) = recv(&mut s).await {
            if st.state == RemoteAppLifecycleState::Active {
                recovered_active = true;
                break;
            }
        }
    }
    assert!(recovered_active, "window must recover to Active once visible and titled again");

    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 37 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyA,
            pressed: true,
            ..
        }
    )));
}

#[tokio::test]
async fn desktop_sibling_app_reclaim_restores_desktop_control_without_promoting_viewers() {
    let (rt, _mock_apps, desktop) = make_runtime();
    {
        let mut st = rt.state.lock().await;
        st.paired_clients.push(PairedClient {
            kind: deskpane_protocol::code::Kind::App,
            client_id: "mac-c".into(),
            client_name: "Mac C".into(),
            auth_token: "tok-c".into(),
            clipboard_enabled: true,
            terminal_enabled: true,
            file_transfer_enabled: true,
            gamepad_enabled: true,
            gamepad_revision: 0,
            paired_at_unix: 3,
        });
        rt.store.save_state(&st).unwrap();
    }

    // 1) Desktop B connects and holds initial control.
    let mut desk_b = spawn_session(rt.clone());
    write_message(&mut desk_b, &app_hello("mac-b", "tok-b", SessionRequest::Desktop))
        .await
        .unwrap();
    let MessageBody::Welcome(wb) = recv(&mut desk_b).await else {
        panic!("expected Desktop B Welcome");
    };
    assert!(wb.control_enabled);

    // 2) App A (different client) connects read-only, plus Viewer C connects read-only.
    let mut app_a = spawn_session(rt.clone());
    write_message(
        &mut app_a,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(40),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa) = recv(&mut app_a).await else {
        panic!("expected App A Welcome");
    };
    assert!(wa.remote_app.unwrap().read_only);

    let mut viewer_c = spawn_session(rt.clone());
    write_message(
        &mut viewer_c,
        &app_hello(
            "mac-c",
            "tok-c",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(41),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wc) = recv(&mut viewer_c).await else {
        panic!("expected Viewer C Welcome");
    };
    assert!(wc.remote_app.unwrap().read_only);

    // 3) App A takes over -> Desktop B receives ControlState(active=false).
    write_message(&mut app_a, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await
        .unwrap();
    let MessageBody::RemoteAppState(a_active) = recv(&mut app_a).await else {
        panic!("expected App A active state");
    };
    assert!(!a_active.read_only);
    let mut desk_b_revoked = false;
    for _ in 0..6 {
        if let MessageBody::ControlState(cs) = recv(&mut desk_b).await {
            if !cs.active {
                desk_b_revoked = true;
                break;
            }
        }
    }
    assert!(desk_b_revoked, "Desktop B must receive ControlState(active=false)");

    // 4) B's sibling App session (same client_id = "mac-b") connects and explicitly reclaims!
    let mut app_b = spawn_session(rt.clone());
    write_message(
        &mut app_b,
        &app_hello(
            "mac-b",
            "tok-b",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(42),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wab) = recv(&mut app_b).await else {
        panic!("expected App B Welcome");
    };
    assert!(wab.remote_app.unwrap().read_only);

    write_message(&mut app_b, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await
        .unwrap();
    let MessageBody::RemoteAppState(b_app_writable) = recv(&mut app_b).await else {
        panic!("expected App B writable state");
    };
    assert!(!b_app_writable.read_only);

    // Original Desktop B MUST receive ControlState(active=true) within 500ms and KeyD MUST work!
    let reclaimed = timeout(Duration::from_millis(500), async {
        loop {
            if let MessageBody::ControlState(cs) = recv(&mut desk_b).await {
                if cs.active {
                    return true;
                }
            }
        }
    })
    .await
    .expect("Desktop B must receive ControlState(active=true) after sibling App B reclaim");
    assert!(reclaimed);

    desktop.clear_recorded_inputs();
    write_message(
        &mut desk_b,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyD,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Display { display_id: None },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyD,
                pressed: true,
                ..
            }
        )),
        "Desktop B KeyD must execute after sibling App B reclaim"
    );

    // 5) When B's Desktop and App disconnect, ordinary read-only Viewer C MUST NOT auto-promote!
    drop(desk_b);
    drop(app_b);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(rt.remote_apps.controller_client_id(), None);
    desktop.clear_recorded_inputs();
    write_message(
        &mut viewer_c,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyE,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 41 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        desktop.recorded_inputs().is_empty(),
        "ordinary viewer must never auto-acquire control when controller disconnects"
    );
}

#[tokio::test]
async fn desktop_fragmented_input_across_aba_handoff_notifies_and_voids_old_frame() {
    let (rt, _mock_apps, desktop) = make_runtime();

    let mut desk_b = spawn_session(rt.clone());
    write_message(&mut desk_b, &app_hello("mac-b", "tok-b", SessionRequest::Desktop))
        .await
        .unwrap();
    let MessageBody::Welcome(wb) = recv(&mut desk_b).await else {
        panic!("expected Desktop B Welcome");
    };
    assert!(wb.control_enabled);

    let mut app_a = spawn_session(rt.clone());
    write_message(
        &mut app_a,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(43),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut app_a).await else {
        panic!("expected App A Welcome");
    };

    // Desktop B starts sending a fragmented KeyC frame (first 6 bytes).
    let old_key_c = deskpane_protocol::encode_frame(&WireMessage::v1(MessageBody::InputEvent(
        InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyC,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Display { display_id: None },
        },
    )))
    .unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut desk_b, &old_key_c[..6])
        .await
        .unwrap();
    tokio::io::AsyncWriteExt::flush(&mut desk_b).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Direct handoff B -> A -> B, asserting notifications at each step!
    assert!(rt.remote_apps.takeover("mac-a").is_some());
    let saw_false = timeout(Duration::from_millis(500), async {
        loop {
            if let MessageBody::ControlState(cs) = recv(&mut desk_b).await {
                if !cs.active {
                    return true;
                }
            }
        }
    })
    .await
    .expect("Desktop B must receive ControlState(active=false)");
    assert!(saw_false);

    assert!(rt.remote_apps.takeover("mac-b").is_some());
    let saw_true = timeout(Duration::from_millis(500), async {
        loop {
            if let MessageBody::ControlState(cs) = recv(&mut desk_b).await {
                if cs.active {
                    return true;
                }
            }
        }
    })
    .await
    .expect("Desktop B must receive ControlState(active=true) on reclaim");
    assert!(saw_true);

    // Complete old fragmented KeyC -> MUST be dropped; new KeyD -> MUST execute!
    desktop.clear_recorded_inputs();
    tokio::io::AsyncWriteExt::write_all(&mut desk_b, &old_key_c[6..])
        .await
        .unwrap();
    write_message(
        &mut desk_b,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::Key {
                key: KeyCode::KeyD,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Display { display_id: None },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let inputs = desktop.recorded_inputs();
    assert!(
        !inputs.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyC,
                ..
            }
        )),
        "pre-handoff fragmented desktop KeyC must be dropped, inputs={inputs:?}"
    );
    assert!(
        inputs.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyD,
                pressed: true,
                ..
            }
        )),
        "post-reclaim desktop KeyD must execute, inputs={inputs:?}"
    );
}

#[tokio::test]
async fn mid_move_handoff_during_click_and_wheel_avoids_deadlock_and_suppresses_input() {
    let (rt, _mock_apps, desktop) = make_runtime();

    let mut app_a = spawn_session(rt.clone());
    write_message(
        &mut app_a,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(44),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa) = recv(&mut app_a).await else {
        panic!("expected App A Welcome");
    };
    assert!(!wa.remote_app.unwrap().read_only);

    let mut desk_b = spawn_session(rt.clone());
    write_message(&mut desk_b, &app_hello("mac-b", "tok-b", SessionRequest::Desktop))
        .await
        .unwrap();
    let MessageBody::Welcome(_) = recv(&mut desk_b).await else {
        panic!("expected Desktop B Welcome");
    };

    // 1st inject_mouse_move establishes pointer inside window A.
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 44 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    desktop.clear_recorded_inputs();

    // Arm synchronous B -> A handoff INSIDE the 2nd inject_mouse_move (pre-click move).
    let handoff_fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rt_hook = rt.clone();
    let fired_click = handoff_fired.clone();
    desktop.set_on_mouse_move(Some(Box::new(move |_| {
        if fired_click.fetch_add(1, Ordering::AcqRel) == 0 {
            assert!(rt_hook.remote_apps.takeover("mac-b").is_some());
            assert!(rt_hook.remote_apps.takeover("mac-a").is_some());
        }
    })));

    // Send MouseDown + MouseUp -> hook runs on same thread without deadlock, and NEITHER Down nor Up fires!
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 44 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 44 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(handoff_fired.load(Ordering::Acquire), 1);
    let after_click = desktop.recorded_inputs();
    assert!(
        !after_click
            .iter()
            .any(|e| matches!(e, RecordedInput::MouseButton { .. })),
        "mid-move handoff during click must suppress both Down and Up, inputs={after_click:?}"
    );

    // Re-arm synchronous B -> A handoff INSIDE MouseWheel's inject_mouse_move.
    desktop.clear_recorded_inputs();
    let wheel_fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rt_hook2 = rt.clone();
    let fired_wheel = wheel_fired.clone();
    desktop.set_on_mouse_move(Some(Box::new(move |_| {
        if fired_wheel.fetch_add(1, Ordering::AcqRel) == 0 {
            assert!(rt_hook2.remote_apps.takeover("mac-b").is_some());
            assert!(rt_hook2.remote_apps.takeover("mac-a").is_some());
        }
    })));
    write_message(
        &mut app_a,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: -120,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 44 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    desktop.set_on_mouse_move(None);
    assert_eq!(wheel_fired.load(Ordering::Acquire), 1);
    let after_wheel = desktop.recorded_inputs();
    assert!(
        !after_wheel
            .iter()
            .any(|e| matches!(e, RecordedInput::MouseWheel { .. })),
        "mid-move handoff during wheel must suppress MouseWheel, inputs={after_wheel:?}"
    );
}

#[tokio::test]
async fn readonly_fragmented_input_is_voided_on_direct_and_sibling_takeover_while_new_input_works() {
    let (rt, _mock_apps, desktop) = make_runtime();

    // Desktop B holds initial control.
    let mut desk_b = spawn_session(rt.clone());
    write_message(&mut desk_b, &app_hello("mac-b", "tok-b", SessionRequest::Desktop))
        .await
        .unwrap();
    let MessageBody::Welcome(wb) = recv(&mut desk_b).await else {
        panic!("expected Desktop B Welcome");
    };
    assert!(wb.control_enabled);

    // App A1 (read-only) and sibling App A2 (same client_id = "mac-a", read-only).
    let mut app_a1 = spawn_session(rt.clone());
    write_message(
        &mut app_a1,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(45),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa1) = recv(&mut app_a1).await else {
        panic!("expected App A1 Welcome");
    };
    assert!(wa1.remote_app.unwrap().read_only);

    let mut app_a2 = spawn_session(rt.clone());
    write_message(
        &mut app_a2,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(46),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(wa2) = recv(&mut app_a2).await else {
        panic!("expected App A2 Welcome");
    };
    assert!(wa2.remote_app.unwrap().read_only);

    // Part 1 (reader_becomes_controller): Read-only A1 sends first 6 bytes of KeyC,
    // then direct takeover grants A control, then A1 finishes KeyC + sends new KeyD.
    let key_c = deskpane_protocol::encode_frame(&WireMessage::v1(MessageBody::InputEvent(
        InputEventMessage {
            seq: 1,
            event: InputEvent::Key {
                key: KeyCode::KeyC,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 45 },
        },
    )))
    .unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut app_a1, &key_c[..6])
        .await
        .unwrap();
    tokio::io::AsyncWriteExt::flush(&mut app_a1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(rt.remote_apps.takeover("mac-a").is_some());
    let MessageBody::RemoteAppState(st_a1) = recv(&mut app_a1).await else {
        panic!("expected A1 writable update");
    };
    assert!(!st_a1.read_only);

    desktop.clear_recorded_inputs();
    tokio::io::AsyncWriteExt::write_all(&mut app_a1, &key_c[6..])
        .await
        .unwrap();
    write_message(
        &mut app_a1,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::Key {
                key: KeyCode::KeyD,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 45 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let part1 = desktop.recorded_inputs();
    assert!(
        !part1
            .iter()
            .any(|e| matches!(e, RecordedInput::Key { key: KeyCode::KeyC, .. })),
        "read-only pre-takeover fragmented KeyC must be dropped, inputs={part1:?}"
    );
    assert!(
        part1.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyD,
                pressed: true,
                ..
            }
        )),
        "post-takeover KeyD must execute, inputs={part1:?}"
    );

    // Part 2 (readonly_fragment_real_takeover): Desktop B reclaims control; read-only A1
    // sends first 6 bytes of KeyE; sibling App A2 sends RemoteAppTakeover over the wire;
    // A1 receives writable notice and completes KeyE + sends new KeyF.
    write_message(
        &mut desk_b,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            text_control_epoch: None,
            active: true,
            reason: "reclaim".into(),
        })),
    )
    .await
    .unwrap();
    let mut a1_ro = false;
    for _ in 0..4 {
        if let MessageBody::RemoteAppState(st) = recv(&mut app_a1).await {
            if st.read_only {
                a1_ro = true;
                break;
            }
        }
    }
    assert!(a1_ro, "A1 must transition to read_only after Desktop B reclaims");

    let key_e = deskpane_protocol::encode_frame(&WireMessage::v1(MessageBody::InputEvent(
        InputEventMessage {
            seq: 3,
            event: InputEvent::Key {
                key: KeyCode::KeyE,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 45 },
        },
    )))
    .unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut app_a1, &key_e[..6])
        .await
        .unwrap();
    tokio::io::AsyncWriteExt::flush(&mut app_a1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    write_message(&mut app_a2, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await
        .unwrap();
    let mut a1_writable = false;
    for _ in 0..4 {
        if let MessageBody::RemoteAppState(st) = recv(&mut app_a1).await {
            if !st.read_only {
                a1_writable = true;
                break;
            }
        }
    }
    assert!(a1_writable, "A1 must receive writable state after sibling A2 takeover");

    desktop.clear_recorded_inputs();
    tokio::io::AsyncWriteExt::write_all(&mut app_a1, &key_e[6..])
        .await
        .unwrap();
    write_message(
        &mut app_a1,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::Key {
                key: KeyCode::KeyF,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 45 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let part2 = desktop.recorded_inputs();
    assert!(
        !part2
            .iter()
            .any(|e| matches!(e, RecordedInput::Key { key: KeyCode::KeyE, .. })),
        "read-only pre-sibling-takeover KeyE must be dropped, inputs={part2:?}"
    );
    assert!(
        part2.iter().any(|e| matches!(
            e,
            RecordedInput::Key {
                key: KeyCode::KeyF,
                pressed: true,
                ..
            }
        )),
        "post-sibling-takeover KeyF must execute, inputs={part2:?}"
    );
}

#[tokio::test]
async fn constrained_cursor_mismatch_suppresses_click_and_wheel_even_when_move_returns_ok() {
    let (rt, _mock_apps, desktop) = make_runtime();

    let mut s = spawn_session(rt);
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(47),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut s).await else {
        panic!("expected Welcome");
    };

    // Establish pointer sample at window center (600, 410).
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 1,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 47 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    desktop.clear_recorded_inputs();

    // Simulate OS cursor constrained at (20, 20) even though inject_mouse_move returns Ok(()).
    desktop.set_constrained_cursor(Some((20, 20)));
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 47 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 47 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: -120,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 47 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let constrained_inputs = desktop.recorded_inputs();
    assert!(
        !constrained_inputs.iter().any(|e| matches!(
            e,
            RecordedInput::MouseButton { .. } | RecordedInput::MouseWheel { .. }
        )),
        "constrained cursor mismatch (20,20 vs 600,410) must suppress click and wheel, inputs={constrained_inputs:?}"
    );

    // Removing the constraint restores normal click and wheel delivery.
    desktop.set_constrained_cursor(None);
    desktop.clear_recorded_inputs();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 5,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 47 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 6,
            event: InputEvent::MouseWheel {
                delta_x: 0,
                delta_y: -120,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 47 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let normal_inputs = desktop.recorded_inputs();
    assert!(normal_inputs.iter().any(|e| matches!(
        e,
        RecordedInput::MouseButton {
            button: MouseButton::Left,
            pressed: true
        }
    )));
    assert!(normal_inputs
        .iter()
        .any(|e| matches!(e, RecordedInput::MouseWheel { delta_y: -120, .. })));
}

#[tokio::test]
async fn shared_pid_audio_stops_immediately_when_bound_window_becomes_hidden_cloaked_or_untitled() {
    #[derive(Clone, Copy, Debug)]
    enum DegradeMode {
        Hidden,
        Cloaked,
        Untitled,
    }
    struct StoppingAudioHandle {
        stop: Arc<AtomicBool>,
    }
    impl AudioStreamProducerHandle for StoppingAudioHandle {
        fn stop(&self) {
            self.stop.store(true, Ordering::Release);
        }
    }
    struct StoppingAudioProvider {
        stopped: Arc<AtomicBool>,
    }
    impl AudioStreamProvider for StoppingAudioProvider {
        fn start_stream(
            &self,
            config: AudioCaptureConfig,
            event_tx: mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_task = stop.clone();
            let stopped_obs = self.stopped.clone();
            tokio::spawn(async move {
                let _ = event_tx
                    .send(AudioPipelineEvent::Started {
                        stream_id: config.stream_id,
                        codec: config.codec,
                        sample_rate: config.sample_rate,
                        channels: config.channels,
                        frame_duration_ms: config.frame_duration_ms,
                        bitrate_bps: config.bitrate_bps,
                        device_name: "MockProcessLoopback".into(),
                                generation: 0,
        })
                    .await;
                let mut ts = 0u64;
                while !stop_task.load(Ordering::Acquire) {
                    let frame = EncodedAudioFrame {
                        stream_id: config.stream_id,
                        codec: config.codec,
                        sample_rate: config.sample_rate,
                        channels: config.channels,
                        payload: vec![0xBB; 48],
                        capture_ts_us: ts,
                        frame_samples_per_channel: 240,
                        input_peak_linear: 0.2,
                    };
                    if event_tx.send(AudioPipelineEvent::Frame(frame)).await.is_err() {
                        break;
                    }
                    ts += 5_000;
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }
                stopped_obs.store(true, Ordering::Release);
            });
            Ok(Box::new(StoppingAudioHandle { stop }))
        }
    }

    for (idx, mode) in [
        DegradeMode::Hidden,
        DegradeMode::Cloaked,
        DegradeMode::Untitled,
    ]
    .into_iter()
    .enumerate()
    {
        let stream_id = 48 + idx as u16;
        let stopped_flag = Arc::new(AtomicBool::new(false));
        let provider: Arc<dyn AudioStreamProvider> = Arc::new(StoppingAudioProvider {
            stopped: stopped_flag.clone(),
        });
        let (rt, mock_apps, _) = make_runtime_with_media(None, Some(provider));
        let (ep_a, ep_b, host_conn, client_conn) = loopback_iroh_pair().await;

        let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
        let rt_task = rt.clone();
        let control_rx = rt.control_tx.subscribe();
        let hello = app_hello_struct(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(stream_id),
            },
        );
        tokio::spawn(async move {
            handle_remote_app_session(
                &mut server_stream,
                rt_task,
                hello,
                RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                Some(stream_id),
                Some(host_conn),
                None,
                control_rx,
            )
            .await;
        });

        let MessageBody::Welcome(_) = recv(&mut client_stream).await else {
            panic!("expected Welcome for {mode:?}");
        };
        write_message(
            &mut client_stream,
            &WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
                stream_id,
                codec: AudioCodec::Opus,
                capture_mode: AudioCaptureMode::ProcessLoopback { pid: 4100 },
                ..StartAudioStream::default_low_latency()
            })),
        )
        .await
        .unwrap();

        let (hdr, payload) = timeout(Duration::from_secs(2), read_media_datagram(&client_conn))
            .await
            .expect("expected initial Opus datagram")
            .unwrap();
        assert!(hdr.valid_audio(payload.len()));

        // Add visible sibling window B sharing PID 4100 AND degrade bound window A
        // (hidden, cloaked, or untitled) simultaneously.
        {
            let mut st = mock_apps.state.lock().unwrap();
            let a = st.nodes.iter_mut().find(|n| n.hwnd == 0x1000).unwrap();
            match mode {
                DegradeMode::Hidden => a.is_visible = false,
                DegradeMode::Cloaked => a.is_cloaked = true,
                DegradeMode::Untitled => a.title.clear(),
            }
        }
        mock_apps.add_window(
            WindowNode {
                hwnd: 0x1400 + idx as u64,
                pid: 4100,
                thread_id: 100,
                owner_hwnd: 0,
                root_owner_hwnd: 0,
                class_name: "Notepad".into(),
                is_popup: false,
                is_tool_window: false,
                is_app_window: true,
                is_visible: true,
                is_minimized: false,
                is_cloaked: false,
                is_elevated: false,
                is_protected: false,
                rect: RemoteWindowRect {
                    x: 1120,
                    y: 90,
                    width: 800,
                    height: 600,
                },
                title: "Sibling Window B".into(),
                app_name: "Notepad".into(),
                dpi_scale: 1.0,
            },
            Some("app:notepad".into()),
        );

        let mut saw_unsupported = false;
        let mut saw_unavailable_state = false;
        for _ in 0..10 {
            match recv(&mut client_stream).await {
                MessageBody::AudioStreamStatus(st)
                    if st.state == AudioStreamState::Unsupported =>
                {
                    saw_unsupported = true;
                }
                MessageBody::RemoteAppState(st)
                    if st.state == RemoteAppLifecycleState::Unavailable =>
                {
                    assert!(
                        matches!(st.audio_isolation, RemoteAppAudioIsolation::Unavailable { .. }),
                        "{mode:?}: degraded bound window with visible sibling must report audio Unavailable, got {:?}",
                        st.audio_isolation
                    );
                    saw_unavailable_state = true;
                }
                _ => {}
            }
            if saw_unsupported && saw_unavailable_state {
                break;
            }
        }
        assert!(saw_unsupported, "{mode:?}: expected AudioStreamStatus::Unsupported");
        assert!(saw_unavailable_state, "{mode:?}: expected RemoteAppState::Unavailable");

        // Drain any in-flight datagrams and assert 0 further packets arrive!
        tokio::time::sleep(Duration::from_millis(60)).await;
        while timeout(Duration::from_millis(15), read_media_datagram(&client_conn))
            .await
            .is_ok()
        {}
        assert!(
            timeout(Duration::from_millis(100), read_media_datagram(&client_conn))
                .await
                .is_err(),
            "{mode:?}: audio datagrams must stop completely when ownership is uncertain"
        );
        assert!(
            stopped_flag.load(Ordering::Acquire),
            "{mode:?}: audio producer must be stopped"
        );

        drop(client_stream);
        ep_a.close().await;
        ep_b.close().await;
    }
}

#[tokio::test]
async fn video_epoch_gates_input_across_poll_hide_reveal_policy_change_and_recovery() {
    struct SyntheticVideoHandle {
        requests: Arc<std::sync::atomic::AtomicUsize>,
        cached: deskpane_media_win::pipeline::CaptureGeneration,
        sink: Arc<VideoSink>,
    }
    impl VideoStreamProducerHandle for SyntheticVideoHandle {
        fn stop(&self) {}
        fn set_cursor_mode(&self, mode: deskpane_protocol::StreamCursorMode) {
            assert!(self.sink.push(StreamPipelineEvent::CursorMode(mode)));
        }
        fn request_idr(&self) {
            self.requests.fetch_add(1, Ordering::AcqRel);
            // A real idle encoder can re-encode the last surface with a new timestamp.
            self.sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
                recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
                capture_ts_us: 999_999, width: 802, height: 602, annex_b: vec![0x99; 40],
            }, self.cached.clone()));
        }
    }
    struct SyntheticVideoProvider {
        sinks: Arc<Mutex<Vec<Arc<VideoSink>>>>,
        requests: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl VideoStreamProvider for SyntheticVideoProvider {
        fn supports_window_cursor_suppression(&self) -> bool {
            true
        }

        fn start_stream(
            &self,
            config: StreamPipelineConfig,
            sink: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            assert_eq!(config.cursor_mode, deskpane_protocol::StreamCursorMode::LocalSynced);
            let sink = Arc::new(sink);
            self.sinks.lock().unwrap().push(sink.clone());
            Ok(Box::new(SyntheticVideoHandle {
                cached: sink.window_capture_generation().unwrap(),
                requests: self.requests.clone(),
                sink,
            }))
        }
    }

    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sinks = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn VideoStreamProvider> = Arc::new(SyntheticVideoProvider {
        sinks: sinks.clone(), requests: requests.clone(),
    });
    let (rt, mock_apps, desktop) = make_runtime_with_media(Some(provider), None);
    let (ep_a, ep_b, host_conn, client_conn) = loopback_iroh_pair().await;

    let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
    let rt_task = rt.clone();
    let control_rx = rt.control_tx.subscribe();
    let mut hello = app_hello_struct(
        "mac-a",
        "tok-a",
        SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            stream_id: Some(52),
        },
    );
    hello.capabilities.local_synced_cursor = true;
    tokio::spawn(async move {
        handle_remote_app_session(
            &mut server_stream,
            rt_task,
            hello,
            RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            Some(52),
            Some(host_conn),
            None,
            control_rx,
        )
        .await;
    });

    let MessageBody::Welcome(welcome) = recv(&mut client_stream).await else {
        panic!("expected Welcome");
    };
    assert!(welcome.capabilities.local_synced_cursor);
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::StartStream(StartStream {
            policy: None,
            stream_id: 52,
            target: CaptureTarget::Window {
                hwnd: 0x1000,
                pid: 4100,
                include_popups: true,
            },
            codec_prefs: vec![VideoCodec::Hevc],
            max_width: 0,
            max_height: 0,
            scale_factor: 1.0,
            max_fps: 60,
            cursor_mode: deskpane_protocol::StreamCursorMode::LocalSynced,
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let sink = sinks.lock().unwrap().pop().unwrap();

    // WGC refused suppression at runtime. Report the effective mode with the first IDR.
    assert!(sink.push(StreamPipelineEvent::Started {
        stream_id: 52,
        codec: VideoCodec::Hevc,
        tier: EncoderTier::Nvenc,
        width: 802,
        height: 602,
        fps: 60,
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
    }));
    assert!(sink.push(StreamPipelineEvent::CompositeRect {
        stream_id: 52,
        rect: RemoteWindowRect {
            x: 120,
            y: 90,
            width: 802,
            height: 602,
        },
    }));
    assert!(sink.push(StreamPipelineEvent::CursorFrame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: true,
        capture_ts_us: 16_667,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0x11, 0x22],
    }, sink.window_capture_generation().unwrap(), Some(deskpane_protocol::StreamCursorMode::RemoteOnly))));
    let mut uni1 = timeout(Duration::from_secs(2), client_conn.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let pkt1 = uni1.read_to_end(1024 * 1024).await.unwrap();
    let hdr1 = MediaDatagramHeader::decode(&pkt1[..MEDIA_HEADER_LEN]).unwrap();
    let MessageBody::VideoStreamStatus(vs1) = recv(&mut client_stream).await else {
        panic!("expected initial Running status");
    };
    assert_eq!(vs1.state, VideoStreamState::Running);
    assert_eq!(vs1.window_epoch, hdr1.video_epoch());
    assert!(hdr1.has_embedded_cursor() && !hdr1.has_redundant_prev_audio());
    assert_eq!(vs1.cursor_mode, Some(deskpane_protocol::StreamCursorMode::RemoteOnly));

    for cursor_mode in [deskpane_protocol::StreamCursorMode::LocalSynced, deskpane_protocol::StreamCursorMode::RemoteOnly] {
        write_message(&mut client_stream, &WireMessage::v1(MessageBody::SetCursorMode {
            stream_id: 52, cursor_mode,
        })).await.unwrap();
        let MessageBody::VideoStreamStatus(status) = recv(&mut client_stream).await else {
            panic!("expected live cursor acknowledgement");
        };
        assert_eq!(status.state, VideoStreamState::Running);
        assert_eq!(status.window_epoch, vs1.window_epoch);
        assert_eq!(status.cursor_mode, Some(cursor_mode));
        // Unknown output in between valid pictures must stay unmarked,
        // including when the last Running status announced RemoteOnly.
        for (stamp, mode) in [(33_334, Some(cursor_mode)), (0, None), (50_001, Some(cursor_mode))] {
            assert!(sink.push(StreamPipelineEvent::CursorFrame(EncodedVideoFrame {
                recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: false,
                capture_ts_us: stamp, width: 802, height: 602,
                annex_b: vec![0, 0, 0, 1, 0x02, 0x01, 0x11, 0x22],
            }, sink.window_capture_generation().unwrap(), mode)));
            let mut uni = timeout(Duration::from_secs(2), client_conn.accept_uni()).await.unwrap().unwrap();
            let packet = uni.read_to_end(1024).await.unwrap();
            let header = MediaDatagramHeader::decode(&packet).unwrap();
            assert_eq!(header.video_epoch(), vs1.window_epoch);
            assert_eq!(header.has_embedded_cursor(), mode.is_some_and(|m| m.draws_host_cursor()));
        }
        assert!(sinks.lock().unwrap().is_empty(), "unexpected replacement producer");
    }
    let old_run = sink.window_capture_generation().unwrap();
    // Part A (reveal_before_idr): Hide window node via poll_tick ONLY (no explicit WindowUnavailable),
    // wait for Unavailable, then reveal back to Active without emitting a 2nd IDR yet!
    mock_apps.state.lock().unwrap().nodes[0].is_visible = false;
    let mut saw_unavail = false;
    for _ in 0..6 {
        if let MessageBody::RemoteAppState(st) = recv(&mut client_stream).await {
            if st.state == RemoteAppLifecycleState::Unavailable {
                saw_unavail = true;
                break;
            }
        }
    }
    assert!(saw_unavail);
    assert!(sink.window_capture_generation().is_none());
    assert!(!old_run.current());
    assert_eq!(requests.load(Ordering::Acquire), 0);

    mock_apps.state.lock().unwrap().nodes[0].is_visible = true;
    let mut saw_active = false;
    for _ in 0..6 {
        if let MessageBody::RemoteAppState(st) = recv(&mut client_stream).await {
            if st.state == RemoteAppLifecycleState::Active {
                saw_active = true;
                break;
            }
        }
    }
    assert!(saw_active);

    assert_eq!(requests.load(Ordering::Acquire), 1);
    // Finish this reveal before minimizing so there is a held key
    // and a previously writable stream when the minimize takes effect.
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
        capture_ts_us: 18_000, width: 802, height: 602, annex_b: vec![0x42; 40],
    }, sink.window_capture_generation().unwrap())));
    let mut reveal = timeout(Duration::from_secs(2), client_conn.accept_uni()).await.unwrap().unwrap();
    assert!(reveal.read_to_end(1024 * 1024).await.unwrap().ends_with(&[0x42; 40]));
    while !matches!(recv(&mut client_stream).await, MessageBody::VideoStreamStatus(v)
        if v.state == VideoStreamState::Running) {}
    press_key(&mut client_stream, 52, 1, KeyCode::KeyA).await;
    key_barrier(&mut client_stream).await;
    assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::Key { key: KeyCode::KeyA, pressed: true, .. })));
    // Restore at the same size without obtaining foreground, then retry
    // focus. Neither transition is proof that a new image has been sent.
    let before_minimize = sink.window_capture_generation().unwrap();
    {
        let mut state = mock_apps.state.lock().unwrap();
        state.restore_without_focus = true;
        state.nodes[0].is_minimized = true;
        state.foreground_hwnd = 0x9999;
    }
    while !matches!(recv(&mut client_stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Minimized && !s.focused) {}
    assert!(!before_minimize.current());
    assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::Key { key: KeyCode::KeyA, pressed: false, .. })));
    write_message(&mut client_stream, &WireMessage::v1(MessageBody::RemoteAppFocus(
        RemoteAppFocus { stream_id: 52, restore: true },
    ))).await.unwrap();
    while !matches!(recv(&mut client_stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Active && !s.focused) {}
    write_message(&mut client_stream, &WireMessage::v1(MessageBody::RemoteAppFocus(
        RemoteAppFocus { stream_id: 52, restore: false },
    ))).await.unwrap();
    while !matches!(recv(&mut client_stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Active && s.focused) {}
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
        capture_ts_us: 19_000, width: 802, height: 602, annex_b: vec![0x76; 40],
    }, before_minimize)));
    // Deliver another delayed IDR from the old encoder after reveal.
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
        capture_ts_us: 20_000, width: 802, height: 602, annex_b: vec![0x77; 40],
    }, old_run)));
    // Non-IDR delta frame after reveal MUST NOT reopen input, and KeyB MUST stay blocked!
    desktop.clear_recorded_inputs();
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: false,
        capture_ts_us: 33_334,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x02, 0x01, 0x33, 0x44],
    }, sink.window_capture_generation().unwrap())));
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
            event: InputEvent::Key {
                key: KeyCode::KeyB,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 52 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        desktop.recorded_inputs().is_empty(),
        "KeyB must remain blocked after poll hide/reveal until a new epoch IDR is transmitted"
    );

    // Now emit 2nd 802x602 IDR -> QUIC frame #2 + Running arrive -> KeyC executes!
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: true,
        capture_ts_us: 50_000,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0x55, 0x66],
    }, sink.window_capture_generation().unwrap())));
    let mut uni2 = timeout(Duration::from_secs(2), client_conn.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let pkt2 = uni2.read_to_end(1024 * 1024).await.unwrap();
    let hdr2 = MediaDatagramHeader::decode(&pkt2[..MEDIA_HEADER_LEN]).unwrap();
    assert_ne!(hdr2.video_epoch(), hdr1.video_epoch());
    let mut saw_running2 = false;
    for _ in 0..4 {
        if let MessageBody::VideoStreamStatus(vs) = recv(&mut client_stream).await {
            if vs.state == VideoStreamState::Running {
                assert_eq!(vs.window_epoch, hdr2.video_epoch());
                saw_running2 = true;
                break;
            }
        }
    }
    assert!(saw_running2);

    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::Key {
                key: KeyCode::KeyC,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 52 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyC,
            pressed: true,
            ..
        }
    )));

    // Part B (recovery_policy_status): WindowUnavailable(protected) -> same-size Started + Rect
    // -> SetVideoPolicy(game=true, office_chroma_444=true) BEFORE any new frame!
    assert!(sink.push(StreamPipelineEvent::WindowUnavailable {
        stream_id: 52,
        reason: "deskpane:app_window_protected".into(),
    }));
    let mut saw_prot = false;
    for _ in 0..4 {
        if let MessageBody::VideoStreamStatus(vs) = recv(&mut client_stream).await {
            // WindowUnavailable is reported as Error, preserving the
            // reason, rather than as the secure desktop.
            if vs.state == VideoStreamState::Error
                && vs.reason.as_deref() == Some("deskpane:app_window_protected")
            {
                saw_prot = true;
                break;
            }
        }
    }
    assert!(saw_prot);

    assert!(sink.push(StreamPipelineEvent::Started {
        stream_id: 52,
        codec: VideoCodec::Hevc,
        tier: EncoderTier::Nvenc,
        width: 802,
        height: 602,
        fps: 60,
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
    }));
    assert!(sink.push(StreamPipelineEvent::CompositeRect {
        stream_id: 52,
        rect: RemoteWindowRect {
            x: 120,
            y: 90,
            width: 802,
            height: 602,
        },
    }));

    desktop.clear_recorded_inputs();
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::SetVideoPolicy(deskpane_protocol::VideoPolicy {
            game: true,
            office_chroma_444: true,
            ..deskpane_protocol::VideoPolicy::default()
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::Key {
                key: KeyCode::KeyD,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 52 },
        })),
    )
    .await
    .unwrap();

    // Policy update MUST NOT emit premature Running, MUST NOT send video, and MUST NOT unblock KeyD!
    assert!(
        timeout(Duration::from_millis(120), client_conn.accept_uni())
            .await
            .is_err(),
        "no new video stream should arrive before a recovery IDR is sent"
    );
    assert!(
        timeout(Duration::from_millis(60), read_message(&mut client_stream))
            .await
            .is_err(),
        "SetVideoPolicy before recovery IDR must not emit premature VideoStreamStatus::Running"
    );
    assert!(
        desktop.recorded_inputs().is_empty(),
        "KeyD must remain blocked after SetVideoPolicy until recovery IDR is transmitted"
    );

    // Emit recovery IDR #3 -> QUIC frame #3 + Running arrive -> KeyD executes!
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: true,
        capture_ts_us: 66_667,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0x77, 0x88],
    }, sink.window_capture_generation().unwrap())));
    let mut uni3 = timeout(Duration::from_secs(2), client_conn.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let pkt3 = uni3.read_to_end(1024 * 1024).await.unwrap();
    let hdr3 = MediaDatagramHeader::decode(&pkt3[..MEDIA_HEADER_LEN]).unwrap();
    assert_ne!(hdr3.video_epoch(), hdr2.video_epoch());
    let MessageBody::VideoStreamStatus(vs3) = recv(&mut client_stream).await else {
        panic!("expected Running status after recovery IDR #3");
    };
    assert_eq!(vs3.state, VideoStreamState::Running);

    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 5,
            event: InputEvent::Key {
                key: KeyCode::KeyD,
                pressed: true,
                repeat: false,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 52 },
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key {
            key: KeyCode::KeyD,
            pressed: true,
            ..
        }
    )));

    // Translation and a no-op resize do not require an encoder restart.
    let previous = sink.window_capture_generation().unwrap();
    for body in [
        MessageBody::RemoteAppMove(RemoteAppMove { stream_id: 52, x: 500, y: 300 }),
        MessageBody::RemoteAppResize(RemoteAppResize { stream_id: 52, width: 960, height: 640 }),
    ] {
        write_message(&mut client_stream, &WireMessage::v1(body)).await.unwrap();
        while !matches!(recv(&mut client_stream).await, MessageBody::RemoteAppState(st)
            if st.window.as_ref().is_some_and(|w| w.x == 500 && w.y == 300)) {}
        assert!(previous.current());
    }
    desktop.clear_recorded_inputs();
    write_message(&mut client_stream, &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
        seq: 6, event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
        video_epoch: None, target: InputTarget::Window { stream_id: 52 },
    }))).await.unwrap();
    key_barrier(&mut client_stream).await;
    assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::MouseMove(p))
        if p.desktop_x == 980 && p.desktop_y == 620));

    // Retire a real size change by the time its acknowledgement is visible,
    // before the producer announces its new format.
    write_message(&mut client_stream, &WireMessage::v1(MessageBody::RemoteAppResize(
        RemoteAppResize { stream_id: 52, width: 1024, height: 768 },
    ))).await.unwrap();
    while !matches!(recv(&mut client_stream).await, MessageBody::RemoteAppState(st)
        if st.window.as_ref().is_some_and(|w| w.width == 1024 && w.height == 768)) {}
    assert!(!previous.current());
    desktop.clear_recorded_inputs();
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
        capture_ts_us: 80_000, width: 802, height: 602, annex_b: vec![0x77; 40],
    }, previous)));
    press_key(&mut client_stream, 52, 7, KeyCode::KeyB).await;
    key_barrier(&mut client_stream).await;
    assert!(desktop.recorded_inputs().is_empty());
    assert!(sink.push(StreamPipelineEvent::Started {
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        stream_id: 52, codec: VideoCodec::Hevc, tier: EncoderTier::Nvenc, width: 1024,
        height: 768, fps: 60,
    }));
    press_key(&mut client_stream, 52, 8, KeyCode::KeyB).await;
    key_barrier(&mut client_stream).await;
    assert!(desktop.recorded_inputs().is_empty());
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
        capture_ts_us: 100_000, width: 1024, height: 768, annex_b: vec![0x45; 40],
    }, sink.window_capture_generation().unwrap())));
    let mut uni = timeout(Duration::from_secs(2), client_conn.accept_uni()).await.unwrap().unwrap();
    let pkt = uni.read_to_end(1024 * 1024).await.unwrap();
    assert!(pkt.ends_with(&[0x45; 40]), "a stale frame escaped after resizing");
    while !matches!(recv(&mut client_stream).await, MessageBody::VideoStreamStatus(v)
        if v.state == VideoStreamState::Running && v.width == Some(1024)) {}
    press_key(&mut client_stream, 52, 9, KeyCode::KeyC).await;
    key_barrier(&mut client_stream).await;
    assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::Key { key: KeyCode::KeyC, pressed: true, .. })));

    // A focus-triggered resize must retire the old ticket before the
    // producer announces a replacement. Running only proves local send.
    let epoch = MediaDatagramHeader::decode(&pkt[..MEDIA_HEADER_LEN]).unwrap().video_epoch().unwrap();
    let before_focus = sink.window_capture_generation().unwrap();
    cover_until_activation(&mock_apps, RemoteWindowRect { x: 500, y: 300, width: 1280, height: 760 });
    desktop.clear_recorded_inputs();
    pointer_event(&mut client_stream, 52, 10, InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 }, Some(epoch)).await;
    pointer_event(&mut client_stream, 52, 11, InputEvent::MouseButton {
        button: MouseButton::Left, pressed: true,
    }, Some(epoch)).await;
    while !matches!(recv(&mut client_stream).await, MessageBody::RemoteAppState(st)
        if st.focused && st.window.as_ref().is_some_and(|w| w.width == 1280)) {}
    assert!(!before_focus.current());
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
        capture_ts_us: 110_000, width: 1024, height: 768, annex_b: vec![0x66; 40],
    }, before_focus)));
    press_key(&mut client_stream, 52, 12, KeyCode::KeyB).await;
    key_barrier(&mut client_stream).await;
    assert!(desktop.recorded_inputs().iter().all(|e| matches!(e, RecordedInput::Key { pressed: false, .. })));
    assert!(sink.push(StreamPipelineEvent::Started {
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        stream_id: 52, codec: VideoCodec::Hevc, tier: EncoderTier::Nvenc, width: 1280,
        height: 760, fps: 60,
    }));
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
        recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
        capture_ts_us: 120_000, width: 1280, height: 760, annex_b: vec![0x55; 40],
    }, sink.window_capture_generation().unwrap())));
    let mut uni = timeout(Duration::from_secs(2), client_conn.accept_uni()).await.unwrap().unwrap();
    let packet = uni.read_to_end(1024 * 1024).await.unwrap();
    assert!(packet.ends_with(&[0x55; 40]));
    let fresh = MediaDatagramHeader::decode(&packet[..MEDIA_HEADER_LEN]).unwrap().video_epoch().unwrap();
    assert_ne!(fresh, epoch);
    while !matches!(recv(&mut client_stream).await, MessageBody::VideoStreamStatus(v)
        if v.state == VideoStreamState::Running && v.window_epoch == Some(fresh)) {}
    desktop.clear_recorded_inputs();
    let center_move = || InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 };
    pointer_event(&mut client_stream, 52, 13, center_move(), Some(epoch)).await;
    key_barrier(&mut client_stream).await;
    assert!(desktop.recorded_inputs().is_empty());
    pointer_event(&mut client_stream, 52, 14, center_move(), Some(fresh)).await;
    key_barrier(&mut client_stream).await;
    assert!(matches!(desktop.recorded_inputs().last(), Some(RecordedInput::MouseMove(p))
        if (p.desktop_x, p.desktop_y) == (1140, 680)));

    drop(client_stream);
    ep_a.close().await;
    ep_b.close().await;
}

async fn open_window_video(
    rt: &Arc<HostRuntime>,
) -> (Endpoint, Endpoint, deskpane_iroh::Connection, DuplexStream) {
    let window = rt.remote_app_backend.list_windows().unwrap().remove(0);
    let (ep_a, ep_b, host_conn, client_conn) = loopback_iroh_pair().await;
    let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
    let rt_task = rt.clone();
    let control_rx = rt.control_tx.subscribe();
    let hello = app_hello_struct(
        "mac-a",
        "tok-a",
        SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach {
                window_id: window.window_id.clone(),
            },
            stream_id: Some(52),
        },
    );
    tokio::spawn(async move {
        handle_remote_app_session(
            &mut server_stream,
            rt_task,
            hello,
            RemoteAppTarget::Attach {
                window_id: window.window_id,
            },
            Some(52),
            Some(host_conn),
            None,
            control_rx,
        )
        .await;
    });

    let MessageBody::Welcome(_) = recv(&mut client_stream).await else {
        panic!("expected Welcome");
    };
    write_message(
        &mut client_stream,
        &WireMessage::v1(MessageBody::StartStream(StartStream {
            policy: None,
            stream_id: 52,
            target: CaptureTarget::Window {
                hwnd: window.hwnd,
                pid: window.pid,
                include_popups: true,
            },
            codec_prefs: vec![VideoCodec::Hevc],
            max_width: 0,
            max_height: 0,
            scale_factor: 1.0,
            max_fps: 60,
            cursor_mode: Default::default(),
        })),
    )
    .await
    .unwrap();
    (ep_a, ep_b, client_conn, client_stream)
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires an interactive Windows desktop and WGC"]
async fn native_wgc_reopens_after_producer_exit() {
    use deskpane_host::video_stream::WindowsVideoStreamProvider;
    use windows_sys::{core::w, Win32::UI::WindowsAndMessaging::*};

    // Own the only window captured by this test. No desktop or user
    // application is used as a source.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE, w!("STATIC"), w!("DeskPane WGC recovery test"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE, 80, 80, 640, 480,
            std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null(),
        );
        tx.send(hwnd as usize).unwrap();
        let mut msg = std::mem::zeroed();
        while IsWindow(hwnd) != 0 && GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    });
    struct Window(usize);
    impl Drop for Window {
        fn drop(&mut self) {
            unsafe { PostMessageW(self.0 as _, WM_CLOSE, 0, 0); }
        }
    }
    let window = Window(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    assert_ne!(window.0, 0);
    struct Handle(Arc<dyn VideoStreamProducerHandle>);
    impl VideoStreamProducerHandle for Handle {
        fn request_idr(&self) { self.0.request_idr(); }
        fn stop(&self) { self.0.stop(); }
    }
    struct Provider(mpsc::UnboundedSender<Arc<dyn VideoStreamProducerHandle>>);
    impl VideoStreamProvider for Provider {
        fn start_stream(
            &self, config: StreamPipelineConfig, sink: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            let handle: Arc<dyn VideoStreamProducerHandle> =
                WindowsVideoStreamProvider.start_stream(config, sink)?.into();
            self.0.send(handle.clone()).unwrap();
            Ok(Box::new(Handle(handle)))
        }
    }
    let (tx, mut producers) = mpsc::unbounded_channel();
    let (rt, apps, _) = make_runtime_with_media(Some(Arc::new(Provider(tx))), None);
    let mut node = apps.state.lock().unwrap().nodes.remove(0);
    node.hwnd = window.0 as u64;
    node.pid = std::process::id();
    apps.add_window(node, None);
    let (a, b, conn, mut stream) = open_window_video(&rt).await;
    let mut previous = None;
    for run in 0..2 {
        let producer = timeout(Duration::from_secs(4), producers.recv()).await.unwrap().unwrap();
        let epoch = timeout(Duration::from_secs(5), async {
            loop {
                let mut uni = conn.accept_uni().await.unwrap();
                if let Ok((header, data)) = deskpane_iroh::read_media_uni_frame(&mut uni).await {
                    if header.is_idr() && header.video_epoch() != previous && !data.is_empty() {
                        break header.video_epoch().unwrap();
                    }
                }
            }
        }).await.expect("native window producer did not deliver a fresh keyframe");
        while !matches!(recv(&mut stream).await, MessageBody::VideoStreamStatus(s)
            if s.state == VideoStreamState::Running && s.window_epoch == Some(epoch)) {}
        if run == 0 {
            previous = Some(epoch);
            let saved = apps.state.lock().unwrap().nodes.remove(0);
            producer.stop();
            while !matches!(recv(&mut stream).await, MessageBody::RemoteAppState(s)
                if s.state == RemoteAppLifecycleState::Unavailable) {}
            apps.state.lock().unwrap().nodes.push(saved);
        }
    }
    drop(stream);
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn exited_window_producer_is_replaced_only_after_identity_and_input_are_revalidated() {
    struct Producer(tokio::task::JoinHandle<()>);
    impl VideoStreamProducerHandle for Producer {
        fn stop(&self) { self.0.abort(); }
        fn request_idr(&self) {}
    }

    // Each producer owns its sink and can only send one IDR. The first
    // exits like WGC when its item closes, even before the next poll.
    #[derive(Default)]
    struct Provider {
        starts: std::sync::atomic::AtomicUsize,
        close: Arc<tokio::sync::Notify>,
        resume: Arc<tokio::sync::Notify>,
    }
    impl VideoStreamProvider for Provider {
        fn start_stream(
            &self, config: StreamPipelineConfig, sink: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            assert!(matches!(config.target, CaptureTarget::Window {
                hwnd: 0x1000, pid: 4100, include_popups: true
            }));
            let run = self.starts.fetch_add(1, Ordering::AcqRel);
            let close = self.close.clone();
            let resume = self.resume.clone();
            Ok(Box::new(Producer(tokio::spawn(async move {
                if run != 0 {
                    resume.notified().await;
                }
                let stream_id = config.stream_id;
                assert!(sink.push(StreamPipelineEvent::Started {
                    stream_id, codec: VideoCodec::Hevc, tier: EncoderTier::Nvenc,
                    width: 800, height: 600, fps: 60, cursor_mode: config.cursor_mode,
                }));
                assert!(sink.push(StreamPipelineEvent::CapturedFrame(EncodedVideoFrame {
                    recovery: Default::default(), codec: VideoCodec::Hevc, is_idr: true,
                    capture_ts_us: 16_667, width: 800, height: 600,
                    annex_b: vec![0, 0, 0, 1, 0x26, 1, run as u8],
                }, sink.window_capture_generation().unwrap())));
                close.notified().await;
                sink.push(StreamPipelineEvent::WindowClosed {
                    stream_id, reason: "deskpane:app_window_closed".into(),
                });
                sink.push(StreamPipelineEvent::Stopped { stream_id });
            }))))
        }
    }
    async fn read_idr(
        conn: &deskpane_iroh::Connection, stream: &mut DuplexStream, run: u8,
    ) -> u32 {
        let mut uni = timeout(Duration::from_secs(3), conn.accept_uni()).await.unwrap().unwrap();
        let bytes = uni.read_to_end(1024 * 1024).await.unwrap();
        assert_eq!(bytes.last(), Some(&run));
        loop {
            if let MessageBody::VideoStreamStatus(s) = recv(stream).await {
                if s.state == VideoStreamState::Running {
                    return s.window_epoch.unwrap();
                }
            }
        }
    }
    let provider = Arc::new(Provider::default());
    let (rt, apps, desktop) = make_runtime_with_media(Some(provider.clone()), None);
    let (a, b, conn, mut stream) = open_window_video(&rt).await;
    let old = read_idr(&conn, &mut stream, 0).await;
    let index = apps.state.lock().unwrap().nodes.iter().position(|n| n.hwnd == 0x1000).unwrap();
    // A reused HWND from another process cannot authorize a restart.
    apps.state.lock().unwrap().nodes[index].pid = 9999;
    provider.close.notify_one();
    while !matches!(recv(&mut stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Unavailable) {}
    assert_eq!(provider.starts.load(Ordering::Acquire), 1);
    apps.state.lock().unwrap().nodes[index].pid = 4100;
    while !matches!(recv(&mut stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Active) {}
    press_key(&mut stream, 52, 1, KeyCode::KeyA).await;
    key_barrier(&mut stream).await;
    assert!(desktop.recorded_inputs().is_empty());
    provider.resume.notify_one();
    let fresh = read_idr(&conn, &mut stream, 1).await;
    assert_ne!(old, fresh);
    for (seq, epoch) in [(2, old), (3, fresh)] {
        pointer_event(&mut stream, 52, seq, InputEvent::Key {
            key: KeyCode::KeyB, pressed: true, repeat: false,
        }, Some(epoch)).await;
        key_barrier(&mut stream).await;
        assert_eq!(desktop.recorded_inputs().len(), usize::from(epoch == fresh));
    }
    assert_eq!(provider.starts.load(Ordering::Acquire), 2);
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn transient_inspection_loss_suspends_and_recovers_media_and_input_before_close() {
    struct SyntheticVideoHandle {
        requests: Arc<std::sync::atomic::AtomicUsize>,
        cached: deskpane_media_win::pipeline::CaptureGeneration,
        sink: Arc<VideoSink>,
    }
    impl VideoStreamProducerHandle for SyntheticVideoHandle {
        fn stop(&self) {}
        fn request_idr(&self) {
            self.requests.fetch_add(1, Ordering::AcqRel);
            let _ = self.sink.push(StreamPipelineEvent::CapturedFrame(
                EncodedVideoFrame {
                    recovery: Default::default(),
                    codec: VideoCodec::Hevc,
                    is_idr: true,
                    capture_ts_us: 999_999,
                    width: 800,
                    height: 600,
                    annex_b: vec![0x99; 40],
                },
                self.cached.clone(),
            ));
        }
    }
    struct SyntheticVideoProvider {
        sinks: Arc<Mutex<Vec<Arc<VideoSink>>>>,
        requests: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl VideoStreamProvider for SyntheticVideoProvider {
        fn start_stream(
            &self,
            _config: StreamPipelineConfig,
            sink: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            let sink = Arc::new(sink);
            self.sinks.lock().unwrap().push(sink.clone());
            Ok(Box::new(SyntheticVideoHandle {
                cached: sink.window_capture_generation().unwrap(),
                requests: self.requests.clone(),
                sink,
            }))
        }
    }

    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sinks = Arc::new(Mutex::new(Vec::new()));
    let provider: Arc<dyn VideoStreamProvider> = Arc::new(SyntheticVideoProvider {
        sinks: sinks.clone(),
        requests: requests.clone(),
    });
    let (rt, mock_apps, desktop) = make_runtime_with_media(Some(provider), None);
    let (ep_a, ep_b, client_conn, mut client_stream) = open_window_video(&rt).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    let sink = sinks.lock().unwrap().pop().unwrap();

    assert!(sink.push(StreamPipelineEvent::Started {
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        stream_id: 52,
        codec: VideoCodec::Hevc,
        tier: EncoderTier::Nvenc,
        width: 800,
        height: 600,
        fps: 60,
    }));
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(
        EncodedVideoFrame {
            recovery: Default::default(),
            codec: VideoCodec::Hevc,
            is_idr: true,
            capture_ts_us: 16_667,
            width: 800,
            height: 600,
            annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0x11, 0x22],
        },
        sink.window_capture_generation().unwrap(),
    )));
    let mut uni = timeout(Duration::from_secs(2), client_conn.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let _ = uni.read_to_end(1024 * 1024).await.unwrap();
    while !matches!(recv(&mut client_stream).await, MessageBody::VideoStreamStatus(v)
        if v.state == VideoStreamState::Running) {}

    press_key(&mut client_stream, 52, 1, KeyCode::KeyA).await;
    key_barrier(&mut client_stream).await;
    assert!(desktop.recorded_inputs().iter().any(|e| matches!(
        e,
        RecordedInput::Key { key: KeyCode::KeyA, pressed: true, .. }
    )));

    // Transient loss: the bound node disappears for one poll. Video must be
    // suspended (not stopped) and input disabled, without a Closed state.
    let saved_node = {
        let mut st = mock_apps.state.lock().unwrap();
        let idx = st.nodes.iter().position(|n| n.hwnd == 0x1000).unwrap();
        st.nodes.remove(idx)
    };
    let mut saw_unavailable = false;
    for _ in 0..6 {
        if let MessageBody::RemoteAppState(st) = recv(&mut client_stream).await {
            if st.state == RemoteAppLifecycleState::Unavailable {
                saw_unavailable = true;
                break;
            }
        }
    }
    assert!(saw_unavailable, "transient miss must surface as Unavailable");
    assert!(
        sink.window_capture_generation().is_none(),
        "suspended video must invalidate the capture generation"
    );
    press_key(&mut client_stream, 52, 2, KeyCode::KeyB).await;
    key_barrier(&mut client_stream).await;
    assert!(
        !desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key { key: KeyCode::KeyB, pressed: true, .. }
        )),
        "input must stay disabled while video is suspended"
    );

    // Recovery: the same window returns. Capture re-enables with a fresh
    // generation + IDR request, and input works again after a new Running.
    mock_apps.state.lock().unwrap().nodes.insert(0, saved_node);
    let mut saw_active = false;
    for _ in 0..6 {
        if let MessageBody::RemoteAppState(st) = recv(&mut client_stream).await {
            if st.state == RemoteAppLifecycleState::Active {
                saw_active = true;
                break;
            }
        }
    }
    assert!(saw_active, "recovered window must return to Active");
    assert_eq!(
        requests.load(Ordering::Acquire),
        1,
        "recovery must request a fresh keyframe for the new generation"
    );
    assert!(sink.push(StreamPipelineEvent::CapturedFrame(
        EncodedVideoFrame {
            recovery: Default::default(),
            codec: VideoCodec::Hevc,
            is_idr: true,
            capture_ts_us: 18_000,
            width: 800,
            height: 600,
            annex_b: vec![0x42; 40],
        },
        sink.window_capture_generation().unwrap(),
    )));
    let mut uni = timeout(Duration::from_secs(2), client_conn.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let _ = uni.read_to_end(1024 * 1024).await.unwrap();
    while !matches!(recv(&mut client_stream).await, MessageBody::VideoStreamStatus(v)
        if v.state == VideoStreamState::Running) {}
    press_key(&mut client_stream, 52, 3, KeyCode::KeyC).await;
    key_barrier(&mut client_stream).await;
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key { key: KeyCode::KeyC, pressed: true, .. }
        )),
        "input must recover after a fresh Running status"
    );

    // Close threshold: a sustained disappearance still closes, and only
    // after the grace polls have elapsed.
    mock_apps
        .state
        .lock()
        .unwrap()
        .nodes
        .retain(|n| n.hwnd != 0x1000);
    let mut saw_closed = false;
    for _ in 0..10 {
        if let MessageBody::RemoteAppState(st) = recv(&mut client_stream).await {
            if st.state == RemoteAppLifecycleState::Closed {
                saw_closed = true;
                break;
            }
        }
    }
    assert!(saw_closed, "sustained loss must eventually declare Closed");

    ep_a.close().await;
    ep_b.close().await;
}

async fn recover_no_video_window(stream: &mut DuplexStream, apps: &MockRemoteAppBackend) {
    let node = {
        let mut state = apps.state.lock().unwrap();
        let idx = state.nodes.iter().position(|n| n.hwnd == 0x1000).unwrap();
        state.nodes.remove(idx)
    };
    while !matches!(recv(stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Unavailable) {}
    apps.state.lock().unwrap().nodes.insert(0, node);
    while !matches!(recv(stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Active) {}
}

#[tokio::test]
async fn no_video_recovery_keeps_refused_stopped_and_inactive_sessions_blocked() {
    for restriction in [
        MessageBody::StartStream(StartStream {
            policy: None,
            stream_id: 55,
            target: CaptureTarget::Display { display_id: "DISPLAY1".into() },
            codec_prefs: vec![],
            max_width: 0,
            max_height: 0,
            scale_factor: 1.0,
            max_fps: 60,
            cursor_mode: Default::default(),
        }),
        MessageBody::StopStream(deskpane_protocol::StopStream { stream_id: 55 }),
        MessageBody::ControlState(ControlState {
            active: false,
            reason: "inactive".into(),
            text_control_epoch: None,
        }),
    ] {
        let (rt, apps, desktop) = make_runtime();
        let (mut stream, _task) = key_session(&rt, "mac-a", "tok-a", 55, false).await;
        write_message(&mut stream, &WireMessage::v1(restriction.clone())).await.unwrap();
        if !matches!(restriction, MessageBody::ControlState(_)) {
            assert!(matches!(recv(&mut stream).await, MessageBody::VideoStreamStatus(s)
                if matches!(s.state, VideoStreamState::Unsupported | VideoStreamState::Stopped)));
        }
        press_key(&mut stream, 55, 1, KeyCode::KeyA).await;
        key_barrier(&mut stream).await;
        assert!(desktop.recorded_inputs().is_empty());
        recover_no_video_window(&mut stream, &apps).await;
        press_key(&mut stream, 55, 2, KeyCode::KeyC).await;
        key_barrier(&mut stream).await;
        assert!(desktop.recorded_inputs().is_empty(), "recovery bypassed {restriction:?}");
    }
}

#[tokio::test]
async fn no_video_recovery_cannot_grant_unnegotiated_input() {
    let (rt, apps, desktop) = make_runtime();
    let (mut stream, server) = tokio::io::duplex(64 * 1024);
    let _task = tokio::spawn(handle_connection(server, rt));
    let mut hello = app_hello_struct("mac-a", "tok-a", SessionRequest::RemoteApp {
        target: RemoteAppTarget::Attach { window_id: "win:00001000:4100:1".into() },
        stream_id: Some(55),
    });
    hello.capabilities.keyboard = false;
    hello.capabilities.mouse_absolute = false;
    write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello))).await.unwrap();
    let MessageBody::Welcome(w) = recv(&mut stream).await else { panic!("expected welcome") };
    assert!(!w.capabilities.keyboard && !w.capabilities.mouse_absolute);
    assert!(!w.remote_app.unwrap().read_only);
    recover_no_video_window(&mut stream, &apps).await;
    press_key(&mut stream, 55, 1, KeyCode::KeyC).await;
    write_message(&mut stream, &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
        seq: 2,
        event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
        video_epoch: None,
        target: InputTarget::Window { stream_id: 55 },
    }))).await.unwrap();
    key_barrier(&mut stream).await;
    assert!(desktop.recorded_inputs().is_empty());
}

#[tokio::test]
async fn no_video_session_restores_input_after_transient_inspection_loss() {
    // A DuplexStream session has no iroh connection, so it is negotiated
    // without video and never receives a Running event to reopen input.
    let (rt, mock_apps, desktop) = make_runtime();
    let (mut stream, _task) = key_session(&rt, "mac-a", "tok-a", 55, false).await;

    press_key(&mut stream, 55, 1, KeyCode::KeyA).await;
    key_barrier(&mut stream).await;
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key { key: KeyCode::KeyA, pressed: true, .. }
        )),
        "input must work initially for a no-video session"
    );

    recover_no_video_window(&mut stream, &mock_apps).await;
    press_key(&mut stream, 55, 2, KeyCode::KeyC).await;
    key_barrier(&mut stream).await;
    assert!(
        desktop.recorded_inputs().iter().any(|e| matches!(
            e,
            RecordedInput::Key { key: KeyCode::KeyC, pressed: true, .. }
        )),
        "no-video input must recover after a transient inspection loss"
    );
}

#[tokio::test]
async fn audio_start_requires_welcome_permission_even_after_isolation_returns() {
    struct UnexpectedAudio;
    impl AudioStreamProvider for UnexpectedAudio {
        fn start_stream(
            &self,
            _: AudioCaptureConfig,
            _: mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            panic!("audio was not negotiated in Welcome");
        }
    }

    for shared_at_welcome in [true, false] {
        let (rt, apps, _) = make_runtime_with_media(None, Some(Arc::new(UnexpectedAudio)));
        if shared_at_welcome {
            let mut st = apps.state.lock().unwrap();
            let mut sibling = st.nodes[0].clone();
            sibling.hwnd = 0x2000;
            sibling.rect.x = 900;
            st.nodes.push(sibling);
        }
        let (ep_a, ep_b, host_conn, _client_conn) = loopback_iroh_pair().await;
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let target = RemoteAppTarget::Attach { window_id: "win:00001000:4100:1".into() };
        let mut hello = app_hello_struct(
            "mac-a", "tok-a",
            SessionRequest::RemoteApp { target: target.clone(), stream_id: Some(53) },
        );
        // In the second case the peer did not advertise process audio.
        hello.capabilities.remote_app_audio = shared_at_welcome;
        let control_rx = rt.control_tx.subscribe();
        let task = tokio::spawn(async move {
            handle_remote_app_session(
                &mut server, rt, hello, target, Some(53), Some(host_conn), None, control_rx,
            ).await;
        });
        let MessageBody::Welcome(w) = recv(&mut client).await else { panic!("expected Welcome") };
        assert!(!w.capabilities.audio_stream && !w.capabilities.remote_app_audio);
        if shared_at_welcome {
            apps.state.lock().unwrap().nodes.pop();
            while !matches!(recv(&mut client).await, MessageBody::RemoteAppState(s)
                if matches!(s.audio_isolation, RemoteAppAudioIsolation::Available { pid: 4100 })) {}
        }
        write_message(&mut client, &WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
            stream_id: 53,
            capture_mode: AudioCaptureMode::ProcessLoopback { pid: 4100 },
            ..Default::default()
        }))).await.unwrap();
        loop {
            if let MessageBody::AudioStreamStatus(status) = recv(&mut client).await {
                assert_eq!(status.state, AudioStreamState::Unsupported);
                break;
            }
        }
        drop(client);
        timeout(Duration::from_secs(3), task).await.unwrap().unwrap();
        ep_a.close().await;
        ep_b.close().await;
    }
}

#[tokio::test]
async fn process_audio_suspends_on_transient_loss_and_recovers_on_renegotiation() {
    struct CountingAudioHandle;
    impl AudioStreamProducerHandle for CountingAudioHandle {
        fn stop(&self) {}
    }
    struct CountingAudioProvider {
        starts: Arc<std::sync::atomic::AtomicUsize>,
        senders: mpsc::UnboundedSender<mpsc::Sender<AudioPipelineEvent>>,
    }
    impl AudioStreamProvider for CountingAudioProvider {
        fn start_stream(
            &self,
            config: AudioCaptureConfig,
            event_tx: mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            self.starts.fetch_add(1, Ordering::AcqRel);
            event_tx.try_send(AudioPipelineEvent::Started {
                stream_id: config.stream_id,
                codec: config.codec,
                sample_rate: config.sample_rate,
                channels: config.channels,
                frame_duration_ms: config.frame_duration_ms,
                bitrate_bps: config.bitrate_bps,
                device_name: "MockProcessLoopback".into(),
                        generation: 0,
        }).unwrap();
            self.senders.send(event_tx).unwrap();
            Ok(Box::new(CountingAudioHandle))
        }
    }

    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (senders, mut producers) = mpsc::unbounded_channel();
    let provider: Arc<dyn AudioStreamProvider> = Arc::new(CountingAudioProvider {
        starts: starts.clone(),
        senders,
    });
    let (rt, mock_apps, _) = make_runtime_with_media(None, Some(provider));
    let (ep_a, ep_b, host_conn, client_conn) = loopback_iroh_pair().await;
    // Drive exactly one packet at a time, independent of capture scheduling.
    // A short sound after recovery cannot depend on later packets catching up.
    let check_packet = |tx: &mpsc::Sender<AudioPipelineEvent>, seq: u16| {
        let tx = tx.clone();
        let conn = &client_conn;
        async move {
            tx.send(AudioPipelineEvent::Frame(EncodedAudioFrame {
                stream_id: 53,
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
                payload: vec![0xAA; 48],
                capture_ts_us: u64::from(seq) * 5_000,
                frame_samples_per_channel: 240,
                input_peak_linear: 0.25,
            })).await.unwrap();
            let (header, _) = timeout(Duration::from_secs(3), read_media_datagram(conn))
                .await.unwrap().unwrap();
            assert_eq!((header.stream_id, header.frame_seq), (53, seq));
        }
    };
    let (mut client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);
    let rt_task = rt.clone();
    let control_rx = rt.control_tx.subscribe();
    let hello = app_hello_struct(
        "mac-a",
        "tok-a",
        SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            stream_id: Some(53),
        },
    );
    tokio::spawn(async move {
        handle_remote_app_session(
            &mut server_stream,
            rt_task,
            hello,
            RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            Some(53),
            Some(host_conn),
            None,
            control_rx,
        )
        .await;
    });
    let MessageBody::Welcome(_) = recv(&mut client_stream).await else {
        panic!("expected Welcome");
    };

    async fn start_audio(stream: &mut DuplexStream) {
        write_message(
            stream,
            &WireMessage::v1(MessageBody::StartAudioStream(StartAudioStream {
                stream_id: 53,
                capture_mode: AudioCaptureMode::ProcessLoopback { pid: 4100 },
                ..Default::default()
            })),
        )
        .await
        .unwrap();
    }
    async fn wait_audio_running(stream: &mut DuplexStream, first_seq: u16) {
        for _ in 0..6 {
            if let MessageBody::AudioStreamStatus(st) = recv(stream).await {
                if st.state == AudioStreamState::Running {
                    assert_eq!(st.first_seq, Some(first_seq));
                    return;
                }
            }
        }
        panic!("audio never reached Running");
    }

    start_audio(&mut client_stream).await;
    wait_audio_running(&mut client_stream, 1).await;
    assert_eq!(starts.load(Ordering::Acquire), 1);

    let first = producers.recv().await.unwrap();
    for seq in 1..=1000 {
        check_packet(&first, seq).await;
    }

    // Transient inspection loss suspends audio.
    let saved_node = {
        let mut st = mock_apps.state.lock().unwrap();
        let idx = st.nodes.iter().position(|n| n.hwnd == 0x1000).unwrap();
        st.nodes.remove(idx)
    };
    let mut saw_unavailable = false;
    for _ in 0..6 {
        if let MessageBody::RemoteAppState(st) = recv(&mut client_stream).await {
            if st.state == RemoteAppLifecycleState::Unavailable {
                saw_unavailable = true;
                break;
            }
        }
    }
    assert!(saw_unavailable);
    // A grant reply republishes the cached state between inspection polls.
    // It must not announce recovery while the window is still missing.
    write_message(&mut client_stream, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await.unwrap();
    assert!(matches!(recv(&mut client_stream).await, MessageBody::RemoteAppState(s)
        if s.state == RemoteAppLifecycleState::Unavailable && !s.focused
            && matches!(s.audio_isolation, RemoteAppAudioIsolation::Unavailable { .. })));
    assert_eq!(
        starts.load(Ordering::Acquire),
        1,
        "suspension must not restart audio by itself"
    );

    // Recovery + client renegotiation restarts playback.
    let second_template = saved_node.clone();
    mock_apps.state.lock().unwrap().nodes.insert(0, saved_node);
    let mut saw_active = false;
    for _ in 0..6 {
        if let MessageBody::RemoteAppState(st) = recv(&mut client_stream).await {
            if st.state == RemoteAppLifecycleState::Active {
                saw_active = true;
                break;
            }
        }
    }
    assert!(saw_active);
    start_audio(&mut client_stream).await;
    wait_audio_running(&mut client_stream, 1001).await;
    assert_eq!(starts.load(Ordering::Acquire), 2);

    let restarted = producers.recv().await.unwrap();
    assert!(first.is_closed());
    for seq in 1001..=1003 {
        check_packet(&restarted, seq).await;
    }

    // Isolation lost (second main window of the same PID): renegotiation
    // must be refused and no new producer started.
    let mut second = second_template;
    second.hwnd = 0x2000;
    second.rect.x = 900;
    mock_apps.state.lock().unwrap().nodes.push(second);
    start_audio(&mut client_stream).await;
    let mut saw_unsupported = false;
    for _ in 0..6 {
        if let MessageBody::AudioStreamStatus(st) = recv(&mut client_stream).await {
            if st.state == AudioStreamState::Unsupported {
                saw_unsupported = true;
                break;
            }
        }
    }
    assert!(saw_unsupported, "shared-process isolation must refuse audio");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(starts.load(Ordering::Acquire), 2);

    ep_a.close().await;
    ep_b.close().await;
}

#[tokio::test]
async fn delayed_async_resize_a_b_a_preserves_final_target_and_publishes_states() {
    use deskpane_host::remote_app::LaunchError;
    use std::collections::VecDeque;

    struct DelayedResizeBackend {
        inner: MockRemoteAppBackend,
        queued: Mutex<VecDeque<(u32, u32)>>,
    }

    impl DelayedResizeBackend {
        fn new() -> Self {
            Self {
                inner: MockRemoteAppBackend::with_sample_apps(),
                queued: Mutex::new(VecDeque::new()),
            }
        }

        fn apply_next_queued(&self, window_id: &str) -> Option<(u32, u32)> {
            let next = self.queued.lock().unwrap().pop_front()?;
            let _ = self.inner.resize_window(window_id, next.0, next.1);
            Some(next)
        }
    }

    impl RemoteAppBackend for DelayedResizeBackend {
        fn supported(&self) -> bool {
            self.inner.supported()
        }
        fn process_audio_supported(&self) -> bool {
            self.inner.process_audio_supported()
        }
        fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
            self.inner.list_catalog()
        }
        fn list_windows(&self) -> Result<Vec<deskpane_protocol::RemoteWindowInfo>, String> {
            self.inner.list_windows()
        }
        fn launch_app(&self, app_id: &str) -> Result<deskpane_protocol::RemoteWindowInfo, LaunchError> {
            self.inner.launch_app(app_id)
        }
        fn inspect_window(&self, window_id: &str) -> Option<deskpane_host::remote_app::WindowInspection> {
            self.inner.inspect_window(window_id)
        }
        fn hit_test(&self, window_id: &str, x: i32, y: i32) -> deskpane_host::remote_app::HitTestOutcome {
            self.inner.hit_test(window_id, x, y)
        }
        fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
            self.inner.focus_window(window_id, restore)
        }
        fn resize_window(
            &self,
            window_id: &str,
            width: u32,
            height: u32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            let cur = self
                .inner
                .inspect_window(window_id)
                .ok_or_else(|| "deskpane:app_window_closed".to_string())?
                .info;
            // Always enqueue in FIFO order (never skip equal-size requests) and return the
            // observed pre-resize geometry, mirroring SWP_ASYNCWINDOWPOS.
            self.queued.lock().unwrap().push_back((width, height));
            Ok(cur)
        }
        fn move_window(
            &self,
            window_id: &str,
            x: i32,
            y: i32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            self.inner.move_window(window_id, x, y)
        }
        fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
            self.inner.request_quit_window(window_id)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac-a".into(),
        client_name: "Mac A".into(),
        auth_token: "tok-a".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: true,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let delayed = Arc::new(DelayedResizeBackend::new());
    let mut rt = HostRuntime::new(store, state, desktop, None);
    rt.remote_app_backend = delayed.clone();
    let rt = Arc::new(rt);

    let mut s = spawn_session(rt);
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: "win:00001000:4100:1".into(),
                },
                stream_id: Some(1),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = recv(&mut s).await else {
        panic!("expected Welcome");
    };
    let sid = w.remote_app.unwrap().stream_id;
    let size_a = (960u32, 640u32);
    let size_b = (820u32, 560u32);

    // Send A -> B -> A -> B before B takes effect (even after observing A immediately).
    write_message(&mut s, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid, width: size_b.0, height: size_b.1,
    }))).await.unwrap();
    let MessageBody::RemoteAppState(st1) = recv(&mut s).await else {
        panic!("expected RemoteAppState after B");
    };
    assert_eq!((st1.window.as_ref().unwrap().width, st1.window.as_ref().unwrap().height), size_a);

    write_message(&mut s, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid, width: size_a.0, height: size_a.1,
    }))).await.unwrap();
    let MessageBody::RemoteAppState(st2) = recv(&mut s).await else {
        panic!("expected RemoteAppState after A");
    };
    assert_eq!((st2.window.as_ref().unwrap().width, st2.window.as_ref().unwrap().height), size_a);

    // Request B again while observed size is still A: must stay FIFO-queued.
    write_message(&mut s, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid, width: size_b.0, height: size_b.1,
    }))).await.unwrap();
    let MessageBody::RemoteAppState(st3) = recv(&mut s).await else {
        panic!("expected RemoteAppState after final B");
    };
    assert_eq!((st3.window.as_ref().unwrap().width, st3.window.as_ref().unwrap().height), size_a);
    assert_eq!(
        delayed.queued.lock().unwrap().iter().copied().collect::<Vec<_>>(),
        vec![size_b, size_a, size_b]
    );

    // Drain queued FIFO updates: B, then A, then final B.
    assert_eq!(delayed.apply_next_queued("win:00001000:4100:1"), Some(size_b));
    let seen_b1 = loop {
        if let MessageBody::RemoteAppState(u) = recv(&mut s).await {
            let win = u.window.unwrap();
            if (win.width, win.height) == size_b {
                break (win.width, win.height);
            }
        }
    };
    assert_eq!(seen_b1, size_b);

    assert_eq!(delayed.apply_next_queued("win:00001000:4100:1"), Some(size_a));
    let seen_a = loop {
        if let MessageBody::RemoteAppState(u) = recv(&mut s).await {
            let win = u.window.unwrap();
            if (win.width, win.height) == size_a {
                break (win.width, win.height);
            }
        }
    };
    assert_eq!(seen_a, size_a);

    assert_eq!(delayed.apply_next_queued("win:00001000:4100:1"), Some(size_b));
    let seen_b2 = loop {
        if let MessageBody::RemoteAppState(u) = recv(&mut s).await {
            let win = u.window.unwrap();
            if (win.width, win.height) == size_b {
                break (win.width, win.height);
            }
        }
    };
    assert_eq!(seen_b2, size_b);
    assert!(delayed.queued.lock().unwrap().is_empty());
}

#[tokio::test]
async fn delayed_async_move_preserves_final_destination_across_intermediate_and_return() {
    use deskpane_host::remote_app::LaunchError;
    use std::collections::VecDeque;

    enum QueuedOp {
        Move(i32, i32),
        Resize(u32, u32),
    }

    struct DelayedMoveResizeBackend {
        inner: MockRemoteAppBackend,
        queued: Mutex<VecDeque<QueuedOp>>,
        pending_origins: Mutex<VecDeque<(i32, i32)>>,
        last_observed: Mutex<Option<(i32, i32)>>,
    }

    impl DelayedMoveResizeBackend {
        fn new() -> Self {
            Self {
                inner: MockRemoteAppBackend::with_sample_apps(),
                queued: Mutex::new(VecDeque::new()),
                pending_origins: Mutex::new(VecDeque::new()),
                last_observed: Mutex::new(None),
            }
        }

        fn apply_next(&self, window_id: &str) -> bool {
            let Some(op) = self.queued.lock().unwrap().pop_front() else {
                return false;
            };
            match op {
                QueuedOp::Move(x, y) => {
                    let _ = self.inner.move_window(window_id, x, y);
                }
                QueuedOp::Resize(w, h) => {
                    let _ = self.inner.resize_window(window_id, w, h);
                }
            }
            true
        }

        fn observe_origin(&self, origin: (i32, i32)) {
            let mut pend = self.pending_origins.lock().unwrap();
            let mut last = self.last_observed.lock().unwrap();
            if pend.front() == Some(&origin) {
                pend.pop_front();
                *last = Some(origin);
            } else if *last != Some(origin) {
                if let Some(idx) = pend.iter().position(|&t| t == origin) {
                    pend.drain(0..=idx);
                }
                *last = Some(origin);
            }
        }
    }

    impl RemoteAppBackend for DelayedMoveResizeBackend {
        fn supported(&self) -> bool {
            self.inner.supported()
        }
        fn process_audio_supported(&self) -> bool {
            self.inner.process_audio_supported()
        }
        fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
            self.inner.list_catalog()
        }
        fn list_windows(&self) -> Result<Vec<deskpane_protocol::RemoteWindowInfo>, String> {
            self.inner.list_windows()
        }
        fn launch_app(&self, app_id: &str) -> Result<deskpane_protocol::RemoteWindowInfo, LaunchError> {
            self.inner.launch_app(app_id)
        }
        fn inspect_window(&self, window_id: &str) -> Option<deskpane_host::remote_app::WindowInspection> {
            let insp = self.inner.inspect_window(window_id)?;
            self.observe_origin((insp.info.x, insp.info.y));
            Some(insp)
        }
        fn hit_test(&self, window_id: &str, x: i32, y: i32) -> deskpane_host::remote_app::HitTestOutcome {
            self.inner.hit_test(window_id, x, y)
        }
        fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
            self.inner.focus_window(window_id, restore)
        }
        fn resize_window(
            &self,
            window_id: &str,
            width: u32,
            height: u32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            let cur = self
                .inner
                .inspect_window(window_id)
                .ok_or_else(|| "deskpane:app_window_closed".to_string())?
                .info;
            self.queued.lock().unwrap().push_back(QueuedOp::Resize(width, height));
            Ok(cur)
        }
        fn move_window(
            &self,
            window_id: &str,
            x: i32,
            y: i32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            let cur = self
                .inner
                .inspect_window(window_id)
                .ok_or_else(|| "deskpane:app_window_closed".to_string())?
                .info;
            let mut last = self.last_observed.lock().unwrap();
            if last.is_none() {
                *last = Some((cur.x, cur.y));
            }
            drop(last);
            self.pending_origins.lock().unwrap().push_back((x, y));
            self.queued.lock().unwrap().push_back(QueuedOp::Move(x, y));
            Ok(cur)
        }
        fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
            self.inner.request_quit_window(window_id)
        }
    }

    let wid = "win:00001000:4100:1";
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac-a".into(),
        client_name: "Mac A".into(),
        auth_token: "tok-a".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: true,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let delayed = Arc::new(DelayedMoveResizeBackend::new());
    let mut rt = HostRuntime::new(store, state, desktop, None);
    rt.remote_app_backend = delayed.clone();
    let rt = Arc::new(rt);

    let mut s = spawn_session(rt);
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: wid.into(),
                },
                stream_id: Some(1),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = recv(&mut s).await else {
        panic!("expected Welcome");
    };
    let sid = w.remote_app.unwrap().stream_id;
    let origin_a = {
        let info = delayed.inner.inspect_window(wid).unwrap().info;
        (info.x, info.y)
    };
    let origin_b = (1200, 120);
    let origin_c = (2400, 160);

    // Queue moves A -> B -> C while still observing A.
    let _ = delayed.move_window(wid, origin_b.0, origin_b.1).unwrap();
    let _ = delayed.move_window(wid, origin_c.0, origin_c.1).unwrap();

    // Apply ONLY B and publish its bounds: final destination C must remain pending.
    assert!(delayed.apply_next(wid));
    let seen_b = loop {
        if let MessageBody::RemoteAppState(u) = recv(&mut s).await {
            let win = u.window.unwrap();
            if (win.x, win.y) == origin_b {
                break (win.x, win.y);
            }
        }
    };
    assert_eq!(seen_b, origin_b);
    assert_eq!(delayed.pending_origins.lock().unwrap().back().copied(), Some(origin_c));

    // Send resize while C is still queued, then drain queue: final state must be at C with resized bounds.
    write_message(&mut s, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid, width: 1024, height: 700,
    }))).await.unwrap();
    let _ = recv(&mut s).await;
    while delayed.apply_next(wid) {}
    let settled = loop {
        if let MessageBody::RemoteAppState(u) = recv(&mut s).await {
            let win = u.window.unwrap();
            if (win.x, win.y) == origin_c && (win.width, win.height) == (1024, 700) {
                break (win.x, win.y, win.width, win.height);
            }
        }
    };
    assert_eq!(settled, (origin_c.0, origin_c.1, 1024, 700));
    assert!(delayed.pending_origins.lock().unwrap().is_empty());

    // Queue A -> B -> A while observing C -> B -> A: immediate observation of C must not drain pending return.
    let cur = delayed.inner.inspect_window(wid).unwrap().info;
    assert_eq!((cur.x, cur.y), origin_c);
    let _ = delayed.move_window(wid, origin_b.0, origin_b.1).unwrap();
    let _ = delayed.move_window(wid, origin_a.0, origin_a.1).unwrap();
    let _ = delayed.inspect_window(wid).unwrap();
    assert_eq!(delayed.pending_origins.lock().unwrap().back().copied(), Some(origin_a));
    while delayed.apply_next(wid) {}
    let final_info = delayed.inspect_window(wid).unwrap().info;
    assert_eq!((final_info.x, final_info.y), origin_a);
    assert!(delayed.pending_origins.lock().unwrap().is_empty());
}

#[tokio::test]
async fn production_move_tracker_reconciles_inset_mismatch_round_trip_and_guards_correction_handoff() {
    use deskpane_host::remote_app::geometry::{
        compute_compensated_resize_rect, BoundsRect, PendingMoveTracker, PendingSizeCorrection,
        ResizeContext,
    };
    use deskpane_host::remote_app::LaunchError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let wid = "win:00001000:4100:1";

    // 1. Round trip A -> B -> A: while uncompleted, queue keeps target A and blocks settlement.
    // Once completion evidence arrives (complete_up_to(2)), queue is completely empty so a
    // subsequent local drag to C (2400, 180) and resize near the old work-area edge uses C
    // instead of pulling the window back to A.
    let mut tracker = PendingMoveTracker::default();
    tracker.record(wid, 1, (2200, 100));
    tracker.record(wid, 2, (100, 100));
    assert_eq!(tracker.target_for(wid), Some((100, 100)));
    assert!(!tracker.is_destination_settled(wid));

    tracker.complete_up_to(wid, 2);
    assert_eq!(tracker.target_for(wid), None);
    assert!(tracker.is_destination_settled(wid));

    // Local user drag moves the window to C (2400, 180) on Monitor 2 (1920..5760).
    let plan_at_c = compute_compensated_resize_rect(ResizeContext {
        raw: BoundsRect { left: 2400, top: 180, right: 3216, bottom: 788 },
        vis: BoundsRect { left: 2408, top: 180, right: 3208, bottom: 780 },
        work_area: Some(BoundsRect { left: 1920, top: 0, right: 5760, bottom: 2064 }),
        req_width: 800,
        req_height: 600,
        source_dpi_scale: 1.0,
        dest_dpi_scale: 1.0,
        pending_raw_origin: tracker.target_for(wid),
    });
    assert_eq!(plan_at_c.clamped_vis_x, 2408);
    assert_eq!(plan_at_c.x, 2400);

    // 2. Move lands while resize (seq 2) is still pending and observed visible width already
    // equals 800: correction MUST NOT retire early in either DPI direction.
    let grow_plan = compute_compensated_resize_rect(ResizeContext {
        raw: BoundsRect { left: 100, top: 100, right: 916, bottom: 708 },
        vis: BoundsRect { left: 108, top: 100, right: 908, bottom: 700 },
        work_area: Some(BoundsRect { left: 1920, top: 0, right: 5760, bottom: 2064 }),
        req_width: 800,
        req_height: 600,
        source_dpi_scale: 1.0,
        dest_dpi_scale: 2.0,
        pending_raw_origin: Some((4944, 100)),
    });
    assert_eq!(grow_plan.used_insets, (16, 0, 32, 16));
    let grow_corr = PendingSizeCorrection {
        request_seq: 2,
        desired_vis: (800, 600),
        effective_target: (800, 600),
        issued_outer: (grow_plan.width, grow_plan.height),
        issued_insets: grow_plan.used_insets,
        deferred_apply: false,
        retries_left: 2,
        stable_polls_left: 2,
    };
    // Only move (seq 1) completed while visible size is already 800x600: cannot retire!
    assert!(!grow_corr.can_retire(1, (816, 608), (800, 600)));
    // Once resize (seq 2) completes with outer 832x616 and unchanged 16px border (vis 816x608),
    // correction triggers.
    assert!(grow_corr.needs_correction(2, 2, (8, 0, 16, 8), (816, 608)));
    assert!(grow_corr.needs_correction(2, 2, (12, 0, 24, 12), (808, 604)));

    let shrink_plan = compute_compensated_resize_rect(ResizeContext {
        raw: BoundsRect { left: 2000, top: 100, right: 2832, bottom: 716 },
        vis: BoundsRect { left: 2016, top: 100, right: 2816, bottom: 700 },
        work_area: Some(BoundsRect { left: 0, top: 0, right: 1920, bottom: 1040 }),
        req_width: 800,
        req_height: 600,
        source_dpi_scale: 2.0,
        dest_dpi_scale: 1.0,
        pending_raw_origin: Some((1112, 100)),
    });
    assert_eq!(shrink_plan.used_insets, (8, 0, 16, 8));
    let shrink_corr = PendingSizeCorrection {
        request_seq: 4,
        desired_vis: (800, 600),
        effective_target: (800, 600),
        issued_outer: (shrink_plan.width, shrink_plan.height),
        issued_insets: shrink_plan.used_insets,
        deferred_apply: false,
        retries_left: 2,
        stable_polls_left: 2,
    };
    // Only move (seq 3) completed while visible size is already 800x600: cannot retire!
    assert!(!shrink_corr.can_retire(3, (832, 616), (800, 600)));
    // Once resize (seq 4) completes with outer 816x608 and unchanged 32px border (vis 784x592),
    // correction triggers.
    assert!(shrink_corr.needs_correction(4, 4, (16, 0, 32, 16), (784, 592)));
    assert!(shrink_corr.needs_correction(4, 4, (12, 0, 24, 12), (792, 596)));

    // 4. Control handoff between inspect_window and apply_pending_size_correction blocks stale writes.
    struct HandoffGuardedBackend {
        inner: MockRemoteAppBackend,
        correction_calls: AtomicUsize,
        on_inspect_once: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl RemoteAppBackend for HandoffGuardedBackend {
        fn supported(&self) -> bool {
            self.inner.supported()
        }
        fn process_audio_supported(&self) -> bool {
            self.inner.process_audio_supported()
        }
        fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
            self.inner.list_catalog()
        }
        fn list_windows(&self) -> Result<Vec<deskpane_protocol::RemoteWindowInfo>, String> {
            self.inner.list_windows()
        }
        fn launch_app(&self, app_id: &str) -> Result<deskpane_protocol::RemoteWindowInfo, LaunchError> {
            self.inner.launch_app(app_id)
        }
        fn inspect_window(&self, window_id: &str) -> Option<deskpane_host::remote_app::WindowInspection> {
            let insp = self.inner.inspect_window(window_id)?;
            if let Some(cb) = self.on_inspect_once.lock().unwrap().take() {
                cb();
            }
            Some(insp)
        }
        fn hit_test(&self, window_id: &str, x: i32, y: i32) -> deskpane_host::remote_app::HitTestOutcome {
            self.inner.hit_test(window_id, x, y)
        }
        fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
            self.inner.focus_window(window_id, restore)
        }
        fn resize_window(&self, window_id: &str, width: u32, height: u32) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            self.inner.resize_window(window_id, width, height)
        }
        fn has_pending_geometry(&self, _window_id: &str) -> bool {
            true
        }
        fn apply_pending_size_correction(&self, _window_id: &str) -> Option<deskpane_protocol::RemoteWindowInfo> {
            self.correction_calls.fetch_add(1, Ordering::AcqRel);
            None
        }
        fn move_window(&self, window_id: &str, x: i32, y: i32) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            self.inner.move_window(window_id, x, y)
        }
        fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
            self.inner.request_quit_window(window_id)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    for (id, name, tok) in [("mac-a", "Mac A", "tok-a"), ("mac-b", "Mac B", "tok-b")] {
        state.paired_clients.push(PairedClient {
            kind: deskpane_protocol::code::Kind::App,
            client_id: id.into(),
            client_name: name.into(),
            auth_token: tok.into(),
            clipboard_enabled: true,
            terminal_enabled: true,
            file_transfer_enabled: true,
            gamepad_enabled: true,
            gamepad_revision: 0,
            paired_at_unix: 1,
        });
    }
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let guarded = Arc::new(HandoffGuardedBackend {
        inner: MockRemoteAppBackend::with_sample_apps(),
        correction_calls: AtomicUsize::new(0),
        on_inspect_once: Mutex::new(None),
    });
    let mut rt = HostRuntime::new(store, state, desktop, None);
    rt.remote_app_backend = guarded.clone();
    let rt = Arc::new(rt);

    let mut s = spawn_session(rt.clone());
    write_message(
        &mut s,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: wid.into(),
                },
                stream_id: Some(1),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = recv(&mut s).await else {
        panic!("expected Welcome");
    };
    let sid = w.remote_app.unwrap().stream_id;

    // Connect a second client (mac-b, initially read-only) so takeover("mac-b") is authorized.
    let mut s_b = spawn_session(rt.clone());
    write_message(
        &mut s_b,
        &app_hello(
            "mac-b",
            "tok-b",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: wid.into(),
                },
                stream_id: Some(2),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv(&mut s_b).await else {
        panic!("expected Welcome for mac-b");
    };

    // Issue resize so session A records last_resize_control_gen.
    write_message(&mut s, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid, width: 820, height: 560,
    }))).await.unwrap();
    let _ = recv(&mut s).await;

    // Arm a handoff to mac-b on the very next inspect_window() (outside handoff_mu).
    let rt_handoff = rt.clone();
    let guarded_handoff = guarded.clone();
    let (handed_off_tx, handed_off_rx) = tokio::sync::oneshot::channel::<()>();
    *guarded.on_inspect_once.lock().unwrap() = Some(Box::new(move || {
        assert!(rt_handoff.remote_apps.takeover("mac-b").is_some());
        guarded_handoff.correction_calls.store(0, Ordering::Release);
        let _ = handed_off_tx.send(());
    }));

    // Wait for poll_tick to hit inspect_window and trigger handoff, then confirm
    // apply_pending_size_correction was NEVER called for stale session A.
    tokio::time::timeout(Duration::from_secs(5), handed_off_rx)
        .await
        .expect("poll_tick should run inspect_window")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(guarded.correction_calls.load(Ordering::Acquire), 0);

    // 5. Per-window isolation, coalescing, epoch invalidation, and deferred probe recovery.
    use deskpane_host::remote_app::geometry::PerWindowGeometryRunner;
    let runner = PerWindowGeometryRunner::new();
    let (a_entered_tx, a_entered_rx) = std::sync::mpsc::channel::<()>();
    let (a_release_tx, a_release_rx) = std::sync::mpsc::channel::<()>();
    let ran_stale = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran_stale_flag = ran_stale.clone();
    let ran_latest_coalesced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran_latest_flag = ran_latest_coalesced.clone();

    // Stall window A inside its worker thread.
    assert!(!runner.submit_resize("win:A", Duration::from_millis(40), move |_, _| {
        let _ = a_entered_tx.send(());
        let _ = a_release_rx.recv_timeout(Duration::from_secs(2));
    }));
    assert!(a_entered_rx.recv_timeout(Duration::from_millis(500)).is_ok());

    // Window B MUST run immediately even though window A is stalled.
    assert!(runner.submit_resize("win:B", Duration::from_millis(500), |_, _| {}));

    // Coalesce two queued resizes on stalled window A: stale one is overwritten by latest.
    assert!(!runner.submit_resize("win:A", Duration::from_millis(10), move |_, _| {
        ran_stale_flag.store(true, Ordering::Release);
    }));
    assert!(!runner.submit_resize("win:A", Duration::from_millis(10), move |_, _| {
        ran_latest_flag.store(true, Ordering::Release);
    }));

    // Control handoff cancels pending work from the previous controller before release.
    runner.cancel_window("win:A");
    a_release_tx.send(()).unwrap();
    let mut b_recovered = false;
    for _ in 0..50 {
        if runner.submit_resize("win:A", Duration::from_millis(40), |_, _| {}) {
            b_recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(b_recovered);
    assert!(!ran_stale.load(Ordering::Acquire));
    assert!(!ran_latest_coalesced.load(Ordering::Acquire));

    // Failed responsiveness probe preserves the latest target as deferred_apply so recovery
    // triggers without another user resize, and cannot retire early while deferred.
    let deferred = PendingSizeCorrection {
        request_seq: 9,
        desired_vis: (960, 640),
        effective_target: (960, 640),
        issued_outer: (980, 650),
        issued_insets: (10, 0, 20, 10),
        deferred_apply: true,
        retries_left: 3,
        stable_polls_left: 2,
    };
    assert!(!deferred.can_retire(9, (980, 650), (960, 640)));
    assert!(deferred.needs_correction(9, 8, (10, 0, 20, 10), (960, 640)));

    // 6. Burst coalescing keeps PendingMoveTracker O(1) bounded and clears on exhaustion/remove.
    let mut burst = PendingMoveTracker::default();
    for seq in 1u64..=500 {
        burst.record("win:burst", seq, (seq as i32 * 2, 100));
    }
    assert_eq!(burst.len(), 1);
    assert_eq!(burst.target_for("win:burst"), Some((1000, 100)));
    // Completing an older superseded sequence must NOT clear the latest target.
    burst.complete_up_to("win:burst", 499);
    assert_eq!(burst.target_for("win:burst"), Some((1000, 100)));
    // Exhausted/failed removal clears the target cleanly.
    burst.remove_seq("win:burst", 500);
    assert!(burst.is_empty());
    assert!(burst.is_destination_settled("win:burst"));
}

#[tokio::test]
async fn geometry_cancellation_tracks_real_registry_handoff_desktop_disconnect_and_same_owner() {
    use deskpane_host::remote_app::LaunchError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CancelCountingBackend {
        inner: MockRemoteAppBackend,
        cancel_calls: AtomicUsize,
        cancelled_windows: Mutex<Vec<String>>,
        pending_submitter: Mutex<Option<String>>,
        active_owner: Mutex<Option<String>>,
    }

    impl RemoteAppBackend for CancelCountingBackend {
        fn supported(&self) -> bool {
            self.inner.supported()
        }
        fn process_audio_supported(&self) -> bool {
            self.inner.process_audio_supported()
        }
        fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
            self.inner.list_catalog()
        }
        fn list_windows(&self) -> Result<Vec<deskpane_protocol::RemoteWindowInfo>, String> {
            self.inner.list_windows()
        }
        fn launch_app(&self, app_id: &str) -> Result<deskpane_protocol::RemoteWindowInfo, LaunchError> {
            self.inner.launch_app(app_id)
        }
        fn inspect_window(&self, window_id: &str) -> Option<deskpane_host::remote_app::WindowInspection> {
            self.inner.inspect_window(window_id)
        }
        fn hit_test(&self, window_id: &str, x: i32, y: i32) -> deskpane_host::remote_app::HitTestOutcome {
            self.inner.hit_test(window_id, x, y)
        }
        fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
            self.inner.focus_window(window_id, restore)
        }
        fn set_geometry_submitter(&self, _window_id: &str, submitter: &str) {
            *self.pending_submitter.lock().unwrap() = Some(submitter.to_string());
        }
        fn resize_window(&self, window_id: &str, width: u32, height: u32) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            *self.active_owner.lock().unwrap() = self.pending_submitter.lock().unwrap().take();
            self.inner.resize_window(window_id, width, height)
        }
        fn move_window(&self, window_id: &str, x: i32, y: i32) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            *self.active_owner.lock().unwrap() = self.pending_submitter.lock().unwrap().take();
            self.inner.move_window(window_id, x, y)
        }
        fn cancel_pending_geometry_for(&self, window_id: &str, submitter: &str) {
            let mut owner = self.active_owner.lock().unwrap();
            if owner.as_deref() == Some(submitter) {
                *owner = None;
                self.cancel_calls.fetch_add(1, Ordering::AcqRel);
                self.cancelled_windows.lock().unwrap().push(window_id.to_string());
            }
        }
        fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
            self.inner.request_quit_window(window_id)
        }
    }

    let wid1 = "win:00001000:4100:1";
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    for (id, name, tok) in [("mac-a", "Mac A", "tok-a"), ("mac-b", "Mac B", "tok-b")] {
        state.paired_clients.push(PairedClient {
            kind: deskpane_protocol::code::Kind::App,
            client_id: id.into(),
            client_name: name.into(),
            auth_token: tok.into(),
            clipboard_enabled: true,
            terminal_enabled: true,
            file_transfer_enabled: true,
            gamepad_enabled: true,
            gamepad_revision: 0,
            paired_at_unix: 1,
        });
    }
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let counting = Arc::new(CancelCountingBackend {
        inner: MockRemoteAppBackend::with_sample_apps(),
        cancel_calls: AtomicUsize::new(0),
        cancelled_windows: Mutex::new(Vec::new()),
        pending_submitter: Mutex::new(None),
        active_owner: Mutex::new(None),
    });
    let mut rt = HostRuntime::new(store, state, desktop, None);
    rt.remote_app_backend = counting.clone();
    let rt = Arc::new(rt);

    // 1. Attach mac-a and submit a resize so mac-a owns pending geometry on wid1.
    let mut s_a = spawn_session(rt.clone());
    write_message(
        &mut s_a,
        &app_hello("mac-a", "tok-a", SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach { window_id: wid1.into() },
            stream_id: Some(1),
        }),
    ).await.unwrap();
    let MessageBody::Welcome(w_a) = recv(&mut s_a).await else {
        panic!("expected Welcome for mac-a");
    };
    let sid_a = w_a.remote_app.unwrap().stream_id;
    write_message(&mut s_a, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid_a, width: 820, height: 560,
    }))).await.unwrap();
    let _ = recv(&mut s_a).await;

    // 2. Repeated takeover by the SAME owner (mac-a) must preserve pending geometry.
    assert!(rt.remote_apps.takeover("mac-a").is_some());
    assert_eq!(counting.cancel_calls.load(Ordering::Acquire), 0);

    // 3. Attach read-only mac-b and disconnect mac-b: must NOT cancel mac-a's geometry.
    let mut s_b = spawn_session(rt.clone());
    write_message(
        &mut s_b,
        &app_hello("mac-b", "tok-b", SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach { window_id: wid1.into() },
            stream_id: Some(2),
        }),
    ).await.unwrap();
    let MessageBody::Welcome(_) = recv(&mut s_b).await else {
        panic!("expected Welcome for mac-b");
    };
    drop(s_b);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(counting.cancel_calls.load(Ordering::Acquire), 0);

    // 4. Desktop takeover by mac-b cancels mac-a's pending geometry via revoke hook.
    let _desk_rx = rt
        .remote_apps
        .register_desktop("desk-b", "mac-b");
    assert!(rt.remote_apps.desktop_takeover("desk-b", "mac-b").is_some());
    assert_eq!(counting.cancel_calls.load(Ordering::Acquire), 1);
    assert_eq!(*counting.cancelled_windows.lock().unwrap(), vec![wid1.to_string()]);
    rt.remote_apps.unregister_desktop("desk-b", "mac-b");

    // 5. mac-a takes over again, submits a resize, then disconnects -> cancels on unregister.
    assert!(rt.remote_apps.takeover("mac-a").is_some());
    write_message(&mut s_a, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid_a, width: 900, height: 600,
    }))).await.unwrap();
    let _ = recv(&mut s_a).await;
    drop(s_a);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while counting.cancel_calls.load(Ordering::Acquire) < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(counting.cancel_calls.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn same_client_closing_older_stream_preserves_newer_stream_geometry_work() {
    use deskpane_host::remote_app::LaunchError;

    struct SubmitterTrackingBackend {
        inner: MockRemoteAppBackend,
        pending_submitter: Mutex<Option<String>>,
        move_owner: Mutex<Option<String>>,
        resize_owner: Mutex<Option<String>>,
    }

    impl RemoteAppBackend for SubmitterTrackingBackend {
        fn supported(&self) -> bool {
            self.inner.supported()
        }
        fn process_audio_supported(&self) -> bool {
            self.inner.process_audio_supported()
        }
        fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
            self.inner.list_catalog()
        }
        fn list_windows(&self) -> Result<Vec<deskpane_protocol::RemoteWindowInfo>, String> {
            self.inner.list_windows()
        }
        fn launch_app(&self, app_id: &str) -> Result<deskpane_protocol::RemoteWindowInfo, LaunchError> {
            self.inner.launch_app(app_id)
        }
        fn inspect_window(&self, window_id: &str) -> Option<deskpane_host::remote_app::WindowInspection> {
            self.inner.inspect_window(window_id)
        }
        fn hit_test(&self, window_id: &str, x: i32, y: i32) -> deskpane_host::remote_app::HitTestOutcome {
            self.inner.hit_test(window_id, x, y)
        }
        fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
            self.inner.focus_window(window_id, restore)
        }
        fn set_geometry_submitter(&self, _window_id: &str, submitter: &str) {
            *self.pending_submitter.lock().unwrap() = Some(submitter.to_string());
        }
        fn resize_window(&self, window_id: &str, width: u32, height: u32) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            *self.resize_owner.lock().unwrap() = self.pending_submitter.lock().unwrap().take();
            self.inner.resize_window(window_id, width, height)
        }
        fn move_window(&self, window_id: &str, x: i32, y: i32) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            *self.move_owner.lock().unwrap() = self.pending_submitter.lock().unwrap().take();
            self.inner.move_window(window_id, x, y)
        }
        fn cancel_pending_geometry_for(&self, _window_id: &str, submitter: &str) {
            let mut mv = self.move_owner.lock().unwrap();
            if mv.as_deref() == Some(submitter) {
                *mv = None;
            }
            let mut rs = self.resize_owner.lock().unwrap();
            if rs.as_deref() == Some(submitter) {
                *rs = None;
            }
        }
        fn has_pending_geometry(&self, _window_id: &str) -> bool {
            self.move_owner.lock().unwrap().is_some()
                || self.resize_owner.lock().unwrap().is_some()
        }
        fn prepare_pending_geometry_for(&self, _window_id: &str, submitter: &str) -> bool {
            self.move_owner.lock().unwrap().as_deref() == Some(submitter)
                || self.resize_owner.lock().unwrap().as_deref() == Some(submitter)
        }
        fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
            self.inner.request_quit_window(window_id)
        }
    }

    let wid = "win:00001000:4100:1";
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac-a".into(),
        client_name: "Mac A".into(),
        auth_token: "tok-a".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: true,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let tracking = Arc::new(SubmitterTrackingBackend {
        inner: MockRemoteAppBackend::with_sample_apps(),
        pending_submitter: Mutex::new(None),
        move_owner: Mutex::new(None),
        resize_owner: Mutex::new(None),
    });
    let mut rt = HostRuntime::new(store, state, desktop, None);
    rt.remote_app_backend = tracking.clone();
    let rt = Arc::new(rt);

    // Stream 1 writes first.
    let mut s1 = spawn_session(rt.clone());
    write_message(&mut s1, &app_hello("mac-a", "tok-a", SessionRequest::RemoteApp {
        target: RemoteAppTarget::Attach { window_id: wid.into() },
        stream_id: Some(1),
    })).await.unwrap();
    let MessageBody::Welcome(w1) = recv(&mut s1).await else {
        panic!("expected Welcome for stream 1");
    };
    let sid1 = w1.remote_app.unwrap().stream_id;
    write_message(&mut s1, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid1, width: 820, height: 560,
    }))).await.unwrap();
    let _ = recv(&mut s1).await;

    // Stream 2 (same client) takes over writing both move and resize.
    let mut s2 = spawn_session(rt.clone());
    write_message(&mut s2, &app_hello("mac-a", "tok-a", SessionRequest::RemoteApp {
        target: RemoteAppTarget::Attach { window_id: wid.into() },
        stream_id: Some(2),
    })).await.unwrap();
    let MessageBody::Welcome(w2) = recv(&mut s2).await else {
        panic!("expected Welcome for stream 2");
    };
    let sid2 = w2.remote_app.unwrap().stream_id;
    write_message(&mut s2, &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
        stream_id: sid2, width: 920, height: 640,
    }))).await.unwrap();
    let _ = recv(&mut s2).await;
    write_message(&mut s2, &WireMessage::v1(MessageBody::RemoteAppMove(RemoteAppMove {
        stream_id: sid2, x: 240, y: 180,
    }))).await.unwrap();
    let _ = recv(&mut s2).await;
    let owner2_resize = tracking.resize_owner.lock().unwrap().clone().unwrap();
    let owner2_move = tracking.move_owner.lock().unwrap().clone().unwrap();

    // Closing older stream 1 must NOT cancel stream 2's active move or resize.
    drop(s1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(tracking.resize_owner.lock().unwrap().as_deref(), Some(owner2_resize.as_str()));
    assert_eq!(tracking.move_owner.lock().unwrap().as_deref(), Some(owner2_move.as_str()));

    // Closing stream 2 clears both cleanly.
    drop(s2);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while (tracking.resize_owner.lock().unwrap().is_some()
        || tracking.move_owner.lock().unwrap().is_some())
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(tracking.resize_owner.lock().unwrap().is_none());
    assert!(tracking.move_owner.lock().unwrap().is_none());
}

#[tokio::test]
async fn split_active_streams_preserve_deferred_move_and_resize_across_both_poll_orders() {
    use deskpane_host::remote_app::geometry::{
        compute_compensated_resize_rect, BoundsRect, ProbeBudgetTracker, ResizeContext,
    };
    use deskpane_host::remote_app::LaunchError;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct SplitGeometryState {
        pending_submitter: Option<String>,
        move_owner: Option<String>,
        resize_owner: Option<String>,
        move_seq: u64,
        resize_seq: u64,
        deferred_move: Option<(u64, i32, i32)>,
        pending_resize: Option<(u64, u32, u32)>,
        budgets: ProbeBudgetTracker,
        applied_move: Option<(i32, i32)>,
        applied_resize: Option<(u32, u32)>,
    }

    struct SplitOwnershipBackend {
        inner: MockRemoteAppBackend,
        responsive: AtomicBool,
        state: Mutex<SplitGeometryState>,
    }

    impl SplitOwnershipBackend {
        fn flush_move_and_resize(&self, wid: &str) {
            let mut st = self.state.lock().unwrap();
            let mut on_dest = st.applied_move.is_some();
            if let Some((_mv_seq, x, y)) = st.deferred_move.take() {
                st.applied_move = Some((x, y));
                st.budgets.remove_move(wid);
                on_dest = true;
            }
            if let Some((_rs_seq, req_w, req_h)) = st.pending_resize.take() {
                // Source monitor is 1280x720; destination monitor is 2560x1440.
                let (work_area, origin) = if on_dest {
                    (
                        BoundsRect {
                            left: 1920,
                            top: 0,
                            right: 4480,
                            bottom: 1440,
                        },
                        st.applied_move.unwrap_or((2000, 100)),
                    )
                } else {
                    (
                        BoundsRect {
                            left: 0,
                            top: 0,
                            right: 1280,
                            bottom: 720,
                        },
                        (100, 100),
                    )
                };
                let plan = compute_compensated_resize_rect(ResizeContext {
                    raw: BoundsRect {
                        left: origin.0,
                        top: origin.1,
                        right: origin.0 + 800,
                        bottom: origin.1 + 550,
                    },
                    vis: BoundsRect {
                        left: origin.0,
                        top: origin.1,
                        right: origin.0 + 800,
                        bottom: origin.1 + 550,
                    },
                    work_area: Some(work_area),
                    pending_raw_origin: Some(origin),
                    req_width: req_w,
                    req_height: req_h,
                    source_dpi_scale: 1.0,
                    dest_dpi_scale: 1.0,
                });
                st.applied_resize = Some((plan.target_vis_w, plan.target_vis_h));
                st.budgets.remove_resize(wid);
            }
        }
    }

    impl RemoteAppBackend for SplitOwnershipBackend {
        fn supported(&self) -> bool {
            self.inner.supported()
        }
        fn process_audio_supported(&self) -> bool {
            self.inner.process_audio_supported()
        }
        fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
            self.inner.list_catalog()
        }
        fn list_windows(&self) -> Result<Vec<deskpane_protocol::RemoteWindowInfo>, String> {
            self.inner.list_windows()
        }
        fn launch_app(
            &self,
            app_id: &str,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, LaunchError> {
            self.inner.launch_app(app_id)
        }
        fn inspect_window(
            &self,
            window_id: &str,
        ) -> Option<deskpane_host::remote_app::WindowInspection> {
            self.inner.inspect_window(window_id)
        }
        fn hit_test(
            &self,
            window_id: &str,
            x: i32,
            y: i32,
        ) -> deskpane_host::remote_app::HitTestOutcome {
            self.inner.hit_test(window_id, x, y)
        }
        fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
            self.inner.focus_window(window_id, restore)
        }
        fn set_geometry_submitter(&self, _window_id: &str, submitter: &str) {
            self.state.lock().unwrap().pending_submitter = Some(submitter.to_string());
        }
        fn move_window(
            &self,
            window_id: &str,
            x: i32,
            y: i32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            let mut st = self.state.lock().unwrap();
            st.move_owner = st.pending_submitter.take();
            st.move_seq += 1;
            let seq = st.move_seq;
            st.budgets.reset_move(window_id, seq);
            if self.responsive.load(Ordering::Acquire) {
                st.deferred_move = None;
                st.applied_move = Some((x, y));
            } else {
                st.deferred_move = Some((seq, x, y));
            }
            drop(st);
            self.inner
                .inspect_window(window_id)
                .map(|i| i.info)
                .ok_or_else(|| "deskpane:app_window_closed".into())
        }
        fn resize_window(
            &self,
            window_id: &str,
            width: u32,
            height: u32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            let mut st = self.state.lock().unwrap();
            st.resize_owner = st.pending_submitter.take();
            st.resize_seq += 1;
            let seq = st.resize_seq;
            st.budgets.reset_resize(window_id, seq);
            st.pending_resize = Some((seq, width, height));
            drop(st);
            if self.responsive.load(Ordering::Acquire) {
                self.flush_move_and_resize(window_id);
            }
            self.inner
                .inspect_window(window_id)
                .map(|i| i.info)
                .ok_or_else(|| "deskpane:app_window_closed".into())
        }
        fn cancel_pending_geometry_for(&self, window_id: &str, submitter: &str) {
            let mut st = self.state.lock().unwrap();
            if st.move_owner.as_deref() == Some(submitter) {
                st.move_owner = None;
                st.deferred_move = None;
                st.budgets.remove_move(window_id);
            }
            if st.resize_owner.as_deref() == Some(submitter) {
                st.resize_owner = None;
                st.pending_resize = None;
                st.budgets.remove_resize(window_id);
            }
        }
        fn has_pending_geometry(&self, _window_id: &str) -> bool {
            let st = self.state.lock().unwrap();
            st.deferred_move.is_some() || st.pending_resize.is_some()
        }
        fn prepare_pending_geometry_for(&self, window_id: &str, submitter: &str) -> bool {
            let proceed = {
                let mut st = self.state.lock().unwrap();
                let mv_seq = st.deferred_move.map(|(s, ..)| s);
                let rs_seq = st.pending_resize.map(|(s, ..)| s);
                let owns_mv = mv_seq.is_some() && st.move_owner.as_deref() == Some(submitter);
                let owns_rs = rs_seq.is_some() && st.resize_owner.as_deref() == Some(submitter);
                if !owns_mv && !owns_rs {
                    return false;
                }
                let mv_ok = if let Some(seq) = mv_seq.filter(|_| owns_mv) {
                    if st.budgets.consume_move(window_id, seq) {
                        true
                    } else {
                        st.deferred_move = None;
                        st.move_seq += 1;
                        st.move_owner = None;
                        st.budgets.remove_move(window_id);
                        false
                    }
                } else {
                    false
                };
                let rs_ok = if let Some(seq) = rs_seq.filter(|_| owns_rs) {
                    if st.budgets.consume_resize(window_id, seq) {
                        true
                    } else {
                        st.pending_resize = None;
                        st.resize_seq += 1;
                        st.resize_owner = None;
                        st.budgets.remove_resize(window_id);
                        false
                    }
                } else {
                    false
                };
                mv_ok || rs_ok
            };
            proceed && self.responsive.load(Ordering::Acquire)
        }
        fn apply_pending_size_correction(
            &self,
            window_id: &str,
        ) -> Option<deskpane_protocol::RemoteWindowInfo> {
            self.flush_move_and_resize(window_id);
            self.inner.inspect_window(window_id).map(|i| i.info)
        }
        fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
            self.inner.request_quit_window(window_id)
        }
    }

    let wid = "win:00001000:4100:1";
    for move_polls_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path().to_path_buf()).unwrap();
        let mut state = HostState::default();
        state.paired_clients.push(PairedClient {
            kind: deskpane_protocol::code::Kind::App,
            client_id: "mac-a".into(),
            client_name: "Mac A".into(),
            auth_token: "tok-a".into(),
            clipboard_enabled: true,
            terminal_enabled: true,
            file_transfer_enabled: true,
            gamepad_enabled: true,
            gamepad_revision: 0,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let backend = Arc::new(SplitOwnershipBackend {
            inner: MockRemoteAppBackend::with_sample_apps(),
            responsive: AtomicBool::new(false),
            state: Mutex::new(SplitGeometryState::default()),
        });
        let mut rt = HostRuntime::new(store, state, desktop, None);
        rt.remote_app_backend = backend.clone();
        let rt = Arc::new(rt);

        // Two active streams from the same client remain open simultaneously.
        let mut s1 = spawn_session(rt.clone());
        write_message(
            &mut s1,
            &app_hello(
                "mac-a",
                "tok-a",
                SessionRequest::RemoteApp {
                    target: RemoteAppTarget::Attach {
                        window_id: wid.into(),
                    },
                    stream_id: Some(1),
                },
            ),
        )
        .await
        .unwrap();
        let MessageBody::Welcome(w1) = recv(&mut s1).await else {
            panic!("expected Welcome for stream 1");
        };
        let sid1 = w1.remote_app.unwrap().stream_id;

        let mut s2 = spawn_session(rt.clone());
        write_message(
            &mut s2,
            &app_hello(
                "mac-a",
                "tok-a",
                SessionRequest::RemoteApp {
                    target: RemoteAppTarget::Attach {
                        window_id: wid.into(),
                    },
                    stream_id: Some(2),
                },
            ),
        )
        .await
        .unwrap();
        let MessageBody::Welcome(w2) = recv(&mut s2).await else {
            panic!("expected Welcome for stream 2");
        };
        let sid2 = w2.remote_app.unwrap().stream_id;

        // Stream 1 owns the deferred move to the destination monitor (2000, 100).
        write_message(
            &mut s1,
            &WireMessage::v1(MessageBody::RemoteAppMove(RemoteAppMove {
                stream_id: sid1,
                x: 2000,
                y: 100,
            })),
        )
        .await
        .unwrap();
        let _ = recv(&mut s1).await;

        // Stream 2 owns the waiting resize sized for the destination monitor (1600x900).
        write_message(
            &mut s2,
            &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
                stream_id: sid2,
                width: 1600,
                height: 900,
            })),
        )
        .await
        .unwrap();
        let _ = recv(&mut s2).await;

        let (owner_mv, owner_rs) = {
            let st = backend.state.lock().unwrap();
            (
                st.move_owner.clone().unwrap(),
                st.resize_owner.clone().unwrap(),
            )
        };
        assert_ne!(owner_mv, owner_rs, "streams must own distinct operations");

        // Two unresponsive polling rounds from both active streams must NOT exhaust
        // either operation's four-attempt budget.
        for _ in 0..2 {
            assert!(!backend.prepare_pending_geometry_for(wid, &owner_mv));
            assert!(!backend.prepare_pending_geometry_for(wid, &owner_rs));
        }
        {
            let st = backend.state.lock().unwrap();
            assert!(st.deferred_move.is_some());
            assert!(st.pending_resize.is_some());
        }

        // Window recovers; verify BOTH polling orders flush the move AND keep the
        // full destination-monitor resize (1600x900, not source-clamped 1280x720).
        backend.responsive.store(true, Ordering::Release);
        let order = if move_polls_first {
            [owner_mv.as_str(), owner_rs.as_str()]
        } else {
            [owner_rs.as_str(), owner_mv.as_str()]
        };
        assert!(backend.prepare_pending_geometry_for(wid, order[0]));
        assert!(backend.apply_pending_size_correction(wid).is_some());
        assert!(!backend.has_pending_geometry(wid));
        {
            let st = backend.state.lock().unwrap();
            assert_eq!(st.applied_move, Some((2000, 100)));
            assert_eq!(st.applied_resize, Some((1600, 900)));
        }

        drop(s1);
        drop(s2);
    }
}

#[tokio::test]
async fn failed_first_move_with_poll_tick_recovers_and_unblocks_resize_across_split_and_revoke() {
    use deskpane_host::remote_app::geometry::{
        PendingMoveTracker, ProbeBudgetTracker,
    };
    use deskpane_host::remote_app::LaunchError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct RecoveryState {
        pending_submitter: Option<String>,
        move_owner: Option<String>,
        resize_owner: Option<String>,
        move_seq: u64,
        move_completed_seq: u64,
        resize_seq: u64,
        pending_moves: PendingMoveTracker,
        deferred_move: Option<(u64, i32, i32, u8)>,
        pending_resize: Option<(u64, u32, u32, u8)>,
        budgets: ProbeBudgetTracker,
        applied_move: Option<(i32, i32)>,
        applied_resize: Option<(u32, u32)>,
    }

    struct FaultInjectedBackend {
        inner: MockRemoteAppBackend,
        move_failures_left: AtomicUsize,
        healthy_polls_seen: AtomicUsize,
        state: Mutex<RecoveryState>,
    }

    impl RemoteAppBackend for FaultInjectedBackend {
        fn supported(&self) -> bool {
            self.inner.supported()
        }
        fn process_audio_supported(&self) -> bool {
            self.inner.process_audio_supported()
        }
        fn list_catalog(&self) -> Result<Vec<RemoteAppEntry>, String> {
            self.inner.list_catalog()
        }
        fn list_windows(&self) -> Result<Vec<deskpane_protocol::RemoteWindowInfo>, String> {
            self.inner.list_windows()
        }
        fn launch_app(
            &self,
            app_id: &str,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, LaunchError> {
            self.inner.launch_app(app_id)
        }
        fn inspect_window(
            &self,
            window_id: &str,
        ) -> Option<deskpane_host::remote_app::WindowInspection> {
            self.inner.inspect_window(window_id)
        }
        fn hit_test(
            &self,
            window_id: &str,
            x: i32,
            y: i32,
        ) -> deskpane_host::remote_app::HitTestOutcome {
            self.inner.hit_test(window_id, x, y)
        }
        fn focus_window(&self, window_id: &str, restore: bool) -> Result<(), String> {
            self.inner.focus_window(window_id, restore)
        }
        fn set_geometry_submitter(&self, _window_id: &str, submitter: &str) {
            self.state.lock().unwrap().pending_submitter = Some(submitter.to_string());
        }
        fn move_window(
            &self,
            window_id: &str,
            x: i32,
            y: i32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            let mut st = self.state.lock().unwrap();
            st.move_owner = st.pending_submitter.take();
            st.move_seq += 1;
            let seq = st.move_seq;
            st.budgets.reset_move(window_id, seq);
            st.pending_moves.record(window_id, seq, (x, y));
            // Simulate transient worker pre-write validation / thread spawn failure:
            // must transition into bounded `deferred_move` instead of stranding `pending_moves`.
            if self.move_failures_left.load(Ordering::Acquire) > 0 {
                self.move_failures_left.fetch_sub(1, Ordering::AcqRel);
                st.deferred_move = Some((seq, x, y, 2));
            } else {
                st.deferred_move = None;
                st.move_completed_seq = seq;
                st.pending_moves.complete_up_to(window_id, seq);
                st.applied_move = Some((x, y));
            }
            drop(st);
            self.inner
                .inspect_window(window_id)
                .map(|i| i.info)
                .ok_or_else(|| "deskpane:app_window_closed".into())
        }
        fn resize_window(
            &self,
            window_id: &str,
            width: u32,
            height: u32,
        ) -> Result<deskpane_protocol::RemoteWindowInfo, String> {
            let mut st = self.state.lock().unwrap();
            st.resize_owner = st.pending_submitter.take();
            st.resize_seq += 1;
            let seq = st.resize_seq;
            st.budgets.reset_resize(window_id, seq);
            if !st.pending_moves.is_destination_settled(window_id) || st.deferred_move.is_some() {
                st.pending_resize = Some((seq, width, height, 2));
            } else {
                st.pending_resize = None;
                st.applied_resize = Some((width, height));
            }
            drop(st);
            self.inner
                .inspect_window(window_id)
                .map(|i| i.info)
                .ok_or_else(|| "deskpane:app_window_closed".into())
        }
        fn cancel_pending_geometry_for(&self, window_id: &str, submitter: &str) {
            let mut st = self.state.lock().unwrap();
            if st.move_owner.as_deref() == Some(submitter) {
                if let Some((seq, ..)) = st.deferred_move.take() {
                    st.pending_moves.remove_seq(window_id, seq);
                }
                st.move_seq += 1;
                st.move_owner = None;
                st.budgets.remove_move(window_id);
            }
            if st.resize_owner.as_deref() == Some(submitter) {
                st.pending_resize = None;
                st.resize_seq += 1;
                st.resize_owner = None;
                st.budgets.remove_resize(window_id);
            }
        }
        fn has_pending_geometry(&self, _window_id: &str) -> bool {
            let st = self.state.lock().unwrap();
            st.deferred_move.is_some() || st.pending_resize.is_some()
        }
        fn prepare_pending_geometry_for(&self, window_id: &str, submitter: &str) -> bool {
            let st = self.state.lock().unwrap();
            let mv_ok = st
                .deferred_move
                .is_some_and(|(seq, ..)| st.budgets.has_move_budget(window_id, seq))
                && st.move_owner.as_deref() == Some(submitter);
            let rs_ok = st
                .pending_resize
                .is_some_and(|(seq, ..)| st.budgets.has_resize_budget(window_id, seq))
                && st.resize_owner.as_deref() == Some(submitter);
            if mv_ok || rs_ok {
                // Healthy window: must NOT consume unresponsive probe budget.
                self.healthy_polls_seen.fetch_add(1, Ordering::AcqRel);
                true
            } else {
                false
            }
        }
        fn apply_pending_size_correction(
            &self,
            window_id: &str,
        ) -> Option<deskpane_protocol::RemoteWindowInfo> {
            let mut st = self.state.lock().unwrap();
            if let Some((seq, x, y, retries)) = st.deferred_move.take() {
                if self.move_failures_left.load(Ordering::Acquire) > 0 {
                    self.move_failures_left.fetch_sub(1, Ordering::AcqRel);
                    if retries > 0 {
                        st.deferred_move = Some((seq, x, y, retries - 1));
                    } else {
                        st.pending_moves.remove_seq(window_id, seq);
                        st.move_seq += 1;
                        st.move_owner = None;
                        st.budgets.remove_move(window_id);
                    }
                    return None;
                }
                st.move_completed_seq = seq;
                st.pending_moves.complete_up_to(window_id, seq);
                st.budgets.remove_move(window_id);
                st.applied_move = Some((x, y));
            }
            if st.pending_moves.is_destination_settled(window_id) {
                if let Some((_rs_seq, w, h, _)) = st.pending_resize.take() {
                    st.budgets.remove_resize(window_id);
                    st.applied_resize = Some((w, h));
                }
            }
            drop(st);
            self.inner.inspect_window(window_id).map(|i| i.info)
        }
        fn request_quit_window(&self, window_id: &str) -> Result<bool, String> {
            self.inner.request_quit_window(window_id)
        }
    }

    let wid = "win:00001000:4100:1";
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    for (id, tok) in [("mac-a", "tok-a"), ("mac-b", "tok-b")] {
        state.paired_clients.push(PairedClient {
            kind: deskpane_protocol::code::Kind::App,
            client_id: id.into(),
            client_name: id.into(),
            auth_token: tok.into(),
            clipboard_enabled: true,
            terminal_enabled: true,
            file_transfer_enabled: true,
            gamepad_enabled: true,
            gamepad_revision: 0,
            paired_at_unix: 1,
        });
    }
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    // Fail initial move + 1 retry, then recover on real `poll_tick`.
    let backend = Arc::new(FaultInjectedBackend {
        inner: MockRemoteAppBackend::with_sample_apps(),
        move_failures_left: AtomicUsize::new(2),
        healthy_polls_seen: AtomicUsize::new(0),
        state: Mutex::new(RecoveryState::default()),
    });
    let mut rt = HostRuntime::new(store, state, desktop, None);
    rt.remote_app_backend = backend.clone();
    let rt = Arc::new(rt);

    // Stream 1 sends a move that fails transiently.
    let mut s1 = spawn_session(rt.clone());
    write_message(
        &mut s1,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: wid.into(),
                },
                stream_id: Some(1),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w1) = recv(&mut s1).await else {
        panic!("expected Welcome for stream 1");
    };
    let sid1 = w1.remote_app.unwrap().stream_id;

    // Stream 2 stays active on the same client for split ownership.
    let mut s2 = spawn_session(rt.clone());
    write_message(
        &mut s2,
        &app_hello(
            "mac-a",
            "tok-a",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: wid.into(),
                },
                stream_id: Some(2),
            },
        ),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w2) = recv(&mut s2).await else {
        panic!("expected Welcome for stream 2");
    };
    let sid2 = w2.remote_app.unwrap().stream_id;

    write_message(
        &mut s1,
        &WireMessage::v1(MessageBody::RemoteAppMove(RemoteAppMove {
            stream_id: sid1,
            x: 2000,
            y: 100,
        })),
    )
    .await
    .unwrap();
    let _ = recv(&mut s1).await;

    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::RemoteAppResize(RemoteAppResize {
            stream_id: sid2,
            width: 1600,
            height: 900,
        })),
    )
    .await
    .unwrap();
    let _ = recv(&mut s2).await;

    // Wait for real `session.rs` `poll_tick` loop (250ms cadence) to retry the move,
    // recover, settle `pending_moves`, and apply stream 2's waiting resize!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let done = {
            let st = backend.state.lock().unwrap();
            st.applied_move == Some((2000, 100))
                && st.applied_resize == Some((1600, 900))
                && st.pending_moves.is_destination_settled(wid)
        };
        if done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    {
        let st = backend.state.lock().unwrap();
        assert_eq!(st.applied_move, Some((2000, 100)));
        assert_eq!(st.applied_resize, Some((1600, 900)));
        assert!(st.pending_moves.is_destination_settled(wid));
    }
    assert!(backend.healthy_polls_seen.load(Ordering::Acquire) >= 2);

    // Queue another failing move on mac-a, then revoke via mac-b takeover:
    // revoked owner's pending geometry must be cleared immediately.
    backend.move_failures_left.store(4, Ordering::Release);
    write_message(
        &mut s1,
        &WireMessage::v1(MessageBody::RemoteAppMove(RemoteAppMove {
            stream_id: sid1,
            x: 2400,
            y: 200,
        })),
    )
    .await
    .unwrap();
    let _ = recv(&mut s1).await;
    assert!(backend.state.lock().unwrap().deferred_move.is_some());

    let mut sb = spawn_session(rt.clone());
    write_message(
        &mut sb,
        &app_hello(
            "mac-b",
            "tok-b",
            SessionRequest::RemoteApp {
                target: RemoteAppTarget::Attach {
                    window_id: wid.into(),
                },
                stream_id: Some(3),
            },
        ),
    )
    .await
    .unwrap();
    let _ = recv(&mut sb).await;
    write_message(&mut sb, &WireMessage::v1(MessageBody::RemoteAppTakeover))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while backend.state.lock().unwrap().deferred_move.is_some()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let st = backend.state.lock().unwrap();
        assert!(st.deferred_move.is_none());
        assert!(st.pending_moves.is_destination_settled(wid));
    }

    drop(s1);
    drop(s2);
    drop(sb);
}

#[test]
fn late_move_completion_after_timeout_does_not_replay_over_local_move_or_clear_newer_move() {
    use deskpane_host::remote_app::geometry::{PendingMoveTracker, ProbeBudgetTracker};

    let wid = "win:00001000:4100:1";
    let mut pending_moves = PendingMoveTracker::default();
    let mut deferred_move: Option<(u64, i32, i32, u8)>;
    let mut move_completed_seq = 0u64;
    let mut current_move_seq = 0u64;
    let mut move_owner: Option<String>;
    let mut budgets = ProbeBudgetTracker::default();
    let mut window_pos;

    let mark_completed = |completed_seq: u64,
                          move_completed_seq: &mut u64,
                          current_move_seq: u64,
                          pending_moves: &mut PendingMoveTracker,
                          deferred_move: &mut Option<(u64, i32, i32, u8)>,
                          move_owner: &mut Option<String>,
                          budgets: &mut ProbeBudgetTracker| {
        if completed_seq > *move_completed_seq {
            *move_completed_seq = completed_seq;
        }
        let cur = *move_completed_seq;
        pending_moves.complete_up_to(wid, cur);
        if deferred_move.is_some_and(|(s, ..)| s <= cur) {
            *deferred_move = None;
        }
        if current_move_seq <= cur {
            *move_owner = None;
        }
        budgets.remove_move_up_to(wid, cur);
    };

    // 1. First move times out into deferred_move while worker is still running.
    current_move_seq += 1;
    let mv1 = current_move_seq;
    move_owner = Some("stream-a".into());
    budgets.reset_move(wid, mv1);
    pending_moves.record(wid, mv1, (1800, 120));
    deferred_move = Some((mv1, 1800, 120, 2));

    // Late worker completes mv1 and moves the window to (1800, 120).
    window_pos = (1800, 120);
    assert_eq!(window_pos, (1800, 120));
    mark_completed(
        mv1,
        &mut move_completed_seq,
        current_move_seq,
        &mut pending_moves,
        &mut deferred_move,
        &mut move_owner,
        &mut budgets,
    );

    // User locally drags window to C = (500, 400).
    window_pos = (500, 400);

    // Subsequent poll finds nothing pending and leaves window at C.
    if let Some((_s, x, y, _)) = deferred_move.take() {
        window_pos = (x, y);
    }
    assert_eq!(window_pos, (500, 400));
    assert!(deferred_move.is_none());
    assert!(pending_moves.is_destination_settled(wid));
    assert!(move_owner.is_none());

    // 2. Older completion must NOT clear a newer deferred move or its budget/owner.
    current_move_seq += 1;
    let mv2 = current_move_seq;
    current_move_seq += 1;
    let mv3 = current_move_seq;
    move_owner = Some("stream-b".into());
    budgets.reset_move(wid, mv3);
    pending_moves.record(wid, mv3, (2200, 260));
    deferred_move = Some((mv3, 2200, 260, 2));

    mark_completed(
        mv2,
        &mut move_completed_seq,
        current_move_seq,
        &mut pending_moves,
        &mut deferred_move,
        &mut move_owner,
        &mut budgets,
    );
    assert_eq!(deferred_move, Some((mv3, 2200, 260, 2)));
    assert_eq!(move_owner.as_deref(), Some("stream-b"));
    assert!(!pending_moves.is_destination_settled(wid));
    assert!(budgets.has_move_budget(wid, mv3));

    // Consume mv3 on recovery poll -> window moves to (2200, 260).
    if let Some((s, x, y, _)) = deferred_move.take() {
        window_pos = (x, y);
        mark_completed(
            s,
            &mut move_completed_seq,
            current_move_seq,
            &mut pending_moves,
            &mut deferred_move,
            &mut move_owner,
            &mut budgets,
        );
    }
    assert_eq!(window_pos, (2200, 260));
    assert!(pending_moves.is_destination_settled(wid));
    assert!(move_owner.is_none());
}

#[test]
fn deferred_resize_preserves_original_size_across_display_limits_and_retry_exhaustion_cancels_job() {
    use deskpane_host::remote_app::geometry::{
        compute_compensated_resize_rect, BoundsRect, PendingSizeCorrection,
        PerWindowGeometryRunner, ResizeContext,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    // Original un-clamped request (1600x900) preserved after a small display (1280x720)
    // moves to a large display (3840x2160), and re-clamped going large -> small.
    let small_wa = BoundsRect { left: 0, top: 0, right: 1280, bottom: 720 };
    let large_wa = BoundsRect { left: 1280, top: 0, right: 5120, bottom: 2160 };
    let corr = PendingSizeCorrection {
        request_seq: 1,
        desired_vis: (1600, 900),
        effective_target: (1280, 720),
        issued_outer: (1280, 720),
        issued_insets: (8, 0, 16, 8),
        deferred_apply: true,
        retries_left: 2,
        stable_polls_left: 2,
    };
    let on_large = compute_compensated_resize_rect(ResizeContext {
        raw: BoundsRect { left: 1400, top: 100, right: 2696, bottom: 828 },
        vis: BoundsRect { left: 1408, top: 100, right: 2688, bottom: 820 },
        work_area: Some(large_wa),
        req_width: corr.desired_vis.0,
        req_height: corr.desired_vis.1,
        source_dpi_scale: 1.0,
        dest_dpi_scale: 1.0,
        pending_raw_origin: None,
    });
    assert_eq!((on_large.target_vis_w, on_large.target_vis_h), (1600, 900));

    let back_on_small = compute_compensated_resize_rect(ResizeContext {
        raw: BoundsRect { left: 0, top: 0, right: 1616, bottom: 908 },
        vis: BoundsRect { left: 8, top: 0, right: 1608, bottom: 900 },
        work_area: Some(small_wa),
        req_width: corr.desired_vis.0,
        req_height: corr.desired_vis.1,
        source_dpi_scale: 1.0,
        dest_dpi_scale: 1.0,
        pending_raw_origin: None,
    });
    assert_eq!((back_on_small.target_vis_w, back_on_small.target_vis_h), (1280, 720));

    // Unchanged borders still retry while `deferred_apply` is true (e.g. failed initial write).
    assert!(corr.needs_correction(1, 0, (8, 0, 16, 8), (1280, 720)));
    assert!(!corr.can_retire(0, (1280, 720), (1600, 900)));

    // Once clamped write succeeds (`deferred_apply = false`), retirement checks `effective_target`
    // (1280x720), NOT un-clamped `desired_vis` (1600x900), so a later display change never resurrects it.
    let clamped_settled = PendingSizeCorrection {
        deferred_apply: false,
        effective_target: (1280, 720),
        issued_outer: (1296, 728),
        ..corr
    };
    assert!(clamped_settled.can_retire(1, (1296, 728), (1280, 720)));

    // Holding the worker through resize retry exhaustion cancels the queued runnable job
    // so releasing the worker runs NO stale write, while independent moves are preserved.
    let runner = PerWindowGeometryRunner::new();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let stale_resize_ran = Arc::new(AtomicBool::new(false));
    let stale_flag = stale_resize_ran.clone();
    let valid_move_ran = Arc::new(AtomicBool::new(false));
    let move_flag = valid_move_ran.clone();

    assert!(!runner.submit_resize("win:exhaust", Duration::from_millis(30), move |_, _| {
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(2));
    }));
    assert!(entered_rx.recv_timeout(Duration::from_millis(500)).is_ok());
    assert!(!runner.submit_resize("win:exhaust", Duration::from_millis(10), move |_, _| {
        stale_flag.store(true, Ordering::Release);
    }));
    assert!(!runner.submit_move("win:exhaust", Duration::from_millis(10), move |_, _| {
        move_flag.store(true, Ordering::Release);
    }));
    // Exhausting resize retries cancels ONLY the queued resize, not the queued move.
    runner.cancel_resize("win:exhaust");
    release_tx.send(()).unwrap();
    let mut drained = false;
    for _ in 0..50 {
        if runner.submit_resize("win:exhaust", Duration::from_millis(40), |_, _| {}) {
            drained = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(drained);
    assert!(!stale_resize_ran.load(Ordering::Acquire));
    assert!(valid_move_ran.load(Ordering::Acquire));
}
