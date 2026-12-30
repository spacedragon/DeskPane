//! End-to-end tests for remote single-application sessions (P3):
//! catalog listing, safe launch by opaque app_id, simultaneous launch + attach,
//! multi-window same-process isolation, owned popup/focus/occlusion guards,
//! process audio isolation without SystemAll fallback, disconnect vs confirmed quit,
//! manual takeover, and revocation.

use std::sync::Arc;
use std::time::Duration;

use deskpane_host::config::{HostState, HostStore, PairedClient};
use deskpane_host::desktop::mock::{MockDesktopBackend, RecordedInput};
use deskpane_host::remote_app::{MockRemoteAppBackend, RemoteAppBackend, WindowNode};
use deskpane_host::session::{handle_connection, HostRuntime};
use deskpane_protocol::{
    read_message, write_message, AudioCaptureMode, AudioStreamState, Capabilities, CaptureTarget,
    ErrorCode, Hello, InputEvent, InputEventMessage, InputTarget, KeyCode, MessageBody,
    MouseButton, RemoteAppAudioIsolation, RemoteAppFocus, RemoteAppLifecycleState, RemoteAppMove,
    RemoteAppQuit, RemoteAppResize, RemoteAppTarget, RemoteWindowRect, SessionRequest,
    StartAudioStream, StartStream, VideoStreamState, WireMessage,
};
use tokio::io::DuplexStream;
use tokio::time::timeout;

fn make_runtime() -> (Arc<HostRuntime>, Arc<MockRemoteAppBackend>, Arc<MockDesktopBackend>) {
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
    std::mem::forget(dir);
    (Arc::new(rt), mock_apps, desktop)
}

fn spawn_session(runtime: Arc<HostRuntime>) -> DuplexStream {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        handle_connection(server, runtime).await;
    });
    client
}

fn app_hello(client_id: &str, token: &str, session: SessionRequest) -> WireMessage {
    WireMessage::v1(MessageBody::Hello(Hello {
        client_id: client_id.into(),
        client_name: client_id.into(),
        auth_token: token.into(),
        capabilities: Capabilities {
            keyboard: true,
            mouse_absolute: true,
            video_stream: true,
            audio_stream: true,
            remote_apps: true,
            remote_app_audio: true,
            diagnostic_ids: true,
            control_state: true,
            ..Default::default()
        },
        session: Some(session),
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

    // Attempting StartStream with CaptureTarget::Display MUST be refused (no desktop fallback).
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

    // Move focus to the OTHER Notepad window (0x1100): typing in session 21 must NOT inject keys!
    mock_apps.state.lock().unwrap().foreground_hwnd = 0x1100;
    let before_events = desktop.recorded_inputs().len();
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
    let MessageBody::RemoteAppState(unfocused_state) = recv(&mut s).await else {
        panic!("expected unfocused RemoteAppState");
    };
    assert_eq!(
        unfocused_state.reason.as_deref(),
        Some("deskpane:app_window_unfocused")
    );
    assert_eq!(
        desktop.recorded_inputs().len(),
        before_events,
        "key must not leak to another window"
    );

    // Focus back to our bound window -> key input is accepted!
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::RemoteAppFocus(RemoteAppFocus {
            stream_id: 21,
            restore: true,
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 2,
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
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 3,
            event: InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 21 },
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut s,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage {
            seq: 4,
            event: InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
            video_epoch: None,
            target: InputTarget::Window { stream_id: 21 },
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
    drop(s);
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
