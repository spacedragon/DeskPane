use std::sync::Arc;
use std::time::Duration;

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
            ..host.clone()
        })
        .unwrap();
    assert_eq!(
        updated.hosts[0].selected_display_id.as_deref(),
        Some("example-display-2")
    );
    let saved_text = std::fs::read_to_string(&path).unwrap();
    assert!(saved_text.contains("\"clientId\""));
    assert!(saved_text.contains("\"certFingerprint\""));
    assert!(saved_text.contains("\"selectedDisplayId\""));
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
    assert!(clip.poll_local_change(10, || Some("old".into())).is_none());

    // Local change produces ClipboardUpdate.
    let msg = clip
        .poll_local_change(11, || Some("hello world".into()))
        .unwrap();
    assert!(matches!(msg.body, MessageBody::ClipboardUpdate(_)));

    // Remote update applies & suppresses echo on the resulting pasteboard changeCount.
    let remote = ClipboardUpdate {
        update_id: "u-1".into(),
        source_device_id: "host-1".into(),
        host_seq: Some(5),
        text: "from windows".into(),
    };
    let ack = clip.handle_remote_update(&remote, |_| 12).unwrap();
    assert!(matches!(ack.body, MessageBody::ClipboardAck(ref a) if a.applied && a.host_seq == 5));
    // Polling changeCount 12 must be suppressed (no echo loop!).
    assert!(
        clip.poll_local_change(12, || Some("from windows".into()))
            .is_none()
    );

    // Stale host_seq <= 5 is rejected.
    let stale = ClipboardUpdate {
        update_id: "u-stale".into(),
        source_device_id: "host-1".into(),
        host_seq: Some(4),
        text: "stale".into(),
    };
    assert!(clip.handle_remote_update(&stale, |_| 13).is_none());
}

#[test]
fn clipboard_controller_paste_barrier_view_only_unicode_and_write_failure() {
    use deskpane_protocol::ClipboardAck;

    let mut clip = ClipboardSyncController::new("client-1".into(), 10);
    clip.set_session_connected(true, true, 10);

    // Rapid local copy with Chinese + emoji + ZWJ arms pending ACK barrier.
    let unicode = "简体/繁體 剪贴板 😀👨‍👩‍👧‍👦🇨🇳\r\n第二行";
    let msg = clip
        .poll_local_change(11, || Some(unicode.into()))
        .expect("unicode copy must emit update");
    let MessageBody::ClipboardUpdate(upd) = msg.body else {
        panic!("expected ClipboardUpdate");
    };
    assert_eq!(upd.text, unicode);
    assert!(clip.has_pending_ack());

    // Host ACK resolves the barrier cleanly.
    assert!(clip.handle_host_ack(&ClipboardAck {
        update_id: upd.update_id,
        host_seq: 1,
        applied: true,
        reason: None,
    }));
    assert!(!clip.has_pending_ack());
    assert!(clip.last_host_rejection.is_none());

    // NUL bytes and oversized JSON-escaped strings are rejected cleanly.
    assert!(clip
        .poll_local_change(12, || Some("bad\0text".into()))
        .is_none());
    assert!(clip
        .poll_local_change(13, || Some("\u{0001}".repeat(25_000)))
        .is_none());

    // Rejected Host ACK clears pending barrier and records structured reason.
    let msg2 = clip
        .poll_local_change(14, || Some("retry".into()))
        .expect("valid copy");
    let MessageBody::ClipboardUpdate(upd2) = msg2.body else {
        panic!("expected ClipboardUpdate");
    };
    assert!(clip.handle_host_ack(&ClipboardAck {
        update_id: upd2.update_id,
        host_seq: 1,
        applied: false,
        reason: Some("clipboard_helper_unavailable".into()),
    }));
    assert!(!clip.has_pending_ack());
    assert_eq!(
        clip.last_host_rejection.as_deref(),
        Some("clipboard_helper_unavailable")
    );

    // Failed local OS write does not advance last_confirmed_host_seq or claim applied.
    let remote = ClipboardUpdate {
        update_id: "r-fail".into(),
        source_device_id: "host-1".into(),
        host_seq: Some(2),
        text: "remote-value".into(),
    };
    assert!(clip.try_handle_remote_update(&remote, |_| None).is_none());
    assert_eq!(clip.last_confirmed_host_seq, 1);

    // Switching to view-only blocks both directions; taking control snapshots fresh baseline.
    clip.set_controlling(false, 14);
    assert!(clip
        .poll_local_change(15, || Some("copied-while-viewing".into()))
        .is_none());
    assert!(clip
        .try_handle_remote_update(&remote, |_| Some(16))
        .is_none());

    clip.set_controlling(true, 15);
    // Unchanged change count 15 must NOT dump text copied while viewing.
    assert!(clip
        .poll_local_change(15, || Some("copied-while-viewing".into()))
        .is_none());
    // A fresh copy after taking control syncs immediately.
    assert!(clip
        .poll_local_change(16, || Some("copied-after-takeover".into()))
        .is_some());

    // Shift+Insert is also recognized as a paste shortcut alongside Cmd+V / Ctrl+V.
    let mut input = InputSessionController::default();
    input.set_host_state(true, true);
    input.set_user_control_enabled(true);
    input.set_video_signal_active(true);
    input.set_window_focused(true);
    let (_, paste_shift) = input.handle_key(KeyCode::ShiftLeft, true, false);
    assert!(!paste_shift);
    let (_, paste_insert) = input.handle_key(KeyCode::Insert, true, false);
    assert!(paste_insert);
}

