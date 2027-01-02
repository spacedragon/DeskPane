use deskpane_i18n as tr;
use super::{
    DeviceAction, SidebarNav, app_settings::sidebar_entry, device_actions,
    frosted_preview_image_bounds, tcp_entries,
};
use gpui_kit::{ParentElement, Styled, div};
use gpui_kit::{
    Bounds, Context, DevicePixels, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers,
    Render, TestAppContext, Window, point, px, size,
};

/// The frosted field is 320x200 (16:10), upscaled from the Host's color field.
fn frosted_image_size() -> gpui_kit::Size<DevicePixels> {
    size(DevicePixels(320), DevicePixels(200))
}

#[test]
fn frosted_preview_covers_a_wider_card_without_side_bars() {
    let bounds = Bounds {
        origin: point(px(40.), px(20.)),
        size: size(px(640.), px(260.)),
    };
    let target = frosted_preview_image_bounds(bounds, frosted_image_size());
    // Cover keeps the card's width and overflows vertically, centered.
    assert_eq!(target.size.width, px(640.));
    assert_eq!(target.size.height, px(400.));
    assert_eq!(target.origin.x, bounds.origin.x);
    assert_eq!(target.origin.y, px(-50.));
    assert!(target.origin.y < bounds.origin.y);
    assert!(target.origin.y + target.size.height > bounds.origin.y + bounds.size.height);
}

#[test]
fn frosted_preview_covers_a_taller_card_without_top_or_bottom_bars() {
    let bounds = Bounds {
        origin: point(px(40.), px(20.)),
        size: size(px(320.), px(300.)),
    };
    let target = frosted_preview_image_bounds(bounds, frosted_image_size());
    // Cover keeps the card's height and overflows horizontally, centered.
    assert_eq!(target.size.width, px(480.));
    assert_eq!(target.size.height, px(300.));
    assert_eq!(target.origin.y, bounds.origin.y);
    assert_eq!(target.origin.x, px(-40.));
    assert!(target.origin.x < bounds.origin.x);
    assert!(target.origin.x + target.size.width > bounds.origin.x + bounds.size.width);
}

struct SidebarProbe(SidebarNav);

impl Render for SidebarProbe {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().flex_col().child(div().flex_1()).child(
            sidebar_entry(self.0 == SidebarNav::AppSettings, true, cx, |probe, cx| {
                probe.0 = SidebarNav::AppSettings;
                cx.notify();
            }),
        )
    }
}

#[test]
fn bottom_settings_entry_works_without_a_host_and_excludes_device_selection() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| SidebarProbe(SidebarNav::DeviceDetail));
    for height in [640., 820.] {
        view.update(cx, |probe, cx| {
            probe.0 = SidebarNav::DeviceDetail;
            cx.notify();
        });
        cx.simulate_resize(size(px(248.), px(height)));
        cx.run_until_parked();
        cx.simulate_click(point(px(60.), px(height - 18.)), Modifiers::none());
        view.read_with(cx, |probe, _| {
            assert_eq!(probe.0, SidebarNav::AppSettings);
            assert!(!probe.0.shows_device());
        });
    }
    for page in [SidebarNav::DeviceDetail, SidebarNav::DeviceSettings, SidebarNav::CaptureCard] {
        assert!(page.shows_device());
    }
    assert!(!SidebarNav::LocalHost.shows_device());
}

// Use the real action row with an event sink instead of opening a shell or session.
#[derive(Default)]
struct ActionProbe(Vec<DeviceAction>);

impl Render for ActionProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        device_actions(true, window, cx, |probe, action, _, _| probe.0.push(action))
    }
}

#[test]
fn each_action_activates_once_including_padding_at_both_window_sizes() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| ActionProbe::default());
    for width in [646., 966.] {
        cx.simulate_resize(size(px(width), px(100.)));
        cx.run_until_parked();
        for x in [
            4.,
            width / 4. - 4.,
            width / 4. + 4.,
            width / 2. - 4.,
            width / 2. + 4.,
            width * 0.75 - 4.,
            width * 0.75 + 4.,
            width - 4.,
        ] {
            let point = point(px(x), px(55.));
            cx.simulate_mouse_move(point, None, Modifiers::none());
            cx.simulate_click(point, Modifiers::none());
        }
        view.update(cx, |probe, _| {
            use DeviceAction::*;
            assert_eq!(
                probe.0,
                [Watch, Watch, Terminal, Terminal, Files, Files, Settings, Settings]
            );
            probe.0.clear();
        });
    }
}

#[test]
fn named_actions_are_focusable_and_activate_with_enter_and_space() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| ActionProbe::default());
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
    let tree: serde_json::Value = serde_json::from_str(&tree).unwrap();
    let nodes = tree["nodes"].as_object().unwrap();
    for label in [tr::view_only(), tr::terminal(), tr::file_transfer(), tr::device_settings()] {
        assert!(
            nodes
                .values()
                .any(|node| { node["aria"]["role"] == "Button" && node["aria"]["label"] == label }),
            "{tree}"
        );
    }
    for key in ["enter", "space", "enter", "space"] {
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        let keystroke =
            cx.update(|_, cx| Keystroke::parse_with_os(key, cx.platform_info().os).unwrap());
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke });
    }
    view.read_with(cx, |probe, _| {
        assert_eq!(
            probe.0,
            [
                DeviceAction::Watch,
                DeviceAction::Terminal,
                DeviceAction::Files,
                DeviceAction::Settings
            ]
        )
    });
}

