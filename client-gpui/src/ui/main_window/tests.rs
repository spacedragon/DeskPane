use deskpane_i18n as tr;
use super::{
    DeviceAction, PowerSegment, SidebarNav, app_settings::sidebar_entry, device_actions,
    frosted_preview_image_bounds, tcp_entries,
};
use gpui_kit::{ParentElement, Styled, div, InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::prelude::FluentBuilder as _;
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
        device_actions(
            true,
            PowerSegment::Hidden,
            false,
            window,
            cx,
            |probe, action, _, _| probe.0.push(action),
            |_, _, cx| cx.notify(),
        )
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
        let actions = device_actions(
            false,
            PowerSegment::Hidden,
            false,
            window,
            cx,
            |probe: &mut Self, action, _, _| probe.0.push(action),
            |_, _, cx| cx.notify(),
        );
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
    use super::{AppController, MainWindowView, PowerChoice, PowerConfirm, PowerSegment};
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
    let pin2 = deskpane_iroh::SecretKey::generate().public().to_string();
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
        power_capable: Some(true),
        wake_interfaces: vec![],
    };
    let host2 = PairedHostRecord {
        host_id: format!("iroh:{pin2}"),
        host_name: "SecondHost".into(),
        address: "127.0.0.2".into(),
        port: 1,
        cert_fingerprint: pin2,
        auth_token: "tok2".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        power_capable: Some(true),
        wake_interfaces: vec![],
    };
    ctrl.update(&mut app, |c, _| {
        c.pair_now(host.clone());
        c.pair_now(host2.clone());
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

    // 1. All overlays stay open while host is online and selected.
    view.update(cx, |v, cx| {
        v.presence.record_for_test(&host.host_id, Reach::Online);
        v.app_launcher_host_id = Some(host.host_id.clone());
        v.tile_context_menu = Some(sample_menu());
        v.power_menu_open = true;
        v.power_menu_opened = Some((host.host_id.clone(), PowerSegment::Online));
        v.power_confirm = Some(PowerConfirm {
            host_id: host.host_id.clone(),
            host_name: host.host_name.clone(),
            choice: PowerChoice::Shutdown,
        });
        v.reconcile_remote_app_overlays(cx);
    });
    view.read_with(cx, |v, _| {
        assert!(v.app_launcher_host_id.is_some());
        assert!(v.tile_context_menu.is_some());
        assert!(v.power_menu_open);
        assert!(v.power_confirm.is_some());
    });

    // 2. Host goes offline -> BOTH remote-app overlays AND power menu/confirm close automatically.
    view.update(cx, |v, cx| {
        v.presence.record_for_test(&host.host_id, Reach::NotFound);
        v.presence.record_for_test(&host.host_id, Reach::NotFound);
        v.reconcile_remote_app_overlays(cx);
    });
    view.read_with(cx, |v, _| {
        assert!(v.app_launcher_host_id.is_none());
        assert!(v.tile_context_menu.is_none());
        assert!(!v.power_menu_open);
        assert!(v.power_confirm.is_none());
    });

    // 3. Reopen while online, then switch device -> BOTH sides' menus and modals close automatically.
    view.update(cx, |v, cx| {
        v.presence.record_for_test(&host.host_id, Reach::Online);
        v.app_launcher_host_id = Some(host.host_id.clone());
        v.tile_context_menu = Some(sample_menu());
        v.power_menu_open = true;
        v.power_menu_opened = Some((host.host_id.clone(), PowerSegment::Online));
        v.power_confirm = Some(PowerConfirm {
            host_id: host.host_id.clone(),
            host_name: host.host_name.clone(),
            choice: PowerChoice::Sleep,
        });
        v.select_device(host2.host_id.clone(), cx);
    });
    view.read_with(cx, |v, _| {
        assert!(v.app_launcher_host_id.is_none());
        assert!(v.tile_context_menu.is_none());
        assert!(!v.power_menu_open);
        assert!(v.power_confirm.is_none());
    });

    // 4. Reopen on host, then remove/unpair host -> all overlays close automatically.
    view.update(cx, |v, cx| {
        v.select_device(host.host_id.clone(), cx);
        v.presence.record_for_test(&host.host_id, Reach::Online);
        v.app_launcher_host_id = Some(host.host_id.clone());
        v.tile_context_menu = Some(sample_menu());
        v.power_menu_open = true;
        v.power_menu_opened = Some((host.host_id.clone(), PowerSegment::Online));
        v.reconcile_remote_app_overlays(cx);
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
        assert!(!v.power_menu_open);
    });
}

/// The action row with a power segment that opens a menu over a bottom hero app strip.
#[derive(Default)]
struct PowerProbe {
    actions: Vec<DeviceAction>,
    open: bool,
    tile_clicks: usize,
    tile_right_clicks: usize,
    tile_menu_open: bool,
    launcher_open: bool,
}

impl Render for PowerProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.open;
        let tile_menu_open = self.tile_menu_open;
        let launcher_open = self.launcher_open;
        let actions = device_actions(
            true,
            PowerSegment::Online,
            open,
            window,
            cx,
            |probe, action, _, _| {
                if matches!(
                    action,
                    DeviceAction::PowerShutdown | DeviceAction::PowerSleep | DeviceAction::PowerOn
                ) {
                    probe.open = false;
                }
                probe.actions.push(action);
            },
            |probe, _, cx| {
                if !probe.open {
                    probe.tile_menu_open = false;
                    probe.launcher_open = false;
                }
                probe.open = !probe.open;
                cx.notify();
            },
        );
        // Simulate hero app tiles positioned right above the action bar, directly under
        // the upward-opening power dropdown.
        let hero_tiles = div()
            .flex_1()
            .w_full()
            .flex()
            .items_end()
            .justify_between()
            .px(px(14.))
            .pb(px(12.))
            .child(
                div()
                    .id("probe-tile-left")
                    .w(px(148.))
                    .h(px(86.))
                    .on_click(cx.listener(|this, _, _, _| this.tile_clicks += 1))
                    .on_mouse_down(
                        gpui_kit::MouseButton::Right,
                        cx.listener(|this, _, _, cx| {
                            this.tile_right_clicks += 1;
                            this.tile_menu_open = true;
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .id("probe-tile-under-power")
                    .w(px(220.))
                    .h(px(86.))
                    .on_click(cx.listener(|this, _, _, _| this.tile_clicks += 1))
                    .on_mouse_down(
                        gpui_kit::MouseButton::Right,
                        cx.listener(|this, _, _, cx| {
                            this.tile_right_clicks += 1;
                            this.tile_menu_open = true;
                            cx.notify();
                        }),
                    ),
            );

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    let closed = if this.tile_menu_open {
                        this.tile_menu_open = false;
                        true
                    } else if this.launcher_open {
                        this.launcher_open = false;
                        true
                    } else if this.open {
                        this.open = false;
                        true
                    } else {
                        false
                    };
                    if closed {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }
            }))
            .child(hero_tiles)
            .child(actions)
            .when(open, |root| {
                root.child(
                    div()
                        .id("power-menu-dismiss")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            gpui_kit::MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.open = false;
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            gpui_kit::MouseButton::Right,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.open = false;
                                cx.notify();
                            }),
                        ),
                )
            })
            .when(tile_menu_open, |root| {
                root.child(
                    div()
                        .id("probe-tile-menu-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            gpui_kit::MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.tile_menu_open = false;
                                cx.notify();
                            }),
                        ),
                )
            })
            .when(launcher_open, |root| {
                root.child(
                    div()
                        .id("probe-launcher-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            gpui_kit::MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.launcher_open = false;
                                cx.notify();
                            }),
                        ),
                )
            })
    }
}