#[tokio::test(flavor = "multi_thread")]
async fn paste_sync_gate_preserves_pointer_keyboard_order_and_handles_focus_rejection_timeout_and_second_copy() {
    use deskpane_gpui::model::clipboard::{PasteKeyDecision, PasteSyncGate};
    use deskpane_host::desktop::mock::{MockDesktopBackend, RecordedInput};
    use deskpane_host::desktop::DesktopBackend;
    use deskpane_host::session::handle_connection;
    use deskpane_protocol::{
        Capabilities, ClipboardAck, ControlState, Hello, read_message, write_message,
    };
    use std::sync::Arc;
    use tempfile::TempDir;

    // Spin up a real HostRuntime session to verify strict sequence ordering end-to-end.
    let dir = TempDir::new().unwrap();
    let store = deskpane_host::config::HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(deskpane_host::config::PairedClient {
        client_id: "mac-gate".into(),
        client_name: "MacGate".into(),
        auth_token: "gate-token".into(),
        clipboard_enabled: true,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled: false,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let runtime = Arc::new(deskpane_host::session::HostRuntime::new(
        store,
        state,
        desktop.clone(),
        false,
        None,
    ));
    let (mut wire, server) = tokio::io::duplex(128 * 1024);
    tokio::spawn(handle_connection(server, runtime));

    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac-gate".into(),
            client_name: "MacGate".into(),
            auth_token: "gate-token".into(),
            capabilities: Capabilities {
                keyboard: true,
                mouse_absolute: true,
                clipboard_text: true,
                control_state: true,
                ..Default::default()
            },
            session: None,
        })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();

    let mut input = InputSessionController::default();
    input.set_host_state(true, true);
    input.set_user_control_enabled(true);
    input.set_video_signal_active(true);
    input.set_window_focused(true);

    let mut clip = ClipboardSyncController::new("mac-gate".into(), 10);
    clip.set_session_connected(true, true, 10);
    clip.set_controlling(true, 10);

    let mut gate = PasteSyncGate::default();

    // --- Scenario 1: Pointer moves + key release during paste wait preserve strict monotonic seq ---
    let (ctrl_d, is_p0) = input.handle_key(KeyCode::ControlLeft, true, false);
    assert!(!is_p0);
    let PasteKeyDecision::SendNow(send_ctrl) =
        gate.on_key(KeyCode::ControlLeft, true, ctrl_d, false, None)
    else {
        panic!("expected immediate Ctrl down");
    };
    for m in send_ctrl {
        write_message(&mut wire, &m).await.unwrap();
    }

    let clip_msg = clip.poll_local_change(11, || Some("新值_指针共存 🚀".into())).unwrap();
    let u1_id = match &clip_msg.body {
        MessageBody::ClipboardUpdate(u) => u.update_id.clone(),
        _ => unreachable!(),
    };
    write_message(&mut wire, &clip_msg).await.unwrap();

    let (v_d, is_paste) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(is_paste);
    assert_eq!(
        gate.on_key(
            KeyCode::KeyV,
            true,
            v_d,
            true,
            clip.pending_ack_update_id()
        ),
        PasteKeyDecision::Armed
    );

    // While awaiting ACK(u1_id), user moves pointer AND releases V & Ctrl!
    let move1 = input.handle_mouse_move_abs(0.25, 0.25).unwrap();
    let move2 = input.handle_mouse_move_abs(0.75, 0.75).unwrap();
    assert!(gate.on_sequenced_input(vec![move1]).is_empty());
    assert!(gate.on_sequenced_input(vec![move2]).is_empty());
    let (v_u, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, v_u, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );
    let (c_u, _) = input.handle_key(KeyCode::ControlLeft, false, false);
    assert_eq!(
        gate.on_key(KeyCode::ControlLeft, false, c_u, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );

    // Second copy arrives during wait -> serialized behind u1_id, so paste stays bound to u1_id!
    assert!(clip.poll_local_change(12, || Some("第二次复制".into())).is_none());
    let u2_id = clip.pending_ack_update_id().unwrap().to_owned();
    assert_ne!(u2_id, u1_id);
    assert_eq!(clip.in_flight_update_id(), Some(u1_id.as_str()));
    assert_eq!(gate.bound_update_id(), Some(u1_id.as_str()));
    assert!(gate
        .on_clipboard_ack(
            &ClipboardAck {
                update_id: u2_id.clone(),
                host_seq: 99,
                applied: true,
                reason: None,
            },
            &mut input,
        )
        .is_empty());
    assert!(gate.is_active());

    // Positive ACK(u1_id) arrives from real Host -> flushes paste + trailing pointer + releases in strict seq order!
    let MessageBody::ClipboardAck(ack1) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected Host ClipboardAck");
    };
    assert!(ack1.applied && ack1.update_id == u1_id);
    let flushed = gate.on_clipboard_ack(&ack1, &mut input);
    assert!(!gate.is_active());
    let mut prev_seq = 0u64;
    for m in flushed {
        if let MessageBody::InputEvent(ref ev) = m.body {
            assert!(ev.seq > prev_seq, "non-monotonic seq: prev={prev_seq}, cur={}", ev.seq);
            prev_seq = ev.seq;
        }
        write_message(&mut wire, &m).await.unwrap();
    }
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 1,
            sent_at_ms: 1,
        })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();

    // Host MUST have received BOTH KeyV down/up AND ControlLeft up (no stuck Ctrl, no dropped paste!),
    // and executed Paste #1 while Host clipboard STILL held u1 ("新值_指针共存 🚀")!
    let recorded = desktop.recorded_inputs();
    assert!(recorded.contains(&RecordedInput::Key {
        key: KeyCode::KeyV,
        pressed: true,
        repeat: false,
    }));
    assert!(recorded.contains(&RecordedInput::Key {
        key: KeyCode::KeyV,
        pressed: false,
        repeat: false,
    }));
    assert!(recorded.contains(&RecordedInput::Key {
        key: KeyCode::ControlLeft,
        pressed: false,
        repeat: false,
    }));
    assert_eq!(
        desktop.get_clipboard_text().unwrap().as_deref(),
        Some("新值_指针共存 🚀")
    );

    // Now the serialized second copy (u2_id) is actually sent over the real wire AFTER Paste #1!
    let (resolved1, next_clip) = clip.handle_host_ack_and_next(&ack1);
    assert!(resolved1);
    let clip_msg2 = next_clip.expect("serialized second copy must promote after ack1");
    write_message(&mut wire, &clip_msg2).await.unwrap();
    let MessageBody::ClipboardAck(ack2) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected Host ClipboardAck for serialized second copy");
    };
    assert!(ack2.applied && ack2.update_id == u2_id);
    assert!(clip.handle_host_ack(&ack2));
    assert_eq!(
        desktop.get_clipboard_text().unwrap().as_deref(),
        Some("第二次复制")
    );

    // --- Scenario 2: Negative ACK cancels only the paste key and preserves trailing input ---
    desktop.clear_recorded_inputs();
    let (c_d2, _) = input.handle_key(KeyCode::ControlLeft, true, false);
    for m in c_d2 {
        write_message(&mut wire, &m).await.unwrap();
    }
    let clip_reject = clip.poll_local_change(13, || Some("会被拒绝".into())).unwrap();
    let u_rej = match &clip_reject.body {
        MessageBody::ClipboardUpdate(u) => u.update_id.clone(),
        _ => unreachable!(),
    };
    let (v_d2, is_p2) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(is_p2);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v_d2, true, Some(&u_rej)),
        PasteKeyDecision::Armed
    );
    let (v_u2, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, v_u2, false, Some(&u_rej)),
        PasteKeyDecision::Deferred
    );
    let trailing_key = input.handle_key(KeyCode::KeyA, true, false).0;
    assert_eq!(
        gate.on_key(KeyCode::KeyA, true, trailing_key, false, Some(&u_rej)),
        PasteKeyDecision::Deferred
    );
    let trailing_up = input.handle_key(KeyCode::KeyA, false, false).0;
    assert_eq!(
        gate.on_key(KeyCode::KeyA, false, trailing_up, false, Some(&u_rej)),
        PasteKeyDecision::Deferred
    );

    let out_rej = gate.on_clipboard_ack(
        &ClipboardAck {
            update_id: u_rej,
            host_seq: 1,
            applied: false,
            reason: Some("clipboard_helper_unavailable".into()),
        },
        &mut input,
    );
    for m in out_rej {
        write_message(&mut wire, &m).await.unwrap();
    }
    // Ctrl is still down on both sides until the user lets go of it.
    let (c_u2, _) = input.handle_key(KeyCode::ControlLeft, false, false);
    let PasteKeyDecision::SendNow(c_u2) =
        gate.on_key(KeyCode::ControlLeft, false, c_u2, false, None)
    else {
        panic!("nothing waits any more");
    };
    for m in c_u2 {
        write_message(&mut wire, &m).await.unwrap();
    }
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 2,
            sent_at_ms: 2,
        })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();
    let recorded2 = desktop.recorded_inputs();
    // The stale paste is gone. Everything else arrived in order, with Ctrl held
    // for the shortcut after the paste and released at the end.
    let key = |key, pressed| RecordedInput::Key { key, pressed, repeat: false };
    assert_eq!(
        recorded2,
        [
            key(KeyCode::ControlLeft, true),
            key(KeyCode::KeyA, true),
            key(KeyCode::KeyA, false),
            key(KeyCode::ControlLeft, false),
        ]
    );

    // --- Scenario 3: Timeout cancels the paste key; late ACK is ignored ---
    let (v_d3, _) = input.handle_key(KeyCode::KeyV, true, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v_d3, true, Some("u-timeout")),
        PasteKeyDecision::Armed
    );
    let out_timeout = gate.on_timeout(&mut input);
    assert!(!out_timeout.iter().any(|m| matches!(
        &m.body,
        MessageBody::InputEvent(e) if matches!(e.event, InputEvent::Key { key: KeyCode::KeyV, .. })
    )));
    // Late ACK arriving after timeout emits nothing.
    assert!(gate
        .on_clipboard_ack(
            &ClipboardAck {
                update_id: "u-timeout".into(),
                host_seq: 5,
                applied: true,
                reason: None,
            },
            &mut input,
        )
        .is_empty());

    // --- Scenario 4: Focus loss (ReleaseAllInput) before ACK invalidates buffered paste & trailing pointer ---
    let (v_d4, _) = input.handle_key(KeyCode::KeyV, true, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v_d4, true, Some("u-blur")),
        PasteKeyDecision::Armed
    );
    let m_blur = input.handle_mouse_move_abs(0.4, 0.4).unwrap();
    assert!(gate.on_sequenced_input(vec![m_blur]).is_empty());
    gate.invalidate();
    let _ = input.set_window_focused(false);
    assert!(!gate.is_active());
    assert!(gate
        .on_clipboard_ack(
            &ClipboardAck {
                update_id: "u-blur".into(),
                host_seq: 6,
                applied: true,
                reason: None,
            },
            &mut input,
        )
        .is_empty());
}