/// The card and the row of a device that sends no picture.
#[derive(Default)]
struct TcpProbe(Vec<DeviceAction>);

impl Render for TcpProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let actions = device_actions(false, window, cx, |probe: &mut Self, action, _, _| {
            probe.0.push(action);
        });
        let entries = tcp_entries(cx, |probe: &mut Self, action, _, _| probe.0.push(action));
        div().size_full().flex().flex_col().child(div().h(px(220.)).child(entries)).child(actions)
    }
}

#[test]
fn without_a_picture_the_page_offers_the_terminal_and_files() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| TcpProbe::default());
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
    let tree: serde_json::Value = serde_json::from_str(&tree).unwrap();
    let mut labels: Vec<_> = tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .filter(|node| node["aria"]["role"] == "Button")
        .map(|node| node["aria"]["label"].as_str().unwrap().to_owned())
        .collect();
    labels.sort();
    let (terminal, files) = (tr::terminal(), tr::file_transfer());
    let mut expected = [terminal, terminal, files, files, tr::device_settings()];
    expected.sort();
    assert_eq!(labels, expected);
    for _ in 0..5 {
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        let keystroke =
            cx.update(|_, cx| Keystroke::parse_with_os("enter", cx.platform_info().os).unwrap());
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke });
    }
    view.read_with(cx, |probe, _| {
        use DeviceAction::*;
        assert_eq!(probe.0, [Terminal, Files, Terminal, Files, Settings]);
    });
}

#[cfg(target_os = "macos")]
#[test]
fn remote_app_overlays_close_when_host_goes_offline_or_is_removed() {
    use super::super::remote_apps_panel::{AppTileContextMenu, TileMenuAction};
    use super::{AppController, MainWindowView};
    use crate::{
        bridge::NativeBridge, model::store::PairedHostRecord,
        platform::local_host::LocalHostControl, transport::presence::Reach,
        ui::local_host::LocalHostPanel,
    };
    use gpui_kit::AppContext as _;
    use std::sync::Arc;

    const CHILD: &str = "MAIN_WINDOW_OVERLAY_TEST_CHILD";
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("profile")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("ui::main_window::tests::remote_app_overlays_close_when_host_goes_offline_or_is_removed")
            .arg("--nocapture")
            .env(CHILD, "1")
            .env(crate::platform::PROFILE_VAR, dir.path().join("profile"))
            .env("HOME", dir.path())
            .env("DESKPANE_LOOPBACK_ONLY", "1")
            .env_remove("DESKPANE_PASTEBOARD")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && log.contains("1 passed"), "{log}");
        return;
    }
    NativeBridge::isolate_test_process();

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
    };
    ctrl.update(&mut app, |c, _| {
        c.pair_now(host.clone());
        c.select_host(host.host_id.clone());
    });
    let local_host = app.new(|cx| LocalHostPanel::new(Arc::new(LocalHostControl::default()), cx));
    let (view, cx) = app.add_window_view(|window, cx| {
        MainWindowView::new(ctrl.clone(), local_host, window, cx)
    });
    cx.run_until_parked();

    let sample_menu = || AppTileContextMenu {
        host_id: host.host_id.clone(),
        position: point(px(100.), px(100.)),
        action: TileMenuAction::OpenWindow {
            window_id: "win:1".into(),
            open_session_id: None,
            attachable: true,
            unavailable_message: String::new(),
        },
        favorite: None,
    };

    // 1. Both overlays stay open while host is online and selected.
    view.update(cx, |v, cx| {
        v.presence.record_for_test(&host.host_id, Reach::Online);
        v.app_launcher_host_id = Some(host.host_id.clone());
        v.tile_context_menu = Some(sample_menu());
        v.reconcile_remote_app_overlays(cx);
    });
    view.read_with(cx, |v, _| {
        assert!(v.app_launcher_host_id.is_some());
        assert!(v.tile_context_menu.is_some());
    });

    // 2. Host goes offline -> both overlays close automatically.
    view.update(cx, |v, cx| {
        v.presence.record_for_test(&host.host_id, Reach::NotFound);
        v.presence.record_for_test(&host.host_id, Reach::NotFound);
        v.reconcile_remote_app_overlays(cx);
    });
    view.read_with(cx, |v, _| {
        assert!(v.app_launcher_host_id.is_none());
        assert!(v.tile_context_menu.is_none());
    });

    // 3. Reopen while online, then remove/unpair host -> both overlays close automatically.
    view.update(cx, |v, cx| {
        v.presence.record_for_test(&host.host_id, Reach::Online);
        v.app_launcher_host_id = Some(host.host_id.clone());
        v.tile_context_menu = Some(sample_menu());
        v.reconcile_remote_app_overlays(cx);
    });
    view.read_with(cx, |v, _| {
        assert!(v.app_launcher_host_id.is_some());
        assert!(v.tile_context_menu.is_some());
    });
    ctrl.update(cx, |c, _| {
        c.store_data.hosts.retain(|h| h.host_id != host.host_id);
        c.selected_host_id = None;
    });
    view.update(cx, |v, cx| {
        v.reconcile_remote_app_overlays(cx);
    });
    view.read_with(cx, |v, _| {
        assert!(v.app_launcher_host_id.is_none());
        assert!(v.tile_context_menu.is_none());
    });
}
