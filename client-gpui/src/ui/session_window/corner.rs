use super::*;
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_millis(1200);
const SLIDE: Duration = Duration::from_millis(190);
const SIDE: f32 = 40.;
const HANDLE: f32 = 10.;
const DRAG_THRESHOLD: f64 = 4.;

#[derive(Default)]
struct Slide {
    deadline: Option<Instant>,
    motion: Option<(Instant, f32, f32)>,
    offset: f32,
}

impl Slide {
    fn sample(&mut self, now: Instant, pinned: bool) {
        if pinned {
            self.deadline = None;
        } else {
            self.deadline.get_or_insert(now + IDLE);
        }
        let target = if self.deadline.is_some_and(|d| now >= d) {
            1.
        } else {
            0.
        };
        if self.motion.map_or(self.offset, |(_, _, to)| to) != target {
            self.motion = Some((now, self.offset, target));
        }
        if let Some((at, from, to)) = self.motion {
            let t = (now.saturating_duration_since(at).as_secs_f32() / SLIDE.as_secs_f32()).min(1.);
            self.offset = from + (to - from) * t * t * (3. - 2. * t);
            if t == 1. {
                self.offset = to;
                self.motion = None;
            }
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
enum Edge {
    #[default]
    Right,
    Left,
    Top,
    Bottom,
}

struct Press {
    start: Point<Pixels>,
    grab: Point<Pixels>,
    dragged: Option<Point<Pixels>>,
}

#[derive(Default)]
pub(super) struct Corner {
    slide: Slide,
    wake: Option<(Instant, Task<()>)>,
    hovered: bool,
    press: Option<Press>,
    safe: Bounds<Pixels>,
    window_height: Pixels,
    edge: Edge,
    // Fraction of available travel, so a resize keeps the same edge and relative position.
    along: Option<f32>,
}

impl Corner {
    fn travel(&self) -> Point<Pixels> {
        point(
            (self.safe.size.width - px(SIDE)).max(px(0.)),
            (self.safe.size.height - px(SIDE)).max(px(0.)),
        )
    }

    /// `slide` runs from 0 (fully shown) to 1 (tucked into the edge).
    fn origin_at(&self, slide: f32) -> Point<Pixels> {
        let span = self.travel();
        if let Some(pos) = self.press.as_ref().and_then(|p| p.dragged) {
            return pos.clamp(&self.safe.origin, &(self.safe.origin + span));
        }
        let x = span.x * self.along.unwrap_or(0.);
        let y = self.along.map_or(px(12.).min(span.y), |t| span.y * t);
        let slide = px(SIDE - HANDLE) * slide;
        self.safe.origin
            + match self.edge {
                Edge::Right => point(span.x + slide, y),
                Edge::Left => point(-slide, y),
                Edge::Top => point(x, -slide),
                Edge::Bottom => point(x, span.y + slide),
            }
    }

    fn origin(&self) -> Point<Pixels> {
        self.origin_at(self.slide.offset)
    }

    fn drag_to(&mut self, pointer: Point<Pixels>) {
        let Some(press) = self.press.as_mut() else {
            return;
        };
        if press.dragged.is_some() || (pointer - press.start).magnitude() >= DRAG_THRESHOLD {
            press.dragged = Some(pointer - press.grab);
        }
    }

    fn release(&mut self, pointer: Point<Pixels>) -> bool {
        // Mouse-up may be the first event at the new position.
        self.drag_to(pointer);
        let pos = self.origin();
        let Some(press) = self.press.take() else {
            return false;
        };
        if press.dragged.is_none() {
            return true;
        }
        let p = pos - self.safe.origin;
        let span = self.travel();
        let mut nearest = (Pixels::MAX, self.edge);
        for (distance, edge) in [
            (span.x - p.x, Edge::Right),
            (p.x, Edge::Left),
            (p.y, Edge::Top),
            (span.y - p.y, Edge::Bottom),
        ] {
            if distance < nearest.0 || (distance == nearest.0 && edge == self.edge) {
                nearest = (distance, edge);
            }
        }
        self.edge = nearest.1;
        let (offset, length) = match self.edge {
            Edge::Left | Edge::Right => (p.y, span.y),
            Edge::Top | Edge::Bottom => (p.x, span.x),
        };
        self.along = Some(if length > px(0.) { offset / length } else { 0. });
        self.slide = Slide::default();
        self.hovered = Bounds::new(self.origin(), size(px(SIDE), px(SIDE))).contains(&pointer);
        false
    }

    pub(super) fn cancel_press(&mut self) {
        self.press = None;
        self.hovered = false;
    }

    /// Full button bounds at its dragged or docked resting spot (ignoring idle slide),
    /// so overlays stay clear of it without jumping as it slides in and out.
    pub(super) fn occupied_bounds(&self) -> Bounds<Pixels> {
        Bounds::new(self.origin_at(0.), size(px(SIDE), px(SIDE)))
    }

    pub(super) fn place_panel(&self, panel: Stateful<Div>) -> Stateful<Div> {
        let button = self.origin();
        let gap = px(8.);
        let safe = self.safe;
        let side = matches!(self.edge, Edge::Left | Edge::Right);
        let width = px(HUD_WIDTH as f32)
            .min((safe.size.width - if side { px(SIDE) + gap } else { px(0.) }).max(px(0.)));
        let x = match self.edge {
            Edge::Left => safe.left() + px(SIDE) + gap,
            Edge::Right => safe.right() - px(SIDE) - gap - width,
            _ => button.x + (px(SIDE) - width) / 2.,
        }
        .clamp(safe.left(), safe.right() - width);
        let panel = panel.left(x).w(width);
        // Use a bottom anchor below the midpoint so short panels stay next to the button.
        if self.edge == Edge::Bottom || (side && button.y + px(SIDE / 2.) > safe.center().y) {
            let bottom = if side {
                button.y + px(SIDE)
            } else {
                safe.bottom() - px(SIDE) - gap
            };
            panel
                .bottom(self.window_height - bottom)
                .max_h((bottom - safe.top()).max(px(0.)))
        } else {
            let top = if side {
                button.y
            } else {
                safe.top() + px(SIDE) + gap
            };
            panel.top(top).max_h((safe.bottom() - top).max(px(0.)))
        }
    }

    pub(super) fn sync<V: 'static>(&mut self, window: &Window, hud_open: bool, cx: &mut Context<V>) {
        self.safe = window.fully_visible_bounds();
        self.window_height = window.viewport_size().height;
        let now = Instant::now();
        self.slide
            .sample(now, self.hovered || self.press.is_some() || hud_open);
        let wake = self.slide.deadline.filter(|d| *d > now);
        if self.wake.as_ref().map(|(d, _)| *d) != wake {
            // Dropping a GPUI task cancels its wake, including on exit or view destruction.
            self.wake = wake.map(|at| {
                (
                    at,
                    cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(at.saturating_duration_since(Instant::now()))
                            .await;
                        let _ = this.update(cx, |_, cx| cx.notify());
                    }),
                )
            });
        }
        if self.slide.motion.is_some() {
            window.request_animation_frame();
        }
    }

