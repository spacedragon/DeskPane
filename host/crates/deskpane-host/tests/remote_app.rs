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
    let mut rt = HostRuntime::new(store, state, desktop.clone(), false, None);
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
    let _ = recv(&mut s).await; // RemoteAppState after move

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
            _config: StreamPipelineConfig,
            event_tx: VideoSink,
        ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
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
    let hello = app_hello_struct(
        "mac-a",
        "tok-a",
        SessionRequest::RemoteApp {
            target: RemoteAppTarget::Attach {
                window_id: "win:00001000:4100:1".into(),
            },
            stream_id: Some(28),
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
        cursor_mode: Default::default(),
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
    assert!(new_sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: true,
        capture_ts_us: 16_667,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB],
    })));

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

    // Now emit WindowUnavailable (SecureDesktopProtected) -> held KeyA MUST release & input blocks!
    assert!(new_sink.push(StreamPipelineEvent::WindowUnavailable {
        stream_id: 28,
        reason: "deskpane:app_window_protected".into(),
    }));
    let MessageBody::VideoStreamStatus(prot) = recv(&mut client_stream).await else {
        panic!("expected protected VideoStreamStatus");
    };
    assert_eq!(prot.state, VideoStreamState::SecureDesktopProtected);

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

    assert!(new_sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::Hevc,
        is_idr: true,
        capture_ts_us: 33_334,
        width: 802,
        height: 602,
        annex_b: vec![0, 0, 0, 1, 0x26, 0x01, 0xDD, 0xEE],
    })));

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
    let mut rt = HostRuntime::new(store, state, failing_desktop, false, None);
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

    // 1) Temporarily hide window -> MUST transition to Unavailable (NOT Closed/EOF!).
    mock_apps.state.lock().unwrap().nodes[0].is_visible = false;
    let MessageBody::RemoteAppState(hidden_st) = recv(&mut s).await else {
        panic!("expected Unavailable state for hidden window");
    };
    assert_eq!(hidden_st.state, RemoteAppLifecycleState::Unavailable);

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
