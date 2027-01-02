use std::sync::Arc;
use std::time::Duration;

use deskpane_gpui::bridge::ClipboardText;
use deskpane_gpui::model::clipboard::ClipboardSyncController;
use deskpane_gpui::model::input::{InputSessionController, map_mac_keycode};
use deskpane_gpui::model::link::LinkQuality;
use deskpane_gpui::model::state::{
    ControlState, CursorMode, CursorPresentationState, FullscreenChromeState,
    HostConnectedVideoAction, HostLink, LocalCursorAppearance, LocalSelectAction,
    NETWORK_VIDEO_DEVICE_ID, NetworkSelectAction, NetworkVideoAvailability, ScaleMode,
    SessionCommand, SessionLifecycle, TransportKind, VideoSignal, VideoSourcePreference,
    VideoSourceRouter, resolve_display_selection_on_connect, resolve_network_video_availability,
};
use deskpane_gpui::model::store::{
    ClientPrefsData, ClientPrefsStore, PairedHostRecord, PairingStore, constant_time_fingerprint_eq,
    format_fingerprint_short, normalize_fingerprint,
};
use deskpane_gpui::model::viewport::{
    PointF, SizeF, effective_video_rect, normalized_video_point,
};
use deskpane_gpui::transport::{
    HostClientEvent, HostSessionClient, HostTransport, TlsTcpTransport, TransportError,
    TransportTarget,
};
use deskpane_host::config::{HostState, HostStore};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use deskpane_protocol::{
    ClipboardUpdate, DisplayInfo, InputEvent, KeyCode, MessageBody, MouseButton, SelectDisplay,
    WireMessage,
};

#[test]
fn pairing_store_reads_swift_client_hosts_json_compatibly() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("client_hosts.json");
    let swift_json = r#"{
  "clientId" : "11111111-1111-4111-8111-111111111111",
  "clientName" : "Example Mac",
  "hosts" : [
    {
      "address" : "192.0.2.42",
      "authToken" : "fake-token-for-swift-compatibility-test",
      "certFingerprint" : "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
      "clipboardEnabled" : true,
      "hostId" : "22222222-2222-4222-8222-222222222222",
      "hostName" : "ExampleHost",
      "port" : 42000,
      "selectedDisplayId" : "example-display-1"
    }
  ]
}"#;
    std::fs::write(&path, swift_json).unwrap();

    let store = PairingStore::new(path.clone());
    let loaded = store.load();
    assert_eq!(loaded.client_id, "11111111-1111-4111-8111-111111111111");
    assert_eq!(loaded.client_name, "Example Mac");
    assert_eq!(loaded.hosts.len(), 1);
    let host = &loaded.hosts[0];
    assert_eq!(host.host_name, "ExampleHost");
    assert_eq!(host.address, "192.0.2.42");
    assert_eq!(host.port, 42000);
    assert_eq!(
        host.selected_display_id.as_deref(),
        Some("example-display-1")
    );
    assert!(host.clipboard_enabled);
    assert_eq!(host.auth_token, "fake-token-for-swift-compatibility-test");

    // Round-trip upsert preserves camelCase schema for Swift client compatibility.
    let updated = store
        .upsert_host(PairedHostRecord {
            selected_display_id: Some("example-display-2".to_string()),
            clipboard_enabled: false,
            ..host.clone()
        }, &loaded)
        .unwrap();
    assert_eq!(
        updated.hosts[0].selected_display_id.as_deref(),
        Some("example-display-2")
    );
    let reloaded = PairingStore::new(path.clone()).load();
    assert_eq!(reloaded.hosts[0].selected_display_id.as_deref(), Some("example-display-2"));
    assert!(!reloaded.hosts[0].clipboard_enabled);
    let saved_text = std::fs::read_to_string(&path).unwrap();
    assert!(saved_text.contains("\"clientId\""));
    assert!(saved_text.contains("\"certFingerprint\""));
    assert!(saved_text.contains("\"selectedDisplayId\""));

    // No choice of a screen is a setting too.
    let host = PairedHostRecord { selected_display_id: None, ..updated.hosts[0].clone() };
    store.upsert_host(host, &updated).unwrap();
    assert_eq!(PairingStore::new(path.clone()).load().hosts[0].selected_display_id, None);
}

#[test]
fn fingerprint_normalization_formatting_and_constant_time_eq() {
    let raw = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let with_colons = "01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF";
    assert_eq!(normalize_fingerprint(with_colons), raw);
    assert!(constant_time_fingerprint_eq(raw, with_colons));
    assert!(!constant_time_fingerprint_eq(raw, "0000"));
    assert_eq!(
        format_fingerprint_short(raw),
        "SHA256 01:23:45:\u{2026}:CD:EF"
    );
}

#[test]
fn transport_kind_infers_tailscale_vs_lan() {
    assert_eq!(
        TransportKind::infer_from_address("100.64.0.20"),
        TransportKind::Tailscale
    );
    assert_eq!(
        TransportKind::infer_from_address("192.0.2.42"),
        TransportKind::Lan
    );
}

#[test]
fn state_dimensions_and_control_invariants() {
    let sig = VideoSignal::Signal {
        device_name: "LCC5046B".into(),
        width: 3840,
        height: 2160,
        fps: 60.0,
        pixel_format: "420f".into(),
    };
    let link = HostLink::Connected {
        quality: LinkQuality { rtt_ms: Some(4), ..Default::default() },
        transport: TransportKind::Lan,
    };
    assert!(sig.has_signal());
    assert!(link.is_connected());
    assert_eq!(
        ControlState::effective(ControlState::Controlling, true, true, true),
        ControlState::Controlling
    );
    // Missing video signal or disconnected host pauses control automatically.
    assert_eq!(
        ControlState::effective(ControlState::Controlling, false, true, true),
        ControlState::Paused
    );
    assert_eq!(
        ControlState::effective(ControlState::Controlling, true, false, true),
        ControlState::Paused
    );
}

