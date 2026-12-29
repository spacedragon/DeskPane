//! Private D-Bus integration test for the Linux StatusNotifierItem tray.
//!
//! Spawns a private `dbus-daemon --session` with a minimal fake
//! `org.kde.StatusNotifierWatcher` so the real D-Bus registration, icon/tooltip
//! properties, DBusMenu layout/actions, disconnect state, and watcher
//! disappear/reappear handling can be exercised without touching the desktop.

#![cfg(target_os = "linux")]

use deskpane_gpui::platform::tray::{IconLook, Instance, Tray, TrayEvent, TrayState};
use deskpane_host::local::DisconnectTarget;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zbus::{
    Connection, Proxy,
    connection::Builder,
    interface,
    names::WellKnownName,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

struct PrivateBus {
    child: Child,
    address: String,
}

impl PrivateBus {
    fn start() -> Option<Self> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--print-address=1", "--print-pid=0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).ok()?;
        let address = line.trim().to_owned();
        if address.is_empty() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        Some(Self { child, address })
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct FakeWatcher {
    items: Arc<Mutex<Vec<String>>>,
    host_registered: bool,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl FakeWatcher {
    fn register_status_notifier_item(&self, service: &str) {
        self.items.lock().unwrap().push(service.to_owned());
    }

    fn register_status_notifier_host(&self, _service: &str) {}

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.lock().unwrap().clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        self.host_registered
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    pred()
}

fn prop_str(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| v.try_into().ok())
}

fn prop_bool(props: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| v.try_into().ok())
}

async fn read_menu_items(
    conn: &Connection,
    service: &str,
    menu_path: &str,
) -> Vec<(i32, HashMap<String, OwnedValue>)> {
    let menu = Proxy::new(conn, service, menu_path, "com.canonical.dbusmenu")
        .await
        .expect("dbusmenu proxy");
    let (_rev, (_root_id, _root_props, children)): (
        u32,
        (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>),
    ) = menu
        .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .expect("GetLayout");
    children
        .into_iter()
        .map(|node| {
            let s: zbus::zvariant::Structure<'_> = node.try_into().expect("menu node struct");
            let fields = s.into_fields();
            let id: i32 = fields[0].try_clone().unwrap().try_into().unwrap();
            let props: HashMap<String, OwnedValue> =
                fields[1].try_clone().unwrap().try_into().unwrap();
            (id, props)
        })
        .collect()
}

async fn click_menu_item(conn: &Connection, service: &str, menu_path: &str, id: i32) {
    let menu = Proxy::new(conn, service, menu_path, "com.canonical.dbusmenu")
        .await
        .expect("dbusmenu proxy");
    let data: OwnedValue = Value::from(0i32).try_into().unwrap();
    menu.call::<_, _, ()>("Event", &(id, "clicked", data, 0u32))
        .await
        .expect("Event");
}

