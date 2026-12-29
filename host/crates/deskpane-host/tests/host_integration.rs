use std::sync::Arc;
use std::time::Duration;

use deskpane_host::config::{sha256_hex, HostStore};
use deskpane_host::desktop::mock::{MockDesktopBackend, RecordedInput};
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use deskpane_protocol::{
    read_message, write_message, Capabilities, ClipboardToggle, ClipboardUpdate, ControlState,
    DisplayInfo, ErrorCode, Hello, InputEvent, InputEventMessage, KeyCode, MessageBody,
    MouseButton, PairRequest, Ping, ReleaseAllInput, WireMessage,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

#[derive(Debug)]
struct FingerprintVerifier {
    expected_sha256: String,
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = sha256_hex(end_entity.as_ref());
        if actual == self.expected_sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "certificate fingerprint mismatch: expected {}, got {}",
                self.expected_sha256, actual
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(deprecated)]
async fn connect_tls(
    addr: std::net::SocketAddr,
    expected_fp: &str,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(FingerprintVerifier {
        expected_sha256: expected_fp.to_string(),
    }))
    .with_no_client_auth();

    let connector = TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(addr).await.unwrap();
    let server_name = ServerName::try_from("localhost".to_string()).unwrap();
    connector.connect(server_name, tcp).await.unwrap()
}

/// A grant on Linux carries a new generation for this device. Clients without
/// live permission updates only have the one from their Welcome, so they must
/// reconnect to use it. See docs/linux-host.md.
const RECONNECT_AFTER_GRANT: bool = cfg!(target_os = "linux");

/// The Host has one control session at a time and refuses the next one until
/// it has noticed that the last one is gone.
async fn session_over(host: &HostRuntime) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while host.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn managed_gate_drops_stalled_sessions_releases_inputs_and_rejects_reconnect() {
    use deskpane_host::{config::PairedClient, session::handle_connection};
    let tmp = TempDir::new().unwrap();
    let store = HostStore::new(tmp.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: "test".into(),
        client_name: "VM".into(),
        auth_token: "token".into(),
        clipboard_enabled: true,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: true,
        file_transfer_enabled: false,
        paired_at_unix: 1,
    });
    state.control_enabled = false;
    let desktop = Arc::new(MockDesktopBackend::default());
    store.save_state(&state).unwrap();
    let mut rt = HostRuntime::new(store, state, desktop.clone(), false, None);
    let gate = tokio::sync::watch::channel(true).0;
    rt.service_gate = Some(gate.clone());
    let host = Arc::new(rt);
    let hello = |token: &str, diagnostic_ids| {
        WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "test".into(),
            client_name: "VM".into(),
            auth_token: token.into(),
            capabilities: Capabilities {
                diagnostic_ids,
                ..Default::default()
            },
            session: None,
        }))
    };
    let connect = || {
        let (client, server) = tokio::io::duplex(2048);
        (
            client,
            tokio::spawn(handle_connection(server, host.clone())),
        )
    };
    // A legacy Hello omits the capability. Only clients that opt in can
    // resolve a diagnostic ID instead of displaying the message verbatim.
    for diagnostic_ids in [false, true] {
        let (mut bad, rejected) = connect();
        write_message(&mut bad, &hello("wrong", diagnostic_ids))
            .await
            .unwrap();
        let MessageBody::Error(error) = read_message(&mut bad).await.unwrap().unwrap().body else {
            panic!("invalid token accepted")
        };
        assert_eq!(error.code, ErrorCode::Unauthorized);
        if diagnostic_ids {
            assert_eq!(error.message, "deskpane:invalid_token");
            assert_eq!(
                deskpane_i18n::peer_message(&error.message),
                deskpane_i18n::invalid_token()
            );
        } else {
            assert_eq!(error.message, deskpane_i18n::invalid_token());
        }
        rejected.await.unwrap();

        let (mut paused, rejected) = connect();
        write_message(&mut paused, &hello("token", diagnostic_ids))
            .await
            .unwrap();
        let MessageBody::Error(error) = read_message(&mut paused).await.unwrap().unwrap().body else {
            panic!("paused managed host accepted a viewer")
        };
        assert_eq!(error.code, ErrorCode::ControlDisabled);
        let expected = if diagnostic_ids {
            "host_paused"
        } else {
            "Remote access is off"
        };
        assert_eq!(error.message, expected);
        rejected.await.unwrap();
    }
    host.set_control_enabled(true).await.unwrap();
    assert!(desktop.recorded_inputs().is_empty());

    let (mut client, running) = connect();
    write_message(&mut client, &hello("token", false)).await.unwrap();
    assert!(
        matches!(read_message(&mut client).await.unwrap().unwrap().body,
        MessageBody::Welcome(w) if !w.clipboard_enabled && !w.capabilities.clipboard_text)
    );
    let button = MouseButton::Left;
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::MouseButton {
                button,
                pressed: true,
            },
        ))),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 2,
            sent_at_ms: 0,
        })),
    )
    .await
    .unwrap();
    read_message(&mut client).await.unwrap().unwrap();
    gate.send_modify(|_| {});
    tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        desktop.recorded_inputs(),
        vec![
            RecordedInput::MouseButton {
                button,
                pressed: true
            },
            RecordedInput::MouseButton {
                button,
                pressed: false
            },
        ]
    );
    tokio::task::yield_now().await;
    let (mut reconnected, running) = connect();
    write_message(&mut reconnected, &hello("token", false)).await.unwrap();
    assert!(matches!(
        read_message(&mut reconnected).await.unwrap().unwrap().body,
        MessageBody::Welcome(_)
    ));
    gate.send_replace(false);
    running.await.unwrap();
    gate.send_modify(|_| {});
    let (mut paused, closed) = connect();
    closed.await.unwrap();
    assert!(read_message(&mut paused).await.unwrap().is_none());
}