#[test]
fn cursor_presentation_safety_invariants() {
    let mut cur = CursorPresentationState::default();
    assert_eq!(cur.mode, CursorMode::RemoteOnly);
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);

    cur.host_connected = true;
    cur.control_active = true;
    cur.window_focused = true;
    cur.pointer_in_video_rect = true;
    assert_eq!(cur.appearance(), LocalCursorAppearance::Hidden);

    // Moving onto HUD must immediately restore cursor.
    cur.pointer_over_hud = true;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    cur.pointer_over_hud = false;
    assert_eq!(cur.appearance(), LocalCursorAppearance::Hidden);

    // Leaving video rect (letterbox bars / titlebar) restores cursor.
    cur.pointer_in_video_rect = false;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    cur.pointer_in_video_rect = true;

    // Debug toggle disables cursor hiding.
    cur.hide_local_cursor_enabled = false;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    cur.hide_local_cursor_enabled = true;

    // Losing window focus or disconnecting restores cursor immediately.
    cur.window_focused = false;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
}

#[test]
fn cursor_presentation_fast_exit_and_local_synced() {
    let mut cur = CursorPresentationState::default();
    cur.host_connected = true;
    cur.control_active = true;
    cur.window_focused = true;
    for _ in 0..3 {
        cur.pointer_in_video_rect = true;
        assert_eq!(cur.appearance(), LocalCursorAppearance::Hidden);
        cur.clear_pointer();
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
        cur.clear_pointer();
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    }
    cur.mode = CursorMode::LocalSynced;
    cur.pointer_in_video_rect = true;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    cur.reset_for_session_end();
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    assert_eq!(cur.mode, CursorMode::LocalSynced);
}

#[test]
fn viewport_letterbox_and_normalized_mapping() {
    // 16:9 4K frame inside a 1440x1000 container -> letterboxed top/bottom.
    let container = SizeF {
        width: 1440.0,
        height: 1000.0,
    };
    let rect = effective_video_rect(container, 3840, 2160, ScaleMode::FitWindow);
    assert!((rect.width - 1440.0).abs() < 0.01);
    assert!((rect.height - 810.0).abs() < 0.01);
    assert!((rect.y - 95.0).abs() < 0.01);

    // Point in top black bar returns None when not dragging.
    assert!(
        normalized_video_point(
            PointF { x: 720.0, y: 20.0 },
            container,
            3840,
            2160,
            ScaleMode::FitWindow,
            false
        )
        .is_none()
    );

    // Center maps to (0.5, 0.5).
    let center = normalized_video_point(
        PointF { x: 720.0, y: 500.0 },
        container,
        3840,
        2160,
        ScaleMode::FitWindow,
        false,
    )
    .unwrap();
    assert!((center.x - 0.5).abs() < 0.001);
    assert!((center.y - 0.5).abs() < 0.001);

    // Dragging clamps outside bar to edge y=0.0.
    let clamped = normalized_video_point(
        PointF { x: 720.0, y: 10.0 },
        container,
        3840,
        2160,
        ScaleMode::FitWindow,
        true,
    )
    .unwrap();
    assert!((clamped.y - 0.0).abs() < 0.001);
}

#[test]
fn input_controller_translates_cmd_v_and_releases_on_blur() {
    assert_eq!(map_mac_keycode(0x00), Some(KeyCode::KeyA));
    assert_eq!(map_mac_keycode(0x09), Some(KeyCode::KeyV));
    assert_eq!(map_mac_keycode(0x37), Some(KeyCode::MetaLeft));
    assert_eq!(map_mac_keycode(0x7E), Some(KeyCode::ArrowUp));

    let mut ctrl = InputSessionController::default();
    ctrl.set_host_state(true, true);
    ctrl.set_video_signal_active(true);
    ctrl.set_user_control_enabled(true);
    ctrl.set_window_focused(true);
    assert!(ctrl.is_forwarding_active());

    // Holding Cmd + pressing V synthesizes ControlLeft + KeyV and flags is_paste = true.
    let (m1, p1) = ctrl.handle_key(KeyCode::MetaLeft, true, false);
    assert!(m1.is_empty());
    assert!(!p1);

    let (m2, p2) = ctrl.handle_key(KeyCode::KeyV, true, false);
    assert!(p2);
    assert_eq!(m2.len(), 2);
    assert!(matches!(
        m2[0].body,
        MessageBody::InputEvent(ref e) if matches!(e.event, InputEvent::Key { key: KeyCode::ControlLeft, pressed: true, .. })
    ));
    assert!(matches!(
        m2[1].body,
        MessageBody::InputEvent(ref e) if matches!(e.event, InputEvent::Key { key: KeyCode::KeyV, pressed: true, .. })
    ));

    // Blurring window emits ReleaseAllInput.
    let blur_msgs = ctrl.set_window_focused(false);
    assert_eq!(blur_msgs.len(), 1);
    assert!(matches!(blur_msgs[0].body, MessageBody::ReleaseAllInput(_)));
}