#[tokio::test]
async fn paste_gate_monotonic_modifier_release_second_paste_and_retry_on_real_host() {
    use deskpane_gpui::model::clipboard::{PasteKeyDecision, PasteSyncGate};
    use deskpane_host::config::{HostStore, PairedClient};
    use deskpane_host::desktop::mock::{MockDesktopBackend, RecordedInput};
    use deskpane_host::desktop::DesktopBackend;
    use deskpane_host::session::{handle_connection, HostRuntime};
    use deskpane_protocol::{
        Capabilities, ClipboardAck, ControlState as WireControlState, Hello, read_message,
        write_message,
    };
    use std::sync::Arc;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        client_id: "mac-repro".into(),
        client_name: "Mac Repro".into(),
        auth_token: "tok-repro".into(),
        clipboard_enabled: true,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled: false,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    desktop.set_clipboard_text("OLD_STALE_HOST_VALUE").unwrap();
    let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), false, None));

    let (mut wire, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_connection(server, runtime));

    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac-repro".into(),
            client_name: "Mac Repro".into(),
            auth_token: "tok-repro".into(),
            capabilities: Capabilities {
                keyboard: true,
                mouse_absolute: true,
                clipboard_text: true,
                control_state: true,
                ..Default::default()
            },
            session: None,
        })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::ControlState(WireControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();

    let mut input = InputSessionController::default();
    input.set_window_focused(true);
    input.set_host_state(true, true);
    input.set_video_signal_active(true);
    input.set_user_control_enabled(true);
    let mut clip = ClipboardSyncController::new("mac-repro".into(), 10);
    clip.set_session_connected(true, true, 10);
    clip.set_controlling(true, 10);
    let mut gate = PasteSyncGate::default();

    // --- Case 1: Intervening Ctrl release + pointer move BETWEEN KeyV down and KeyV up ---
    let (ctrl_d, _) = input.handle_key(KeyCode::ControlLeft, true, false);
    for m in ctrl_d {
        write_message(&mut wire, &m).await.unwrap();
    }
    let clip_msg = clip.poll_local_change(11, || Some("顺序验证_1 🚀".into())).unwrap();
    let u1 = match &clip_msg.body {
        MessageBody::ClipboardUpdate(u) => u.update_id.clone(),
        _ => unreachable!(),
    };
    write_message(&mut wire, &clip_msg).await.unwrap();
    let (v_d, is_p) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(is_p);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v_d, true, clip.pending_ack_update_id()),
        PasteKeyDecision::Armed
    );
    // User releases Ctrl AND moves pointer BEFORE releasing KeyV!
    let (ctrl_u, _) = input.handle_key(KeyCode::ControlLeft, false, false);
    assert_eq!(
        gate.on_key(KeyCode::ControlLeft, false, ctrl_u, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );
    let mv = input.handle_mouse_move_abs(0.6, 0.4).unwrap();
    assert!(gate.on_sequenced_input(vec![mv]).is_empty());
    let (v_u, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, v_u, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );

    let MessageBody::ClipboardAck(ack1) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected ClipboardAck");
    };
    assert!(ack1.applied && ack1.update_id == u1);
    let _ = clip.handle_host_ack(&ack1);
    let flushed = gate.on_clipboard_ack(&ack1, &mut input);
    let mut prev_seq = 0u64;
    for m in &flushed {
        if let MessageBody::InputEvent(ev) = &m.body {
            assert!(
                ev.seq > prev_seq,
                "non-monotonic input seq: prev={prev_seq}, cur={} in {flushed:?}",
                ev.seq
            );
            prev_seq = ev.seq;
        }
    }
    for m in flushed {
        write_message(&mut wire, &m).await.unwrap();
    }
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping { seq: 1, sent_at_ms: 1 })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();
    let rec = desktop.recorded_inputs();
    assert!(
        rec.contains(&RecordedInput::Key {
            key: KeyCode::ControlLeft,
            pressed: false,
            repeat: false,
        }),
        "Host dropped intervening ControlLeft release -> stuck Ctrl! recorded={rec:?}"
    );
    assert!(
        rec.contains(&RecordedInput::Key {
            key: KeyCode::KeyV,
            pressed: false,
            repeat: false,
        }),
        "Host missed KeyV release! recorded={rec:?}"
    );

    // --- Case 2: Second paste pressed during ACK wait MUST also be cancelled on rejection/timeout ---
    desktop.clear_recorded_inputs();
    let (c_d2, _) = input.handle_key(KeyCode::ControlLeft, true, false);
    for m in c_d2 {
        write_message(&mut wire, &m).await.unwrap();
    }
    let _clip_rej = clip.poll_local_change(12, || Some("待确认值".into())).unwrap();
    let u_rej = clip.pending_ack_update_id().unwrap().to_owned();
    let (v1_d, p1) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(p1);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v1_d, true, Some(&u_rej)),
        PasteKeyDecision::Armed
    );
    let (v1_u, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, v1_u, false, Some(&u_rej)),
        PasteKeyDecision::Deferred
    );
    let (v2_d, p2) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(p2);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v2_d, true, Some(&u_rej)),
        PasteKeyDecision::Deferred
    );
    let (v2_u, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, v2_u, false, Some(&u_rej)),
        PasteKeyDecision::Deferred
    );
    let rej_ack = ClipboardAck {
        update_id: u_rej,
        host_seq: 2,
        applied: false,
        reason: Some("clipboard_helper_unavailable".into()),
    };
    let _ = clip.handle_host_ack(&rej_ack);
    let out_rej = gate.on_clipboard_ack(&rej_ack, &mut input);
    assert!(
        !out_rej.iter().any(|m| matches!(
            &m.body,
            MessageBody::InputEvent(e) if matches!(e.event, InputEvent::Key { key: KeyCode::KeyV, .. })
        )),
        "second paste during wait leaked KeyV on negative ACK! out={out_rej:?}"
    );
    for m in out_rej {
        write_message(&mut wire, &m).await.unwrap();
    }

    // --- Case 3: Unchanged retry after rejection AND after timeout MUST re-send and await confirmation ---
    // Clipboard change_count is still 12 ("待确认值"), which was rejected above.
    assert!(clip.poll_local_change(12, || Some("待确认值".into())).is_none());
    let retry_msg = clip
        .poll_local_change_for_paste(12, || Some("待确认值".into()))
        .expect("unchanged paste retry after rejection must re-send ClipboardUpdate");
    let u_retry1 = match &retry_msg.body {
        MessageBody::ClipboardUpdate(u) => u.update_id.clone(),
        _ => unreachable!(),
    };
    // Simulate timeout on u_retry1 (without sending it to Host).
    let (c_d3, _) = input.handle_key(KeyCode::ControlLeft, true, false);
    for m in c_d3 {
        write_message(&mut wire, &m).await.unwrap();
    }
    let (v_d3, p3) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(p3);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v_d3, true, clip.pending_ack_update_id()),
        PasteKeyDecision::Armed
    );
    let timed_out_id = gate.bound_update_id().unwrap().to_owned();
    assert_eq!(timed_out_id, u_retry1);
    let out_to = gate.on_timeout(&mut input);
    assert!(out_to.is_empty(), "only the paste was waiting: {out_to:?}");
    // Let go of V, which the Host never saw pressed.
    let _ = input.handle_key(KeyCode::KeyV, false, false);
    for m in out_to {
        write_message(&mut wire, &m).await.unwrap();
    }
    assert!(clip.on_update_timeout(&timed_out_id).is_none());

    // Now user retries paste AGAIN with unchanged change_count=12 after timeout!
    let retry_msg2 = clip
        .poll_local_change_for_paste(12, || Some("待确认值".into()))
        .expect("unchanged paste retry after timeout must re-send ClipboardUpdate");
    let u_retry2 = match &retry_msg2.body {
        MessageBody::ClipboardUpdate(u) => u.update_id.clone(),
        _ => unreachable!(),
    };
    assert_ne!(u_retry2, u_retry1);
    write_message(&mut wire, &retry_msg2).await.unwrap();
    let (c_d4, _) = input.handle_key(KeyCode::ControlLeft, true, false);
    for m in c_d4 {
        write_message(&mut wire, &m).await.unwrap();
    }
    let (v_d4, p4) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(p4);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, v_d4, true, clip.pending_ack_update_id()),
        PasteKeyDecision::Armed
    );
    let (v_u4, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, v_u4, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );
    let (c_u4, _) = input.handle_key(KeyCode::ControlLeft, false, false);
    assert_eq!(
        gate.on_key(KeyCode::ControlLeft, false, c_u4, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );
    let MessageBody::ClipboardAck(ack_r2) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected Host ClipboardAck for retry");
    };
    assert!(ack_r2.applied && ack_r2.update_id == u_retry2);
    let out_r2 = gate.on_clipboard_ack(&ack_r2, &mut input);
    assert!(clip.handle_host_ack(&ack_r2));
    for m in out_r2 {
        write_message(&mut wire, &m).await.unwrap();
    }
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping { seq: 2, sent_at_ms: 2 })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();
    assert_eq!(desktop.get_clipboard_text().unwrap().as_deref(), Some("待确认值"));

    // --- Case 4: Second copy before first ACK + second paste -> each paste matches its own confirmed value ---
    let (c_d5, _) = input.handle_key(KeyCode::ControlLeft, true, false);
    for m in c_d5 {
        write_message(&mut wire, &m).await.unwrap();
    }
    let msg_a = clip.poll_local_change(13, || Some("FIRST_VAL".into())).unwrap();
    let u_a = match &msg_a.body {
        MessageBody::ClipboardUpdate(u) => u.update_id.clone(),
        _ => unreachable!(),
    };
    write_message(&mut wire, &msg_a).await.unwrap();
    // Paste #1 bound to FIRST_VAL (u_a)
    let (va_d, pa) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(pa);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, va_d, true, clip.pending_ack_update_id()),
        PasteKeyDecision::Armed
    );
    let (va_u, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, va_u, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );
    // Copy #2 ("SECOND_VAL") arrives BEFORE Ack(u_a) -> serialized as u_b
    assert!(clip.poll_local_change(14, || Some("SECOND_VAL".into())).is_none());
    let u_b = clip.pending_ack_update_id().unwrap().to_owned();
    assert_ne!(u_b, u_a);
    // Paste #2 pressed after Copy #2 -> bound to u_b (NOT u_a!)
    let (vb_d, pb) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(pb);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, vb_d, true, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );
    let (vb_u, _) = input.handle_key(KeyCode::KeyV, false, false);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, false, vb_u, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );
    let (c_u5, _) = input.handle_key(KeyCode::ControlLeft, false, false);
    assert_eq!(
        gate.on_key(KeyCode::ControlLeft, false, c_u5, false, clip.pending_ack_update_id()),
        PasteKeyDecision::Deferred
    );

    // Real Ack(u_a) arrives: flushes ONLY Paste #1 (while Host holds FIRST_VAL), then sends u_b!
    let MessageBody::ClipboardAck(ack_a) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected Ack(u_a)");
    };
    assert!(ack_a.applied && ack_a.update_id == u_a);
    desktop.clear_recorded_inputs();
    let out_a = gate.on_clipboard_ack(&ack_a, &mut input);
    assert!(gate.is_active(), "Paste #2 must remain waiting for u_b!");
    assert_eq!(gate.bound_update_id(), Some(u_b.as_str()));
    for m in out_a {
        write_message(&mut wire, &m).await.unwrap();
    }
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping { seq: 3, sent_at_ms: 3 })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();
    // At Paste #1 execution time, Host clipboard is STILL FIRST_VAL and exactly 1 KeyV down ran!
    assert_eq!(desktop.get_clipboard_text().unwrap().as_deref(), Some("FIRST_VAL"));
    assert_eq!(
        desktop
            .recorded_inputs()
            .iter()
            .filter(|i| matches!(i, RecordedInput::Key { key: KeyCode::KeyV, pressed: true, .. }))
            .count(),
        1
    );

    // Promote and actually send u_b over real wire!
    let (resolved_a, msg_b) = clip.handle_host_ack_and_next(&ack_a);
    assert!(resolved_a);
    let msg_b = msg_b.expect("u_b must promote after Ack(u_a)");
    write_message(&mut wire, &msg_b).await.unwrap();
    let MessageBody::ClipboardAck(ack_b) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected Ack(u_b)");
    };
    assert!(ack_b.applied && ack_b.update_id == u_b);
    desktop.clear_recorded_inputs();
    let out_b = gate.on_clipboard_ack(&ack_b, &mut input);
    assert!(!gate.is_active());
    assert!(clip.handle_host_ack(&ack_b));
    for m in out_b {
        write_message(&mut wire, &m).await.unwrap();
    }
    write_message(
        &mut wire,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping { seq: 4, sent_at_ms: 4 })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut wire).await.unwrap().unwrap();
    // At Paste #2 execution time, Host clipboard is SECOND_VAL and KeyV + Ctrl↑ both arrived!
    assert_eq!(desktop.get_clipboard_text().unwrap().as_deref(), Some("SECOND_VAL"));
    let rec_b = desktop.recorded_inputs();
    assert!(rec_b.contains(&RecordedInput::Key { key: KeyCode::KeyV, pressed: true, repeat: false }));
    assert!(rec_b.contains(&RecordedInput::Key { key: KeyCode::ControlLeft, pressed: false, repeat: false }));

    // --- Case 5: Copy #1 (u_x) -> Copy #2 (u_y) BEFORE Paste -> Ack(u_x) must NOT flush Paste ---
    let msg_x = clip.poll_local_change(15, || Some("SUPERSEDED_X".into())).unwrap();
    let u_x = match &msg_x.body {
        MessageBody::ClipboardUpdate(u) => u.update_id.clone(),
        _ => unreachable!(),
    };
    write_message(&mut wire, &msg_x).await.unwrap();
    assert!(clip.poll_local_change(16, || Some("INTENDED_Y".into())).is_none());
    let u_y = clip.pending_ack_update_id().unwrap().to_owned();
    let (c_d6, _) = input.handle_key(KeyCode::ControlLeft, true, false);
    for m in c_d6 {
        write_message(&mut wire, &m).await.unwrap();
    }
    let (vy_d, py) = input.handle_key(KeyCode::KeyV, true, false);
    assert!(py);
    assert_eq!(
        gate.on_key(KeyCode::KeyV, true, vy_d, true, clip.pending_ack_update_id()),
        PasteKeyDecision::Armed
    );
    assert_eq!(gate.bound_update_id(), Some(u_y.as_str()));
    let MessageBody::ClipboardAck(ack_x) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected Ack(u_x)");
    };
    assert!(ack_x.applied && ack_x.update_id == u_x);
    assert!(gate.on_clipboard_ack(&ack_x, &mut input).is_empty(), "Ack(u_x) must NOT flush paste bound to u_y");
    assert!(gate.is_active());
    let (_, msg_y) = clip.handle_host_ack_and_next(&ack_x);
    write_message(&mut wire, &msg_y.unwrap()).await.unwrap();
    let MessageBody::ClipboardAck(ack_y) = read_message(&mut wire).await.unwrap().unwrap().body
    else {
        panic!("expected Ack(u_y)");
    };
    assert!(ack_y.applied && ack_y.update_id == u_y);
    let out_y = gate.on_clipboard_ack(&ack_y, &mut input);
    assert!(!out_y.is_empty());
    assert!(!gate.is_active());
    assert!(clip.handle_host_ack(&ack_y));
    assert_eq!(desktop.get_clipboard_text().unwrap().as_deref(), Some("INTENDED_Y"));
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

