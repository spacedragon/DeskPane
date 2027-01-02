//! End-to-end client-side integration tests for `RemoteAppManager` against a real
//! TLS `deskpane-host` server using the mock remote-app backend.
//!
//! Verifies:
//! - Catalog listing (`list_remote_apps`) of authorized apps and running windows
//! - Simultaneous newly launched app + already-running attached window on separate connections
//! - Disconnect keeps the remote app running and leaves the other session unaffected
//! - Unconfirmed quit is refused; confirmed quit sends graceful close
//! - Scoped input rejects mismatched window IDs

use std::sync::Arc;
use std::time::Duration;

use deskpane_gpui::bridge::NativeBridge;
use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::remote_app::{
    RemoteAppError, RemoteAppFavoritesStore, RemoteAppManager, RemoteAppSessionEvent,
    ScopedWindowMouseAction,
};
use deskpane_gpui::transport::HostTransport;
use deskpane_gpui::transport::tls::TlsTcpTransport;
use deskpane_host::config::{HostState, HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::remote_app::{MockRemoteAppBackend, RemoteAppBackend};
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use deskpane_protocol::{InputEvent, KeyCode, MouseButton};
use tokio::time::timeout;

async fn wait_ready(
    rx: &deskpane_gpui::remote_app::RemoteAppEvents,
) -> deskpane_gpui::remote_app::RemoteAppSessionSummary {
    timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("event channel closed before Ready") {
                RemoteAppSessionEvent::Ready(summary) => return summary,
                RemoteAppSessionEvent::Disconnected { reason, code } => {
                    panic!("session disconnected before Ready: {reason} ({code:?})")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for RemoteApp Ready")
}

#[tokio::test]
async fn client_launches_and_attaches_two_remote_apps_simultaneously() {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path().to_path_buf()).unwrap();
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac-client-1".into(),
        client_name: "Mac Test".into(),
        auth_token: "secret-token".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: true,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let tls_identity = store.load_or_generate_tls(&state.host_name).unwrap();

    let desktop = Arc::new(MockDesktopBackend::default());
    let mock_apps = Arc::new(MockRemoteAppBackend::with_sample_apps());
    let mut rt = HostRuntime::new(store, state.clone(), desktop, None);
    rt.remote_app_backend = mock_apps.clone();
    let rt = Arc::new(rt);

    let server = start_tls_server("127.0.0.1:0", &tls_identity, rt.clone())
        .await
        .expect("start tls server");

    let record = PairedHostRecord {
        host_id: state.host_id.clone(),
        host_name: state.host_name.clone(),
        address: "127.0.0.1".into(),
        port: server.local_addr.port(),
        cert_fingerprint: tls_identity.fingerprint_sha256.clone(),
        auth_token: "secret-token".into(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };

    let (bridge, _shared, _wakeup, _events) = NativeBridge::decode_only();
    let fav_store = RemoteAppFavoritesStore::new(dir.path().join("favorites.json"));
    let manager = Arc::new(RemoteAppManager::with_favorites(
        Arc::new(bridge),
        fav_store,
    ));
    let transport: Arc<dyn HostTransport> = Arc::new(TlsTcpTransport);

    // 1. Fetch authorized catalog & open windows from paired Host.
    let inventory = manager
        .list_remote_apps(
            record.clone(),
            "mac-client-1".into(),
            "Mac Test".into(),
            transport.clone(),
        )
        .await
        .expect("list remote apps");
    assert!(inventory.apps.iter().any(|a| a.app_id == "app:calculator"));
    assert_eq!(inventory.windows.len(), 1);
    let existing_window_id = inventory.windows[0].window_id.clone();

    // 2. Simultaneously launch Calculator AND attach existing Notepad window.
    let (launched_handle, launched_rx) = manager
        .launch_remote_app(
            record.clone(),
            "mac-client-1".into(),
            "Mac Test".into(),
            "app:calculator".into(),
            transport.clone(),
        )
        .expect("launch calculator");
    let (attached_handle, attached_rx) = manager
        .attach_remote_window(
            record.clone(),
            "mac-client-1".into(),
            "Mac Test".into(),
            existing_window_id.clone(),
            transport.clone(),
        )
        .expect("attach notepad");

    let s1 = wait_ready(&launched_rx).await;
    let s2 = wait_ready(&attached_rx).await;
    assert_ne!(s1.stream_id, s2.stream_id);
    assert_eq!(s1.window.app_name, "Calculator");
    assert_eq!(s2.window.window_id, existing_window_id);
    assert_eq!(manager.list_remote_app_sessions().len(), 2);

    // 3. Target validation fails closed when expected_window_id does not match.
    assert!(matches!(
        manager.send_window_key(
            launched_handle.session_id(),
            &existing_window_id,
            KeyCode::KeyA,
            true,
            false
        ),
        Err(RemoteAppError::TargetMismatch)
    ));
    // TLS has no single-window video. Never inject without a picture.
    assert!(matches!(
        manager.send_window_mouse(
            launched_handle.session_id(),
            &s1.window.window_id,
            ScopedWindowMouseAction::Button {
                button: MouseButton::Left,
                pressed: true,
                at: Some((0.5, 0.5)),
            }
        ),
        Err(RemoteAppError::Unavailable(_))
    ));

    // 4. Disconnecting launched session keeps remote Calculator running AND leaves Notepad live.
    assert!(manager.disconnect_remote_app(launched_handle.session_id()));
    expect_one_disconnect(&launched_rx).await;
    assert_eq!(manager.list_remote_app_sessions().len(), 1);
    assert!(mock_apps.inspect_window(&s1.window.window_id).is_some());
    assert!(attached_handle.is_connected());

    let (reconnected, reconnect_rx) = manager
        .attach_remote_window(
            record.clone(),
            "mac-client-1".into(),
            "Mac Test".into(),
            s1.window.window_id.clone(),
            transport.clone(),
        )
        .unwrap();
    let restored = wait_ready(&reconnect_rx).await;
    assert_eq!(restored.window.hwnd, s1.window.hwnd);
    assert_ne!(restored.session_id, s1.session_id);
    assert!(attached_handle.is_connected());

    // 5. Unconfirmed quit fails closed; confirmed quit gracefully closes Notepad.
    assert!(matches!(
        manager
            .quit_remote_app(attached_handle.session_id(), false)
            .await,
        Err(RemoteAppError::QuitUnconfirmed)
    ));
    let quit_res = manager
        .quit_remote_app(attached_handle.session_id(), true)
        .await
        .expect("confirmed quit");
    assert!(quit_res.accepted && quit_res.closed);
    assert!(mock_apps.inspect_window(&existing_window_id).is_none());

    manager.disconnect_host_sessions(&record.host_id);
    expect_one_disconnect(&attached_rx).await;
    expect_one_disconnect(&reconnect_rx).await;
    assert!(!reconnected.is_connected());
    assert!(manager.list_remote_app_sessions().is_empty());
    assert!(mock_apps.inspect_window(&s1.window.window_id).is_some());
    server.shutdown().await;
}

async fn expect_one_disconnect(rx: &deskpane_gpui::remote_app::RemoteAppEvents) -> String {
    timeout(Duration::from_secs(5), async {
        let mut terminal = None;
        while let Ok(event) = rx.recv().await {
            assert!(terminal.is_none(), "event after disconnect: {event:?}");
            if let RemoteAppSessionEvent::Disconnected { reason, .. } = event {
                terminal = Some(reason);
            }
        }
        terminal.expect("connection ended silently")
    })
    .await
    .unwrap()
}

async fn expect_quit(reader: &mut tokio::io::DuplexStream) {
    use deskpane_protocol::{MessageBody, read_message};
    timeout(Duration::from_secs(3), async {
        loop {
            match read_message(reader).await.unwrap().unwrap().body {
                MessageBody::Ping(_) => continue,
                MessageBody::RemoteAppQuit(q) if q.confirm && q.stream_id == 77 => break,
                other => panic!("unexpected message {other:?}"),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn negotiation_fences_focus_and_write_failure_or_legacy_welcome_ends_once() {
    use deskpane_gpui::model::state::TransportKind;
    use deskpane_gpui::transport::{
        BoxFuture, ConnectedTransport, TransportError, TransportTarget,
    };
    use deskpane_protocol::{
        Capabilities, MessageBody, RemoteAppWelcome, Welcome, WireMessage, read_message,
        write_message,
    };
    use std::sync::Mutex;

    struct Script(Mutex<Option<ConnectedTransport>>, Mutex<Vec<String>>);
    impl Script {
        fn observe(&self, record: &PairedHostRecord, event: &str) {
            assert_eq!(record.host_id, "host");
            assert_eq!(record.auth_token, "token");
            assert_eq!(record.client_id.as_deref(), Some("mac"));
            self.1.lock().unwrap().push(event.into());
        }
    }
    impl HostTransport for Script {
        fn watch_close(&self, record: &PairedHostRecord, _: &mut ConnectedTransport) {
            self.observe(record, "watch");
        }
        fn refusal(&self, record: &PairedHostRecord, err: &deskpane_protocol::ErrorMessage) {
            self.observe(record, &err.message);
        }
        fn pairing_verified(&self, record: &PairedHostRecord, _: std::time::Instant) {
            self.observe(record, "verified");
        }
        fn identity_changed(&self, record: &PairedHostRecord) {
            self.observe(record, "identity");
        }
        fn recheck_pairing(&self, record: &PairedHostRecord) {
            self.observe(record, "recheck");
        }
        fn name(&self) -> &'static str {
            "script"
        }
        fn connect<'a>(
            &'a self,
            _: &'a TransportTarget,
        ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
            Box::pin(async move { Ok(self.0.lock().unwrap().take().unwrap()) })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (bridge, _shared, _wake, _events) = NativeBridge::decode_only();
    let manager = Arc::new(RemoteAppManager::with_favorites(
        Arc::new(bridge),
        RemoteAppFavoritesStore::new(dir.path().join("favorites.json")),
    ));
    let apps = MockRemoteAppBackend::with_sample_apps();
    let target = apps.inspect_window("win:00001000:4100:1").unwrap();
    for mode in [
        "catalog_revoked",
        "catalog_closed",
        "catalog_changed",
        "app_revoked",
        "app_closed",
        "app_changed",
        "missing_flags",
        "initial",
        "malformed",
        "quit",
        "stalled_ui",
        "supported",
    ] {
        let legacy = mode == "missing_flags";
        let (mut from_client, tx) = tokio::io::duplex(8192);
        let (rx, mut to_client) = tokio::io::duplex(8192);
        let script = Arc::new(Script(
            Mutex::new(Some(ConnectedTransport {
                stream: Box::new(tokio::io::join(rx, tx)),
                transport_kind: TransportKind::Lan,
                peer_fingerprint: if mode.ends_with("_changed") {
                    "def"
                } else {
                    "abc"
                }
                .into(),
                endpoint: None,
                iroh_connection: None,
            })),
            Mutex::default(),
        ));
        let record = PairedHostRecord {
            host_id: "host".into(),
            host_name: "Host".into(),
            address: "127.0.0.1".into(),
            port: 1000,
            cert_fingerprint: "abc".into(),
            auth_token: "token".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        };
        if mode.starts_with("catalog_") || mode.starts_with("app_") {
            let test_manager = manager.clone();
            let transport = script.clone();
            let catalog = mode.starts_with("catalog_");
            let window = target.info.window_id.clone();
            let operation = tokio::spawn(async move {
                if catalog {
                    assert!(
                        test_manager
                            .list_remote_apps(record, "mac".into(), "Mac".into(), transport,)
                            .await
                            .is_err()
                    );
                } else {
                    let (_, events) = test_manager
                        .attach_remote_window(record, "mac".into(), "Mac".into(), window, transport)
                        .unwrap();
                    expect_one_disconnect(&events).await;
                }
            });
            if !mode.ends_with("_changed") {
                let MessageBody::Hello(hello) =
                    read_message(&mut from_client).await.unwrap().unwrap().body
                else {
                    panic!()
                };
                assert_eq!(hello.client_id, "mac");
                // The single-window stream depends on this to negotiate
                // Host cursor suppression instead of a double cursor.
                assert!(hello.capabilities.local_synced_cursor);
                if mode.ends_with("_revoked") {
                    write_message(
                        &mut to_client,
                        &WireMessage::v1(MessageBody::Error(deskpane_protocol::ErrorMessage {
                            code: deskpane_protocol::ErrorCode::Unauthorized,
                            message: "deskpane:revoked".into(),
                            fatal: true,
                        })),
                    )
                    .await
                    .unwrap();
                }
                drop(to_client);
            }
            timeout(Duration::from_secs(5), operation)
                .await
                .unwrap()
                .unwrap();
            let expected: &[&str] = if mode.ends_with("_changed") {
                &["identity"]
            } else if mode.ends_with("_closed") {
                &["watch", "recheck"]
            } else {
                &["watch", "deskpane:revoked"]
            };
            assert_eq!(script.1.lock().unwrap().as_slice(), expected, "{mode}");
            continue;
        }
        let (app, events) = manager
            .attach_remote_window(
                record.clone(),
                "mac".into(),
                "Mac".into(),
                target.info.window_id.clone(),
                script.clone(),
            )
            .unwrap();
        assert!(matches!(
            read_message(&mut from_client).await.unwrap().unwrap().body,
            MessageBody::Hello(_)
        ));
        assert!(matches!(app.focus(true), Err(RemoteAppError::NotConnected)));
        assert_eq!(
            manager
                .find_session_for_window(&record.host_id, &target.info.window_id)
                .unwrap()
                .session_id(),
            app.session_id()
        );
        assert!(matches!(
            manager.attach_remote_window(
                record,
                "mac".into(),
                "Mac".into(),
                target.info.window_id.clone(),
                script.clone()
            ),
            Err(RemoteAppError::Restricted(_))
        ));
        assert_eq!(manager.list_remote_app_sessions().len(), 1);
        if matches!(mode, "initial" | "malformed") {
            let text = if mode == "initial" {
                "Invalid initial message"
            } else {
                "Invalid stream identifier"
            };
            write_message(
                &mut to_client,
                &WireMessage::v1(MessageBody::Error(deskpane_protocol::ErrorMessage {
                    code: deskpane_protocol::ErrorCode::InvalidMessage,
                    message: text.into(),
                    fatal: true,
                })),
            )
            .await
            .unwrap();
            assert!(matches!(
                events.recv().await.unwrap(),
                RemoteAppSessionEvent::Connecting
            ));
            let RemoteAppSessionEvent::Disconnected { reason, code } = events.recv().await.unwrap()
            else {
                panic!("expected handshake rejection")
            };
            assert_eq!(code, Some(deskpane_protocol::ErrorCode::InvalidMessage));
            assert_eq!(
                reason,
                if mode == "initial" {
                    deskpane_i18n::remote_app_hello_rejected()
                } else {
                    text
                }
            );
            assert!(events.recv().await.is_err());
            assert!(manager.list_remote_app_sessions().is_empty());
            continue;
        }
        let welcome = Welcome {
            session_id: "test".into(),
            host_id: "host".into(),
            host_name: "Host".into(),
            route_ticket: None,
            selected_display: None,
            displays: vec![],
            clipboard_enabled: false,
            control_enabled: true,
            heartbeat_interval_ms: 1000,
            heartbeat_timeout_ms: 5000,
            terminal: None,
            file_transfer: None,
            app_catalog: None,
            capabilities: Capabilities {
                keyboard: true,
                mouse_absolute: true,
                remote_apps: !legacy,
                ..Default::default()
            },
            remote_app: (!legacy).then(|| {
                Box::new(RemoteAppWelcome {
                    session_id: "test".into(),
                    stream_id: 77,
                    window: target.info.clone(),
                    audio_isolation: target.audio_isolation.clone(),
                    disabled_features: vec![],
                    read_only: false,
                })
            }),
            physical_interfaces: None,
        };
        write_message(
            &mut to_client,
            &WireMessage::v1(MessageBody::Welcome(welcome)),
        )
        .await
        .unwrap();
        if !legacy {
            assert_eq!(wait_ready(&events).await.stream_id, 77);
            app.focus(false).unwrap();
            loop {
                match read_message(&mut from_client).await.unwrap().unwrap().body {
                    MessageBody::Ping(_) => continue,
                    MessageBody::RemoteAppFocus(focus) => {
                        assert_eq!(focus.stream_id, 77);
                        assert!(!focus.restore);
                        break;
                    }
                    other => panic!("unexpected command {other:?}"),
                }
            }
            if mode == "quit" {
                use deskpane_protocol::RemoteAppQuitResult;
                let reply = |closed| {
                    WireMessage::v1(MessageBody::RemoteAppQuitResult(RemoteAppQuitResult {
                        stream_id: 77,
                        accepted: true,
                        closed,
                        reason: None,
                    }))
                };
                // Only the requesting task uses the paused clock. The session
                // reader and writer run on the shared transport runtime.
                tokio::time::pause();
                let first = app.request_quit_wait(true);
                tokio::pin!(first);
                tokio::select! {
                    biased;
                    result = &mut first => panic!("early quit result: {result:?}"),
                    _ = std::future::ready(()) => {}
                }
                assert!(matches!(
                    app.request_quit(true),
                    Err(RemoteAppError::QuitPending)
                ));
                assert!(matches!(
                    app.request_quit_wait(true).await,
                    Err(RemoteAppError::QuitPending)
                ));
                tokio::time::advance(Duration::from_secs(6)).await;
                assert!(matches!(first.await, Err(RemoteAppError::Transport(_))));
                tokio::time::resume();
                // There is no request ID. Until the delayed reply is drained,
                // neither the UI nor the API may issue another Quit.
                assert!(matches!(
                    app.request_quit(true),
                    Err(RemoteAppError::QuitPending)
                ));
                assert!(matches!(
                    app.request_quit_wait(true).await,
                    Err(RemoteAppError::QuitPending)
                ));
                expect_quit(&mut from_client).await;
                write_message(&mut to_client, &reply(false)).await.unwrap();
                assert!(
                    matches!(events.recv().await.unwrap(), RemoteAppSessionEvent::QuitResult(result) if !result.closed)
                );

                // Two confirmed UI calls still issue just one command.
                app.request_quit(true).unwrap();
                assert!(matches!(
                    app.request_quit(true),
                    Err(RemoteAppError::QuitPending)
                ));
                assert!(matches!(
                    app.request_quit_wait(true).await,
                    Err(RemoteAppError::QuitPending)
                ));
                expect_quit(&mut from_client).await;
                write_message(&mut to_client, &reply(false)).await.unwrap();
                assert!(
                    matches!(events.recv().await.unwrap(), RemoteAppSessionEvent::QuitResult(result) if !result.closed)
                );

                let retry = app.clone();
                let pending = tokio::spawn(async move { retry.request_quit_wait(true).await });
                expect_quit(&mut from_client).await;
                assert!(matches!(
                    app.request_quit_wait(true).await,
                    Err(RemoteAppError::QuitPending)
                ));
                assert!(!pending.is_finished());
                write_message(&mut to_client, &reply(true)).await.unwrap();
                assert!(pending.await.unwrap().unwrap().closed);
                assert!(
                    matches!(events.recv().await.unwrap(), RemoteAppSessionEvent::QuitResult(result) if result.closed)
                );
            }
            if mode == "stalled_ui" {
                // Leave the event receiver entirely idle, including through
                // fatal shutdown. An older Host may report Running without
                // tagging the epoch, then report active focus with no reason.
                let running: WireMessage = serde_json::from_str(
                    r#"{"version":1,"type":"video_stream_status","payload":{"stream_id":77,"state":"running","width":320,"height":180}}"#
                ).unwrap();
                write_message(&mut to_client, &running).await.unwrap();
                timeout(Duration::from_secs(4), async {
                    for i in 1..=256 {
                        let mut window = target.info.clone();
                        window.x = i;
                        let update = deskpane_protocol::RemoteAppStateUpdate {
                            stream_id: 77,
                            state: deskpane_protocol::RemoteAppLifecycleState::Active,
                            window: Some(window),
                            audio_isolation: target.audio_isolation.clone(),
                            read_only: false,
                            focused: true,
                            reason: None,
                        };
                        write_message(
                            &mut to_client,
                            &WireMessage::v1(MessageBody::RemoteAppState(update)),
                        )
                        .await
                        .unwrap();
                    }
                    while app.summary().window.x != 256 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert_eq!(
                        app.summary().status_reason.as_deref(),
                        Some(deskpane_i18n::remote_app_epoch_required())
                    );
                    assert!(!app.video_running());
                    app.focus(true).unwrap();
                    let mut focused = false;
                    loop {
                        match read_message(&mut from_client).await.unwrap().unwrap().body {
                            MessageBody::RemoteAppFocus(f) => focused = f.restore,
                            MessageBody::Ping(_) if focused => break,
                            MessageBody::Ping(_) => {}
                            other => panic!("unexpected message {other:?}"),
                        }
                    }
                    write_message(
                        &mut to_client,
                        &WireMessage::v1(MessageBody::Error(deskpane_protocol::ErrorMessage {
                            code: deskpane_protocol::ErrorCode::Unauthorized,
                            message: "deskpane:revoked".into(),
                            fatal: true,
                        })),
                    )
                    .await
                    .unwrap();
                    while manager.get_session(app.session_id()).is_some() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("an idle UI must not block the socket reader");
                let mut count = 0;
                let mut latest = 0;
                loop {
                    count += 1;
                    match events.recv().await.unwrap() {
                        RemoteAppSessionEvent::StateUpdated(state) => latest = state.window.x,
                        RemoteAppSessionEvent::Disconnected { code, .. } => {
                            assert_eq!(code, Some(deskpane_protocol::ErrorCode::Unauthorized));
                            break;
                        }
                        _ => {}
                    }
                }
                assert_eq!(
                    script.1.lock().unwrap().as_slice(),
                    ["watch", "verified", "deskpane:revoked"]
                );
                assert_eq!(latest, 256);
                assert!(count <= 65);
                assert!(events.recv().await.is_err());
                continue;
            }
            // Fail only writes. The read half remains open throughout teardown.
            drop(from_client);
            app.focus(false).unwrap();
        } else {
            assert!(matches!(
                events.recv().await.unwrap(),
                RemoteAppSessionEvent::Connecting
            ));
            assert!(matches!(
                events.recv().await.unwrap(),
                RemoteAppSessionEvent::Disconnected {
                    code: Some(deskpane_protocol::ErrorCode::RemoteAppUnavailable),
                    ..
                }
            ));
            assert!(events.recv().await.is_err());
            assert!(!app.is_connected());
            continue;
        }
        expect_one_disconnect(&events).await;
        assert_eq!(
            script.1.lock().unwrap().as_slice(),
            ["watch", "verified", "recheck"]
        );
        assert!(manager.get_session(app.session_id()).is_none());
    }
}

#[cfg(target_os = "macos")]
#[path = "support/exchange.rs"]
mod exchange;

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn two_iroh_windows_decode_reassigned_video_and_only_isolated_process_audio() {
    use deskpane_gpui::transport::{DeskPaneTransport, IrohTransport};
    use deskpane_host::audio_stream::{AudioStreamProducerHandle, AudioStreamProvider};
    use deskpane_host::iroh_server::IrohServer;
    use deskpane_host::video_stream::{VideoSink, VideoStreamProducerHandle, VideoStreamProvider};
    use deskpane_media_win::{
        AudioCaptureConfig, AudioPipelineEvent, EncodedVideoFrame, EncoderTier, OpusAudioEncoder,
        OpusEncoderConfig, StreamPipelineConfig, StreamPipelineEvent,
    };
    use deskpane_protocol::{
        AudioCaptureMode, AudioCodec, AudioStreamState, CaptureTarget, RemoteAppAudioIsolation,
        RemoteAppLifecycleState, VideoCodec,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::time::sleep;

    use deskpane_gpui::transport::{
        BoxFuture, BoxedHostStream, ConnectedTransport, TransportError, TransportTarget,
    };
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    struct StalledWrites {
        stream: BoxedHostStream,
        stall: Arc<AtomicBool>,
    }
    impl AsyncRead for StalledWrites {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for StalledWrites {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.stall.load(Ordering::Acquire) {
                return Poll::Pending;
            }
            Pin::new(&mut self.stream).poll_write(cx, bytes)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }
    const REOPEN_AFTER: u16 = 64;
    // Forward control frames in order. Pause only the Host-to-client half
    // of B at a real loss of focus, while B can still send input.
    #[derive(Default)]
    struct Lag {
        packet_arrived: tokio::sync::Notify,
        allow_running: tokio::sync::Notify,
        armed: AtomicBool,
        held: tokio::sync::Notify,
        release: tokio::sync::Notify,
        resume: tokio::sync::Notify,
        keys: std::sync::Mutex<Vec<(KeyCode, bool)>>,
    }

    impl Lag {
        fn relay(self: Arc<Self>, stream: BoxedHostStream, conn: deskpane_iroh::Connection) -> BoxedHostStream {
            use deskpane_protocol::{MessageBody, read_message, write_message};
            let (client, proxy) = tokio::io::duplex(65536);
            let (mut from_host, mut to_host) = tokio::io::split(stream);
            let (mut from_client, mut to_client) = tokio::io::split(proxy);
            let replies = self.clone();
            tokio::spawn(async move {
                let mut wait_for_return = false;
                while let Ok(Some(mut msg)) = read_message(&mut from_host).await {
                    if let MessageBody::AudioStreamStatus(st) = &mut msg.body
                        && st.state == AudioStreamState::Running
                    {
                        // Emulate a legacy peer on B. The only datagram on
                        // this connection is process audio (video uses uni streams).
                        let first = st.first_seq.take().unwrap();
                        if first == 1 {
                            let mut poll = tokio::time::interval(Duration::from_millis(1));
                            while conn.stats().frame_rx.datagram == 0 {
                                poll.tick().await;
                            }
                            replies.packet_arrived.notify_one();
                            replies.allow_running.notified().await;
                        } else {
                            assert_eq!(first, REOPEN_AFTER + 1);
                        }
                    }
                    if matches!(&msg.body, MessageBody::RemoteAppState(state) if !state.focused)
                        && replies.armed.swap(false, Ordering::AcqRel)
                    {
                        replies.held.notify_one();
                        replies.release.notified().await;
                        wait_for_return = true;
                    } else if wait_for_return
                        && matches!(&msg.body,
                        MessageBody::RemoteAppState(state) if state.focused)
                    {
                        replies.resume.notified().await;
                        wait_for_return = false;
                    }
                    if write_message(&mut to_client, &msg).await.is_err() {
                        break;
                    }
                }
            });
            tokio::spawn(async move {
                while let Ok(Some(msg)) = read_message(&mut from_client).await {
                    if let MessageBody::InputEvent(input) = &msg.body
                        && let InputEvent::Key { key, pressed, .. } = &input.event
                    {
                        self.keys.lock().unwrap().push((*key, *pressed));
                    }
                    if write_message(&mut to_host, &msg).await.is_err() {
                        break;
                    }
                }
            });
            Box::new(client)
        }
    }
    struct Link(Arc<DeskPaneTransport>, Arc<AtomicBool>, Option<Arc<Lag>>);
    impl HostTransport for Link {
        fn name(&self) -> &'static str {
            "test-link"
        }
        fn connect<'a>(
            &'a self,
            target: &'a TransportTarget,
        ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
            Box::pin(async move {
                let mut connection = self.0.connect(target).await?;
                if let Some(lag) = &self.2 {
                    connection.stream = lag.clone().relay(
                        connection.stream, connection.iroh_connection.clone().unwrap(),
                    );
                }
                connection.stream = Box::new(StalledWrites {
                    stream: connection.stream,
                    stall: self.1.clone(),
                });
                Ok(connection)
            })
        }
    }

    NativeBridge::isolate_test_process();
    struct Producer(Arc<AtomicBool>);
    impl VideoStreamProducerHandle for Producer {
        fn request_idr(&self) {}
        fn stop(&self) {
            self.0.store(true, Ordering::Release);
        }
    }
    impl AudioStreamProducerHandle for Producer {
        fn stop(&self) {
            self.0.store(true, Ordering::Release);
        }
    }
    #[derive(Default)]
    struct Video {
        pause: Arc<AtomicBool>,
        second: std::sync::Mutex<Option<Arc<VideoSink>>>,
    }
    impl VideoStreamProvider for Video {
        fn start_stream(
            &self,
            cfg: StreamPipelineConfig,
            sink: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
            let CaptureTarget::Window { pid, .. } = cfg.target else {
                panic!("desktop fallback")
            };
            let width = if pid == 4100 { 640 } else { 800 };
            let sink = Arc::new(sink);
            if width == 800 {
                *self.second.lock().unwrap() = Some(sink.clone());
            }
            let pause = self.pause.clone();
            let codec = VideoCodec::H264;
            let bytes = NativeBridge::encode_synthetic_annex_b_for_test(codec, width, 360).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let producer = Producer(stop.clone());
            tokio::spawn(async move {
                sink.push(StreamPipelineEvent::Started {
                    cursor_mode: cfg.cursor_mode,
                    stream_id: cfg.stream_id,
                    codec,
                    tier: EncoderTier::Nvenc,
                    width,
                    height: 360,
                    fps: 20,
                });
                let mut seq = 0;
                while !stop.load(Ordering::Acquire) {
                    sleep(Duration::from_millis(50)).await;
                    if width == 800 && pause.load(Ordering::Acquire) {
                        continue;
                    }
                    let Some(generation) = sink.window_capture_generation() else {
                        continue;
                    };
                    seq += 1;
                    if !sink.push(StreamPipelineEvent::CapturedFrame(
                        EncodedVideoFrame {
                            recovery: Default::default(),
                            codec,
                            is_idr: true,
                            capture_ts_us: seq * 50_000,
                            width,
                            height: 360,
                            annex_b: bytes.clone(),
                        },
                        generation,
                    )) {
                        break;
                    }
                }
            });
            Ok(Box::new(producer))
        }
    }
    #[derive(Default)]
    struct Audio {
        continue_a: Arc<tokio::sync::Notify>,
        continue_b: Arc<tokio::sync::Notify>,
        last_a: Arc<std::sync::Mutex<Vec<u8>>>,
        starts_a: std::sync::atomic::AtomicUsize,
        fail_a: AtomicBool,
    }
    impl AudioStreamProvider for Audio {
        fn start_stream(
            &self,
            cfg: AudioCaptureConfig,
            tx: tokio::sync::mpsc::Sender<AudioPipelineEvent>,
        ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
            let AudioCaptureMode::ProcessLoopback { pid } = cfg.capture_mode else {
                panic!("system mix requested")
            };
            assert!(matches!(pid, 4100 | 4200));
            let mut pause = if pid == 4100 {
                let previous = self.starts_a.fetch_add(1, Ordering::AcqRel);
                if self.fail_a.load(Ordering::Acquire) {
                    return Err("synthetic process capture failure".into());
                }
                (previous > 0).then(|| self.continue_a.clone())
            } else {
                Some(self.continue_b.clone())
            };
            let continue_b = self.continue_b.clone();
            let last_a = self.last_a.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let producer = Producer(stop.clone());
            tokio::spawn(async move {
                let mut encoder = OpusAudioEncoder::new(OpusEncoderConfig {
                    stream_id: cfg.stream_id,
                    sample_rate: cfg.sample_rate,
                    channels: cfg.channels,
                    frame_duration_ms: cfg.frame_duration_ms,
                    bitrate_bps: cfg.bitrate_bps,
                })
                .unwrap();
                let started = || AudioPipelineEvent::Started {
                    stream_id: cfg.stream_id,
                    codec: AudioCodec::Opus,
                    sample_rate: cfg.sample_rate,
                    channels: cfg.channels,
                    frame_duration_ms: cfg.frame_duration_ms,
                    bitrate_bps: cfg.bitrate_bps,
                    device_name: "Synthetic process".into(),
                    generation: 0,
                };
                tx.send(started()).await.unwrap();
                let mut sent = 0u32;
                let mut frames = Vec::new();
                let mut timestamp = 0;
                while !stop.load(Ordering::Acquire) {
                    sleep(Duration::from_millis(5)).await;
                    timestamp += 5_000;
                    encoder
                        .push_interleaved_pcm(&[0.0; 480], timestamp, &mut frames)
                        .unwrap();
                    for frame in frames.drain(..) {
                        if pid == 4100 {
                            *last_a.lock().unwrap() = frame.payload.clone();
                        }
                        if tx.send(AudioPipelineEvent::Frame(frame)).await.is_err() {
                            return;
                        }
                        if let Some(resume) = pause.take() {
                            resume.notified().await;
                            if pid == 4100 && sent == 0 {
                                // Reopen in place. Let Running cross the wire
                                // before releasing a single new notification.
                                tx.send(started()).await.unwrap();
                                resume.notified().await;
                                pause = Some(resume);
                            }
                        }
                        sent += 1;
                        if pid == 4200 && sent == u32::from(REOPEN_AFTER) {
                            // Same sender, same sequence counter, new endpoint.
                            continue_b.notified().await;
                            tx.send(started()).await.unwrap();
                            continue_b.notified().await;
                            pause = Some(continue_b.clone());
                        }
                    }
                }
            });
            Ok(Box::new(producer))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let state = store.load_state().unwrap();
    let apps = Arc::new(MockRemoteAppBackend::with_sample_apps());
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, desktop.clone(), None);
    rt.remote_app_backend = apps.clone();
    let video = Arc::new(Video::default());
    rt.video_stream_provider = Some(video.clone());
    let audio = Arc::new(Audio::default());
    rt.audio_stream_provider = Some(audio.clone());
    let rt = Arc::new(rt);
    let server = IrohServer::start_with_default_port(rt.clone(), 0)
        .await
        .unwrap()
        .unwrap();
    let ticket = timeout(Duration::from_secs(10), async {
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
        dir.path().join("device.key"),
    )));
    let identity = rt.store.load_or_generate_tls("Test").unwrap();
    let tls = start_tls_server("127.0.0.1:0", &identity, rt.clone())
        .await
        .unwrap();
    let code = rt
        .create_code(deskpane_code::Purpose::LongTerm, false)
        .await
        .unwrap();
    let mut record = exchange::pair(
        transport.0.clone(),
        "Mac",
        deskpane_gpui::transport::code::Way::Address {
            host: "127.0.0.1".into(),
            port: tls.local_addr.port(),
        },
        code.to_string(),
    )
    .await;
    tls.shutdown().await;
    record.address = format!("iroh:{ticket}");
    let (bridge, shared, _wake, _events) = NativeBridge::decode_only();
    let manager = Arc::new(RemoteAppManager::with_favorites(
        Arc::new(bridge),
        RemoteAppFavoritesStore::new(dir.path().join("favorites.json")),
    ));
    let (_reserved, _, _) = rt
        .remote_apps
        .register_app(
            "reserved".into(),
            rt.state.lock().await.paired_clients[0].client_id.clone(),
            "reserved".into(),
            Some(1),
        )
        .unwrap();
    let stall_a = Arc::new(AtomicBool::new(false));
    let stall_b = Arc::new(AtomicBool::new(false));
    let lag = Arc::new(Lag::default());
    let (a, rx_a) = manager
        .attach_remote_window(
            record.clone(),
            "mac".into(),
            "Mac".into(),
            "win:00001000:4100:1".into(),
            Arc::new(Link(transport.clone(), stall_a.clone(), None)),
        )
        .unwrap();
    let sa = wait_ready(&rx_a).await;
    assert_ne!(a.stream_id(), sa.stream_id);
    a.focus(false).unwrap();
    timeout(Duration::from_secs(15), async {
        let mut starting = false;
        let mut running = false;
        loop {
            match rx_a.recv().await.unwrap() {
                RemoteAppSessionEvent::AudioStatus(status) => match status.state {
                    AudioStreamState::Starting => starting = true,
                    AudioStreamState::Running => {
                        assert!(starting);
                        running = true;
                    }
                    other => panic!("unexpected audio status {other:?}"),
                },
                RemoteAppSessionEvent::StateUpdated(s) if s.audio_active => {
                    assert!(running);
                    break;
                }
                RemoteAppSessionEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    // Lose A's window briefly. On its return, fail process capture while
    // the Host still reports the PID as isolated.
    let suspend_a = || async {
        let (index, node) = {
            let mut state = apps.state.lock().unwrap();
            let index = state.nodes.iter().position(|n| n.hwnd == sa.window.hwnd).unwrap();
            (index, state.nodes.remove(index))
        };
        timeout(Duration::from_secs(5), async {
            while a.summary().lifecycle != RemoteAppLifecycleState::Unavailable {
                sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        assert!(!a.summary().audio_active && !a.can_retry_audio());
        let delivered = a.summary().audio_packets_delivered;
        apps.state.lock().unwrap().nodes.insert(index, node);
        delivered
    };
    assert_eq!(audio.starts_a.load(Ordering::Acquire), 1);
    audio.fail_a.store(true, Ordering::Release);
    let suspended = suspend_a().await;
    let wait_for_failure = || async {
        timeout(Duration::from_secs(5), async {
            loop {
                match rx_a.recv().await.unwrap() {
                    RemoteAppSessionEvent::AudioStatus(s) if s.state == AudioStreamState::Unsupported => break,
                    RemoteAppSessionEvent::Disconnected { reason, .. } => panic!("{reason}"),
                    _ => {}
                }
            }
        }).await.unwrap();
        assert!(a.can_retry_audio());
        assert_eq!(a.summary().audio_packets_delivered, suspended);
    };
    wait_for_failure().await;
    for title in ["First rename", "Second rename", "Third rename"] {
        apps.state.lock().unwrap().nodes.iter_mut()
            .find(|n| n.hwnd == sa.window.hwnd).unwrap().title = title.into();
        timeout(Duration::from_secs(5), async {
            while a.summary().window.title != title {
                sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(audio.starts_a.load(Ordering::Acquire), 2);
        assert!(a.can_retry_audio());
    }
    a.retry_audio();
    wait_for_failure().await;
    assert_eq!(audio.starts_a.load(Ordering::Acquire), 3);

    // A new loss and recovery must trigger exactly one automatic request
    // and deliver new Opus packets to the native player without user input.
    audio.fail_a.store(false, Ordering::Release);
    assert_eq!(suspend_a().await, suspended);
    timeout(Duration::from_secs(10), async {
        let first = loop {
            if let RemoteAppSessionEvent::AudioStatus(st) = rx_a.recv().await.unwrap()
                && st.state == AudioStreamState::Running
            {
                break st.first_seq.unwrap();
            }
        };
        while !matches!(rx_a.recv().await.unwrap(), RemoteAppSessionEvent::StateUpdated(s)
            if s.audio_active && s.audio_packets_delivered > suspended) {}
        // The recovered producer is held after one packet until the
        // native player has accepted that single notification.
        assert_eq!(a.summary().audio_packets_delivered, suspended + 1);
        audio.continue_a.notify_one();
        loop {
            if let RemoteAppSessionEvent::AudioStatus(st) = rx_a.recv().await.unwrap() {
                assert_eq!(st.state, AudioStreamState::Running);
                assert_eq!(st.first_seq, Some(first.wrapping_add(1)));
                break;
            }
        }
        assert!(a.summary().audio_active);
        audio.continue_a.notify_one();
        let mut poll = tokio::time::interval(Duration::from_millis(5));
        while a.summary().audio_packets_delivered == suspended + 1 {
            poll.tick().await;
        }
        assert_eq!(a.summary().audio_packets_delivered, suspended + 2);
        audio.continue_a.notify_one();
        while a.summary().audio_packets_delivered < suspended + 3 {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert!(a.summary().audio_active && !a.can_retry_audio());
    assert_eq!(audio.starts_a.load(Ordering::Acquire), 4);

    let (b, rx_b) = manager
        .launch_remote_app(
            record.clone(),
            "mac".into(),
            "Mac".into(),
            "app:calculator".into(),
            Arc::new(Link(transport.clone(), stall_b.clone(), Some(lag.clone()))),
        )
        .unwrap();
    let sb = wait_ready(&rx_b).await;
    assert_ne!(sa.stream_id, sb.stream_id);
    assert!(matches!(
        sb.audio_isolation,
        RemoteAppAudioIsolation::Available { pid: 4200 }
    ));
    // Only one packet can cross the loopback link before the reliable
    // Running status. No second packet can wake the player afterwards.
    timeout(Duration::from_secs(5), lag.packet_arrived.notified()).await.unwrap();
    assert_eq!(b.summary().audio_packets_delivered, 0);
    assert!(!b.summary().audio_active);
    lag.allow_running.notify_one();
    // Wait for real packet delivery into both native players before
    // invalidating A. A Running status alone is insufficient.
    timeout(Duration::from_secs(10), async {
        while !a.summary().audio_active || !b.summary().audio_active {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let before_b = b.summary().audio_packets_delivered;
    assert_eq!(before_b, 1);
    // Consume the initial legacy Running, then reopen the endpoint only
    // after its last packet reached the player. Hold packet 65 until the
    // repeated Running is processed, and packet 66 until 65 is accepted.
    timeout(Duration::from_secs(8), async {
        while !matches!(rx_b.recv().await.unwrap(), RemoteAppSessionEvent::AudioStatus(st)
            if st.state == AudioStreamState::Running && st.first_seq.is_none()) {}
        audio.continue_b.notify_one();
        let mut poll = tokio::time::interval(Duration::from_millis(5));
        while b.summary().audio_packets_delivered < u64::from(REOPEN_AFTER) {
            poll.tick().await;
        }
        audio.continue_b.notify_one();
        loop {
            if let RemoteAppSessionEvent::AudioStatus(st) = rx_b.recv().await.unwrap() {
                assert_eq!((st.state, st.first_seq), (AudioStreamState::Running, None));
                break;
            }
        }
        assert!(b.summary().audio_active, "same-format reopen must preserve playback");
        audio.continue_b.notify_one();
        while b.summary().audio_packets_delivered == u64::from(REOPEN_AFTER) {
            poll.tick().await;
        }
        assert_eq!(b.summary().audio_packets_delivered, u64::from(REOPEN_AFTER) + 1);
        assert!(b.summary().audio_active);
        audio.continue_b.notify_one();
    }).await.expect("the first packet after an in-place reopen must reach the player");
    assert!(a.summary().audio_packets_delivered > 0);
    let old_packet = audio.last_a.lock().unwrap().clone();
    assert!(!old_packet.is_empty());
    let mut sibling = apps
        .state
        .lock()
        .unwrap()
        .nodes
        .iter()
        .find(|n| n.pid == 4100)
        .unwrap()
        .clone();
    sibling.hwnd = 0x1111;
    sibling.root_owner_hwnd = 0x1111;
    apps.add_window(sibling, Some("app:notepad".into()));
    let stopped_at = timeout(Duration::from_secs(5), async {
        let mut stopped = None;
        loop {
            match rx_a.recv().await.unwrap() {
                RemoteAppSessionEvent::AudioStatus(status)
                    if status.state == AudioStreamState::Unsupported =>
                {
                    assert_eq!(status.stream_id, sa.stream_id);
                    assert!(!a.summary().audio_active);
                    stopped = Some(a.summary().audio_packets_delivered);
                    assert_eq!(
                        a.bridge().push_stream_audio_packet(
                            false,
                            a.stream_id(),
                            1,
                            5_000,
                            &old_packet,
                        ),
                        Err(-2),
                        "retired native player must reject late audio"
                    );
                }
                RemoteAppSessionEvent::StateUpdated(st)
                    if matches!(
                        st.audio_isolation,
                        RemoteAppAudioIsolation::Unavailable { .. }
                    ) =>
                {
                    assert!(!st.audio_active);
                    break stopped.expect("Host must send Unsupported before the window update");
                }
                RemoteAppSessionEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    let after_b = b.summary().audio_packets_delivered;
    timeout(Duration::from_secs(5), async {
        while b.summary().audio_packets_delivered < after_b + 3 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(b.summary().audio_active);
    assert_eq!(a.summary().audio_packets_delivered, stopped_at);
    assert_eq!(
        a.bridge()
            .push_stream_audio_packet(false, a.stream_id(), 2, 10_000, &old_packet,),
        Err(-2)
    );
    let frame = |session: &deskpane_gpui::remote_app::RemoteAppSessionSummary| {
        manager
            .capture_window_frame(&session.session_id, &session.window.window_id)
            .ok()
    };
    timeout(Duration::from_secs(15), async {
        while frame(&sa).is_none() || frame(&sb).is_none() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(frame(&sa).unwrap().width, 640);
    assert_eq!(frame(&sb).unwrap().width, 800);
    use deskpane_host::desktop::mock::RecordedInput;
    let held = deskpane_gpui::remote_app::AppModifiers {
        shift: true,
        ..Default::default()
    };
    let initial = (frame(&sb).unwrap().sequence >> 16) as u32;
    let key_input = |key, pressed| RecordedInput::Key {
        key,
        pressed,
        repeat: false,
    };
    let keyboard = &desktop;
    let wait_for_keys = |count| async move {
        timeout(Duration::from_secs(4), async {
            while keyboard.recorded_inputs().len() < count {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    };
    let down = key_input(KeyCode::ShiftLeft, true);
    let up = key_input(KeyCode::ShiftLeft, false);
    b.send_modified_input(initial, Some(held), []).unwrap();
    wait_for_keys(1).await;
    assert_eq!(desktop.recorded_inputs(), [down.clone()]);
    // Welcome has no focus flag. Force the first positive confirmation
    // after the Host has already accepted Shift, without changing size.
    assert!(!b.summary().focused);
    b.move_window(sb.window.x + 1, sb.window.y).unwrap();
    timeout(Duration::from_secs(4), async {
        while !b.summary().focused || b.summary().window.x != sb.window.x + 1 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let release_then_a = || async {
        b.send_modified_input(initial, Some(Default::default()), [])
            .unwrap();
        b.send_key(KeyCode::KeyA, true, false).unwrap();
        b.send_key(KeyCode::KeyA, false, false).unwrap();
        timeout(Duration::from_secs(4), async {
            while !matches!(
                desktop.recorded_inputs().last(),
                Some(RecordedInput::Key {
                    key: KeyCode::KeyA,
                    pressed: false,
                    ..
                })
            ) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            desktop.recorded_inputs(),
            [
                down.clone(),
                up.clone(),
                key_input(KeyCode::KeyA, true),
                key_input(KeyCode::KeyA, false),
            ]
        );
        desktop.clear_recorded_inputs();
    };
    release_then_a().await;

    // The old loss is still in flight when the Host regains focus and
    // accepts a new Shift. Release it between the ordered false and true updates,
    // then repeat with the release after both updates.
    for between in [true, false] {
        let sibling_frame = frame(&sa).unwrap().sequence;
        lag.keys.lock().unwrap().clear();
        lag.armed.store(true, Ordering::Release);
        apps.state.lock().unwrap().foreground_hwnd = sa.window.hwnd;
        timeout(Duration::from_secs(4), lag.held.notified())
            .await
            .unwrap();
        assert!(b.summary().focused);
        b.focus(false).unwrap();
        timeout(Duration::from_secs(4), async {
            while apps.state.lock().unwrap().foreground_hwnd != sb.window.hwnd {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        b.send_modified_input(initial, Some(held), []).unwrap();
        wait_for_keys(1).await;
        assert_eq!(desktop.recorded_inputs(), [down.clone()]);
        lag.release.notify_one();
        timeout(Duration::from_secs(4), async {
            while b.summary().focused {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if between {
            release_then_a().await;
        }
        lag.resume.notify_one();
        timeout(Duration::from_secs(4), async {
            while !b.summary().focused || !frame(&sa).is_some_and(|f| f.sequence > sibling_frame) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if !between {
            release_then_a().await;
        }
        assert_eq!(
            *lag.keys.lock().unwrap(),
            [
                (KeyCode::ShiftLeft, true),
                (KeyCode::ShiftLeft, false),
                (KeyCode::KeyA, true),
                (KeyCode::KeyA, false),
            ]
        );
    }
    // Actual loss of foreground releases Shift on the Host. The same
    // physical hold must be sent again after focus returns, in this epoch.
    b.send_modified_input(initial, Some(held), []).unwrap();
    wait_for_keys(1).await;
    assert_eq!(desktop.recorded_inputs(), [down.clone()]);
    apps.state.lock().unwrap().foreground_hwnd = sa.window.hwnd;
    timeout(Duration::from_secs(4), async {
        while b.summary().focused {
            sleep(Duration::from_millis(10)).await;
        }
        b.focus(false).unwrap();
        while !b.summary().focused {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    b.send_modified_input(initial, Some(held), []).unwrap();
    b.set_control_active(true, "already active");
    b.send_modified_input(initial, Some(Default::default()), [])
        .unwrap();
    wait_for_keys(4).await;
    assert_eq!(
        desktop.recorded_inputs(),
        [down.clone(), up.clone(), down.clone(), up]
    );
    desktop.clear_recorded_inputs();
    apps.state
        .lock()
        .unwrap()
        .nodes
        .iter_mut()
        .find(|w| w.pid == sb.window.pid)
        .unwrap()
        .is_minimized = true;
    timeout(Duration::from_secs(5), async {
        while b.summary().lifecycle != RemoteAppLifecycleState::Minimized {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(frame(&sb).is_none());
    b.focus(true).unwrap();
    timeout(Duration::from_secs(10), async {
        while frame(&sb).is_none() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let before = (frame(&sb).unwrap().sequence >> 16) as u32;
    b.send_modified_input(before, Some(held), []).unwrap();
    wait_for_keys(1).await;
    assert_eq!(desktop.recorded_inputs(), [down]);
    // Hold a real decoded frame across an error and same-size restart.
    // Simulate a callback completing after Running but before the new
    // decoded image is made available to the view.
    let slot = shared.slot_for(b.stream_id());
    let old = slot.lock().pending.pop_back().unwrap();
    let sink = video.second.lock().unwrap().clone().unwrap();
    video.pause.store(true, Ordering::Release);
    assert!(sink.push(StreamPipelineEvent::WindowUnavailable {
        stream_id: sb.stream_id,
        reason: "deskpane:app_window_protected".into(),
    }));
    // A single-window WindowUnavailable is reported as Error (preserving
    // the reason), not as the secure desktop.
    timeout(Duration::from_secs(5), async {
        loop {
            if matches!(rx_b.recv().await.unwrap(), RemoteAppSessionEvent::VideoStatus(s)
                if s.state == deskpane_protocol::VideoStreamState::Error
                    && s.reason.as_deref() == Some("deskpane:app_window_protected"))
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(frame(&sb).is_none());
    let gesture = || {
        [
            InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ]
    };
    let epoch = (old.sequence >> 16) as u32;
    assert!(matches!(
        desktop.recorded_inputs().last(),
        Some(RecordedInput::Key {
            key: KeyCode::ShiftLeft,
            pressed: false,
            ..
        })
    ));
    desktop.clear_recorded_inputs();
    assert!(b.send_frame_input(epoch, gesture()).is_err());
    assert!(sink.push(StreamPipelineEvent::Started {
        cursor_mode: deskpane_protocol::StreamCursorMode::RemoteOnly,
        stream_id: sb.stream_id,
        codec: VideoCodec::H264,
        tier: EncoderTier::Nvenc,
        width: 800,
        height: 360,
        fps: 20,
    }));
    video.pause.store(false, Ordering::Release);
    timeout(Duration::from_secs(10), async {
        while !frame(&sb).is_some_and(|f| (f.sequence >> 16) as u32 != epoch) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    video.pause.store(true, Ordering::Release);
    // Drain the synthetic producer before controlling callback order.
    sleep(Duration::from_millis(150)).await;
    let current = {
        let mut frames = slot.lock();
        let current = frames.pending.pop_back().unwrap();
        frames.pending.clear();
        frames.pending.push_back(old);
        current
    };
    assert!(frame(&sb).is_none());
    assert!(!b.video_running());
    assert!(b.send_key(KeyCode::KeyC, true, false).is_err());
    let fresh_epoch = (current.sequence >> 16) as u32;
    slot.lock().pending.push_back(current);
    assert!(b.video_running());
    // The old frame was validated before the restart. Its coordinates
    // cannot be relabeled with the replacement epoch on enqueue.
    assert!(b.send_frame_input(epoch, gesture()).is_err());
    // The Host released Shift while capture was unavailable. GPUI never
    // received a physical modifier change. Resume with exactly Shift + A.
    let key = |pressed| InputEvent::Key {
        key: KeyCode::KeyA,
        pressed,
        repeat: false,
    };
    b.send_modified_input(fresh_epoch, Some(held), [key(true)])
        .unwrap();
    b.send_modified_input(fresh_epoch, Some(held), [key(false)])
        .unwrap();
    b.send_modified_input(fresh_epoch, Some(Default::default()), [])
        .unwrap();
    timeout(Duration::from_secs(4), async {
        while desktop.recorded_inputs().len() < 4 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        desktop.recorded_inputs().as_slice(),
        [
            RecordedInput::Key {
                key: KeyCode::ShiftLeft,
                pressed: true,
                ..
            },
            RecordedInput::Key {
                key: KeyCode::KeyA,
                pressed: true,
                ..
            },
            RecordedInput::Key {
                key: KeyCode::KeyA,
                pressed: false,
                ..
            },
            RecordedInput::Key {
                key: KeyCode::ShiftLeft,
                pressed: false,
                ..
            },
        ]
    ));
    desktop.clear_recorded_inputs();
    assert!(b.send_frame_input(fresh_epoch, gesture()).is_ok());
    b.send_frame_input(
        fresh_epoch,
        [InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        }],
    )
    .unwrap();
    timeout(Duration::from_secs(4), async {
        while !matches!(
            desktop.recorded_inputs().last(),
            Some(RecordedInput::MouseButton { pressed: false, .. })
        ) {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        desktop.recorded_inputs().as_slice(),
        [
            RecordedInput::MouseMove(_),
            RecordedInput::MouseMove(_),
            RecordedInput::MouseButton { pressed: true, .. },
            RecordedInput::MouseButton { pressed: false, .. },
        ]
    ));
    video.pause.store(false, Ordering::Release);
    let previous = frame(&sb).unwrap().sequence;
    // A's UI stopped reading after audio started. Deliver more than the
    // former queue capacity while B continues receiving decoded pictures.
    timeout(Duration::from_secs(6), async {
        for batch in 0..8 {
            for i in 0..32 {
                a.move_window(300 + batch * 32 + i, 90).unwrap();
            }
            while a.summary().window.x != 331 + batch * 32 {
                sleep(Duration::from_millis(10)).await;
            }
        }
        while !frame(&sb).is_some_and(|f| f.sequence > previous) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let previous = frame(&sb).unwrap().sequence;
    stall_a.store(true, Ordering::Release);
    a.focus(false).unwrap();
    let began = std::time::Instant::now();
    timeout(Duration::from_secs(5), async {
        while manager.get_session(a.session_id()).is_some() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        expect_one_disconnect(&rx_a).await,
        deskpane_i18n::remote_app_write_timeout()
    );
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(!a.is_connected());
    assert!(shared.slot_for(a.stream_id()).lock().pending.is_empty());
    timeout(Duration::from_secs(5), async {
        while !frame(&sb).is_some_and(|f| f.sequence > previous) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Reattach to A. A local backlog on B must not close either remote
    // application, and A's new connection must keep decoding.
    stall_a.store(false, Ordering::Release);
    let (again, rx_again) = manager
        .attach_remote_window(
            record,
            "mac".into(),
            "Mac".into(),
            sa.window.window_id.clone(),
            Arc::new(Link(transport, stall_a, None)),
        )
        .unwrap();
    let restored = wait_ready(&rx_again).await;
    assert!(!restored.audio_active);
    assert!(matches!(
        restored.audio_isolation,
        RemoteAppAudioIsolation::Unavailable { .. }
    ));
    // Welcome did not negotiate process audio. Later isolation alone
    // cannot grant it, even if a user requests a retry.
    apps.state.lock().unwrap().nodes.retain(|node| node.hwnd != 0x1111);
    timeout(Duration::from_secs(5), async {
        while !matches!(again.summary().audio_isolation, RemoteAppAudioIsolation::Available { pid: 4100 }) {
            sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert!(!again.can_retry_audio());
    again.retry_audio();
    let before = timeout(Duration::from_secs(8), async {
        loop {
            if let Some(f) = frame(&restored) {
                break f.sequence;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // A burst cannot grow unbounded behind a stalled writer.
    stall_b.store(true, Ordering::Release);
    let accepted = (0..4096)
        .take_while(|_| b.send_mouse_move(0.5, 0.5).is_ok())
        .count();
    assert!(accepted > 0 && accepted <= 129);
    assert_eq!(
        expect_one_disconnect(&rx_b).await,
        deskpane_i18n::remote_app_input_backlog()
    );
    assert!(apps.inspect_window(&sb.window.window_id).is_some());
    assert!(apps.inspect_window(&sa.window.window_id).is_some());
    assert!(apps.state.lock().unwrap().quit_requests.is_empty());
    timeout(Duration::from_secs(5), async {
        while !frame(&restored).is_some_and(|f| f.sequence > before) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(audio.starts_a.load(Ordering::Acquire), 4);
    assert_eq!(again.summary().audio_packets_delivered, 0);
    again.disconnect();
    assert_eq!(
        expect_one_disconnect(&rx_again).await,
        deskpane_i18n::disconnected()
    );
    server.shutdown().await;
}