#[test]
fn clipboard_controller_suppresses_echo_and_enforces_monotonic_seq() {
    let mut clip = ClipboardSyncController::new("client-1".into(), 10);
    clip.set_session_connected(true, true, 10);

    // Unchanged count does not dump pre-existing clipboard.
    assert!(clip.poll_local_change(10, || ClipboardText::Text("old".into())).is_none());

    // Local change produces ClipboardUpdate.
    let msg = clip
        .poll_local_change(11, || ClipboardText::Text("hello world".into()))
        .unwrap()
        .unwrap();
    assert!(matches!(msg.body, MessageBody::ClipboardUpdate(_)));

    // Remote update applies & suppresses echo on the resulting pasteboard changeCount.
    let remote = ClipboardUpdate {
        update_id: "u-1".into(),
        source_device_id: "host-1".into(),
        host_seq: Some(5),
        text: "from windows".into(),
    };
    assert!(clip.handle_remote_update(&remote, |_| None).is_none());
    assert_eq!(clip.last_confirmed_host_seq, 0);
    let ack = clip.handle_remote_update(&remote, |_| Some(12)).unwrap();
    assert!(matches!(ack.body, MessageBody::ClipboardAck(ref a) if a.applied && a.host_seq == 5));
    // Polling changeCount 12 must be suppressed (no echo loop!).
    assert!(
        clip.poll_local_change(12, || ClipboardText::Text("from windows".into()))
            .is_none()
    );

    // Stale host_seq <= 5 is rejected.
    let stale = ClipboardUpdate {
        update_id: "u-stale".into(),
        source_device_id: "host-1".into(),
        host_seq: Some(4),
        text: "stale".into(),
    };
    assert!(clip.handle_remote_update(&stale, |_| Some(13)).is_none());
}

#[test]
fn fullscreen_chrome_hides_and_toggles_controls() {
    let mut chrome = FullscreenChromeState::default();
    assert!(chrome.titlebar_visible());
    chrome.on_enter_fullscreen();
    assert!(!chrome.titlebar_visible());
    chrome.toggle_fullscreen_controls();
    assert!(chrome.titlebar_visible());
    chrome.on_exit_fullscreen();
    assert!(chrome.titlebar_visible());
}

#[test]
fn session_lifecycle_does_not_auto_connect_on_launch_or_pairing() {
    let mut lifecycle = SessionLifecycle::new();
    assert!(!lifecycle.session_open);
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);
    assert_eq!(lifecycle.active_host_id, None);
    assert_eq!(lifecycle.desired_control_state, ControlState::ViewOnly);
    assert!(!lifecycle.should_auto_reconnect(true));

    // Pairing a new Host while in main-window standby must not preemptively connect.
    assert_eq!(lifecycle.on_host_paired("host-demo"), None);
    assert!(!lifecycle.session_open);
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);
    assert_eq!(lifecycle.active_host_id, None);
}