    fn button<V: 'static>(
        &self,
        cx: &Context<V>,
        corner: fn(&mut V) -> &mut Corner,
        enter: fn(&mut V, &mut Context<V>),
        toggle: fn(&mut V, &mut Context<V>),
    ) -> impl IntoElement + use<V> {
        let origin = self.origin();
        let track = |right: bool| {
            div()
                .w(px(17.))
                .h(px(7.))
                .border(px(1.5))
                .border_color(rgb(0x111827))
                .rounded_full()
                .px(px(1.))
                .flex()
                .items_center()
                .when(right, |row| row.justify_end())
                .child(div().size(px(3.)).rounded_full().bg(rgb(0x111827)))
        };
        // Install capture listeners in paint, before the next down. Fast moves and releases
        // outside the button must work even when no frame was drawn since the press.
        let moved = cx.listener(move |view, event: &MouseMoveEvent, _, cx| {
            let c = corner(view);
            if c.press.is_none() {
                return;
            }
            if event.dragging() {
                c.drag_to(event.position);
                cx.stop_propagation();
            } else {
                c.cancel_press();
            }
            cx.notify();
        });
        let released = cx.listener(move |view, event: &MouseUpEvent, _, cx| {
            if event.button == MouseButton::Left && corner(view).press.is_some() {
                cx.stop_propagation();
                if corner(view).release(event.position) {
                    toggle(view, cx);
                }
                cx.notify();
            }
        });
        let pressed = self.press.is_some();
        let capture = canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                    if phase.capture() && (pressed || ev.dragging()) {
                        moved(ev, window, cx);
                    }
                });
                window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                    if phase.capture() {
                        released(ev, window, cx);
                    }
                });
            },
        )
        .absolute()
        .inset_0();
        // Clip both paint and hit testing to the safe area. Only the moving button occludes.
        div()
            .absolute()
            .left(self.safe.left())
            .top(self.safe.top())
            .w(self.safe.size.width)
            .h(self.safe.size.height)
            .overflow_hidden()
            .child(capture)
            .child(
                div()
                    .id("fullscreen-center")
                    .absolute()
                    .left(origin.x - self.safe.left())
                    .top(origin.y - self.safe.top())
                    .size(px(SIDE))
                    .occlude()
                    .cursor_pointer()
                    .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
                    .on_hover(cx.listener(move |view, inside: &bool, _, cx| {
                        corner(view).hovered = *inside;
                        if *inside {
                            enter(view, cx);
                        }
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            corner(view).press = Some(Press {
                                start: ev.position,
                                grab: ev.position - origin,
                                dragged: None,
                            });
                            enter(view, cx);
                            cx.notify();
                        }),
                    )
                    .rounded(px(12.))
                    .border_1()
                    .border_color(rgba(0x33415532))
                    .bg(rgb(if self.hovered { 0xffffff } else { 0xf6f8fc }))
                    .shadow_md()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(3.))
                    .child(track(false))
                    .child(track(true)),
            )
    }
}