#[test]
fn power_menu_over_app_tiles_blocks_click_through_in_both_directions() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| PowerProbe::default());
    let width = 646.;
    cx.simulate_resize(size(px(width), px(300.)));
    cx.run_until_parked();
    let power_point = point(px(width * 0.7), px(268.));
    let left_tile_point = point(px(80.), px(180.));
    let menu_item_over_tile = point(px(width * 0.8 - 110.), px(166.));

    // 1. Open power menu -> clicking a menu item over the app tile triggers shutdown
    //    and NEVER clicks through to the tile underneath.
    cx.simulate_mouse_move(power_point, None, Modifiers::none());
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |p, _| assert!(p.open));

    cx.simulate_click(menu_item_over_tile, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |p, _| {
        assert!(!p.open);
        assert_eq!(p.actions, [DeviceAction::PowerShutdown]);
        assert_eq!(p.tile_clicks, 0, "power menu item click must not hit tile underneath");
    });

    // 2. Reopen power menu -> clicking outside directly over an app tile ONLY closes
    //    the power menu and NEVER clicks through to the tile underneath.
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |p, _| assert!(p.open));

    cx.simulate_click(left_tile_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |p, _| {
        assert!(!p.open);
        assert_eq!(p.tile_clicks, 0, "outside click must only close power menu, not click tile");
    });

    // 3. Reopen power menu -> right-clicking an app tile ONLY closes power menu without opening tile menu.
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    cx.simulate_event(gpui_kit::MouseDownEvent {
        position: left_tile_point,
        button: gpui_kit::MouseButton::Right,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    cx.run_until_parked();
    view.read_with(cx, |p, _| {
        assert!(!p.open);
        assert_eq!(p.tile_right_clicks, 0);
        assert!(!p.tile_menu_open);
    });

    // 4. App tile context menu open -> clicking directly on the power button ONLY closes
    //    the tile context menu and does NOT open the power menu.
    view.update(cx, |p, cx| {
        p.tile_menu_open = true;
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |p, _| {
        assert!(!p.tile_menu_open);
        assert!(!p.open, "tile context menu backdrop must block clicking power button");
    });

    // 5. Launcher modal open -> clicking directly on the power button ONLY closes the
    //    launcher modal and does NOT open the power menu.
    view.update(cx, |p, cx| {
        p.launcher_open = true;
        cx.notify();
    });
    cx.run_until_parked();
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |p, _| {
        assert!(!p.launcher_open);
        assert!(!p.open, "launcher modal backdrop must block clicking power button");
    });

    // 6. Escape closes only the currently open layer.
    view.update(cx, |p, cx| {
        p.open = true;
        cx.notify();
    });
    cx.run_until_parked();
    let esc = cx.update(|_, cx| Keystroke::parse_with_os("escape", cx.platform_info().os).unwrap());
    cx.simulate_event(KeyDownEvent {
        keystroke: esc.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke: esc });
    cx.run_until_parked();
    view.read_with(cx, |p, _| assert!(!p.open));
}

#[test]
fn power_segment_opens_a_menu_with_shutdown_and_sleep() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| PowerProbe::default());
    let width = 646.;
    cx.simulate_resize(size(px(width), px(300.)));
    cx.run_until_parked();
    // Five equal segments: watch, terminal, files, power, settings.
    let power_point = point(px(width * 0.7), px(268.));
    cx.simulate_mouse_move(power_point, None, Modifiers::none());
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |probe, _| assert!(probe.open));
    // The menu sits above the power segment, right-aligned to it.
    let menu_x = px(width * 0.8 - 110.);
    cx.simulate_click(point(menu_x, px(166.)), Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |probe, _| {
        assert_eq!(probe.actions, [DeviceAction::PowerShutdown]);
        assert!(!probe.open);
    });
}