#[test]
fn session_lifecycle_auto_connects_on_enter_desktop_and_applies_saved_display() {
    let mut lifecycle = SessionLifecycle::new();

    // Unpaired client entering the desktop is guided into pairing rather than connecting.
    assert_eq!(lifecycle.enter_desktop(None), Some(SessionCommand::PromptPairing));
    assert!(!lifecycle.session_open);
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);

    // Paired client entering the desktop opens session, enables Controlling, and auto-connects.
    assert_eq!(
        lifecycle.enter_desktop(Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert!(lifecycle.session_open);
    assert_eq!(lifecycle.desired_control_state, ControlState::Controlling);
    assert_eq!(lifecycle.host_link, HostLink::Connecting);
    assert!(lifecycle.is_host_connecting_for("host-demo"));

    // Entering the desktop again while already connecting does not duplicate connections.
    assert_eq!(lifecycle.enter_desktop(Some("host-demo")), None);

    // Handshake completion transitions to Connected.
    assert_eq!(
        lifecycle.on_host_connected("host-demo", TransportKind::Lan),
        None
    );
    assert!(lifecycle.is_host_connected_for("host-demo"));
    assert_eq!(lifecycle.enter_desktop(Some("host-demo")), None);

    // Saved selectedDisplayId is automatically resolved & sent to Host when different from Welcome.
    let displays = vec![
        DisplayInfo {
            id: "DISPLAY1".into(),
            name: "\\\\.\\DISPLAY1".into(),
            width: 3840,
            height: 2160,
            x: 0,
            y: 0,
            dpi_scale: 1.5,
            is_primary: true,
        },
        DisplayInfo {
            id: "DISPLAY2".into(),
            name: "\\\\.\\DISPLAY2".into(),
            width: 2560,
            height: 1440,
            x: 3840,
            y: 0,
            dpi_scale: 1.0,
            is_primary: false,
        },
    ];
    assert_eq!(
        resolve_display_selection_on_connect(Some("DISPLAY2"), Some("DISPLAY1"), &displays),
        (Some("DISPLAY2".into()), Some("DISPLAY2".into()))
    );
    // Already matching Welcome needs no redundant SelectDisplay wire message.
    assert_eq!(
        resolve_display_selection_on_connect(Some("DISPLAY1"), Some("DISPLAY1"), &displays),
        (Some("DISPLAY1".into()), None)
    );
    // Unplugged/missing saved display falls back gracefully to Host's active display.
    assert_eq!(
        resolve_display_selection_on_connect(Some("DISPLAY99"), Some("DISPLAY1"), &displays),
        (Some("DISPLAY1".into()), None)
    );
}

#[test]
fn session_lifecycle_view_only_does_not_force_connect_until_control_enabled() {
    let mut lifecycle = SessionLifecycle::new();

    // View only opens session without connecting to Host.
    assert_eq!(lifecycle.enter_view_only(), None);
    assert!(lifecycle.session_open);
    assert_eq!(lifecycle.desired_control_state, ControlState::ViewOnly);
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);
    assert_eq!(lifecycle.active_host_id, None);
    assert!(!lifecycle.should_auto_reconnect(true));

    // Trying to enable Control without a paired host prompts pairing and stays ViewOnly.
    assert_eq!(
        lifecycle.set_control_state(ControlState::Controlling, None),
        Some(SessionCommand::PromptPairing)
    );
    assert_eq!(lifecycle.desired_control_state, ControlState::ViewOnly);
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);

    // Manually enabling Control inside ViewOnly auto-connects the paired Host on demand.
    assert_eq!(
        lifecycle.set_control_state(ControlState::Controlling, Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert_eq!(lifecycle.desired_control_state, ControlState::Controlling);
    assert_eq!(lifecycle.host_link, HostLink::Connecting);
}

#[test]
fn session_lifecycle_auto_disconnects_on_exit_and_guards_stale_events() {
    let mut lifecycle = SessionLifecycle::new();

    // 1. Exiting from ViewOnly (never connected) leaves standby cleanly without a disconnect command.
    assert_eq!(lifecycle.enter_view_only(), None);
    assert_eq!(lifecycle.exit_session("session_window_closed"), None);
    assert!(!lifecycle.session_open);
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);

    // 2. Entering desktop -> connecting -> connected -> exiting desktop auto-disconnects Host.
    assert_eq!(
        lifecycle.enter_desktop(Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert_eq!(
        lifecycle.on_host_connected("host-demo", TransportKind::Tailscale),
        None
    );
    assert!(lifecycle.is_host_connected_for("host-demo"));

    assert_eq!(
        lifecycle.exit_session("return_to_main"),
        Some(SessionCommand::DisconnectHost {
            reason: "return_to_main"
        })
    );
    assert!(!lifecycle.session_open);
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);
    assert_eq!(lifecycle.active_host_id, None);
    assert_eq!(lifecycle.desired_control_state, ControlState::ViewOnly);
    // Second exit call (e.g. window on_release after on_window_should_close) is idempotent.
    assert_eq!(lifecycle.exit_session("session_window_released"), None);

    // 3. Exiting mid-handshake ignores late Connecting / Connected events and guards against leaks.
    assert_eq!(
        lifecycle.enter_desktop(Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert_eq!(
        lifecycle.exit_session("session_window_closed"),
        Some(SessionCommand::DisconnectHost {
            reason: "session_window_closed"
        })
    );
    assert!(!lifecycle.on_host_connecting("host-demo"));
    assert_eq!(
        lifecycle.on_host_connected("host-demo", TransportKind::Lan),
        Some(SessionCommand::DisconnectHost {
            reason: "stale_connect_after_exit"
        })
    );
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);

    // 4. Connection error while session is open allows explicit Retry and optional auto-reconnect.
    assert_eq!(
        lifecycle.enter_desktop(Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert!(lifecycle.on_host_disconnected("connection refused".into()));
    assert_eq!(
        lifecycle.host_link,
        HostLink::Error("connection refused".into())
    );
    assert!(lifecycle.should_auto_reconnect(true));
    assert!(!lifecycle.should_auto_reconnect(false));
    assert_eq!(
        lifecycle.retry_connect(Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert_eq!(lifecycle.host_link, HostLink::Connecting);
}

#[path = "support/exchange.rs"]
mod exchange;

#[tokio::test]
async fn end_to_end_tls13_pair_connect_and_control_against_real_deskpane_host() {
    let tmp = tempfile::tempdir().unwrap();
    let store = HostStore::new(tmp.path().to_path_buf()).unwrap();
    let identity = store.load_or_generate_tls("TEST-ExampleHost").unwrap();
    let host_fp = identity.fingerprint_sha256.clone();

    let state = HostState {
        pairing_is_trust: true,
        clipboard_blocked: false,
        clipboard_revision: 0,
        #[cfg(target_os = "linux")]
        device_clipboard_revisions: Default::default(),
        host_id: "host-test-1".into(),
        host_name: "TEST-ExampleHost".into(),
        control_enabled: true,
        selected_display_id: Some("DISPLAY1".into()),
        paired_clients: vec![],
        temporary: vec![],
    };
    let desktop = Arc::new(MockDesktopBackend::default());
    store.save_state(&state).unwrap();
    let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), None));

    let server = start_tls_server("127.0.0.1:0", &identity, runtime.clone())
        .await
        .unwrap();
    let port = server.local_addr.port();

    let transport: Arc<dyn HostTransport> = Arc::new(TlsTcpTransport);

    // 1. Fingerprint mismatch must fail before sending anything.
    let bad_target = TransportTarget::new(
        "127.0.0.1",
        port,
        Some("0000000000000000000000000000000000000000000000000000000000000000".into()),
    );
    let err = transport.connect(&bad_target).await.err().unwrap();
    assert!(matches!(err, TransportError::FingerprintMismatch { .. }));

    // Pair by address and reconnect with the device identity proven over TLS.
    let code = runtime.create_code(deskpane_code::Purpose::LongTerm, false).await.unwrap();
    let mut record = exchange::pair(
        deskpane_gpui::transport::IrohTransport::new(tmp.path().join("client.key")),
        "MacTest", deskpane_gpui::transport::code::Way::Address { host: "127.0.0.1".into(), port },
        code.to_string()).await;
    assert_eq!(record.cert_fingerprint, host_fp);
    assert_eq!(record.host_name, "TEST-ExampleHost");
    record.clipboard_enabled = true;
    let (client, event_rx) = HostSessionClient::new(transport);
    client.connect(
        record,
        "client-gpui-test".into(),
        "MacTest".into(),
    );

    let mut connected_ok = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(2), event_rx.recv()).await {
            if let HostClientEvent::Connected { welcome, .. } = ev {
                assert_eq!(welcome.host_name, "TEST-ExampleHost");
                assert!(!welcome.displays.is_empty());
                connected_ok = true;
                break;
            }
        }
    }
    assert!(connected_ok, "did not receive Welcome from real deskpane-host");

    // The first local TLS heartbeat has an RTT but no QUIC counters or prior RTT.
    let first = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            if let HostClientEvent::RttUpdated { quality, .. } = event_rx.recv().await.unwrap() {
                break quality;
            }
        }
    }).await.expect("missing heartbeat");
    assert!(first.rtt_ms.is_some());
    assert_eq!(first.variation_ms, None);
    assert_eq!(first.tx_lost, None);
    assert!(!first.unstable);

    // Send input and display select.
    let mut input = InputSessionController::default();
    input.set_host_state(true, true);
    input.set_video_signal_active(true);
    input.set_user_control_enabled(true);
    input.set_window_focused(true);
    let msgs = input.handle_mouse_button(MouseButton::Left, true, Some((0.5, 0.5)));
    client.send_batch(msgs);
    client.send(WireMessage::v1(MessageBody::SelectDisplay(SelectDisplay {
        display_id: "DISPLAY1".into(),
    })));

    // SelectDisplay can overtake queued input. Wait for both events at the host.
    use deskpane_host::desktop::mock::RecordedInput;
    let left_press = RecordedInput::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    };
    let recorded = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let events = desktop.recorded_inputs();
            let moved = events
                .iter()
                .any(|e| matches!(e, RecordedInput::MouseMove(_)));
            if moved && events.contains(&left_press) {
                break events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "Timed out waiting for mouse movement and left button press. Recorded inputs: {:?}",
            desktop.recorded_inputs()
        )
    });
    assert!(
        !recorded.is_empty(),
        "Host MockDesktopBackend did not receive injected mouse events"
    );

    client.disconnect();
    // Explicit disconnect must not leak a spurious error Disconnected event after cancellation.
    tokio::time::sleep(Duration::from_millis(80)).await;
    while let Ok(ev) = event_rx.try_recv() {
        assert!(
            !matches!(ev, HostClientEvent::Disconnected { .. }),
            "unexpected stale Disconnected event after clean disconnect: {ev:?}"
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn end_to_end_session_lifecycle_binds_tls_host_link_to_desktop_session() {
    let tmp = tempfile::tempdir().unwrap();
    let store = HostStore::new(tmp.path().to_path_buf()).unwrap();
    let identity = store.load_or_generate_tls("TEST-AUTO-HOST").unwrap();
    let host_fp = identity.fingerprint_sha256.clone();

    let state = HostState {
        pairing_is_trust: true,
        clipboard_blocked: false,
        clipboard_revision: 0,
        #[cfg(target_os = "linux")]
        device_clipboard_revisions: Default::default(),
        host_id: "host-auto-1".into(),
        host_name: "TEST-AUTO-HOST".into(),
        control_enabled: true,
        selected_display_id: Some("DISPLAY1".into()),
        paired_clients: vec![],
        temporary: vec![],
    };
    let desktop = Arc::new(MockDesktopBackend::default());
    store.save_state(&state).unwrap();
    let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), None));

    let server = start_tls_server("127.0.0.1:0", &identity, runtime.clone())
        .await
        .unwrap();
    let port = server.local_addr.port();
    let transport: Arc<dyn HostTransport> = Arc::new(TlsTcpTransport);

    let code = runtime.create_code(deskpane_code::Purpose::LongTerm, false).await.unwrap();
    let mut record = exchange::pair(
        deskpane_gpui::transport::IrohTransport::new(tmp.path().join("client.key")),
        "MacAutoTest", deskpane_gpui::transport::code::Way::Address { host: "127.0.0.1".into(), port },
        code.to_string()).await;
    assert_eq!(record.cert_fingerprint, host_fp);
    record.clipboard_enabled = true;

    let (client, event_rx) = HostSessionClient::new(transport);
    let mut lifecycle = SessionLifecycle::new();

    // 1. Standby & ViewOnly do not connect to Host.
    assert_eq!(lifecycle.on_host_paired(&record.host_id), None);
    assert_eq!(lifecycle.enter_view_only(), None);
    assert!(event_rx.try_recv().is_err());

    // 2. Enabling Control inside session triggers on-demand TLS connect.
    assert_eq!(
        lifecycle.set_control_state(ControlState::Controlling, Some(&record.host_id)),
        Some(SessionCommand::ConnectHost(record.host_id.clone()))
    );
    client.connect(record.clone(), "client-auto-test".into(), "MacAutoTest".into());

    let mut connected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(2), event_rx.recv()).await {
            if let HostClientEvent::Connected {
                host_id,
                transport: kind,
                ..
            } = ev
            {
                assert_eq!(lifecycle.on_host_connected(&host_id, kind), None);
                connected = true;
                break;
            }
        }
    }
    assert!(connected, "expected Host connection when enabling Control");
    assert!(lifecycle.is_host_connected_for(&record.host_id));

    // 3. Exiting desktop cleanly disconnects Host and returns to standby.
    assert_eq!(
        lifecycle.exit_session("session_window_closed"),
        Some(SessionCommand::DisconnectHost {
            reason: "session_window_closed"
        })
    );
    client.disconnect();
    assert_eq!(lifecycle.host_link, HostLink::Disconnected);
    assert!(!lifecycle.session_open);

    server.shutdown().await;
}

