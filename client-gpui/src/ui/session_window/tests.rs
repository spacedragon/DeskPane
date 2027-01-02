use super::{Slider, SliderState, hud_layer};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext, Bounds, Context, Entity, InteractiveElement, IntoElement, Modifiers, MouseButton,
    ParentElement, Pixels, Render, ScrollDelta, ScrollEvent, StatefulInteractiveElement, Styled,
    TestAppContext, Window, canvas, div, point, px,
};
use std::{cell::Cell, rc::Rc};

// GPUI disables debug selectors in release builds. Measure the painted area
// without adding a flex item or intercepting clicks.
#[derive(Default)]
pub(super) struct LayoutProbe(Rc<Cell<Option<Bounds<Pixels>>>>);

impl LayoutProbe {
    pub(super) fn marker(&self) -> impl IntoElement + use<> {
        let bounds = self.0.clone();
        bounds.set(None);
        canvas(|_, _, _| (), move |area, _, _, _| bounds.set(Some(area)))
            .absolute()
            .inset_0()
    }

    pub(super) fn bounds(&self) -> Bounds<Pixels> {
        self.0.get().expect("element was not painted")
    }
}

// Exercise the production hitboxes without starting a NativeBridge or connecting to a host.
struct SessionProbe {
    open: bool,
    titlebar: bool,
    slider: Entity<SliderState>,
    underlying: Vec<&'static str>,
}

impl Render for SessionProbe {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(
                div()
                    .id("underlying")
                    .size_full()
                    .on_any_mouse_down(cx.listener(|s, _, _, _| s.underlying.push("down")))
                    .on_mouse_move(cx.listener(|s, ev: &gpui_kit::MouseMoveEvent, _, _| {
                        if ev.pressed_button.is_some() {
                            s.underlying.push("drag");
                        }
                    }))
                    .capture_any_mouse_up(cx.listener(|s, _, _, _| s.underlying.push("up")))
                    .on_scroll(cx.listener(|s, _, _, _| s.underlying.push("scroll")))
                    .on_click(cx.listener(|s, _, _, cx| {
                        s.underlying.push("click");
                        s.open = !s.open;
                        cx.notify();
                    })),
            )
            .when(self.open, |root| {
                let panel = div()
                    .h(px(100.0))
                    .flex()
                    .items_center()
                    .child(Slider::new(&self.slider));
                root.child(hud_layer(panel.id("panel"), None, self.titlebar, cx, |s, cx| {
                    s.open = false;
                    cx.notify();
                }))
            })
    }
}

fn session(_: &mut Window, cx: &mut Context<SessionProbe>) -> SessionProbe {
    SessionProbe {
        open: true,
        titlebar: true,
        slider: cx.new(|_| SliderState::new()),
        underlying: Vec::new(),
    }
}

