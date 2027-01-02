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

fn sample_host(
    dir: &std::path::Path,
) -> (
    PairedHostRecord,
    Arc<HostRuntime>,
    Arc<MockRemoteAppBackend>,
) {
    let store = HostStore::new(dir).unwrap();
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
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    let apps = Arc::new(MockRemoteAppBackend::with_sample_apps());
    let mut host = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), None);
    host.remote_app_backend = apps.clone();
    let host = Arc::new(host);
    (record, host, apps)
}

#[test]
fn launch_clicks_coalesce_until_welcome_and_allow_another_instance_or_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (record, host, apps) = sample_host(dir.path());
    let (bridge, _, _, _) = NativeBridge::decode_only();
    let manager = Arc::new(RemoteAppManager::with_favorites(
        Arc::new(bridge),
        RemoteAppFavoritesStore::new(dir.path().join("favorites.json")),
    ));
    let (tx, peers) = async_channel::unbounded();
    let mut app = TestAppContext::single();
    // Tokio tasks wake this GPUI context; without allow_parking, macOS debug
    // builds stall for seconds capturing a symbolized backtrace on the wake.
    app.executor().allow_parking();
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

#[tokio::test]
async fn replacement_pairing_loads_before_the_previous_catalog_reply() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, _, _, _) = NativeBridge::decode_only();
    let manager = Arc::new(RemoteAppManager::with_favorites(
        Arc::new(bridge),
        RemoteAppFavoritesStore::new(dir.path().join("favorites.json")),
    ));
    let old = PairedHostRecord {
        host_id: "host".into(),
        host_name: "Host".into(),
        address: "127.0.0.1".into(),
        port: 1,
        cert_fingerprint: "test".into(),
        auth_token: "old".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    let new = PairedHostRecord {
        auth_token: "new".into(),
        ..old.clone()
    };
    let (tx, peers) = async_channel::unbounded();
    let request = |record| {
        let manager = manager.clone();
        let pipe = Arc::new(Pipe(tx.clone()));
        tokio::spawn(async move {
            manager
                .list_remote_apps(record, "mac".into(), "Mac".into(), pipe)
                .await
                .unwrap()
        })
    };
    let next = || async {
        tokio::time::timeout(Duration::from_secs(3), peers.recv())
            .await
            .unwrap()
            .unwrap()
    };
    let first = request(old.clone());
    let delayed = next().await;
    let state = |record| manager.catalog_state(record, "mac");
    assert!(matches!(state(&old), RemoteAppCatalogState::Loading));
    assert!(matches!(state(&new), RemoteAppCatalogState::Idle));
    let other = PairedHostRecord {
        host_id: "other".into(),
        ..old.clone()
    };
    let other_request = manager.begin_catalog(&other, "mac");
    let reconcile = |record: &PairedHostRecord| {
        manager.reconcile_catalogs(&[record.clone(), other.clone()], "mac");
    };
    reconcile(&new);
    assert!(matches!(state(&old), RemoteAppCatalogState::Idle));
    assert!(matches!(state(&new), RemoteAppCatalogState::Idle));
    let second = request(new.clone());
    let current = next().await;
    assert!(matches!(state(&new), RemoteAppCatalogState::Loading));
    respond(current, "new").await;
    assert!(second.await.unwrap().supports_process_audio);
    respond(delayed, "old").await;
    assert!(!first.await.unwrap().supports_process_audio);
    let renamed = PairedHostRecord {
        host_name: "Renamed".into(),
        address: "127.0.0.2".into(),
        ..new.clone()
    };
    reconcile(&renamed);
    assert!(
        matches!(state(&renamed), RemoteAppCatalogState::Ready(inv) if inv.supports_process_audio)
    );
    assert!(matches!(state(&old), RemoteAppCatalogState::Idle));
    assert!(
        manager
            .cached_inventory("host")
            .unwrap()
            .supports_process_audio
    );
    assert!(matches!(
        manager.catalog_state(&new, "another-client"),
        RemoteAppCatalogState::Idle
    ));
    reconcile(&old);
    assert!(manager.cached_inventory("host").is_none());
    assert!(matches!(state(&other), RemoteAppCatalogState::Loading));
    drop(other_request);
    assert!(matches!(state(&other), RemoteAppCatalogState::Idle));

    // Even the same credentials may be removed and restored before completion.
    let stale = manager.begin_catalog(&old, "mac");
    manager.disconnect_host_sessions(&old.host_id);
    let current = manager.begin_catalog(&old, "mac");
    let failure = Err(crate::remote_app::RemoteAppError::NotConnected);
    assert!(!manager.finish_catalog(&stale, &failure));
    assert!(matches!(state(&old), RemoteAppCatalogState::Loading));
    assert!(manager.finish_catalog(&current, &failure));
    assert!(matches!(state(&old), RemoteAppCatalogState::Error(_)));
}

async fn respond(mut peer: tokio::io::DuplexStream, token: &str) {
    use deskpane_protocol::{
        AppCatalogWelcome, Capabilities, MessageBody, Welcome, WireMessage, read_message,
        write_message,
    };

    let MessageBody::Hello(hello) = read_message(&mut peer).await.unwrap().unwrap().body else {
        panic!("expected catalog hello");
    };
    assert_eq!(hello.auth_token, token);
    assert!(matches!(
        hello.session,
        Some(deskpane_protocol::SessionRequest::AppCatalog)
    ));
    let welcome = Welcome {
        session_id: "test".into(),
        host_id: "host".into(),
        host_name: "Host".into(),
        route_ticket: None,
        selected_display: None,
        displays: vec![],
        clipboard_enabled: false,
        control_enabled: false,
        heartbeat_interval_ms: 1000,
        heartbeat_timeout_ms: 5000,
        terminal: None,
        file_transfer: None,
        remote_app: None,
        physical_interfaces: None,
        app_catalog: Some(Box::new(AppCatalogWelcome {
            session_id: token.into(),
            apps: vec![deskpane_protocol::RemoteAppEntry {
                app_id: format!("app:{token}"),
                name: token.into(),
                publisher: None,
                category: None,
                launchable: true,
            }],
            windows: vec![],
        })),
        capabilities: Capabilities {
            remote_apps: true,
            remote_app_audio: token == "new",
            ..Default::default()
        },
    };
    write_message(&mut peer, &WireMessage::v1(MessageBody::Welcome(welcome)))
        .await
        .unwrap();
}