#[tokio::test]
async fn end_to_end_tls13_pair_connect_and_control_against_real_deskpane_host() {
    let tmp = tempfile::tempdir().unwrap();
    let store = HostStore::new(tmp.path().to_path_buf()).unwrap();
    let identity = store.load_or_generate_tls("TEST-ExampleHost").unwrap();
    let host_fp = identity.fingerprint_sha256.clone();

    let state = HostState {
        clipboard_blocked: false,
        host_id: "host-test-1".into(),
        host_name: "TEST-ExampleHost".into(),
        control_enabled: true,
        selected_display_id: Some("DISPLAY1".into()),
        paired_clients: vec![],
    };
    let desktop = Arc::new(MockDesktopBackend::default());
    store.save_state(&state).unwrap();
    let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), true, None));
    let pairing_code = runtime
        .start_pairing_window(Some("123456".into()), Duration::from_secs(60))
        .await;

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

    // 2. Pair with valid 6-digit code & pinned SHA-256 fingerprint.
    let pair_out = HostSessionClient::pair_async(
        transport.clone(),
        "127.0.0.1".into(),
        port,
        Some(host_fp.clone()),
        "client-gpui-test".into(),
        "MacTest".into(),
        pairing_code,
    )
    .await
    .unwrap();
    assert!(pair_out.approved);
    assert_eq!(pair_out.host_name, "TEST-ExampleHost");
    let token = pair_out.auth_token.expect("missing auth token");

    // 3. Connect full control session and verify Welcome + InputEvent + SelectDisplay + Pong.
    let (client, event_rx) = HostSessionClient::new(transport);
    client.connect(
        PairedHostRecord {
            host_id: pair_out.host_id,
            host_name: pair_out.host_name,
            address: "127.0.0.1".into(),
            port,
            cert_fingerprint: host_fp,
            auth_token: token,
            clipboard_enabled: true,
            selected_display_id: None,
        },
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
        clipboard_blocked: false,
        host_id: "host-auto-1".into(),
        host_name: "TEST-AUTO-HOST".into(),
        control_enabled: true,
        selected_display_id: Some("DISPLAY1".into()),
        paired_clients: vec![],
    };
    let desktop = Arc::new(MockDesktopBackend::default());
    store.save_state(&state).unwrap();
    let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), true, None));
    let pairing_code = runtime
        .start_pairing_window(Some("654321".into()), Duration::from_secs(60))
        .await;

    let server = start_tls_server("127.0.0.1:0", &identity, runtime.clone())
        .await
        .unwrap();
    let port = server.local_addr.port();
    let transport: Arc<dyn HostTransport> = Arc::new(TlsTcpTransport);

    let pair_out = HostSessionClient::pair_async(
        transport.clone(),
        "127.0.0.1".into(),
        port,
        Some(host_fp.clone()),
        "client-auto-test".into(),
        "MacAutoTest".into(),
        pairing_code,
    )
    .await
    .unwrap();
    assert!(pair_out.approved);

    let record = PairedHostRecord {
        host_id: pair_out.host_id,
        host_name: pair_out.host_name,
        address: "127.0.0.1".into(),
        port,
        cert_fingerprint: host_fp,
        auth_token: pair_out.auth_token.expect("missing auth token"),
        clipboard_enabled: true,
        selected_display_id: Some("DISPLAY1".into()),
    };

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
