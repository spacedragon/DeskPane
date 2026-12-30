use super::*;
use crate::bridge::NativeBridge;
use crate::remote_app::RemoteAppFavoritesStore;
use crate::transport::client::{shared_runtime, shutdown::Pipe};
use deskpane_host::{
    config::{HostState, HostStore, PairedClient},
    desktop::mock::MockDesktopBackend,
    remote_app::MockRemoteAppBackend,
    session::{HostRuntime, handle_connection},
};
use deskpane_protocol::RemoteAppLifecycleState;
use gpui_kit::{
    Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Render, TestAppContext, Window, point,
    size,
};
use std::time::Duration;

// Render the same GPUI button as the catalog and favorites. A pipe lets
// the test hold a handshake open or complete it between two mouse clicks.
struct LaunchProbe {
    manager: Arc<RemoteAppManager>,
    record: PairedHostRecord,
    pipe: Arc<Pipe>,
}

impl Render for LaunchProbe {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let manager = self.manager.clone();
        let record = self.record.clone();
        let pipe = self.pipe.clone();
        launch_button(
            Button::new("launch").label("Launch").small(),
            manager.clone(),
            record.host_id.clone(),
            "app:calculator".into(),
            move |_, app_id, _| {
                manager
                    .launch_remote_app(
                        record.clone(),
                        "mac".into(),
                        "Mac".into(),
                        app_id,
                        pipe.clone(),
                    )
                    .unwrap();
            },
        )
    }
}

#[test]
fn launch_clicks_coalesce_until_welcome_and_allow_another_instance_or_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = HostState::default();
    state.paired_clients.push(PairedClient {
        kind: deskpane_protocol::code::Kind::App,
        client_id: "mac".into(),
        client_name: "Mac".into(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        terminal_enabled: false,
        file_transfer_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let record = PairedHostRecord {
        host_id: state.host_id.clone(),
        host_name: "Host".into(),
        address: "127.0.0.1".into(),
        port: 1,
        cert_fingerprint: "test".into(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
    };
    let apps = Arc::new(MockRemoteAppBackend::with_sample_apps());
    let mut host = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
    host.remote_app_backend = apps.clone();
    let host = Arc::new(host);
    let (bridge, _, _, _) = NativeBridge::decode_only();
    let manager = Arc::new(RemoteAppManager::with_favorites(
        Arc::new(bridge),
        RemoteAppFavoritesStore::new(dir.path().join("favorites.json")),
    ));
    let (tx, peers) = async_channel::unbounded();
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (_, cx) = app.add_window_view(|_, _| LaunchProbe {
        manager: manager.clone(),
        record: record.clone(),
        pipe: Arc::new(Pipe(tx)),
    });
    cx.simulate_resize(size(px(200.), px(80.)));
    cx.run_until_parked();
    let position = point(px(12.), px(12.));
    cx.simulate_mouse_move(position, None, Modifiers::none());
    let mut click = |click_count| {
        cx.simulate_event(MouseDownEvent {
            position,
            button: MouseButton::Left,
            modifiers: Modifiers::none(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position,
            button: MouseButton::Left,
            modifiers: Modifiers::none(),
            click_count,
        });
    };
    let next = || {
        shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(3), peers.recv())
                .await
                .unwrap()
                .unwrap()
        })
    };
    let ready = |count| {
        shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let sessions = manager.list_remote_app_sessions();
                    if sessions.len() == count
                        && sessions
                            .iter()
                            .all(|s| s.lifecycle == RemoteAppLifecycleState::Active)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        })
    };

    click(1);
    let first = next();
    click(2);
    click(1); // another single click while the same handshake is pending
    assert_eq!(manager.list_remote_app_sessions().len(), 1);
    assert!(manager.accept_panel_launch("other-host", "app:calculator", 1));
    assert!(manager.accept_panel_launch(&record.host_id, "app:notepad", 1));
    assert!(!manager.accept_panel_launch(&record.host_id, "app:calculator", 1));
    shared_runtime().spawn(handle_connection(first, host.clone()));
    ready(1);
    click(2); // a fast reply before the second half of a double click
    assert_eq!(manager.list_remote_app_sessions().len(), 1);

    click(1);
    drop(next()); // a failed second launch must not poison future clicks
    ready(1);
    click(1);
    shared_runtime().spawn(handle_connection(next(), host));
    ready(2);
    let sessions = manager.list_remote_app_sessions();
    assert_ne!(sessions[0].window.pid, sessions[1].window.pid);
    assert_eq!(
        apps.state
            .lock()
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.pid != 4100)
            .count(),
        2
    );
    assert!(peers.is_empty());
    manager.disconnect_host_sessions(&record.host_id);
}