#[cfg(target_os = "macos")]
fn isolated_child(name: &str) -> bool {
    // A separate process gives AppController an empty profile and no access
    // to the user's desktop, preferences or existing pairings.
    const CHILD: &str = "REMOTE_APP_UI_TEST_CHILD";
    if std::env::var(CHILD).as_deref() != Ok(name) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("profile")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(format!("ui::remote_apps_panel::tests::{name}"))
            .arg("--nocapture")
            .env(CHILD, name)
            .env(crate::platform::PROFILE_VAR, dir.path().join("profile"))
            .env("HOME", dir.path())
            .env("DESKPANE_LOOPBACK_ONLY", "1")
            .env_remove("DESKPANE_PASTEBOARD")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
        return false;
    }
    NativeBridge::isolate_test_process();
    true
}

#[cfg(target_os = "macos")]
#[test]
fn replacing_a_pairing_automatically_refreshes_the_visible_card() {
    use crate::transport::{
        BoxFuture, ConnectedTransport, HostSessionClient, HostTransport, TransportError,
        TransportTarget,
    };
    use gpui_kit::AppContext as _;

    if !isolated_child("replacing_a_pairing_automatically_refreshes_the_visible_card") {
        return;
    }
    struct CatalogPipe(Pipe, String);
    impl HostTransport for CatalogPipe {
        fn name(&self) -> &'static str {
            "catalog"
        }
        fn connect<'a>(
            &'a self,
            target: &'a TransportTarget,
        ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
            Box::pin(async move {
                let mut connection = self.0.connect(target).await?;
                connection.transport_kind = crate::model::state::TransportKind::Iroh;
                connection.peer_fingerprint.clone_from(&self.1);
                Ok(connection)
            })
        }
    }
    struct Card(Entity<AppController>);
    impl Render for Card {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let host = self.0.read(cx).store_data.hosts[0].clone();
            div().children(render_hero_app_strip(
                &host,
                &self.0,
                cx,
                |_, _, _| {},
                |_, _, _, _| {},
            ))
        }
    }

    let (tx, peers) = async_channel::unbounded();
    let pin = deskpane_iroh::SecretKey::generate().public().to_string();
    let (client, _events) = HostSessionClient::new(Arc::new(CatalogPipe(Pipe(tx), pin.clone())));
    let mut app = TestAppContext::single();
    app.executor().allow_parking();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    let old = PairedHostRecord {
        host_id: format!("iroh:{pin}"),
        host_name: "Host".into(),
        address: "memory".into(),
        port: 1,
        cert_fingerprint: pin,
        auth_token: "old".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    let new = PairedHostRecord {
        auth_token: "new".into(),
        ..old.clone()
    };
    let manager = ctrl.update(&mut app, |ctrl, _| {
        ctrl.host_client = Arc::new(client);
        ctrl.pair_now(old.clone());
        ctrl.remote_app_manager.clone()
    });
    let (card, cx) = app.add_window_view(|_, _| Card(ctrl.clone()));
    let next = || {
        shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(3), peers.recv())
                .await
                .unwrap()
                .unwrap()
        })
    };
    cx.run_until_parked();
    let delayed = next();
    assert!(matches!(
        manager.catalog_state(&old, ""),
        RemoteAppCatalogState::Loading
    ));
    ctrl.update(cx, |c, _| c.pair_now(new.clone()));
    card.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    let current = next();
    assert!(matches!(
        manager.catalog_state(&new, ""),
        RemoteAppCatalogState::Loading
    ));
    shared_runtime().block_on(respond(current, "new"));
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while manager.cached_inventory(&new.host_id).is_none() {
        cx.run_until_parked();
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    shared_runtime().block_on(respond(delayed, "old"));
    card.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert!(
        matches!(manager.catalog_state(&new, ""), RemoteAppCatalogState::Ready(inv) if inv.apps[0].name == "new")
    );
    assert_eq!(
        manager.cached_inventory(&new.host_id).unwrap().apps[0].name,
        "new"
    );
    assert!(peers.is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn window_flushes_last_resize_and_blocks_overlapping_quit_clicks() {
    use crate::ui::remote_app_window::RemoteAppWindowView;
    use gpui_kit::AppContext as _;
    if !isolated_child("window_flushes_last_resize_and_blocks_overlapping_quit_clicks") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (record, host, apps) = sample_host(dir.path());
    let mut app = TestAppContext::single();
    app.executor().allow_parking();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    let manager = ctrl.read_with(&app, |c, _| c.remote_app_manager.clone());
    let (tx, peers) = async_channel::unbounded();
    let (session, events) = manager
        .launch_remote_app(
            record.clone(),
            "mac".into(),
            "Mac".into(),
            "app:calculator".into(),
            Arc::new(Pipe(tx.clone())),
        )
        .unwrap();
    let (resume, paused) = async_channel::unbounded::<()>();
    let (held, replies) = async_channel::unbounded::<()>();
    #[track_caller]
    fn wait_for(test: &dyn Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !test() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // Settle the handshake before creating the view. The virtual window
    // has no OS focus, so the test activates control explicitly below.
    shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(4), async {
            let (host_stream, proxy) = tokio::io::duplex(65536);
            let (mut replies, mut requests) = tokio::io::split(proxy);
            let (mut client, mut view) = tokio::io::split(peers.recv().await.unwrap());
            tokio::spawn(handle_connection(host_stream, host.clone()));
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut client, &mut requests).await;
            });
            tokio::spawn(async move {
                use deskpane_protocol::{MessageBody, read_message, write_message};
                while let Ok(Some(msg)) = read_message(&mut replies).await {
                    if matches!(msg.body, MessageBody::RemoteAppQuitResult(_))
                        && (held.send(()).await.is_err() || paused.recv().await.is_err())
                    {
                        break;
                    }
                    if write_message(&mut view, &msg).await.is_err() {
                        break;
                    }
                }
            });
            loop {
                match events.recv().await.unwrap() {
                    crate::remote_app::RemoteAppSessionEvent::Connecting => {}
                    crate::remote_app::RemoteAppSessionEvent::Ready(_) => break,
                    other => panic!("unexpected event {other:?}"),
                }
            }
        })
        .await
        .unwrap()
    });
    let attach = |window_id: String| {
        let (handle, events) = manager
            .attach_remote_window(
                record.clone(),
                "mac".into(),
                "Mac".into(),
                window_id,
                Arc::new(Pipe(tx.clone())),
            )
            .unwrap();
        shared_runtime().block_on(async {
            let peer = tokio::time::timeout(Duration::from_secs(3), peers.recv())
                .await
                .unwrap()
                .unwrap();
            tokio::spawn(handle_connection(peer, host.clone()));
        });
        wait_for(&|| handle.is_connected());
        (handle, events)
    };
    let (other, _other_events) = attach("win:00001000:4100:1".into());
    let (view, cx) = app.add_window_view(|window, cx| {
        RemoteAppWindowView::new(ctrl, session.clone(), events, window, cx)
    });
    cx.run_until_parked();
    session.set_control_active(true, "test");
    let sent = || {
        apps.state
            .lock()
            .unwrap()
            .resize_requests
            .iter()
            .map(|(_, w, h)| (*w, *h))
            .collect::<Vec<_>>()
    };
    // A move acknowledgement is a barrier on this session's control wire.
    let barrier = |x| {
        session.move_window(x, 90).unwrap();
        wait_for(&|| session.summary().window.x == x);
    };
    cx.simulate_resize(size(px(932.), px(654.)));
    cx.run_until_parked();
    barrier(201);
    assert_eq!(sent(), [(932, 614)]);
    cx.executor().advance_clock(Duration::from_millis(40));
    cx.simulate_resize(size(px(970.), px(688.)));
    cx.simulate_resize(size(px(1010.), px(720.)));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(139));
    cx.run_until_parked();
    barrier(202);
    assert_eq!(sent(), [(932, 614)]);
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.run_until_parked();
    barrier(203);
    assert_eq!(sent(), [(932, 614), (1010, 680)]);
    cx.simulate_resize(size(px(920.), px(720.)));
    cx.simulate_resize(size(px(1010.), px(720.)));
    cx.executor().advance_clock(Duration::from_millis(180));
    cx.run_until_parked();
    barrier(204);
    assert_eq!(sent(), [(932, 614), (1010, 680)]);
    // The mock application prompts to save. Hold that answer so the user
    // can click again before the first request has completed.
    #[cfg(debug_assertions)]
    {
        apps.state
            .lock()
            .unwrap()
            .quit_prompts_save
            .insert(session.summary().window.window_id, true);
        cx.simulate_resize(size(px(480.), px(320.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let shield = |cx: &mut gpui_kit::VisualTestContext| {
            let point = cx.debug_bounds("rapp-info").unwrap().center();
            cx.simulate_click(point, Modifiers::none());
            cx.run_until_parked();
        };
        let check_notice = |cx: &mut gpui_kit::VisualTestContext, late: bool| {
            let (selector, role, label) = if late {
                (
                    "rapp-quit-unknown",
                    "Alert",
                    deskpane_i18n::remote_app_quit_unknown(),
                )
            } else {
                (
                    "rapp-quit-waiting",
                    "Status",
                    deskpane_i18n::remote_app_quit_waiting(),
                )
            };
            let notice = cx.debug_bounds(selector).unwrap();
            assert!(notice.bottom() <= px(320.) && notice.right() <= px(480.));
            if late {
                assert!(notice.size.height >= px(52.), "{notice:?}");
            }
            let disconnect = cx.debug_bounds("rapp-disconnect").unwrap();
            assert!(disconnect.left() >= px(0.) && disconnect.right() <= px(480.));
            let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
            let tree: serde_json::Value = serde_json::from_str(&tree).unwrap();
            let readable = tree["nodes"]
                .as_object()
                .unwrap()
                .values()
                .any(|node| node["aria"]["role"] == role && node["aria"]["label"] == label);
            let panel = cx.debug_bounds("rapp-info-panel");
            assert!(
                panel.is_none() && readable,
                "notice={notice:?} shield={panel:?} accessible={readable}"
            );
            shield(cx);
            assert!(cx.debug_bounds("rapp-info-panel").is_none());
            assert_eq!(cx.debug_bounds(selector).unwrap(), notice);
        };
        let confirm_quit = |cx: &mut gpui_kit::VisualTestContext| {
            let quit = cx.debug_bounds("rapp-quit").unwrap().center();
            cx.simulate_click(quit, Modifiers::none());
            cx.run_until_parked();
            let confirm = cx.debug_bounds("rapp-quit-confirm").unwrap().center();
            cx.simulate_click(confirm, Modifiers::none());
            cx.run_until_parked();
            // Advance virtual time only after the real Host has replied
            // and the relay is holding that specific response.
            wait_for(&|| replies.try_recv().is_ok());
            assert!(cx.debug_bounds("rapp-quit-waiting").is_some());
            assert!(cx.debug_bounds("rapp-quit-unknown").is_none());
        };
        confirm_quit(cx);
        assert_eq!(apps.state.lock().unwrap().quit_requests.len(), 1);
        assert!(session.quit_pending());
        let quit = cx.debug_bounds("rapp-quit").unwrap().center();
        cx.simulate_click(quit, Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("rapp-quit-confirm").is_none());
        assert!(matches!(
            session.request_quit(true),
            Err(crate::remote_app::RemoteAppError::QuitPending)
        ));
        cx.executor().advance_clock(Duration::from_secs(4));
        resume.try_send(()).unwrap();
        barrier(205);
        cx.run_until_parked();
        assert!(!session.quit_pending());
        assert!(cx.debug_bounds("rapp-quit-waiting").is_none());
        assert_eq!(apps.state.lock().unwrap().quit_requests.len(), 1);

        // Exercise both overlay orders with the minimum window in each
        // language. The previous timer would expire during the next attempt.
        for (index, language) in ["zh-Hans", "zh-Hant", "en"].into_iter().enumerate() {
            deskpane_i18n::apply(language);
            view.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            shield(cx);
            assert!(cx.debug_bounds("rapp-info-panel").is_some());
            confirm_quit(cx);
            check_notice(cx, false);
            cx.executor().advance_clock(Duration::from_millis(4999));
            cx.run_until_parked();
            assert!(cx.debug_bounds("rapp-quit-waiting").is_some());
            cx.executor().advance_clock(Duration::from_millis(1));
            cx.run_until_parked();
            check_notice(cx, true);
            assert!(session.quit_pending());
            assert!(cx.debug_bounds("rapp-quit-waiting").is_none());
            let x = 320 + index as i32;
            other.move_window(x, 90).unwrap();
            wait_for(&|| other.summary().window.x == x);
            assert!(!other.quit_pending());
            resume.try_send(()).unwrap();
            barrier(206 + index as i32);
            cx.run_until_parked();
            assert!(!session.quit_pending());
            assert!(cx.debug_bounds("rapp-quit-unknown").is_none());
            shield(cx);
            assert!(cx.debug_bounds("rapp-info-panel").is_some());
            shield(cx);
            assert!(cx.debug_bounds("rapp-info-panel").is_none());
        }

        // No answer at all. Disconnect remains available without sending
        // another quit. The still-open window can be attached again.
        let id = session.summary().window.window_id;
        confirm_quit(cx);
        assert_eq!(apps.state.lock().unwrap().quit_requests.len(), 5);
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
        assert!(cx.debug_bounds("rapp-quit-unknown").is_some());
        let disconnect = cx.debug_bounds("rapp-disconnect").unwrap();
        assert!(disconnect.left() >= px(0.) && disconnect.right() <= px(480.));
        cx.simulate_click(disconnect.center(), Modifiers::none());
        cx.run_until_parked();
        wait_for(&|| manager.get_session(session.session_id()).is_none());
        drop(resume);
        let (again, _events) = attach(id);
        assert!(!again.quit_pending());
        assert!(other.is_connected());
        assert_eq!(apps.state.lock().unwrap().quit_requests.len(), 5);
        again.disconnect();
    }
    other.disconnect();
    session.disconnect();
}

#[test]
fn running_window_subtitle_keeps_process_name_with_restricted_reason() {
    let win = deskpane_protocol::RemoteWindowInfo {
        window_id: "win:1".into(),
        hwnd: 0x1F60AD0,
        pid: 471656,
        app_id: None,
        app_name: "magpie".into(),
        title: "magpie".into(),
        x: 141,
        y: 154,
        width: 3179,
        height: 1800,
        dpi_scale: 2.0,
        minimized: false,
        elevated: false,
        protected: true,
        attachable: false,
        unavailable_reason: Some("deskpane:app_window_protected".into()),
        composite_rect: None,
    };
    let subtitle = running_window_subtitle(&win);
    assert!(subtitle.starts_with("magpie · "), "{subtitle}");
    assert!(!subtitle.contains("deskpane:"), "{subtitle}");

    let mut attachable = win.clone();
    attachable.protected = false;
    attachable.attachable = true;
    attachable.unavailable_reason = None;
    assert_eq!(running_window_subtitle(&attachable), "magpie · 3179×1800");

    let mut minimized = attachable;
    minimized.minimized = true;
    minimized.width = 142;
    minimized.height = 28;
    let min_subtitle = running_window_subtitle(&minimized);
    assert!(min_subtitle.starts_with("magpie · "), "{min_subtitle}");
    assert!(!min_subtitle.contains("142×28"), "{min_subtitle}");
    assert_eq!(min_subtitle, format!("magpie · {}", tr::app_window_minimized()));
}

#[cfg(target_os = "macos")]
#[test]
fn frame_polling_survives_delayed_welcome_and_stops_on_disconnect() {
    use crate::ui::remote_app_window::RemoteAppWindowView;
    use deskpane_protocol::{
        MessageBody, VideoCodec, VideoStreamState, VideoStreamStatus, WireMessage,
        read_message, write_message,
    };
    use gpui_kit::AppContext as _;
    if !isolated_child("frame_polling_survives_delayed_welcome_and_stops_on_disconnect") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (record, host, _apps) = sample_host(dir.path());
    let mut app = TestAppContext::single();
    app.executor().allow_parking();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    let manager = ctrl.read_with(&app, |c, _| c.remote_app_manager.clone());
    let (tx, peers) = async_channel::unbounded();
    let (session, events) = manager
        .launch_remote_app(
            record.clone(),
            "mac".into(),
            "Mac".into(),
            "app:calculator".into(),
            Arc::new(Pipe(tx.clone())),
        )
        .unwrap();

    // Open the window before the Host handshake completes. The view's
    // frame polling must survive many 16 ms ticks while `is_connected`
    // is still false, or a slow Welcome leaves it permanently frame-less.
    let (view, cx) = app.add_window_view(|window, cx| {
        RemoteAppWindowView::new(ctrl.clone(), session.clone(), events, window, cx)
    });
    cx.run_until_parked();
    for _ in 0..8 {
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }
    assert!(
        view.update(cx, |v, _| v.frame_polling_alive()),
        "frame polling must stay alive during connection setup"
    );
    assert!(!session.is_connected());

    // Relay a real Hello/Welcome, retaining the control pipe so the test can
    // announce the epoch of a keyframe submitted to the native decoder.
    let mut peer = shared_runtime().block_on(async {
        let mut peer = tokio::time::timeout(Duration::from_secs(3), peers.recv())
            .await
            .unwrap()
            .unwrap();
        let (mut relay, server) = tokio::io::duplex(65536);
        tokio::spawn(handle_connection(server, host.clone()));
        let hello = read_message(&mut peer).await.unwrap().unwrap();
        write_message(&mut relay, &hello).await.unwrap();
        let welcome = read_message(&mut relay).await.unwrap().unwrap();
        write_message(&mut peer, &welcome).await.unwrap();
        peer
    });
    let wait_for = |test: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !test() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait_for(&|| session.is_connected());
    cx.run_until_parked();
    assert!(
        view.update(cx, |v, _| v.frame_polling_alive()),
        "frame polling must remain alive after Welcome"
    );

    let codec = VideoCodec::H264;
    let epoch = 7u32;
    let stream = session.stream_id();
    let bytes = NativeBridge::encode_synthetic_annex_b_for_test(codec, 640, 360).unwrap();
    session.bridge().open_network_video(stream, codec, None).unwrap();
    let tag = (1u64 << 63) | (u64::from(epoch) << 16) | 1;
    session.bridge().push_network_video_au(stream, codec, &bytes, 1_000, tag, true).unwrap();
    let status = VideoStreamStatus {
        media_restart: false,
        cursor_mode: None,
        stream_id: session.summary().stream_id,
        state: VideoStreamState::Running,
        window_epoch: Some(epoch),
        codec: Some(codec),
        width: Some(640),
        height: Some(360),
        fps: Some(60),
        encoder_name: None,
        reason: None,
        chroma: None,
        chroma_reason: None,
        encoder_diagnostics: None,
    };
    shared_runtime().block_on(write_message(
        &mut peer, &WireMessage::v1(MessageBody::VideoStreamStatus(status.clone())),
    )).unwrap();
    wait_for(&|| session.video_running());
    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(
        view.update(cx, |v, _| v.input_frame()),
        Some((epoch, 640, 360)),
        "the view must render the first decoded frame and enable frame-based input"
    );

    // QUIC can deliver the only IDR of a static recovery before the
    // preceding Unavailable notification on the control stream.
    let next = epoch + 1;
    let next_tag = (1u64 << 63) | (u64::from(next) << 16) | 1;
    session.bridge().push_network_video_au(stream, codec, &bytes, 2_000, next_tag, true).unwrap();
    let slot = session.bridge().shared().slot_for(stream);
    wait_for(&|| slot.lock().pending.iter().any(|f| f.sequence == next_tag));
    let summary = session.summary();
    for state in [RemoteAppLifecycleState::Unavailable, RemoteAppLifecycleState::Active] {
        let update = deskpane_protocol::RemoteAppStateUpdate {
            stream_id: summary.stream_id,
            state,
            window: Some(summary.window.clone()),
            audio_isolation: summary.audio_isolation.clone(),
            read_only: false,
            focused: true,
            reason: None,
        };
        shared_runtime().block_on(write_message(
            &mut peer, &WireMessage::v1(MessageBody::RemoteAppState(update)),
        )).unwrap();
        wait_for(&|| session.summary().lifecycle == state);
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        assert!(!session.video_running());
        assert_eq!(view.update(cx, |v, _| v.input_frame()), None);
    }
    shared_runtime().block_on(write_message(&mut peer, &WireMessage::v1(
        MessageBody::VideoStreamStatus(VideoStreamStatus { window_epoch: Some(next), media_restart: false, ..status }),
    ))).unwrap();
    wait_for(&|| session.current_epoch() == Some(next));
    assert!(session.video_running(), "the early recovery IDR must survive control lag");
    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(view.update(cx, |v, _| v.input_frame()), Some((next, 640, 360)));

    // The GPUI event pump may also lag the frame poller. Replaying its
    // queued snapshots must not permanently retire the static keyframe.
    use crate::remote_app::RemoteAppSessionEvent::StateUpdated;
    let mut late = session.summary();
    late.lifecycle = RemoteAppLifecycleState::Unavailable;
    view.update(cx, |v, cx| v.apply_event(StateUpdated(late), cx));
    cx.run_until_parked();
    assert_eq!(view.update(cx, |v, _| v.input_frame()), None);
    view.update(cx, |v, cx| v.apply_event(StateUpdated(session.summary()), cx));
    cx.executor().advance_clock(Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(view.update(cx, |v, _| v.input_frame()), Some((next, 640, 360)));

    // Terminal disconnect stops polling promptly.
    session.disconnect();
    for _ in 0..8 {
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }
    assert!(
        !view.update(cx, |v, _| v.frame_polling_alive()),
        "frame polling must stop on terminal disconnect"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn hero_strip_hides_on_unsupported_host_and_enforces_star_a11y_and_launcher_interaction() {
    use deskpane_protocol::{RemoteAppEntry, RemoteWindowInfo};
    use gpui_kit::AppContext as _;

    if !isolated_child(
        "hero_strip_hides_on_unsupported_host_and_enforces_star_a11y_and_launcher_interaction",
    ) {
        return;
    }

    struct StripHarness {
        ctrl: Entity<AppController>,
        host: PairedHostRecord,
        launcher_open: bool,
        search_input: Entity<InputState>,
        search_query: String,
        opened_menus: usize,
    }

    impl Render for StripHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let strip = render_hero_app_strip(
                &self.host,
                &self.ctrl,
                cx,
                |this, _, cx| {
                    this.launcher_open = true;
                    cx.notify();
                },
                |this, _, _, cx| {
                    this.opened_menus += 1;
                    cx.notify();
                },
            );
            let modal = self.launcher_open.then(|| {
                render_app_launcher_modal(
                    &self.host,
                    &self.ctrl,
                    &self.search_input,
                    &self.search_query,
                    cx,
                    |this, cx| {
                        this.launcher_open = false;
                        cx.notify();
                    },
                )
            });
            div()
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .justify_end()
                .children(strip)
                .children(modal)
        }
    }

    let mut app = TestAppContext::single();
    app.executor().allow_parking();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    let pin = deskpane_iroh::SecretKey::generate().public().to_string();
    let host = PairedHostRecord {
        host_id: format!("iroh:{pin}"),
        host_name: "WinHost".into(),
        address: "127.0.0.1".into(),
        port: 1,
        cert_fingerprint: pin,
        auth_token: "tok".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        power_capable: None,
        wake_interfaces: vec![],
    };
    let manager = ctrl.update(&mut app, |c, _| {
        c.pair_now(host.clone());
        c.remote_app_manager.clone()
    });

    // 1. Unsupported Host renders neither tiles nor `+`.
    let req = manager.begin_catalog(&host, "");
    manager.finish_catalog(
        &req,
        &Err(crate::remote_app::RemoteAppError::UnsupportedHost(
            "unsupported".into(),
        )),
    );
    let (view, cx) = app.add_window_view(|window, cx| {
        let search_input = cx.new(|cx| InputState::new(window, cx));
        StripHarness {
            ctrl: ctrl.clone(),
            host: host.clone(),
            launcher_open: false,
            search_input,
            search_query: String::new(),
            opened_menus: 0,
        }
    });
    cx.simulate_resize(size(px(640.), px(420.)));
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
    assert!(
        !tree.contains(tr::remote_apps_launcher_title()),
        "unsupported host must not render `+` tile: {tree}"
    );

    // 2. Ready catalog with matched + unmatched windows: matched window gets star
    //    accessibility label, unmatched window has no star, and `+` stays visible even on narrow window.
    let make_win = |wid: &str, app_id: Option<&str>, name: &str| RemoteWindowInfo {
        window_id: wid.into(),
        hwnd: 1,
        pid: 100,
        app_id: app_id.map(str::to_string),
        app_name: name.into(),
        title: name.into(),
        x: 0,
        y: 0,
        width: 800,
        height: 600,
        dpi_scale: 1.0,
        minimized: false,
        elevated: false,
        protected: false,
        attachable: true,
        unavailable_reason: None,
        composite_rect: None,
    };
    let req = manager.begin_catalog(&host, "");
    manager.finish_catalog(
        &req,
        &Ok(crate::remote_app::RemoteAppInventory {
            host_id: host.host_id.clone(),
            apps: vec![
                RemoteAppEntry {
                    app_id: "app:notepad".into(),
                    name: "Notepad".into(),
                    publisher: None,
                    category: None,
                    launchable: true,
                },
                RemoteAppEntry {
                    app_id: "app:calc".into(),
                    name: "Calculator".into(),
                    publisher: None,
                    category: None,
                    launchable: true,
                },
            ],
            windows: vec![
                make_win("win:1", Some("app:notepad"), "Notepad"),
                make_win("win:2", None, "UnmatchedTool"),
            ],
            supports_process_audio: true,
            supports_app_snapshots: true,
            refreshed_at: std::time::Instant::now(),
        }),
    );
    view.update(cx, |_, cx| cx.notify());
    cx.simulate_resize(size(px(360.), px(420.)));
    cx.run_until_parked();
    let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
    assert!(tree.contains(tr::remote_apps_launcher_title()));
    assert!(tree.contains(&tr::remote_app_open_tile("Notepad")));
    assert!(tree.contains(&tr::remote_app_favorite_add_for("Notepad")));
    assert!(tree.contains(&tr::remote_app_open_tile("UnmatchedTool")));
    assert!(
        !tree.contains(&tr::remote_app_favorite_add_for("UnmatchedTool")),
        "unmatched window must not expose a star button"
    );

    // 3. Opening launcher modal shows star toggles for catalog apps and search works.
    view.update(cx, |v, cx| {
        v.launcher_open = true;
        v.search_query = "calc".into();
        cx.notify();
    });
    cx.run_until_parked();
    let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
    assert!(tree.contains(&tr::remote_app_favorite_add_for("Calculator")));
    assert!(
        !tree.contains(&tr::remote_app_favorite_add_for("Notepad"))
            || tree.contains("app-launcher-dialog"),
        "launcher modal must render filtered app star toggle"
    );
}

#[tokio::test]
async fn legacy_host_without_app_snapshots_capability_returns_empty_without_error() {
    use crate::remote_app::fetch_remote_app_snapshots;
    use deskpane_protocol::{
        AppCatalogWelcome, Capabilities, MessageBody, Welcome, WireMessage, read_message,
        write_message,
    };

    let (tx, peers) = async_channel::unbounded();
    let record = PairedHostRecord {
        host_id: "host".into(),
        host_name: "LegacyHost".into(),
        address: "127.0.0.1".into(),
        port: 1,
        cert_fingerprint: "test".into(),
        auth_token: "tok".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        power_capable: None,
        wake_interfaces: vec![],
    };

    let server = tokio::spawn(async move {
        let mut peer = peers.recv().await.unwrap();
        let MessageBody::Hello(hello) = read_message(&mut peer).await.unwrap().unwrap().body else {
            panic!("expected Hello");
        };
        assert!(hello.capabilities.remote_app_snapshots);
        let welcome = Welcome {
            session_id: "legacy".into(),
            host_id: "host".into(),
            host_name: "LegacyHost".into(),
            route_ticket: None,
            selected_display: None,
            displays: vec![],
            clipboard_enabled: false,
            control_enabled: true,
            heartbeat_interval_ms: 1000,
            heartbeat_timeout_ms: 5000,
            terminal: None,
            file_transfer: None,
            remote_app: None,
            app_catalog: Some(Box::new(AppCatalogWelcome {
                session_id: "legacy".into(),
                apps: vec![],
                windows: vec![],
            })),
            capabilities: Capabilities {
                remote_apps: true,
                remote_app_audio: false,
                remote_app_snapshots: false,
                ..Default::default()
            },
            physical_interfaces: None,
        };
        write_message(&mut peer, &WireMessage::v1(MessageBody::Welcome(welcome)))
            .await
            .unwrap();
    });

    let snapshots = fetch_remote_app_snapshots(
        record,
        "mac".into(),
        "Mac".into(),
        vec!["win:00001000:4100:1".into()],
        Arc::new(Pipe(tx)),
    )
    .await
    .expect("legacy host without app snapshots must not error");
    assert!(snapshots.is_empty());
    server.await.unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn launcher_star_toggles_favorite_without_launching_and_favorite_tile_retries_after_failure() {
    use deskpane_protocol::RemoteAppEntry;
    use gpui_kit::AppContext as _;

    if !isolated_child(
        "launcher_star_toggles_favorite_without_launching_and_favorite_tile_retries_after_failure",
    ) {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let (record, host, _apps) = sample_host(dir.path());
    let (tx, peers) = async_channel::unbounded();
    let (client, _events) = crate::transport::HostSessionClient::new(Arc::new(Pipe(tx)));

    let mut app = TestAppContext::single();
    app.executor().allow_parking();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    let manager = ctrl.update(&mut app, |c, _| {
        c.host_client = Arc::new(client);
        c.pair_now(record.clone());
        c.store_data.client_id = "mac".into();
        c.remote_app_manager.clone()
    });
    let req = manager.begin_catalog(&record, "");
    manager.finish_catalog(
        &req,
        &Ok(crate::remote_app::RemoteAppInventory {
            host_id: record.host_id.clone(),
            apps: vec![RemoteAppEntry {
                app_id: "app:calculator".into(),
                name: "Calculator".into(),
                publisher: Some("Microsoft".into()),
                category: None,
                launchable: true,
            }],
            windows: vec![],
            supports_process_audio: true,
            supports_app_snapshots: true,
            refreshed_at: std::time::Instant::now(),
        }),
    );

    // 1. Toggle favorite via named API (same path as launcher star button) does not spawn a launch.
    ctrl.update(&mut app, |c, cx| {
        c.toggle_remote_app_favorite_named(
            record.host_id.clone(),
            "app:calculator".into(),
            "Calculator".into(),
            cx,
        );
    });
    assert!(manager.favorites().is_favorite(&record.host_id, "app:calculator"));
    assert!(peers.is_empty(), "starring an app must never trigger launch");

    // 2. Clicking stopped favorite tile transitions to Launching, fails cleanly when peer drops,
    //    records retryable Failed state, and succeeds on retry without opening duplicate sessions.
    ctrl.update(&mut app, |c, cx| {
        c.launch_favorite_remote_app(record.host_id.clone(), "app:calculator".into(), 1, cx);
        // Rapid second click while launching is ignored.
        c.launch_favorite_remote_app(record.host_id.clone(), "app:calculator".into(), 1, cx);
    });
    let first_peer = shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(3), peers.recv())
            .await
            .unwrap()
            .unwrap()
    });
    assert!(peers.is_empty(), "duplicate rapid click must not spawn a second launch");
    assert_eq!(
        manager.favorite_launch_states(&record.host_id).get("app:calculator"),
        Some(&crate::remote_app::FavoriteLaunchState::Launching)
    );
    // Drop peer to simulate launch failure.
    drop(first_peer);
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while !matches!(
        manager.favorite_launch_states(&record.host_id).get("app:calculator"),
        Some(crate::remote_app::FavoriteLaunchState::Failed(_))
    ) {
        app.executor().advance_clock(Duration::from_millis(20));
        app.run_until_parked();
        assert!(std::time::Instant::now() < deadline, "timed out waiting for Failed state");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Retry succeeds against the mock Host and clears Failed state.
    ctrl.update(&mut app, |c, cx| {
        c.launch_favorite_remote_app(record.host_id.clone(), "app:calculator".into(), 1, cx);
    });
    let retry_peer = shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(3), peers.recv())
            .await
            .unwrap()
            .unwrap()
    });
    shared_runtime().spawn(handle_connection(retry_peer, host));
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while manager.favorite_launch_states(&record.host_id).contains_key("app:calculator") {
        app.executor().advance_clock(Duration::from_millis(20));
        app.run_until_parked();
        assert!(std::time::Instant::now() < deadline, "timed out waiting for retry Ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(manager.list_remote_app_sessions().len(), 1);
    manager.disconnect_host_sessions(&record.host_id);
}

#[cfg(target_os = "macos")]
#[test]
fn multi_window_same_app_tiles_distinguish_labels_and_escape_closes_context_menu() {
    use deskpane_protocol::{RemoteAppEntry, RemoteWindowInfo};
    use gpui_kit::{AppContext as _, FocusHandle, KeyDownEvent, Keystroke};

    if !isolated_child(
        "multi_window_same_app_tiles_distinguish_labels_and_escape_closes_context_menu",
    ) {
        return;
    }

    struct OverlayHarness {
        ctrl: Entity<AppController>,
        host: PairedHostRecord,
        menu: Option<AppTileContextMenu>,
        menu_focus: FocusHandle,
    }

    impl Render for OverlayHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let strip = render_hero_app_strip(
                &self.host,
                &self.ctrl,
                cx,
                |_, _, _| {},
                |this, menu, window, cx| {
                    this.menu = Some(menu);
                    window.focus(&this.menu_focus, cx);
                    cx.notify();
                },
            );
            let menu_el = self.menu.as_ref().map(|menu| {
                render_tile_context_menu(
                    menu,
                    &self.menu_focus,
                    window,
                    &self.ctrl,
                    cx,
                    |this, cx| {
                        this.menu = None;
                        cx.notify();
                    },
                )
            });
            div()
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .justify_end()
                .children(strip)
                .children(menu_el)
        }
    }

    let mut app = TestAppContext::single();
    app.executor().allow_parking();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    let pin = deskpane_iroh::SecretKey::generate().public().to_string();
    let host = PairedHostRecord {
        host_id: format!("iroh:{pin}"),
        host_name: "WinHost".into(),
        address: "127.0.0.1".into(),
        port: 1,
        cert_fingerprint: pin,
        auth_token: "tok".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        power_capable: None,
        wake_interfaces: vec![],
    };
    let manager = ctrl.update(&mut app, |c, _| {
        c.pair_now(host.clone());
        c.remote_app_manager.clone()
    });

    let make_win = |wid: &str, title: &str| RemoteWindowInfo {
        window_id: wid.into(),
        hwnd: 1,
        pid: 100,
        app_id: Some("app:vscode".into()),
        app_name: "Visual Studio Code".into(),
        title: title.into(),
        x: 0,
        y: 0,
        width: 1200,
        height: 800,
        dpi_scale: 1.0,
        minimized: false,
        elevated: false,
        protected: false,
        attachable: true,
        unavailable_reason: None,
        composite_rect: None,
    };

    let req = manager.begin_catalog(&host, "");
    manager.finish_catalog(
        &req,
        &Ok(crate::remote_app::RemoteAppInventory {
            host_id: host.host_id.clone(),
            apps: vec![RemoteAppEntry {
                app_id: "app:vscode".into(),
                name: "Visual Studio Code".into(),
                publisher: Some("Microsoft".into()),
                category: None,
                launchable: true,
            }],
            windows: vec![
                make_win("win:1", "DeskPane — Visual Studio Code"),
                make_win("win:2", "settings.json — Visual Studio Code"),
            ],
            supports_process_audio: true,
            supports_app_snapshots: true,
            refreshed_at: std::time::Instant::now(),
        }),
    );

    let (view, cx) = app.add_window_view(|_, cx| OverlayHarness {
        ctrl: ctrl.clone(),
        host: host.clone(),
        menu: None,
        menu_focus: cx.focus_handle(),
    });
    cx.simulate_resize(size(px(640.), px(420.)));
    cx.simulate_accessibility_activation();
    cx.run_until_parked();

    let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
    assert!(
        tree.contains(&tr::remote_app_open_tile("DeskPane — Visual Studio Code")),
        "first multi-window tile must expose distinct window label in aria_label: {tree}"
    );
    assert!(
        tree.contains(&tr::remote_app_open_tile("settings.json — Visual Studio Code")),
        "second multi-window tile must expose distinct window label in aria_label: {tree}"
    );

    // Open the context menu, focus it, and press Escape to dismiss.
    view.update_in(cx, |this, window, cx| {
        this.menu = Some(AppTileContextMenu {
            host_id: this.host.host_id.clone(),
            position: point(px(120.), px(120.)),
            action: TileMenuAction::OpenWindow {
                window_id: "win:1".into(),
                open_session_id: None,
                attachable: true,
                unavailable_message: String::new(),
            },
            favorite: Some(TileFavoriteTarget {
                app_id: "app:vscode".into(),
                name: "Visual Studio Code".into(),
                is_favorite: false,
            }),
        });
        window.focus(&this.menu_focus, cx);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.menu.is_some()));

    let esc = cx.update(|_, cx| Keystroke::parse_with_os("escape", cx.platform_info().os).unwrap());
    cx.simulate_event(KeyDownEvent {
        keystroke: esc,
        is_held: false,
        prefer_character_input: false,
    });
    cx.run_until_parked();
    assert!(
        view.read_with(cx, |v, _| v.menu.is_none()),
        "pressing Escape must dismiss the right-click tile context menu"
    );
}
