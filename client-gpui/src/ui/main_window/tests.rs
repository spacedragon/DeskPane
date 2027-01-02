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

/// The action row with a power segment that opens a menu.
#[derive(Default)]
struct PowerProbe {
    actions: Vec<DeviceAction>,
    open: bool,
}

impl Render for PowerProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.open;
        let actions = device_actions(
            true,
            PowerSegment::Online,
            open,
            window,
            cx,
            |probe, action, _, _| {
                // As the real view, choosing a power action closes the menu.
                if matches!(action, DeviceAction::PowerShutdown | DeviceAction::PowerSleep | DeviceAction::PowerOn) {
                    probe.open = false;
                }
                probe.actions.push(action);
            },
            |probe, _, cx| {
                probe.open = !probe.open;
                cx.notify();
            },
        );
        // As in the hero card, the bar sits at the bottom, with room above
        // for the menu; the dismiss layer covers the empty area above it.
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if this.open && ev.keystroke.key == "escape" {
                    this.open = false;
                    cx.notify();
                }
            }))
            .when(open, |root| {
                root.child(
                    div()
                        .id("power-menu-dismiss")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open = false;
                            cx.notify();
                        })),
                )
            })
            .child(div().flex_1())
            .child(actions)
    }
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
