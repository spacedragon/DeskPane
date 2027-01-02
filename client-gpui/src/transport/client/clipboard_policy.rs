//! A real authenticated QUIC session with ephemeral keys and a synthetic desktop.
use super::*;
use crate::transport::IrohTransport;
use deskpane_host::{
    config::{HostStore, PairedClient},
    desktop::mock::MockDesktopBackend,
    iroh_server::IrohServer,
    local::{LocalHost, Request},
    service_clipboard::ServiceClipboard,
    session::HostRuntime,
};
use deskpane_protocol::ClipboardToggle;
use tokio::time::{sleep, timeout};

#[tokio::test]
async fn host_clipboard_switch_over_quic() {
    if !deskpane_iroh::loopback_only() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "transport::client::clipboard_policy::host_clipboard_switch_over_quic",
            ])
            .env(deskpane_iroh::LOOPBACK_VAR, "1")
            .output()
            .unwrap();
        let output =
            String::from_utf8_lossy(&result.stdout) + String::from_utf8_lossy(&result.stderr);
        assert!(
            result.status.success() && output.contains("1 passed"),
            "{output}"
        );
        return;
    }
    timeout(Duration::from_secs(20), exercise()).await.unwrap();
}

async fn exercise() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("client.key");
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: deskpane_iroh::device_id(deskpane_iroh::load_secret(&key).unwrap().public()),
        client_name: "fixture".into(),
        auth_token: "fixture".into(),
        clipboard_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let mut runtime = HostRuntime::new(
        store,
        state,
        Arc::new(MockDesktopBackend::default()),
        None,
    );
    runtime.service_gate = Some(tokio::sync::watch::channel(true).0);
    runtime.service_clipboard = Some(ServiceClipboard::new(true, || true));
    let runtime = Arc::new(runtime);
    let relay = runtime.service_clipboard.as_ref().unwrap();
    let host = LocalHost::new(runtime.clone(), String::new(), None, || None);
    let server = IrohServer::start_with_options(runtime.clone(), 0, true)
        .await
        .unwrap()
        .unwrap();
    assert!(server.bound_sockets().iter().all(|a| a.ip().is_loopback()));
    let ticket = loop {
        if let Some(ticket) = server.status().ticket {
            break ticket;
        }
        sleep(Duration::from_millis(10)).await;
    };
    let record = PairedHostRecord {
        host_id: format!("iroh:{}", server.status().endpoint_id),
        host_name: "fixture".into(),
        address: format!("iroh:{ticket}"),
        port: 0,
        cert_fingerprint: server.status().endpoint_id,
        auth_token: "fixture".into(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    let (client, events) = HostSessionClient::new(Arc::new(IrohTransport::new(key)));
    let connect = async || {
        client.connect(record.clone(), "fixture".into(), "fixture".into());
        loop {
            match events.recv().await.unwrap() {
                HostClientEvent::Connected {
                    welcome, session_id,
                    transport: TransportKind::Iroh,
                    ..
                } => break (session_id, welcome),
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
    };
    let toggle = |enabled| {
        client.send(WireMessage::v1(MessageBody::ClipboardToggle(
            ClipboardToggle { enabled },
        )))
    };
    let control = |session, welcome: &Welcome| {
        let mut input = crate::model::input::InputSessionController::default();
        input.set_host_state(true, welcome.control_enabled);
        input.set_user_control_enabled(true);
        let ready = input.set_video_signal_active(true);
        drop(client.queue_control(ready, &input, Some((session, welcome.capabilities.text_control_epoch.unwrap()))));
    };
    // As a Host of an earlier version, which had a switch for every device.
    let switch = async |allowed| {
        runtime.set_clipboard_allowed(allowed).await.unwrap();
        let snapshot = host.apply(Request::Status {}).await.unwrap();
        assert_eq!(snapshot.clipboard_allowed, allowed);
        let saved = runtime.store.load_state().unwrap();
        assert_eq!(saved.clipboard_blocked, !allowed);
        assert!(saved.paired_clients[0].clipboard_enabled);
    };
    let send = |grant: &TextGrant, text: &str| {
        client.send_clipboard_text(
            grant,
            WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
                update_id: text.into(),
                text: text.into(),
                host_seq: None,
                source_device_id: "fixture".into(),
            })),
        )
    };
    let applied = async |text: &str| loop {
        if let HostClientEvent::ClipboardAck(session_id, ack) = events.recv().await.unwrap() {
            assert!(client.is_current_session(session_id));
            assert_eq!(ack.update_id, text);
            break ack.applied;
        }
    };
    let receive = async |text: &str| {
        loop {
            if let Some(write) = relay.take_write() {
                assert_eq!(write.text, text);
                write.result.send(true).unwrap();
                break;
            }
            sleep(Duration::from_millis(1)).await;
        }
        assert!(applied(text).await);
    };
    let (session, welcome) = connect().await;
    assert!(welcome.clipboard_enabled);
    assert!(
        welcome
            .capabilities
            .clipboard_policy
            .is_some_and(|g| g != 0)
    );
    control(session, &welcome);
    let first = client.grant_clipboard_text().unwrap();
    assert!(send(&first, "initial"));
    receive("initial").await;
    // The notice can reach the client before the Host finishes saving.
    assert!(!client.clipboard_off_on_host());
    switch(false).await;
    assert_eq!(relay.generation(), 0);
    let wait_policy = async |allowed| {
        loop {
            match events.recv().await.unwrap() {
                HostClientEvent::ClipboardPolicyChanged(_) => {
                    if client.grant_clipboard_text().is_some() == allowed {
                        break;
                    }
                }
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                HostClientEvent::ClipboardAck(..) => panic!("unexpected text reached the Host"),
                _ => {}
            }
        }
    };
    wait_policy(false).await;
    assert!(client.clipboard_off_on_host(), "the user hears why");
    assert!(!first.is_live());
    assert!(!send(&first, "closed A"));
    toggle(true);
    assert!(client.grant_clipboard_text().is_none());
    assert!(!send(&first, "closed B"));
    client.disconnect();
    host.wait_until_released().await;

    let (session, welcome) = connect().await;
    assert!(!welcome.clipboard_enabled);
    assert_eq!(welcome.capabilities.clipboard_policy, Some(0));
    assert!(welcome.capabilities.clipboard_text);
    control(session, &welcome);
    toggle(true); // Restore the saved preference as the controller would.
    assert!(client.grant_clipboard_text().is_none());
    assert!(client.clipboard_off_on_host());
    switch(true).await;
    wait_policy(true).await;
    assert!(!client.clipboard_off_on_host());
    let restored = client.grant_clipboard_text().unwrap();
    assert!(!send(&first, "copied while closed"));
    assert!(send(&restored, "restored"));
    receive("restored").await;

    // The session may observe both changes together.
    switch(false).await;
    switch(true).await;
    wait_policy(true).await;
    assert!(!restored.is_live());
    assert!(!send(&restored, "stale"));
    // A local explicit opt-in does not wait for another policy round trip.
    // Only a Linux Host counts it as a new policy, which it has to announce.
    #[cfg(target_os = "linux")]
    let policy = || client.active.lock().as_ref().unwrap().outbound.lock().clipboard_policy;
    #[cfg(target_os = "linux")]
    let before = policy();
    toggle(false);
    assert!(client.grant_clipboard_text().is_none());
    toggle(true);
    #[cfg(target_os = "linux")]
    while policy() == before || policy() == Some(0) {
        sleep(Duration::from_millis(1)).await;
    }
    let fresh = client.grant_clipboard_text().unwrap();
    assert!(send(&fresh, "first after local opt-in"));
    receive("first after local opt-in").await;
    client.disconnect();
    host.wait_until_released().await;
    server.shutdown().await;
}