#[test]
fn private_dbus_watcher_lifecycle_and_menu_actions() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("skipping private D-Bus test: dbus-daemon unavailable");
        return;
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let initial = TrayState {
        look: IconLook {
            enabled: true,
            active: false,
            warning: false,
        },
        tip: "DeskPane · Idle".into(),
        disconnect: None,
        labels: Default::default(),
    };
    let Instance::First(tray) = Tray::start(
        Some(bus.address.clone()),
        Some("io.deskpane.Instance.p_lifecycle".into()),
        None,
        false,
        "deskpane-test".into(),
        initial,
        move |event| {
            let _ = tx.send(event);
        },
    ) else {
        panic!("expected first instance");
    };

    // 1. No watcher present: shown() stays false.
    std::thread::sleep(Duration::from_millis(250));
    assert!(!tray.shown());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let watcher_name = WellKnownName::from_static_str("org.kde.StatusNotifierWatcher").unwrap();
        let items = Arc::new(Mutex::new(Vec::<String>::new()));

        // 2. Start fake watcher: item registers and becomes shown.
        let watcher_conn = Builder::address(bus.address.as_str())
            .unwrap()
            .serve_at(
                "/StatusNotifierWatcher",
                FakeWatcher {
                    items: items.clone(),
                    host_registered: true,
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        watcher_conn
            .request_name(watcher_name.clone())
            .await
            .unwrap();

        assert!(
            wait_until(Duration::from_secs(3), || tray.shown()
                && !items.lock().unwrap().is_empty()),
            "tray did not register with fake watcher"
        );
        let service = items.lock().unwrap().last().unwrap().clone();

        // Drain availability(true).
        let mut saw_available = false;
        while let Ok(ev) = rx.try_recv() {
            if ev == TrayEvent::Availability(true) {
                saw_available = true;
            }
        }
        assert!(saw_available, "expected Availability(true)");

        // 3. Inspect SNI properties and idle menu.
        let client_conn = Builder::address(bus.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let item = Proxy::new(
            &client_conn,
            service.as_str(),
            "/StatusNotifierItem",
            "org.kde.StatusNotifierItem",
        )
        .await
        .unwrap();
        let id: String = item.get_property("Id").await.unwrap();
        assert_eq!(id, "deskpane-test");
        let pixmaps: Vec<(i32, i32, Vec<u8>)> = item.get_property("IconPixmap").await.unwrap();
        assert_eq!(pixmaps.len(), 2);
        let menu_path: OwnedObjectPath = item.get_property("Menu").await.unwrap();
        assert_eq!(menu_path.as_str(), "/MenuBar");

        let menu_items = read_menu_items(&client_conn, &service, menu_path.as_str()).await;
        assert_eq!(menu_items.len(), 6);
        assert_eq!(
            prop_str(&menu_items[0].1, "label").as_deref(),
            Some("DeskPane · Idle")
        );
        assert_eq!(prop_bool(&menu_items[0].1, "enabled"), Some(false));
        assert_eq!(prop_bool(&menu_items[1].1, "enabled"), Some(true));
        assert_eq!(prop_bool(&menu_items[2].1, "enabled"), Some(false));
        assert_eq!(prop_bool(&menu_items[5].1, "enabled"), Some(true));

        let open_id = menu_items[1].0;
        let disconnect_id = menu_items[2].0;
        let quit_id = menu_items[5].0;

        click_menu_item(&client_conn, &service, menu_path.as_str(), menu_items[3].0).await;
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), TrayEvent::Access(None));

        // Clicking disabled Disconnect produces no event.
        click_menu_item(&client_conn, &service, menu_path.as_str(), disconnect_id).await;
        std::thread::sleep(Duration::from_millis(100));
        assert!(rx.try_recv().is_err());

        // Clicking Open and Activate emit TrayEvent::Open, consuming any
        // preceding ProvideXdgActivationToken exactly once.
        item.call::<_, _, ()>("ProvideXdgActivationToken", &("menu-tok",))
            .await
            .unwrap();
        click_menu_item(&client_conn, &service, menu_path.as_str(), open_id).await;
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            TrayEvent::Open(Some("menu-tok".into()))
        );
        item.call::<_, _, ()>("ProvideXdgActivationToken", &("act-tok",))
            .await
            .unwrap();
        item.call::<_, _, ()>("Activate", &(0i32, 0i32))
            .await
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            TrayEvent::Open(Some("act-tok".into()))
        );
        item.call::<_, _, ()>("Activate", &(0i32, 0i32))
            .await
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            TrayEvent::Open(None)
        );

        // 4. Switch to controlled state: Disconnect becomes enabled and works.
        tray.set(TrayState {
            look: IconLook {
                enabled: true,
                active: true,
                warning: false,
            },
            tip: "DeskPane · Controlled by peer".into(),
            disconnect: Some(DisconnectTarget::Desktop("visit-7".into())),
            labels: Default::default(),
        });
        // Wait briefly for the async update to propagate.
        let mut updated = None;
        for _ in 0..40 {
            let m = read_menu_items(&client_conn, &service, menu_path.as_str()).await;
            if prop_bool(&m[2].1, "enabled") == Some(true) {
                updated = Some(m);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let updated = updated.expect("Disconnect item did not become enabled");
        assert_eq!(
            prop_str(&updated[0].1, "label").as_deref(),
            Some("DeskPane · Controlled by peer")
        );
        click_menu_item(&client_conn, &service, menu_path.as_str(), updated[2].0).await;
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            TrayEvent::Disconnect(DisconnectTarget::Desktop("visit-7".into()))
        );

        // Clicking Quit emits TrayEvent::Quit.
        click_menu_item(&client_conn, &service, menu_path.as_str(), quit_id).await;
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            TrayEvent::Quit
        );

        // 5. Watcher disappears: shown() becomes false and Availability(false) arrives.
        drop(watcher_conn);
        assert!(
            wait_until(Duration::from_secs(3), || !tray.shown()),
            "tray did not clear shown() when watcher disappeared"
        );
        let mut saw_unavailable = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(TrayEvent::Availability(false)) = rx.try_recv() {
                saw_unavailable = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_unavailable, "expected Availability(false)");

        // 6. Watcher returns: item re-registers and shown() becomes true again.
        let items2 = Arc::new(Mutex::new(Vec::<String>::new()));
        let watcher_conn2 = Builder::address(bus.address.as_str())
            .unwrap()
            .serve_at(
                "/StatusNotifierWatcher",
                FakeWatcher {
                    items: items2.clone(),
                    host_registered: true,
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        watcher_conn2.request_name(watcher_name).await.unwrap();
        assert!(
            wait_until(Duration::from_secs(3), || tray.shown()
                && !items2.lock().unwrap().is_empty()),
            "tray did not re-register when watcher returned"
        );

        tray.close();
        assert!(!tray.shown());
        drop(client_conn);
        drop(watcher_conn2);
    });
}