pub(super) fn fullscreen(window: &Window) -> bool {
    window.is_fullscreen() || window.is_simple_fullscreen()
}

pub(super) fn toggle(window: &Window) {
    if window.is_simple_fullscreen() {
        window.toggle_simple_fullscreen();
    } else {
        window.toggle_fullscreen();
    }
}

impl SessionWindowView {
    pub(super) fn sync_fullscreen(&mut self, window: &Window, cx: &mut Context<Self>) {
        let active = fullscreen(window);
        if self.controller.read(cx).fullscreen_chrome.is_fullscreen != active {
            self.stats_cache.invalidate_screen();
            self.corner = Corner::default();
            self.controller.update(cx, |ctrl, cx| {
                if active {
                    self.saved_hud = ctrl.hud_visible;
                    ctrl.fullscreen_chrome.on_enter_fullscreen();
                    ctrl.hud_visible = false;
                } else {
                    ctrl.fullscreen_chrome.on_exit_fullscreen();
                    ctrl.hud_visible = self.saved_hud;
                }
                ctrl.cursor_state.pointer_over_hud = false;
                ctrl.host_client
                    .send_batch(ctrl.input_controller.release_all("fullscreen_transition"));
                ctrl.sync_native_control_hooks();
                cx.notify();
            });
        }
        let vp = window.viewport_size();
        self.canvas_size = SizeF {
            width: f64::from(vp.width).max(1.),
            height: (f64::from(vp.height) - if active { 0. } else { TITLEBAR_HEIGHT }).max(1.),
        };
    }

