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
use deskpane_gpui::transport::tls::TlsTcpTransport;
use deskpane_gpui::transport::HostTransport;
use deskpane_host::config::{HostState, HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::remote_app::{MockRemoteAppBackend, RemoteAppBackend};
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use deskpane_protocol::{KeyCode, MouseButton};
use tokio::time::timeout;

async fn wait_ready(
    rx: &async_channel::Receiver<RemoteAppSessionEvent>,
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
    let mut rt = HostRuntime::new(store, state.clone(), desktop, false, None);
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
    };

    let (bridge, _shared, _wakeup, _events) = NativeBridge::decode_only();
    let fav_store = RemoteAppFavoritesStore::new(dir.path().join("favorites.json"));
    let manager = Arc::new(RemoteAppManager::with_favorites(Arc::new(bridge), fav_store));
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
    assert!(manager
        .send_window_mouse(
            launched_handle.session_id(),
            &s1.window.window_id,
            ScopedWindowMouseAction::Button {
                button: MouseButton::Left,
                pressed: true,
                at: Some((0.5, 0.5)),
            }
        )
        .is_ok());

    // 4. Disconnecting launched session keeps remote Calculator running AND leaves Notepad live.
    assert!(manager.disconnect_remote_app(launched_handle.session_id()));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(manager.list_remote_app_sessions().len(), 1);
    assert!(mock_apps.inspect_window(&s1.window.window_id).is_some());
    assert!(attached_handle.is_connected());

    // 5. Unconfirmed quit fails closed; confirmed quit gracefully closes Notepad.
    assert!(matches!(
        manager.quit_remote_app(attached_handle.session_id(), false).await,
        Err(RemoteAppError::QuitUnconfirmed)
    ));
    let quit_res = manager
        .quit_remote_app(attached_handle.session_id(), true)
        .await
        .expect("confirmed quit");
    assert!(quit_res.accepted && quit_res.closed);
    assert!(mock_apps.inspect_window(&existing_window_id).is_none());

    manager.disconnect_remote_app(attached_handle.session_id());
    server.shutdown().await;
}