#[test]
fn power_menu_closes_on_an_outside_click_and_on_escape() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| PowerProbe::default());
    let width = 646.;
    cx.simulate_resize(size(px(width), px(300.)));
    cx.run_until_parked();
    let power_point = point(px(width * 0.7), px(268.));
    // Open the menu, then click the empty area above the bar.
    cx.simulate_mouse_move(power_point, None, Modifiers::none());
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |probe, _| assert!(probe.open));
    cx.simulate_click(point(px(width * 0.5), px(60.)), Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |probe, _| assert!(!probe.open));
    // Reopen and dismiss with Escape.
    cx.simulate_mouse_move(power_point, None, Modifiers::none());
    cx.simulate_click(power_point, Modifiers::none());
    cx.run_until_parked();
    view.read_with(cx, |probe, _| assert!(probe.open));
    let keystroke = cx.update(|_, cx| Keystroke::parse_with_os("escape", cx.platform_info().os).unwrap());
    cx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke });
    cx.run_until_parked();
    view.read_with(cx, |probe, _| assert!(!probe.open));
}

#[test]
fn power_segment_follows_presence_not_the_desktop_session() {
    use super::{PowerSegment, power_segment_for};
    use crate::ui::main_window::presence::HostStatus;
    // Reachable without an open desktop session: still shut down / sleep.
    assert_eq!(power_segment_for(HostStatus::Online, Some(true), false), PowerSegment::Online);
    // A live session behaves the same.
    assert_eq!(power_segment_for(HostStatus::Connected, Some(true), true), PowerSegment::Online);
    // Confirmed unreachable: wake only when interfaces are recorded.
    assert_eq!(power_segment_for(HostStatus::NotFound, Some(true), true), PowerSegment::Wake);
    assert_eq!(power_segment_for(HostStatus::NotFound, Some(true), false), PowerSegment::NoWakeInfo);
    // Old Hosts never show the button.
    assert_eq!(power_segment_for(HostStatus::Online, Some(false), true), PowerSegment::Hidden);
    assert_eq!(power_segment_for(HostStatus::Connected, Some(false), true), PowerSegment::Hidden);
    // Reachable but capability never reported (for example, after a
    // client restart with a pairing made before this was recorded).
    assert_eq!(power_segment_for(HostStatus::Online, None, false), PowerSegment::UnknownCapability);
    // Connecting, checking, unknown and failed never show Power On.
    for status in [HostStatus::Connecting, HostStatus::Checking, HostStatus::Unknown, HostStatus::Failed] {
        assert_eq!(power_segment_for(status, Some(true), true), PowerSegment::Hidden, "{status:?}");
    }
}