#[test]
fn long_system_shortcuts_leave_both_ends_of_the_switch_clickable() {
    #[derive(Default)]
    struct Probe {
        checked: bool,
        row: LayoutProbe,
    }
    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let row = super::system_shortcuts_row(
                "Win · Alt+Tab · Ctrl+Esc",
                super::Switch::new("shortcuts")
                    .checked(self.checked)
                    .on_change(cx.listener(|probe, checked, _, cx| {
                        probe.checked = *checked;
                        cx.notify();
                    })),
            );
            div().size_full().child(hud_layer(
                div()
                    .id("panel")
                    .border_1()
                    .p(px(16.))
                    .text_size(px(13.))
                    .child(row.child(self.row.marker())),
                None,
                true,
                cx,
                |_, _| panic!("click escaped the panel"),
            ))
        }
    }

    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| Probe::default());
    for (width, height) in [(800., 520.), (1100., 780.)] {
        cx.simulate_resize(gpui_kit::size(px(width), px(height)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let row = view.read_with(cx, |probe, _| probe.row.bounds());
        assert_eq!(row.right(), px(width - super::HUD_MARGIN as f32 - 17.));
        for (inset, expected) in [(33., true), (3., false)] {
            let position = point(row.right() - px(inset), row.center().y);
            cx.simulate_click(position, Modifiers::none());
            assert_eq!(view.read_with(cx, |probe, _| probe.checked), expected);
            cx.update(|window, cx| assert!(window.focused(cx).is_some()));
        }
    }
}

#[test]
fn outside_click_only_dismisses_then_next_click_reaches_underlying_control() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(session);
    let right = cx.update(|window, _| window.viewport_size().width);
    let toolbar = point(right - px(80.), px(22.));
    let canvas = point(px(80.), px(250.));
    let below_panel = point(right - px(80.), px(161.));

    for (position, button, titlebar) in [
        (toolbar, MouseButton::Left, true),
        (canvas, MouseButton::Left, true),
        (below_panel, MouseButton::Right, true),
        (canvas, MouseButton::Middle, false),
        (point(px(10.), px(8.)), MouseButton::Left, false),
    ] {
        view.update(cx, |s, cx| {
            s.titlebar = titlebar;
            s.underlying.clear();
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_mouse_down(position, button, Modifiers::none());
        cx.simulate_mouse_move(position + point(px(2.), px(2.)), button, Modifiers::none());
        cx.simulate_mouse_up(position, button, Modifiers::none());
        view.read_with(cx, |s, _| {
            assert!(!s.open);
            assert!(s.underlying.is_empty(), "{:?}", s.underlying);
        });
        cx.simulate_click(position, Modifiers::none());
        view.read_with(cx, |s, _| {
            assert!(s.open);
            assert_eq!(s.underlying, ["down", "up", "click"]);
        });
    }
}

#[test]
fn panel_owns_inside_clicks_and_slider_drags_but_allows_outside_scroll() {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(session);
    let right = cx.update(|window, _| window.viewport_size().width);
    let inside = point(right - px(180.), px(110.));
    let outside = point(px(20.), px(110.));
    cx.simulate_click(point(right - px(40.), px(70.)), Modifiers::none());
    cx.simulate_mouse_down(inside, MouseButton::Left, Modifiers::none());
    assert!(view.read_with(cx, |s, cx| s.slider.read(cx).value().end()) > 0.);
    cx.simulate_mouse_move(
        inside - point(px(30.), px(0.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
    view.read_with(cx, |s, cx| {
        assert_eq!(s.slider.read(cx).value().end(), 0.);
        assert!(s.open);
        assert!(s.underlying.is_empty());
    });

    for (position, expected_scrolls) in [(inside, 0), (outside, 1)] {
        cx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Lines(point(0., 1.)),
            ..Default::default()
        });
        view.read_with(cx, |s, _| {
            assert!(s.open);
            assert_eq!(s.underlying, vec!["scroll"; expected_scrolls]);
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn navigation_drag_ends_on_the_titlebar_and_tab_focus_blurs_the_canvas() {
    use gpui_kit::{FocusHandle, NavigationDirection};
    use crate::model::input::InputSessionController;
    use deskpane_protocol::KeyCode;
    struct Probe {
        input: InputSessionController,
        root: FocusHandle,
        tab: FocusHandle,
        held: bool,
        blurred: bool,
    }
    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .track_focus(&self.root)
                .child(div().h(px(44.)).w_full().track_focus(&self.tab))
                .child(super::navigation_buttons(
                    div().id("canvas").flex_1().w_full(),
                    cx,
                    |view, _, _, _| view.held = true,
                    |view, _, _, _| view.held = false,
                ))
        }
    }
    let mut app = TestAppContext::single();
    let (view, cx) = app.add_window_view(|window, cx: &mut Context<Probe>| {
        let root = cx.focus_handle();
        window.focus(&root, cx);
        cx.on_blur(&root, window, |view, _, _| {
            view.blurred = !view.input.release_all("session_root_blur").is_empty();
        })
            .detach();
        let mut input = InputSessionController::native();
        input.window_focused = true;
        input.user_control_enabled = true;
        input.host_connected = true;
        input.host_control_enabled = true;
        input.video_signal_active = true;
        Probe {
            input,
            root,
            tab: cx.focus_handle(),
            held: false,
            blurred: false,
        }
    });
    cx.run_until_parked();
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.focus(&view.read(cx).root.clone(), cx);
        window.refresh();
    });
    cx.run_until_parked();
    for direction in [NavigationDirection::Back, NavigationDirection::Forward] {
        let button = MouseButton::Navigate(direction);
        cx.simulate_mouse_down(point(px(60.), px(160.)), button, Modifiers::none());
        assert!(view.read_with(cx, |v, _| v.held));
        cx.simulate_mouse_up(point(px(60.), px(12.)), button, Modifiers::none());
        assert!(!view.read_with(cx, |v, _| v.held));
    }
    cx.update(|window, cx| {
        assert!(view.read(cx).root.is_focused(window));
        view.update(cx, |probe, _| {
            probe.blurred = false;
            let code = probe.input.linux_keycode(38, Some(KeyCode::KeyA), true, false).unwrap();
            assert!(!probe.input.handle_key(code, true, false).0.is_empty());
            assert!(probe.input.key_held(code));
        });
        window.focus(&view.read(cx).tab.clone(), cx);
        window.refresh();
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, _| v.blurred && !v.input.key_held(KeyCode::KeyA)));
}

#[test]
fn reconnect_or_host_switch_clears_the_signal() {
    use crate::model::state::{HostLink, SessionLifecycle, TransportKind};
    let mut session = SessionLifecycle { session_open: true, ..Default::default() };
    for host in ["first", "first", "second"] {
        assert!(session.on_host_connecting(host));
        assert!(session.on_host_connected(host, TransportKind::Iroh).is_none());
        let HostLink::Connected { quality, .. } = &mut session.host_link else { panic!() };
        assert_eq!(*quality, Default::default());
        quality.rtt_ms = Some(180);
        quality.unstable = true;
        assert_eq!(super::signal_bars(&session.host_link, false).2, 2);
        session.on_host_disconnected(String::new());
        assert_eq!(super::signal_bars(&session.host_link, false).2, 1);
    }
}

#[test]
fn the_refresh_rate_follows_the_display_of_the_window() {
    use gpui_kit::{DisplayId, Subscription};
    use std::{cell::RefCell, time::Duration};
    struct Empty { _display: Subscription }
    impl Render for Empty {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }
    let mut app = TestAppContext::single();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let report = seen.clone();
    let (_view, cx) = app.add_window_view(move |window, cx: &mut Context<Empty>| {
        Empty { _display: super::follow_display(window, cx, move |hz, _, _| report.borrow_mut().push(hz)) }
    });
    for interval in [Some(Duration::from_secs(1) / 144), None, Some(Duration::from_secs(1) / 120)] {
        cx.simulate_display_refresh_interval_change(DisplayId::new(1), interval);
        cx.run_until_parked();
    }
    assert_eq!(*seen.borrow(), [60, 144, 60, 120]);
}

#[test]
fn files_over_the_picture_show_the_hint_and_never_become_remote_input() {
    use gpui_kit::{ExternalPaths, FileDropEvent};

    #[derive(Default)]
    struct Probe {
        dropped: Vec<std::path::PathBuf>,
        forwarded: usize,
        hint: LayoutProbe,
    }
    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let canvas = div()
                .id("session-input")
                .absolute()
                .inset_0()
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|p, _, _, _| p.forwarded += 1),
                );
            div()
                .group(super::FILE_DROP_GROUP)
                .relative()
                .size_full()
                .child(super::accept_files(
                    canvas,
                    cx,
                    |p, _, _, _| p.forwarded += 1,
                    |_, _| {},
                    |p, paths, _| p.dropped = paths,
                ))
                .child(super::file_drop_hint(self.hint.marker()))
        }
    }

    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let (view, cx) = app.add_window_view(|_, _| Probe::default());
    let shown = |cx: &mut gpui_kit::VisualTestContext| {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.read_with(cx, |p, _| p.hint.0.get().is_some())
    };
    let position = point(px(200.), px(200.));
    let file = std::path::PathBuf::from("/synthetic/a.txt");
    let entered = || FileDropEvent::Entered {
        position,
        paths: ExternalPaths([file.clone()].into_iter().collect()),
    };
    assert!(!shown(cx));
    cx.simulate_event(entered());
    assert!(shown(cx));
    cx.simulate_event(FileDropEvent::Exited);
    assert!(!shown(cx));
    view.read_with(cx, |p, _| assert!(p.dropped.is_empty()));

    cx.simulate_event(entered());
    cx.simulate_event(FileDropEvent::Submit { position });
    cx.simulate_event(FileDropEvent::Exited);
    assert!(!shown(cx));
    view.read_with(cx, |p, _| {
        assert_eq!(p.dropped, std::slice::from_ref(&file));
        assert_eq!(p.forwarded, 0);
    });
    // Ordinary input works again after the drop.
    cx.simulate_mouse_move(position, None, Modifiers::none());
    view.read_with(cx, |p, _| assert_eq!(p.forwarded, 1));
}