#[test]
fn network_video_picker_standby_enter_desktop_and_switch_back_with_capture_card_present() {
    let devices = [
        ("usb-lcc5046b", true, false),
        ("obs-virtual-cam", false, false),
        ("synthetic-4k60", false, true),
    ];

    // 1. Default startup with LCC5046B plugged in picks the capture card.
    let mut router = VideoSourceRouter::new(VideoSourcePreference::Auto, None, true, &devices);
    assert_eq!(router.active_video_device_id.as_deref(), Some("usb-lcc5046b"));
    assert!(!router.network_video_active);

    // 2. Paired iroh Host in standby (Disconnected) makes Network Video immediately selectable!
    let standby_avail = resolve_network_video_availability(
        Some("DemoPC"),
        Some(TransportKind::Iroh),
        &HostLink::Disconnected,
        false,
    );
    assert_eq!(
        standby_avail,
        NetworkVideoAvailability::ReadyOnConnect {
            host_name: "DemoPC".into(),
        }
    );
    assert!(standby_avail.is_selectable());

    // 3. User picks the iroh network video source in Main Window before connecting.
    let action = router.select_network_video(&standby_avail, false, false, false);
    assert_eq!(
        action,
        NetworkSelectAction::ArmStandby {
            connect_host: false,
        }
    );
    assert_eq!(router.preference, VideoSourcePreference::NetworkIroh);
    assert_eq!(
        router.active_video_device_id.as_deref(),
        Some(NETWORK_VIDEO_DEVICE_ID)
    );
    assert!(router.is_network_selected(&standby_avail));
    assert!(router.is_armed_network_standby(&standby_avail));
    assert!(!router.network_video_active);
    // Any stale capture-card signal from LCC5046B must be ignored while Network Video is armed.
    assert!(router.should_ignore_bridge_video_event(Some("usb-lcc5046b")));
    assert!(router.should_ignore_bridge_video_event(None));

    // 4. USB hotplug / device list refresh MUST NOT silently reset selection back to LCC5046B.
    router.on_video_devices_updated(&["usb-lcc5046b", "obs-virtual-cam", "synthetic-4k60"]);
    assert_eq!(router.preference, VideoSourcePreference::NetworkIroh);
    assert_eq!(
        router.active_video_device_id.as_deref(),
        Some(NETWORK_VIDEO_DEVICE_ID)
    );

    // 5. Entering the desktop connects iroh Host and starts 4K60 video + 5ms Opus audio even with LCC5046B attached.
    let mut lifecycle = SessionLifecycle::new();
    assert_eq!(
        lifecycle.enter_desktop(Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert_eq!(
        lifecycle.on_host_connected("host-demo", TransportKind::Iroh),
        None
    );
    let on_conn = router.on_host_connected(TransportKind::Iroh, true, true, 1);
    assert_eq!(
        on_conn,
        HostConnectedVideoAction::StartNetworkStream { start_audio: true }
    );
    router.network_audio_active = true;
    assert!(router.network_video_active);
    assert_eq!(
        router.active_video_device_id.as_deref(),
        Some(NETWORK_VIDEO_DEVICE_ID)
    );
    assert!(router.should_ignore_bridge_video_event(Some("usb-lcc5046b")));
    assert!(!router.should_ignore_bridge_video_event(Some(NETWORK_VIDEO_DEVICE_ID)));

    // 6. Switching back to LCC5046B inside session HUD stops network video/audio and restores capture card.
    let back_local = router.select_local_device("usb-lcc5046b");
    assert_eq!(
        back_local,
        LocalSelectAction::ActivateLocal {
            device_id: "usb-lcc5046b".into(),
            stop_network_stream: true,
        }
    );
    assert_eq!(
        router.preference,
        VideoSourcePreference::LocalDevice {
            device_id: "usb-lcc5046b".into(),
        }
    );
    assert!(!router.network_video_active);
    assert!(!router.network_audio_active);
    assert_eq!(router.active_video_device_id.as_deref(), Some("usb-lcc5046b"));
    assert!(!router.should_ignore_bridge_video_event(Some("usb-lcc5046b")));

    // 7. Switching back to Network Video while already connected starts streaming immediately.
    let connected_avail = resolve_network_video_availability(
        Some("DemoPC"),
        Some(TransportKind::Iroh),
        &lifecycle.host_link,
        true,
    );
    assert_eq!(
        connected_avail,
        NetworkVideoAvailability::ReadyConnected {
            host_name: "DemoPC".into(),
        }
    );
    assert_eq!(
        router.select_network_video(&connected_avail, true, false, true),
        NetworkSelectAction::StartStreamNow { start_audio: true }
    );
    router.network_audio_active = true;
    assert!(router.network_video_active);

    // 8. Exiting desktop disconnects Host and stops live streams while keeping NetworkIroh armed for next entry.
    assert_eq!(
        lifecycle.exit_session("return_to_main"),
        Some(SessionCommand::DisconnectHost {
            reason: "return_to_main",
        })
    );
    assert_eq!(router.on_host_disconnected(), (true, true));
    assert!(!router.network_video_active);
    assert!(!router.network_audio_active);
    assert_eq!(router.preference, VideoSourcePreference::NetworkIroh);
    assert_eq!(
        router.active_video_device_id.as_deref(),
        Some(NETWORK_VIDEO_DEVICE_ID)
    );
}

#[test]
fn network_video_availability_view_only_connect_and_prefs_persistence() {
    // 1. Availability states: unpaired, legacy TLS, connected iroh without video capability.
    assert!(matches!(
        resolve_network_video_availability(None, None, &HostLink::Disconnected, false),
        NetworkVideoAvailability::Unavailable { .. }
    ));
    assert!(matches!(
        resolve_network_video_availability(
            Some("LegacyPC"),
            Some(TransportKind::Lan),
            &HostLink::Disconnected,
            false
        ),
        NetworkVideoAvailability::Unavailable { .. }
    ));
    assert!(matches!(
        resolve_network_video_availability(
            Some("OldIrohHost"),
            Some(TransportKind::Iroh),
            &HostLink::Connected {
                quality: LinkQuality { rtt_ms: Some(2), ..Default::default() },
                transport: TransportKind::Iroh,
            },
            false
        ),
        NetworkVideoAvailability::Unavailable { .. }
    ));

    // 2. ViewOnly with NetworkIroh armed connects Host while preserving ViewOnly (no remote input).
    let mut lifecycle = SessionLifecycle::new();
    assert_eq!(
        lifecycle.enter_view_only_with_host(Some("host-demo"), true),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert!(lifecycle.session_open);
    assert_eq!(lifecycle.desired_control_state, ControlState::ViewOnly);
    assert_eq!(lifecycle.host_link, HostLink::Connecting);

    // Switching to NetworkIroh inside a disconnected ViewOnly session requests on-demand Host connect.
    let mut lifecycle2 = SessionLifecycle::new();
    assert_eq!(lifecycle2.enter_view_only(), None);
    let mut router = VideoSourceRouter::new(
        VideoSourcePreference::Auto,
        None,
        true,
        &[("usb-lcc5046b", true, false)],
    );
    let avail = resolve_network_video_availability(
        Some("DemoPC"),
        Some(TransportKind::Iroh),
        &lifecycle2.host_link,
        false,
    );
    assert_eq!(
        router.select_network_video(&avail, lifecycle2.session_open, false, false),
        NetworkSelectAction::ArmStandby { connect_host: true }
    );
    assert_eq!(
        lifecycle2.connect_in_open_session(Some("host-demo")),
        Some(SessionCommand::ConnectHost("host-demo".into()))
    );
    assert_eq!(lifecycle2.desired_control_state, ControlState::ViewOnly);

    // 3. Persisted NetworkIroh preference survives restart even with LCC5046B plugged in.
    let tmp = tempfile::tempdir().unwrap();
    let prefs_store = ClientPrefsStore::new(tmp.path().join("client_prefs.json"));
    assert_eq!(
        prefs_store.load().video_source_preference,
        VideoSourcePreference::Auto
    );
    prefs_store
        .save(&ClientPrefsData {
            video_source_preference: VideoSourcePreference::NetworkIroh,
            ..Default::default()
        })
        .unwrap();
    let loaded = prefs_store.load();
    assert_eq!(
        loaded.video_source_preference,
        VideoSourcePreference::NetworkIroh
    );

    let restarted = VideoSourceRouter::new(
        loaded.video_source_preference,
        None,
        true,
        &[("usb-lcc5046b", true, false)],
    );
    assert_eq!(restarted.preference, VideoSourcePreference::NetworkIroh);
    assert_eq!(
        restarted.active_video_device_id.as_deref(),
        Some(NETWORK_VIDEO_DEVICE_ID)
    );
}

#[test]
fn user_visible_labels_omit_iroh_and_redundant_network_audio_prefix() {
    // 1. Transport labels and unavailability reasons must never expose internal "iroh" library name.
    assert_eq!(TransportKind::Iroh.label(), "Direct");
    assert!(!TransportKind::Iroh.label().to_ascii_lowercase().contains("iroh"));

    for avail in [
        resolve_network_video_availability(None, None, &HostLink::Disconnected, false),
        resolve_network_video_availability(
            Some("LegacyPC"),
            Some(TransportKind::Lan),
            &HostLink::Disconnected,
            false,
        ),
        resolve_network_video_availability(
            Some("OldHost"),
            Some(TransportKind::Iroh),
            &HostLink::Connected {
                quality: LinkQuality { rtt_ms: Some(3), ..Default::default() },
                transport: TransportKind::Iroh,
            },
            false,
        ),
    ] {
        let reason = avail.unavailable_reason().expect("expected unavailable reason");
        assert!(
            !reason.to_ascii_lowercase().contains("iroh"),
            "user-visible reason leaked iroh: {reason}"
        );
    }

    // 2. PairedHostRecord route_label & connection_path_label hide "iroh" prefix.
    let node_record = PairedHostRecord {
        host_id: "iroh:0123456789ababcdef".into(),
        host_name: "DemoPC".into(),
        address: "iroh:unparsed-ticket-fallback".into(),
        port: 0,
        cert_fingerprint: "0123456789ababcdef0123456789".into(),
        auth_token: "tok".into(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    assert_eq!(node_record.route_label(), "LAN device · 0123456789ab");
    assert!(!node_record.route_label().to_ascii_lowercase().contains("iroh"));
    assert_eq!(node_record.connection_path_label(), "Direct");

    // 3. AudioSnapshot::detail omits the redundant prefix in rows already labeled as network audio.
    let net_audio = deskpane_gpui::bridge::AudioSnapshot {
        source_kind: "network_opus".into(),
        state_kind: "running".into(),
        is_running: true,
        effective_muted: false,
        ..Default::default()
    };
    assert_eq!(net_audio.summary(), "Network audio Opus 48kHz · Ready");
    assert_eq!(net_audio.detail(), "Opus 48kHz · Ready");
    assert!(!net_audio.detail().starts_with("Network audio"));
    let pcm = deskpane_gpui::bridge::AudioSnapshot {
        source_kind: "network_pcm".into(),
        ..net_audio
    };
    assert_eq!(pcm.detail(), "PCM 48kHz · Ready");
}

#[test]
fn invisible_video_releases_input_and_never_replays_an_old_repeat() {
    let mut input = InputSessionController::default();
    input.set_host_state(true, true);
    input.set_user_control_enabled(true);
    input.set_window_focused(true);
    input.video_epoch = Some(42);
    input.set_video_signal_active(true);
    let mut queue = deskpane_protocol::PrioritizedOutboundQueue::default();
    queue.push(input.handle_key(KeyCode::KeyA, true, false).0.remove(0));
    queue.push(
        input
            .handle_mouse_button(MouseButton::Left, true, None)
            .remove(0),
    );
    for msg in input.set_video_signal_active(false) {
        queue.push(msg);
    }
    assert!(matches!(
        queue.pop().unwrap().body,
        MessageBody::ControlState(_)
    ));
    assert!(matches!(
        queue.pop().unwrap().body,
        MessageBody::ReleaseAllInput(_)
    ));
    assert!(queue.is_empty());
    assert!(input.build_ctrl_alt_del().is_empty());
    assert!(input.handle_mouse_move_abs(0.2, 0.3).is_none());
    input.video_epoch = Some(43);
    input.set_video_signal_active(true);
    assert!(input.handle_key(KeyCode::KeyA, true, true).0.is_empty());
    let event = input.handle_key(KeyCode::KeyB, true, false).0.remove(0);
    assert!(matches!(event.body,MessageBody::InputEvent(ev) if ev.video_epoch==Some(43)));
}

#[test]
fn desired_stream_cursor_mode_tracks_control_and_classification() {
    use deskpane_gpui::model::state::desired_stream_cursor_mode;
    use deskpane_protocol::StreamCursorMode as Wire;
    // (game, relative, desired control, host grant, host suppression)
    // Initial viewing: no pointer positions are sent, so the Host cursor
    // must stay in the frame even on a capable, non-game Host.
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::ViewOnly, true, true),
        Wire::RemoteOnly
    );
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::Paused, true, true),
        Wire::RemoteOnly
    );
    // Initial denial: desired control without a Host grant keeps the
    // Host cursor, because input forwarding is paused.
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::Controlling, false, true),
        Wire::RemoteOnly
    );
    // Handoff to control: non-game, capable Host -> client-rendered.
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::Controlling, true, true),
        Wire::LocalSynced
    );
    // Handoff back to viewing, or loss of the Host grant: reconcile to
    // Host-rendered.
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::ViewOnly, true, true),
        Wire::RemoteOnly
    );
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::Controlling, false, true),
        Wire::RemoteOnly
    );
    // Recovery of the grant returns to the client-rendered cursor.
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::Controlling, true, true),
        Wire::LocalSynced
    );
    // Crossing into Game while controlling.
    assert_eq!(
        desired_stream_cursor_mode(true, false, ControlState::Controlling, true, true),
        Wire::RemoteOnly
    );
    // Relative input on its own keeps the Host cursor even when the
    // classifier reports Office (Auto with host scenes) or Media.
    assert_eq!(
        desired_stream_cursor_mode(false, true, ControlState::Controlling, true, true),
        Wire::RemoteOnly
    );
    // Toggling relative input off returns to the client-rendered cursor.
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::Controlling, true, true),
        Wire::LocalSynced
    );
    // Legacy Host without suppression support, even when controlling.
    assert_eq!(
        desired_stream_cursor_mode(false, false, ControlState::Controlling, true, false),
        Wire::RemoteOnly
    );
}

