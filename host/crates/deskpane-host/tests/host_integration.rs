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

#[tokio::test]
async fn managed_gate_drops_stalled_sessions_releases_inputs_and_rejects_reconnect() {
    use deskpane_host::{config::PairedClient, session::handle_connection};
    let tmp = TempDir::new().unwrap();
    let store = HostStore::new(tmp.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        client_id: "test".into(),
        client_name: "VM".into(),
        auth_token: "token".into(),
        clipboard_enabled: true,
        terminal_enabled: true,
        paired_at_unix: 1,
    });
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, desktop.clone(), false, None);
    let gate = tokio::sync::watch::channel(true).0;
    rt.service_gate = Some(gate.clone());
    let host = Arc::new(rt);
    let hello = |token: &str| {
        WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "test".into(),
            client_name: "VM".into(),
            auth_token: token.into(),
            capabilities: Capabilities::default(),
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
    let (mut bad, rejected) = connect();
    write_message(&mut bad, &hello("wrong")).await.unwrap();
    assert!(
        matches!(read_message(&mut bad).await.unwrap().unwrap().body,
        MessageBody::Error(e) if e.code == ErrorCode::Unauthorized)
    );
    rejected.await.unwrap();
    assert!(desktop.recorded_inputs().is_empty());

    let (mut client, running) = connect();
    write_message(&mut client, &hello("token")).await.unwrap();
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
    write_message(&mut reconnected, &hello("token")).await.unwrap();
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
    let mut rt = HostRuntime::new(store, state, mock_desktop.clone(), true, None);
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
    write_message(
        &mut sess,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac-test-1".into(),
            client_name: "Test Mac".into(),
            auth_token: auth_token.clone(),
            capabilities: Capabilities::default(),
            session: None,
        })),
    )
    .await
    .unwrap();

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