#[tokio::test]
async fn pairing_input_release_clipboard_and_revoke_flow() {
    let tmp = TempDir::new().unwrap();
    let store = HostStore::new(tmp.path()).unwrap();
    let state = store.load_state().unwrap();
    let identity = store.load_or_generate_tls(&state.host_name).unwrap();

    let mock_desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, mock_desktop.clone(), false, None);
    rt.heartbeat_timeout = Duration::from_millis(800);
    let runtime = Arc::new(rt);

    let code = runtime
        .start_pairing_window(Some("123456".to_string()), Duration::from_secs(60))
        .await;
    let server = start_tls_server("127.0.0.1:0", &identity, runtime.clone())
        .await
        .unwrap();

    // 1. Pair over TLS with pinned fingerprint.
    let mut pair_conn = connect_tls(server.local_addr, &identity.fingerprint_sha256).await;
    write_message(
        &mut pair_conn,
        &WireMessage::v1(MessageBody::PairRequest(PairRequest {
            client_id: "mac-test-1".into(),
            client_name: "Test Mac".into(),
            pairing_code: code.clone(),
        })),
    )
    .await
    .unwrap();

    let pair_resp = read_message(&mut pair_conn).await.unwrap().unwrap();
    let auth_token = match pair_resp.body {
        MessageBody::PairResponse(resp) => {
            assert!(resp.approved);
            resp.auth_token.expect("auth token present")
        }
        other => panic!("expected pair_response, got {:?}", other),
    };
    drop(pair_conn);

    // Pairing is all the permission there is.
    let paired = runtime.store.load_state().unwrap().paired_clients.remove(0);
    assert!(paired.gamepad_enabled && paired.terminal_enabled && paired.file_transfer_enabled);

    // 2. Reusing the one-time pairing code must fail.
    let mut reuse_conn = connect_tls(server.local_addr, &identity.fingerprint_sha256).await;
    write_message(
        &mut reuse_conn,
        &WireMessage::v1(MessageBody::PairRequest(PairRequest {
            client_id: "mac-evil".into(),
            client_name: "Evil Mac".into(),
            pairing_code: code,
        })),
    )
    .await
    .unwrap();
    match read_message(&mut reuse_conn).await.unwrap().unwrap().body {
        MessageBody::PairResponse(resp) => assert!(!resp.approved),
        other => panic!("expected rejected pair_response, got {:?}", other),
    }
    drop(reuse_conn);

    // 3. Connect authenticated control session.
    let mut sess = connect_tls(server.local_addr, &identity.fingerprint_sha256).await;
    let hello = WireMessage::v1(MessageBody::Hello(Hello {
        client_id: "mac-test-1".into(),
        client_name: "Test Mac".into(),
        auth_token: auth_token.clone(),
        capabilities: Capabilities::default(),
        session: None,
    }));
    write_message(&mut sess, &hello).await.unwrap();

    match read_message(&mut sess).await.unwrap().unwrap().body {
        MessageBody::Welcome(w) => {
            assert!(w.control_enabled);
            assert!(!w.clipboard_enabled);
            assert_eq!(w.displays.len(), 2);
            assert_eq!(w.selected_display.as_ref().unwrap().id, "DISPLAY1");
        }
        other => panic!("expected welcome, got {:?}", other),
    }

    // 4. Ping/Pong heartbeat.
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 7,
            sent_at_ms: 1234,
        })),
    )
    .await
    .unwrap();
    match read_message(&mut sess).await.unwrap().unwrap().body {
        MessageBody::Pong(p) => assert_eq!(p.seq, 7),
        other => panic!("expected pong, got {:?}", other),
    }

    // 5. Hold a key and mouse button, move mouse, then send ReleaseAllInput.
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::MouseMoveAbs { x: 0.5, y: 0.5 },
        ))),
    )
    .await
    .unwrap();
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            2,
            InputEvent::Key {
                key: KeyCode::ControlLeft,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            3,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            },
        ))),
    )
    .await
    .unwrap();
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::ReleaseAllInput(ReleaseAllInput {
            reason: "window_blur".into(),
        })),
    )
    .await
    .unwrap();

    // Sync via Ping so we know prior messages were processed.
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 8,
            sent_at_ms: 1235,
        })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut sess).await.unwrap().unwrap();

    let recorded = mock_desktop.recorded_inputs();
    assert!(recorded.contains(&RecordedInput::Key {
        key: KeyCode::ControlLeft,
        pressed: false,
        repeat: false
    }));
    assert!(recorded.contains(&RecordedInput::MouseButton {
        button: MouseButton::Left,
        pressed: false
    }));

    // 6. Enable clipboard sync and verify Client -> Host + echo suppression + Host -> Client.
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle {
            enabled: true,
        })),
    )
    .await
    .unwrap();
    if RECONNECT_AFTER_GRANT {
        write_message(
            &mut sess,
            &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
                update_id: "u-mac-0".into(),
                source_device_id: "mac-test-1".into(),
                host_seq: None,
                text: "too early".into(),
            })),
        )
        .await
        .unwrap();
        match read_message(&mut sess).await.unwrap().unwrap().body {
            MessageBody::ClipboardAck(ack) => assert!(!ack.applied),
            other => panic!("expected clipboard_ack, got {:?}", other),
        }
        drop(sess);
        session_over(&runtime).await;
        sess = connect_tls(server.local_addr, &identity.fingerprint_sha256).await;
        write_message(&mut sess, &hello).await.unwrap();
        match read_message(&mut sess).await.unwrap().unwrap().body {
            MessageBody::Welcome(w) => assert!(w.control_enabled && w.clipboard_enabled),
            other => panic!("expected welcome, got {:?}", other),
        }
    }
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "u-mac-1".into(),
            source_device_id: "mac-test-1".into(),
            host_seq: None,
            text: "你好\nDeskPane".into(),
        })),
    )
    .await
    .unwrap();

    match read_message(&mut sess).await.unwrap().unwrap().body {
        MessageBody::ClipboardAck(ack) => {
            assert!(ack.applied);
            assert_eq!(ack.update_id, "u-mac-1");
            assert_eq!(ack.host_seq, 1);
        }
        other => panic!("expected clipboard_ack, got {:?}", other),
    }

    // Trigger genuine local Windows copy -> Client must receive host_seq = 2 (no echo of seq 1).
    mock_desktop.simulate_local_clipboard_copy("From Windows\r\nLine 2");
    match read_message(&mut sess).await.unwrap().unwrap().body {
        MessageBody::ClipboardUpdate(upd) => {
            assert_eq!(upd.host_seq, Some(2));
            assert_eq!(upd.text, "From Windows\r\nLine 2");
        }
        other => panic!("expected clipboard_update from host, got {:?}", other),
    }

    // 7. Hold key and abruptly drop connection -> Host must release key automatically.
    mock_desktop.clear_recorded_inputs();
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            9,
            InputEvent::Key {
                key: KeyCode::ShiftLeft,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            text_control_epoch: None,
            active: true,
            reason: "ready".into(),
        })),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(sess);
    tokio::time::sleep(Duration::from_millis(120)).await;

    let after_drop = mock_desktop.recorded_inputs();
    assert!(after_drop.contains(&RecordedInput::Key {
        key: KeyCode::ShiftLeft,
        pressed: false,
        repeat: false
    }));

    // 8. Revoke device and verify reconnect is rejected with Unauthorized.
    assert!(runtime.revoke_client("mac-test-1").await.unwrap());
    let mut revoked_conn = connect_tls(server.local_addr, &identity.fingerprint_sha256).await;
    write_message(
        &mut revoked_conn,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac-test-1".into(),
            client_name: "Test Mac".into(),
            auth_token,
            capabilities: Capabilities::default(),
            session: None,
        })),
    )
    .await
    .unwrap();
    match read_message(&mut revoked_conn).await.unwrap().unwrap().body {
        MessageBody::Error(err) => assert_eq!(err.code, ErrorCode::Unauthorized),
        other => panic!("expected unauthorized error, got {:?}", other),
    }

    // Verify display change helper doesn't panic.
    mock_desktop.set_displays(vec![DisplayInfo {
        id: "DISPLAY1".into(),
        name: "Primary".into(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: 1.0,
        is_primary: true,
    }]);

    server.shutdown().await;
}