#[test]
fn local_synced_never_hides_the_only_cursor() {
    // Non-game default: the Host suppresses its cursor in the frame, so the
    // local cursor must stay visible even while controlling in the video
    // rect, and the debug hide toggle must not strand the user cursorless.
    let mut cur = CursorPresentationState {
        mode: CursorMode::LocalSynced,
        ..CursorPresentationState::default()
    };
    cur.host_connected = true;
    cur.control_active = true;
    cur.window_focused = true;
    cur.pointer_in_video_rect = true;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    cur.hide_local_cursor_enabled = true;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    cur.hide_local_cursor_enabled = false;
    assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);

    // View-only never hides the local cursor, in either mode.
    for mode in [CursorMode::RemoteOnly, CursorMode::LocalSynced] {
        let view = CursorPresentationState {
            mode,
            host_connected: true,
            control_active: false,
            window_focused: true,
            pointer_in_video_rect: true,
            ..CursorPresentationState::default()
        };
        assert_eq!(
            view.appearance(),
            LocalCursorAppearance::SystemDefault,
            "view-only must keep the local cursor in {mode:?}"
        );
    }

    // The wire mode and the local presentation mode stay in sync.
    assert_eq!(
        CursorMode::from(deskpane_protocol::StreamCursorMode::LocalSynced),
        CursorMode::LocalSynced
    );
    assert_eq!(
        CursorMode::from(deskpane_protocol::StreamCursorMode::RemoteOnly),
        CursorMode::RemoteOnly
    );
}