    pub(super) fn corner_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        self.corner.button(
            cx,
            |this| &mut this.corner,
            |this, cx| {
                this.controller
                    .update(cx, |ctrl, _| ctrl.enter_local_controls())
            },
            |this, cx| {
                this.controller.update(cx, |ctrl, cx| {
                    ctrl.toggle_control_center();
                    cx.notify();
                })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::LayoutProbe;
    use super::{Corner, Edge, HANDLE, IDLE, Instant, SIDE, SLIDE, Slide, hud_layer};
    use gpui_kit::prelude::FluentBuilder as _;
    use gpui_kit::{
        Bounds, Context, InteractiveElement, IntoElement, Modifiers, MouseButton, MouseMoveEvent,
        ParentElement, Render, Styled, TestAppContext, Window, div, point, px, size,
    };

    #[derive(Default)]
    struct Probe {
        corner: Corner,
        panel: LayoutProbe,
        open: bool,
        canvas: Vec<&'static str>,
    }

    impl Render for Probe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.corner.sync(window, self.open, cx);
            div()
                .size_full()
                .child(
                    div()
                        .size_full()
                        .on_any_mouse_down(cx.listener(|s, _, _, _| s.canvas.push("down")))
                        .on_mouse_move(cx.listener(|s, ev: &MouseMoveEvent, _, _| {
                            if ev.dragging() {
                                s.canvas.push("drag");
                            }
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|s, _, _, _| s.canvas.push("up")),
                        ),
                )
                .child(self.corner.button(
                    cx,
                    |s| &mut s.corner,
                    |_, _| {},
                    |s, _| s.open = !s.open,
                ))
                .when(self.open, |root| {
                    root.child(hud_layer(
                        div()
                            .id("panel")
                            .child(self.panel.marker())
                            .h(px(100.)),
                        Some(&self.corner),
                        false,
                        cx,
                        |s, cx| {
                            s.open = false;
                            cx.notify();
                        },
                    ))
                })
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fullscreen_screen_change_during_corner_slide() {
        use super::{AppController, SessionWindowView};
        use crate::model::store::{ClientPrefsData, ClientPrefsStore};
        use crate::platform::TEST_PROFILE;
        use gpui_kit::AppContext;

        crate::bridge::NativeBridge::isolate_test_process();
        let profile = tempfile::tempdir().unwrap();
        TEST_PROFILE.set(Some(profile.path().to_owned()));
        ClientPrefsStore::open_default()
            .save(&ClientPrefsData {
                skip_update_check: true,
                ..Default::default()
            })
            .unwrap();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let ctrl = app.update(|cx| cx.new(|cx| AppController::new(Some("test".into()), None, cx)));
        let (view, cx) =
            app.add_window_view(|window, cx| SessionWindowView::new(ctrl.clone(), window, cx));

        for scale in [2., 1., 2.] {
            cx.update(|window, _| window.toggle_fullscreen());
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert!(ctrl.read_with(cx, |c, _| c.fullscreen_chrome.is_fullscreen));
            // Expire the idle timer without drawing. AppKit's screen-change
            // callback can be the first update after the deadline.
            view.update(cx, |s, _| {
                assert!(s.corner.slide.deadline.is_some());
                s.corner.slide.deadline = Some(Instant::now() - IDLE);
            });
            cx.simulate_scale_factor_change(scale);
            cx.update(|window, cx| window.draw(cx).clear(cx));
            view.read_with(cx, |s, _| assert!(s.corner.slide.motion.is_some()));
            assert!(cx.update(|window, cx| window.simulate_next_frame(cx)) > 0);
            cx.simulate_resize(size(px(1200.), px(800.)));
            view.update(cx, |s, _| {
                if let Some((start, _, _)) = &mut s.corner.slide.motion {
                    *start -= SLIDE;
                }
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            view.read_with(cx, |s, _| assert_eq!(s.corner.slide.offset, 1.));
            cx.update(|window, _| window.toggle_fullscreen());
            cx.run_until_parked();
            assert!(!ctrl.read_with(cx, |c, _| c.fullscreen_chrome.is_fullscreen));
            view.read_with(cx, |s, _| assert_eq!(s.corner.slide.offset, 0.));
        }
        drop(app);
        TEST_PROFILE.set(None);
    }

    #[test]
    fn drag_captures_across_canvas_then_click_opens_inward_on_each_edge() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe::default());
        let safe = cx.update(|window, _| window.fully_visible_bounds());
        let grab = point(px(7.), px(28.));
        let center = safe.center();
        assert_eq!(
            view.read_with(cx, |s, _| s.corner.origin()),
            point(safe.right() - px(SIDE), px(12.))
        );
        for (edge, end) in [
            (Edge::Left, point(px(25.), center.y)),
            (Edge::Bottom, point(center.x, safe.bottom() - px(80.))),
            (Edge::Right, point(safe.right() - px(100.), center.y)),
            (Edge::Top, point(center.x, px(40.))),
        ] {
            let start = view.read_with(cx, |s, _| s.corner.origin()) + grab;
            cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
            for pointer in [center, center + point(px(13.), px(11.)), end] {
                cx.simulate_mouse_move(pointer, MouseButton::Left, Modifiers::none());
                assert_eq!(view.read_with(cx, |s, _| s.corner.origin()), pointer - grab);
            }
            cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
            let origin = view.read_with(cx, |s, _| {
                assert_eq!(s.corner.edge, edge);
                assert!(!s.open);
                assert!(s.canvas.is_empty(), "{:?}", s.canvas);
                s.corner.origin()
            });
            let expected = match edge {
                Edge::Top => point(end.x - grab.x, safe.top()),
                Edge::Bottom => point(end.x - grab.x, safe.bottom() - px(SIDE)),
                Edge::Left => point(safe.left(), end.y - grab.y),
                Edge::Right => point(safe.right() - px(SIDE), end.y - grab.y),
            };
            assert!((origin - expected).magnitude() < 0.01);
            cx.simulate_mouse_down(origin + grab, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(
                origin + grab + point(px(2.), px(1.)),
                MouseButton::Left,
                Modifiers::none(),
            );
            let panel = view.read_with(cx, |s, _| {
                assert!(s.open, "small movement opens panel");
                s.panel.bounds()
            });
            assert_eq!(panel.intersect(&safe), panel);
            assert!(match edge {
                Edge::Left => panel.left() >= origin.x + px(SIDE),
                Edge::Right => panel.right() <= origin.x,
                Edge::Top => panel.top() >= origin.y + px(SIDE),
                Edge::Bottom => panel.bottom() <= origin.y,
            });
            cx.simulate_click(origin + grab, Modifiers::none());
            view.read_with(cx, |s, _| assert!(!s.open && s.canvas.is_empty()));
        }
        cx.simulate_mouse_down(center, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(center + grab, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(center + grab, MouseButton::Left, Modifiers::none());
        view.read_with(cx, |s, _| assert_eq!(s.canvas, ["down", "drag", "up"]));
    }

    #[test]
    fn corner_release_outside_resized_window_and_return_drag_never_toggle() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe::default());
        cx.simulate_resize(size(px(315.), px(210.)));
        cx.run_until_parked();
        let safe = cx.update(|window, _| window.fully_visible_bounds());
        assert_eq!(safe.size, size(px(315.), px(210.)));
        let start = view.read_with(cx, |s, _| s.corner.origin()) + point(px(12.), px(20.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(safe.center(), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(start, MouseButton::Left, Modifiers::none());
        view.read_with(cx, |s, _| assert!(!s.open && s.canvas.is_empty()));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(
            point(px(-30.), px(250.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        let button = point(px(12.), safe.bottom() - px(20.));
        view.read_with(cx, |s, _| {
            assert!(!s.open && s.canvas.is_empty());
            assert_eq!(s.corner.origin(), point(px(0.), safe.bottom() - px(SIDE)));
        });
        cx.simulate_click(button, Modifiers::none());
        let panel = view.read_with(cx, |s, _| {
            assert!(s.open);
            s.panel.bounds()
        });
        assert_eq!(panel.intersect(&safe), panel);
        assert!(panel.left() >= px(SIDE));
        assert_eq!(panel.bottom(), safe.bottom());
    }

    #[test]
    fn collapsed_handle_only_blocks_its_visible_strip_and_click_pins_the_panel() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe::default());
        let right = cx.update(|window, _| window.viewport_size().width);
        view.update(cx, |s, cx| {
            assert!(s.corner.slide.deadline.is_some());
            s.corner.slide.deadline = Some(Instant::now() - SLIDE);
            s.corner.slide.offset = 1.;
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_click(point(right - px(HANDLE + 3.), px(32.)), Modifiers::none());
        let handle = point(right - px(4.), px(32.));
        cx.simulate_mouse_move(handle, None, Modifiers::none());
        view.read_with(cx, |s, _| {
            assert!(s.corner.hovered && s.corner.slide.deadline.is_none());
            assert_eq!(s.canvas, ["down", "up"]);
        });
        cx.simulate_click(handle, Modifiers::none());
        cx.simulate_mouse_move(point(px(30.), px(80.)), None, Modifiers::none());
        view.read_with(cx, |s, _| {
            assert!(s.open && s.corner.slide.deadline.is_none());
            assert_eq!(s.canvas, ["down", "up"]);
        });
    }

    #[test]
    fn cancelled_drag_and_resize_keep_the_dock_inside_the_safe_area() {
        let mut c = Corner {
            safe: Bounds::new(point(px(20.), px(44.)), size(px(1000.), px(600.))),
            ..Default::default()
        };
        let start = c.origin();
        c.press = Some(super::Press {
            start,
            grab: point(px(0.), px(0.)),
            dragged: None,
        });
        c.drag_to(point(px(-200.), px(900.)));
        assert_eq!(c.origin(), point(px(20.), px(604.)));
        c.cancel_press();
        assert_eq!(c.origin(), start);
        assert!(!c.release(start));
        c.press = Some(super::Press {
            start,
            grab: point(px(0.), px(0.)),
            dragged: None,
        });
        assert!(!c.release(point(px(-1.), px(324.))));
        c.safe.size = size(px(510.), px(320.));
        assert_eq!(c.origin(), point(px(20.), px(184.)));
        c.safe.size = size(px(20.), px(18.));
        assert_eq!(c.origin(), c.safe.origin);
    }

    #[test]
    fn idle_slide_reverses_smoothly_and_restarts_only_when_unpinned() {
        let mut c = Slide::default();
        let now = Instant::now();
        c.sample(now, false);
        assert_eq!(c.offset, 0.);
        c.sample(now + IDLE, false);
        c.sample(now + IDLE + SLIDE / 2, false);
        assert!((c.offset - 0.5).abs() < 0.001);
        let hover = now + IDLE + SLIDE / 2;
        c.sample(hover, true);
        assert!((c.offset - 0.5).abs() < 0.001);
        c.sample(hover + SLIDE, true);
        assert_eq!(c.offset, 0.);
        assert!(c.deadline.is_none());
        let close = hover + IDLE * 9;
        c.sample(close, true);
        c.sample(close, false);
        assert_eq!(c.deadline, Some(close + IDLE));
        c.sample(close + IDLE, false);
        c.sample(close + IDLE + SLIDE, false);
        assert_eq!(c.offset, 1.);
        c.sample(close + IDLE + SLIDE, true);
        c.sample(close + IDLE + SLIDE * 2, true);
        assert_eq!(c.offset, 0.);
    }
}