#[test]
fn single_instance_per_profile_and_no_dbus_fallback() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("skipping private D-Bus test: dbus-daemon unavailable");
        return;
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let Instance::First(first) = Tray::start(
        Some(bus.address.clone()),
        Some("io.deskpane.Instance.p_alpha".into()),
        None,
        false,
        "deskpane-alpha".into(),
        TrayState::default(),
        move |event| {
            let _ = tx.send(event);
        },
    ) else {
        panic!("expected first alpha instance");
    };

    // Second launch for the same profile asks the first to open and exits.
    let second = Tray::start(
        Some(bus.address.clone()),
        Some("io.deskpane.Instance.p_alpha".into()),
        Some("launch-tok-99".into()),
        false,
        "deskpane-alpha".into(),
        TrayState::default(),
        |_| {},
    );
    assert!(matches!(second, Instance::Running));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        TrayEvent::Open(Some("launch-tok-99".into()))
    );

    // Different profile coexists as its own first instance.
    let Instance::First(other) = Tray::start(
        Some(bus.address.clone()),
        Some("io.deskpane.Instance.p_beta".into()),
        None,
        false,
        "deskpane-beta".into(),
        TrayState::default(),
        |_| {},
    ) else {
        panic!("expected separate beta instance");
    };

    // Missing D-Bus starts normally with shown() == false.
    let Instance::First(no_bus) = Tray::start(
        Some("unix:path=/nonexistent/deskpane-tray-bus".into()),
        Some("io.deskpane.Instance.p_alpha".into()),
        None,
        false,
        "deskpane-nobus".into(),
        TrayState::default(),
        |_| {},
    ) else {
        panic!("expected no-dbus fallback to start as First");
    };
    assert!(!no_bus.shown());

    no_bus.close();
    other.close();
    first.close();
}