#[tokio::test]
async fn clipboard_permission_follows_the_saved_state_of_each_device() {
    use deskpane_host::{config::PairedClient, session::handle_connection};
    let tmp = TempDir::new().unwrap();
    let store = HostStore::new(tmp.path()).unwrap();
    let mut state = store.load_state().unwrap();
    for id in ["a", "b"] {
        state.paired_clients.push(PairedClient {
            kind: Default::default(),
            client_id: id.into(),
            client_name: id.into(),
            auth_token: format!("{id}-token"),
            clipboard_enabled: true,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
    }
    store.save_state(&state).unwrap();
    let host = |state| {
        let store = HostStore::new(tmp.path()).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        Arc::new(HostRuntime::new(store, state, desktop, false, None))
    };
    let running = host(state.clone());
    let identity = store.load_or_generate_tls("test").unwrap();
    let server = start_tls_server("127.0.0.1:0", &identity, running.clone())
        .await
        .unwrap();
    let hello = Hello {
        client_id: "a".into(),
        client_name: "a".into(),
        auth_token: "a-token".into(),
        capabilities: Capabilities {
            clipboard_text: true,
            ..Default::default()
        },
        session: None,
    };
    let connect = || async {
        let (mut client, stream) = tokio::io::duplex(64 * 1024);
        tokio::spawn(handle_connection(stream, running.clone()));
        write_message(
            &mut client,
            &WireMessage::v1(MessageBody::Hello(hello.clone())),
        )
        .await
        .unwrap();
        assert!(matches!(
            read_message(&mut client).await.unwrap().unwrap().body,
            MessageBody::Welcome(w) if w.clipboard_enabled
        ));
        client
    };
    let mut client = connect().await;
    let mut seq = 0;
    // Whether the session accepts clipboard text right now.
    macro_rules! accepts {
        () => {{
            seq += 1;
            let update = ClipboardUpdate {
                update_id: format!("update-{seq}"),
                source_device_id: "a".into(),
                host_seq: None,
                text: format!("text {seq}"),
            };
            write_message(
                &mut client,
                &WireMessage::v1(MessageBody::ClipboardUpdate(update)),
            )
            .await
            .unwrap();
            loop {
                if let MessageBody::ClipboardAck(ack) =
                    read_message(&mut client).await.unwrap().unwrap().body
                {
                    break ack.applied;
                }
            }
        }};
    }
    let saved = |id: &str| {
        let state = store.load_state().unwrap();
        let client = state.paired_clients.into_iter().find(|c| c.client_id == id);
        client.unwrap().clipboard_enabled
    };
    assert!(accepts!());

    // Another process changes the other device, then this one.
    let other = host(state);
    assert!(other
        .set_clipboard_enabled("b", "b-token", false)
        .await
        .unwrap());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(accepts!());
    assert!(!other
        .set_clipboard_enabled("a", "wrong", false)
        .await
        .unwrap());
    assert!(other
        .set_clipboard_enabled("a", "a-token", false)
        .await
        .unwrap());
    assert!(other
        .set_clipboard_enabled("b", "b-token", true)
        .await
        .unwrap());
    tokio::time::timeout(Duration::from_secs(5), async {
        while accepts!() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();

    // A failure to save withdraws at once, is saved later, and never grants.
    let toggle =
        |enabled| WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle { enabled }));
    // Turns it back on for the client that was refused.
    macro_rules! granted {
        () => {{
            write_message(&mut client, &toggle(true)).await.unwrap();
            if RECONNECT_AFTER_GRANT {
                assert!(!accepts!());
                drop(client);
                session_over(&running).await;
                client = connect().await;
            }
            assert!(accepts!() && saved("a"));
        }};
    }
    granted!();
    let path = tmp.path().join("host_state.json");
    let kept = tmp.path().join("kept.json");
    std::fs::rename(&path, &kept).unwrap();
    write_message(&mut client, &toggle(false)).await.unwrap();
    assert!(!accepts!());
    write_message(&mut client, &toggle(true)).await.unwrap();
    assert!(!accepts!());
    // A rejected copy can precede completion of the asynchronous grant.
    // Wait for a later save on the same Host without superseding A’s grant.
    running.set_clipboard_enabled("b", "b-token", true).await.unwrap_err();
    std::fs::rename(&kept, &path).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while saved("a") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(!accepts!() && saved("b"));

    // The same when the state can still be read but not written.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let writable = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(tmp.path(), mode).unwrap()
        };
        granted!();
        writable(0o500);
        write_message(&mut client, &toggle(false)).await.unwrap();
        assert!(!accepts!());
        write_message(&mut client, &toggle(true)).await.unwrap();
        assert!(!accepts!());
        // A rejected copy can precede completion of the asynchronous grant.
        // Wait for a later save on the same Host without superseding A’s grant.
        running.set_clipboard_enabled("b", "b-token", true).await.unwrap_err();
        assert!(saved("a") && saved("b"));
        writable(0o700);
        tokio::time::timeout(Duration::from_secs(5), async {
            while saved("a") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(!accepts!() && saved("b"));
    }
    server.shutdown().await;
}

/// Real Host processes on one state directory, driven through their consoles.
#[cfg(unix)]
mod processes {
    use super::*;
    use deskpane_host::config::PairedClient;
    use deskpane_protocol::SessionRequest;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
    use tokio::process::{Child, ChildStdin, ChildStdout, Command};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(30);

    fn state_dir(devices: &[&str]) -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients = devices
            .iter()
            .map(|id| PairedClient {
                kind: Default::default(),
                client_id: (*id).into(),
                client_name: "test".into(),
                auth_token: format!("{id}-token"),
                clipboard_enabled: false,
                gamepad_enabled: false,
                gamepad_revision: 0,
                terminal_enabled: true,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            })
            .collect();
        store.save_state(&state).unwrap();
        dir
    }

    fn command(dir: &TempDir) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_deskpane-host"));
        cmd.env("DESKPANE_LOOPBACK_ONLY", "1")
            .arg("--state-dir")
            .arg(dir.path())
            .kill_on_drop(true);
        cmd
    }

    async fn one_shot(dir: &TempDir, args: &[&str]) -> (bool, String) {
        let out = command(dir).args(args).output().await.unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(text).unwrap())
    }

    fn devices(dir: &TempDir) -> Vec<String> {
        let state = HostStore::new(dir.path()).unwrap().load_state().unwrap();
        state
            .paired_clients
            .into_iter()
            .map(|c| c.client_id)
            .collect()
    }

    struct Host {
        child: Child,
        stdin: ChildStdin,
        stdout: Lines<BufReader<ChildStdout>>,
        addr: std::net::SocketAddr,
        fingerprint: String,
    }

    impl Host {
        async fn start(mut cmd: Command) -> Self {
            let mut child = cmd
                .args(["--listen", "127.0.0.1:0", "--print-ready-json"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
            let ready = timeout(WAIT, stdout.next_line()).await.unwrap();
            let ready: serde_json::Value =
                serde_json::from_str(&ready.unwrap().expect("Host exited early")).unwrap();
            Self {
                child,
                stdin,
                stdout,
                addr: ready["listen_addr"].as_str().unwrap().parse().unwrap(),
                fingerprint: ready["cert_fingerprint"].as_str().unwrap().into(),
            }
        }

        async fn console(&mut self, line: &str, reply: &str) {
            let line = format!("{line}\n");
            self.stdin.write_all(line.as_bytes()).await.unwrap();
            let answer = timeout(WAIT, self.stdout.next_line()).await.unwrap();
            let answer = answer.unwrap().unwrap();
            assert!(answer.starts_with(reply), "{answer}");
        }

        async fn quit(mut self) {
            self.stdin.write_all(b"quit\n").await.unwrap();
            assert!(timeout(WAIT, self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success());
        }

        async fn terminal(&self, device: &str) -> Session {
            let mut stream = connect_tls(self.addr, &self.fingerprint).await;
            let hello = Hello {
                client_id: device.into(),
                client_name: "test".into(),
                auth_token: format!("{device}-token"),
                capabilities: Capabilities {
                    terminal: true,
                    ..Default::default()
                },
                session: Some(SessionRequest::Terminal {
                    cols: 80,
                    rows: 24,
                    resume: None,
                }),
            };
            write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello)))
                .await
                .unwrap();
            Session(stream)
        }

        async fn refuses(&self, device: &str) {
            self.terminal(device).await.ends(WAIT).await;
        }
    }

    struct Session(tokio_rustls::client::TlsStream<TcpStream>);

    impl Session {
        /// The first message that is not terminal output.
        async fn next(&mut self, limit: Duration) -> MessageBody {
            timeout(limit, async {
                loop {
                    match read_message(&mut self.0).await.unwrap().unwrap().body {
                        MessageBody::TerminalOutput(_) => (),
                        body => return body,
                    }
                }
            })
            .await
            .unwrap()
        }

        async fn opened(mut self) -> Self {
            assert!(matches!(self.next(WAIT).await, MessageBody::Welcome(_)));
            self
        }

        async fn ends(&mut self, limit: Duration) {
            let end = self.next(limit).await;
            assert!(
                matches!(&end, MessageBody::Error(e) if e.code == ErrorCode::Unauthorized),
                "{end:?}"
            );
        }

        async fn works(&mut self) {
            let ping = Ping {
                seq: 7,
                sent_at_ms: 0,
            };
            write_message(&mut self.0, &WireMessage::v1(MessageBody::Ping(ping)))
                .await
                .unwrap();
            assert!(matches!(self.next(WAIT).await, MessageBody::Pong(p) if p.seq == 7));
        }
    }

    #[tokio::test]
    async fn console_pause_explains_read_only_viewing_and_preserves_pairing() {
        let dir = state_dir(&["paired"]);
        let mut cmd = command(&dir);
        cmd.args(["--mock-desktop", "serve"]);
        let mut host = Host::start(cmd).await;
        let notice = "Remote control PAUSED. Paired devices can still view the desktop, except on Linux where screen sharing also stops.";
        for command in ["control off", "pair", "session-key", "code", "code --long-term"] {
            host.console(command, notice).await;
        }
        assert_eq!(devices(&dir), ["paired"]);
        host.console("control on", "Remote control ENABLED").await;
        host.quit().await;
    }

    #[tokio::test]
    async fn console_revokes_the_exact_legacy_id_and_disconnects_only_its_session() {
        let dir = state_dir(&["a", "a old"]);
        let mut cmd = command(&dir);
        cmd.args(["--mock-desktop", "serve"]);
        let mut host = Host::start(cmd).await;
        let mut prefix = host.terminal("a").await.opened().await;
        let mut legacy = host.terminal("a old").await.opened().await;
        host.console(r#"revoke "a old""#, "Revoked a old").await;
        legacy.ends(Duration::from_secs(5)).await;
        host.refuses("a old").await;
        prefix.works().await;
        assert_eq!(devices(&dir), ["a"]);
        host.quit().await;
    }

    #[tokio::test]
    async fn console_and_offline_revocations_both_survive_a_restart() {
        let dir = state_dir(&["a", "b", "c"]);
        let serve = || {
            let mut cmd = command(&dir);
            cmd.args(["--mock-desktop", "serve"]);
            cmd
        };
        let mut host = Host::start(serve()).await;
        let mut a = host.terminal("a").await.opened().await;
        let mut b = host.terminal("b").await.opened().await;
        let mut c = host.terminal("c").await.opened().await;

        assert!(one_shot(&dir, &["revoke", "b"]).await.0);
        b.ends(Duration::from_secs(5)).await;
        a.works().await;
        c.works().await;
        host.console("control on", "Remote control ENABLED").await;
        host.console("terminal allow a", "").await;
        assert_eq!(devices(&dir), ["a", "c"]);

        host.console("revoke a", "Revoked a").await;
        a.ends(Duration::from_secs(5)).await;
        c.works().await;
        assert_eq!(devices(&dir), ["c"]);
        host.quit().await;

        let host = Host::start(serve()).await;
        host.refuses("a").await;
        host.refuses("b").await;
        host.terminal("c").await.opened().await;
        host.quit().await;
    }

    /// Only the policy of the process. No device asks for the desktop, so the
    /// portal is never contacted.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_running_on_demand_host_keeps_its_revocations() {
        let shared = format!("iroh:{}", "a".repeat(64));
        let dir = state_dir(&[&shared, "b", "c"]);
        let serve = || {
            let mut cmd = command(&dir);
            cmd.args([
                "serve",
                "--on-demand",
                "--no-relay",
                "--share-with",
                &shared,
            ])
            .env("XDG_CURRENT_DESKTOP", "KDE")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("WAYLAND_DISPLAY", "wayland-deskpane-test")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env_remove("GAMESCOPE_WAYLAND_DISPLAY");
            cmd
        };
        assert!(one_shot(&dir, &["revoke", "c"]).await.0);
        let mut host = Host::start(serve()).await;
        host.refuses("c").await;
        let mut b = host.terminal("b").await.opened().await;
        // Its console is the place to revoke while it runs.
        let (ok, text) = one_shot(&dir, &["revoke", "b"]).await;
        assert!(!ok && text.contains("Nothing was saved"), "{text}");
        assert_eq!(devices(&dir), [shared.as_str(), "b"]);
        b.works().await;
        host.console("revoke b", "Revoked b").await;
        b.ends(Duration::from_secs(5)).await;
        assert_eq!(devices(&dir), [shared.as_str()]);
        host.quit().await;
        let host = Host::start(serve()).await;
        host.refuses("b").await;
        host.quit().await;
    }
}