#[test]
fn updated_launch_queues_and_inherits_instance_name() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("skipping private D-Bus test: dbus-daemon unavailable");
        return;
    };

    let (old_tx, old_rx) = std::sync::mpsc::channel();
    let Instance::First(old) = Tray::start(
        Some(bus.address.clone()),
        Some("io.deskpane.Instance.p_update".into()),
        None,
        false,
        "deskpane-update-old".into(),
        TrayState::default(),
        move |event| {
            let _ = old_tx.send(event);
        },
    ) else {
        panic!("expected old instance to start as First");
    };

    // Updated launch queues for the bus name and continues immediately without
    // calling Open on the old instance.
    let (new_tx, new_rx) = std::sync::mpsc::channel();
    let Instance::First(new) = Tray::start(
        Some(bus.address.clone()),
        Some("io.deskpane.Instance.p_update".into()),
        Some("update-tok".into()),
        true,
        "deskpane-update-new".into(),
        TrayState::default(),
        move |event| {
            let _ = new_tx.send(event);
        },
    ) else {
        panic!("expected updated instance to continue as First");
    };
    assert!(
        old_rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "updated launch must not call Open on the old instance"
    );

    // Once the old instance exits, D-Bus hands ownership to the queued new one.
    old.close();

    let third = Tray::start(
        Some(bus.address.clone()),
        Some("io.deskpane.Instance.p_update".into()),
        Some("after-update".into()),
        false,
        "deskpane-update-third".into(),
        TrayState::default(),
        |_| {},
    );
    assert!(matches!(third, Instance::Running));
    assert_eq!(
        new_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        TrayEvent::Open(Some("after-update".into()))
    );

    new.close();
}

/// Requires an isolated X server. Closing the actual main window removes
/// the old view's event subscription before the tray opens its replacement.
#[test]
#[ignore = "runs separately on Xvfb"]
fn access_reopens_the_host_panel_after_close_to_tray() {
    use x11rb::{
        connection::Connection as _,
        protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, MapState},
    };
    struct App(Child);
    impl Drop for App {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let bus = PrivateBus::start().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    rt.block_on(async {
        let items = Arc::new(Mutex::new(Vec::new()));
        let conn = Builder::address(bus.address.as_str()).unwrap()
            .serve_at("/StatusNotifierWatcher", FakeWatcher { items: items.clone(), host_registered: true }).unwrap()
            .build().await.unwrap();
        conn.request_name("org.kde.StatusNotifierWatcher").await.unwrap();
        let (x, screen) = x11rb::connect(None).unwrap();
        let root = x.setup().roots[screen].root;
        let atom = |name| x.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let title = atom(b"_NET_WM_NAME");
        let windows = || x.query_tree(root).unwrap().reply().unwrap().children;
        let visible = |expected: &str| windows().into_iter().find(|&id| {
            x.get_window_attributes(id).unwrap().reply().is_ok_and(|w| w.map_state == MapState::VIEWABLE)
                && x.get_property(false, id, title, AtomEnum::ANY, 0, 100).unwrap().reply()
                    .is_ok_and(|p| p.value == expected.as_bytes())
        });
        let dir = tempfile::tempdir().unwrap();
        let _app = App(Command::new(env!("CARGO_BIN_EXE_deskpane-gpui"))
            .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env("DESKPANE_PROFILE_DIR", dir.path())
            .env("DESKPANE_STATE_DIR", dir.path().join("host"))
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("DESKPANE_LOOPBACK_ONLY", "1")
            .env("DESKPANE_MOCK_DESKTOP", "1")
            .env("LANG", "en_US.UTF-8")
            .env_remove("WAYLAND_DISPLAY").env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap());
        let limit = Duration::from_secs(30);
        assert!(wait_until(limit, || !items.lock().unwrap().is_empty() && visible("DeskPane").is_some()));
        let service = items.lock().unwrap()[0].clone();
        let menu = read_menu_items(&conn, &service, "/MenuBar").await;
        let original = visible("DeskPane").unwrap();
        let close = ClientMessageEvent::new(32, original, atom(b"WM_PROTOCOLS"),
            [atom(b"WM_DELETE_WINDOW"), 0, 0, 0, 0]);
        x.send_event(false, original, EventMask::NO_EVENT, close).unwrap().check().unwrap();
        assert!(wait_until(limit, || !windows().contains(&original)), "main window did not close");
        click_menu_item(&conn, &service, "/MenuBar", menu[3].0).await;
        assert!(wait_until(limit, || visible("DeskPane · Remote access").is_some()),
            "the recreated window did not display Remote access");
    });
}
