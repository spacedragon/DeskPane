//! Independent local Mac window for a single remote application session (P3).
//!
//! Multiple `RemoteAppWindowView` instances can run simultaneously side-by-side
//! (e.g., a newly launched application and another already-running window), each
//! bound to its own connection, `stream_id` video slot, and isolated audio player.
//! Closing this window disconnects while keeping the remote application running;
//! quitting the remote application requires explicit confirmation.

use std::sync::Arc;
use std::time::Duration;

use deskpane_i18n as tr;
use deskpane_protocol::{
    InputEvent, KeyCode, MouseButton as WireMouseButton, RemoteAppAudioIsolation, RemoteAppLifecycleState,
};
use gpui_kit::{
    App, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyDownEvent, KeyUpEvent, Modifiers, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NavigationDirection, ObjectFit,
    ParentElement as _, Pixels, Point, Render, Role, ScrollDelta, ScrollEvent,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px, rgb, rgba,
};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::bridge::PixelBuffer;
use crate::bridge::display::video_surface;
use crate::model::state::ScaleMode;
use crate::model::viewport::{
    PointF, SizeF, effective_video_rect, normalized_video_point,
};
use crate::remote_app::{
    AppModifiers, RemoteAppEvents, RemoteAppSessionEvent, RemoteAppSessionHandle,
    RemoteAppSessionSummary, remote_app_display_title,
};
use crate::ui::controller::{AppController, RemoteCursor};
use crate::ui::stream::WindowPresentation;
use crate::ui::theme::tokens;

const BAR_HEIGHT: f64 = 40.0;

fn map_wire_button(button: MouseButton) -> Option<WireMouseButton> {
    match button {
        MouseButton::Left => Some(WireMouseButton::Left),
        MouseButton::Right => Some(WireMouseButton::Right),
        MouseButton::Middle => Some(WireMouseButton::Middle),
        MouseButton::Navigate(NavigationDirection::Back) => Some(WireMouseButton::X1),
        MouseButton::Navigate(NavigationDirection::Forward) => Some(WireMouseButton::X2),
    }
}

fn map_gpui_key(name: &str) -> Option<KeyCode> {
    use KeyCode::*;
    Some(match name {
        "a" => KeyA,
        "b" => KeyB,
        "c" => KeyC,
        "d" => KeyD,
        "e" => KeyE,
        "f" => KeyF,
        "g" => KeyG,
        "h" => KeyH,
        "i" => KeyI,
        "j" => KeyJ,
        "k" => KeyK,
        "l" => KeyL,
        "m" => KeyM,
        "n" => KeyN,
        "o" => KeyO,
        "p" => KeyP,
        "q" => KeyQ,
        "r" => KeyR,
        "s" => KeyS,
        "t" => KeyT,
        "u" => KeyU,
        "v" => KeyV,
        "w" => KeyW,
        "x" => KeyX,
        "y" => KeyY,
        "z" => KeyZ,
        "0" | ")" => Digit0,
        "1" | "!" => Digit1,
        "2" | "@" => Digit2,
        "3" | "#" => Digit3,
        "4" | "$" => Digit4,
        "5" | "%" => Digit5,
        "6" | "^" => Digit6,
        "7" | "&" => Digit7,
        "8" | "*" => Digit8,
        "9" | "(" => Digit9,
        "f1" => F1,
        "f2" => F2,
        "f3" => F3,
        "f4" => F4,
        "f5" => F5,
        "f6" => F6,
        "f7" => F7,
        "f8" => F8,
        "f9" => F9,
        "f10" => F10,
        "f11" => F11,
        "f12" => F12,
        "escape" => Escape,
        "tab" | "iso_left_tab" => Tab,
        "space" => Space,
        "enter" | "return" => Enter,
        "backspace" => Backspace,
        "delete" => Delete,
        "insert" => Insert,
        "home" => Home,
        "end" => End,
        "pageup" | "prior" => PageUp,
        "pagedown" | "next" => PageDown,
        "left" => ArrowLeft,
        "right" => ArrowRight,
        "up" => ArrowUp,
        "down" => ArrowDown,
        "-" | "_" => Minus,
        "=" | "+" => Equal,
        "[" | "{" => BracketLeft,
        "]" | "}" => BracketRight,
        "\\" | "|" => Backslash,
        ";" | ":" => Semicolon,
        "'" | "\"" => Quote,
        "`" | "~" => Backquote,
        "," | "<" => Comma,
        "." | ">" => Period,
        "/" | "?" => Slash,
        _ => return None,
    })
}

struct RenderedFrame {
    tag: u64,
    pixel_buffer: PixelBuffer,
    width: u32,
    height: u32,
}

impl RenderedFrame {
    fn epoch(&self) -> u32 {
        (self.tag >> 16) as u32
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::WindowPresentation;
    use crate::bridge::{WindowSurface, display::SurfaceEvent::*};
    use crate::transport::media::EMBEDDED_CURSOR_TAG as CURSOR;

    #[test]
    fn a_running_update_cannot_hide_the_pointer_over_an_old_picture() {
        let (wake, redraw) = async_channel::bounded(1);
        let mut window = WindowPresentation::default();
        let old = (1_u64 << 63) | (7 << 16) | 21;
        window.select(101, old, &wake);
        WindowSurface::lookup(101).unwrap()(Presented(1.0));
        window.select(105, (old + 1) | CURSOR, &wake);
        WindowSurface::lookup(105).unwrap()(Committed);
        window.select(102, (old + 2) | CURSOR, &wake);
        assert!(WindowSurface::lookup(105).is_none());
        let delayed = WindowSurface::lookup(102).unwrap();
        delayed(Committed);
        delayed(Presented(0.0));
        assert!(!window.embedded(Some(7)));
        assert!(redraw.is_empty());

        // A newer selection can be dropped while the previous drawable is in flight.
        window.select(103, old + 3, &wake);
        let dropped = WindowSurface::lookup(103).unwrap();
        dropped(Committed);
        delayed(Presented(2.0));
        assert!(redraw.try_recv().is_ok());
        assert!(!window.embedded(None));
        assert!(!window.embedded(Some(6)));
        assert!(window.embedded(Some(7)));
        window.select(104, old + 4, &wake);
        assert!(window.embedded(Some(7)));
        WindowSurface::lookup(104).unwrap()(Presented(4.0));
        assert!(redraw.try_recv().is_ok());
        delayed(Presented(3.0));
        assert!(!window.embedded(Some(7)));
        assert!(redraw.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn flip_counts_are_local_to_one_window_and_retired_on_blur_or_epoch_change() {
        use gpui_d3d11::video::PresentQueue;
        let (wake, _) = async_channel::bounded(1);
        let (mut a, mut b) = (WindowPresentation::default(), WindowPresentation::default());
        let (mut first, mut second) = (PresentQueue::default(), PresentQueue::default());
        let marked = CURSOR | (7 << 16) | 1;
        a.select(301, marked, &wake);
        b.select(302, marked, &wake);
        first.submitted(Some(1), WindowSurface::lookup(301).unwrap());
        second.submitted(Some(1), WindowSurface::lookup(302).unwrap());
        assert!(!a.embedded(Some(7)) && !b.embedded(Some(7)));
        a.clear();
        first.displayed(Some(1), 1.);
        assert!(!a.embedded(Some(7)) && !b.embedded(Some(7)));
        b.select(303, (7 << 16) | 2, &wake);
        second.submitted(Some(2), WindowSurface::lookup(303).unwrap());
        second.displayed(Some(2), 2.);
        assert!(!b.embedded(Some(7)));
        b.select(304, marked + 2, &wake);
        second.submitted(Some(3), WindowSurface::lookup(304).unwrap());
        b.select(305, marked + (1 << 16), &wake);
        second.displayed(Some(3), 3.);
        assert!(!b.embedded(Some(8)));
        second.submitted(Some(4), WindowSurface::lookup(305).unwrap());
        assert!(second.displayed(None, 4.));
        assert!(!b.embedded(Some(8)));
        second.displayed(Some(4), 5.);
        assert!(b.embedded(Some(8)));
    }

    #[test]
    fn late_presentations_cannot_follow_focus_or_a_reused_buffer_into_another_window() {
        let (wake, redraw) = async_channel::bounded(1);
        let (mut a, mut b) = (WindowPresentation::default(), WindowPresentation::default());
        let marked = (1_u64 << 63) | (9 << 16) | 42 | CURSOR;
        a.select(201, marked, &wake);
        let before_blur = WindowSurface::lookup(201).unwrap();
        a.clear();
        assert!(WindowSurface::lookup(201).is_none());

        b.select(201, marked, &wake);
        a.select(202, marked, &wake);
        before_blur(Presented(1.0));
        assert!(!a.embedded(Some(9)) && !b.embedded(Some(9)));
        assert!(redraw.is_empty());
        let previous_epoch = WindowSurface::lookup(202).unwrap();
        WindowSurface::lookup(201).unwrap()(Presented(2.0));
        assert!(!a.embedded(Some(9)) && b.embedded(Some(9)));
        a.select(203, marked + (1 << 16), &wake);
        previous_epoch(Presented(3.0));
        assert!(!a.embedded(Some(9)) && !a.embedded(Some(10)));
        b.clear();
        WindowSurface::lookup(203).unwrap()(Presented(4.0));
        assert!(a.embedded(Some(10)) && !b.embedded(Some(9)));
    }
}

const RESIZE_INTERVAL: Duration = Duration::from_millis(180);

#[derive(Default)]
struct ResizeThrottle {
    last: Option<(u32, u32)>,
    pending: Option<(u32, u32)>,
    timer_running: bool,
}

impl ResizeThrottle {
    // The first change starts one timer. All further changes replace its
    // trailing size, including a drag back to the size already sent.
    fn request(&mut self, size: (u32, u32)) -> Option<(u32, u32)> {
        self.pending = (self.last != Some(size)).then_some(size);
        if self.timer_running { None } else { self.tick() }
    }

    fn tick(&mut self) -> Option<(u32, u32)> {
        let next = self.pending.take();
        self.timer_running = next.is_some();
        if next.is_some() {
            self.last = next;
        }
        next
    }
}

// Dropping this notice cancels its timer. A reply, disconnect or later
// attempt cannot inherit a deadline from the previous attempt.
struct QuitNotice {
    timed_out: bool,
    _timer: gpui_kit::Task<()>,
}

pub struct RemoteAppWindowView {
    controller: Entity<AppController>,
    session: Arc<RemoteAppSessionHandle>,
    summary: RemoteAppSessionSummary,
    focus_handle: FocusHandle,
    window_active: bool,
    embedded_cursor_epoch: Option<u32>,
    presentation: WindowPresentation,
    presentation_wake: async_channel::Sender<()>,
    cursor: std::rc::Rc<RemoteCursor>,
    current_frame: Option<RenderedFrame>,
    displayed: Option<(u32, u32, u32)>,
    canvas_size: SizeF,
    resize: ResizeThrottle,
    disconnected_reason: Option<String>,
    last_os_title: Option<String>,
    /// Cleared when the frame polling task exits (terminal disconnect
    /// or view disposal). Kept so tests can observe polling survival.
    #[cfg(test)]
    frame_polling: std::sync::Arc<std::sync::atomic::AtomicBool>,
    quit_confirm_open: bool,
    quit_notice: Option<QuitNotice>,
    info_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl RemoteAppWindowView {
    pub fn new(
        controller: Entity<AppController>,
        session: Arc<RemoteAppSessionHandle>,
        events: RemoteAppEvents,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let summary = session.summary();

        let act_sub = cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            this.window_active = active;
            if active {
                this.session.set_control_active(true, "window_focus");
                let _ = this.session.focus(false);
            } else {
                this.presentation.clear();
                this.set_cursor_hidden(false, cx);
                this.cursor.invalidate();
                this.session.release_all_input("window_blur");
                this.session.set_control_active(false, "window_blur");
            }
            cx.notify();
        });

        let release_sub = cx.on_release(|this, cx| {
            this.set_cursor_hidden(false, cx);
        });

        let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
            this.maybe_send_resize(window, cx);
            cx.notify();
        });

        let session_for_close = session.clone();
        let ctrl_for_close = controller.downgrade();
        let session_id_for_close = session.session_id().to_string();
        window.on_window_should_close(cx, move |_window, cx| {
            // Closing the Mac window disconnects while keeping the remote application running!
            session_for_close.disconnect();
            let _ = ctrl_for_close.update(cx, |ctrl, cx| {
                ctrl.remote_app_windows.remove(&session_id_for_close);
                ctrl.remote_app_window_hosts.remove(&session_id_for_close);
                cx.notify();
            });
            true
        });

        // Event pump from the independent remote-app connection.
        let event_task = cx.spawn(async move |weak, cx| {
            while let Ok(ev) = events.recv().await {
                let alive = weak
                    .update(cx, |this, cx| {
                        this.apply_event(ev, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });

        // Frame polling loop strictly reading this window's own `stream_id` slot.
        let stream = Arc::downgrade(&session);
        #[cfg(test)]
        let frame_polling = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        #[cfg(test)]
        let frame_polling_task = frame_polling.clone();
        let frame_task = cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let Some(session) = stream.upgrade() else { break };
                // Stop only on terminal disconnect (or view disposal
                // above). `is_connected` is still false during setup
                // before Welcome, and exiting then would leave a
                // connected window permanently without frames/input.
                if session.is_disconnected() {
                    break;
                }
                // A delayed UI event can clear the submitted frame after
                // the next run's only IDR was rendered. Deduplicate against
                // the frame the view still owns, so it can be restored.
                if weak.update(cx, |this, cx| {
                    let latest = session.with_current_frame(|frame| {
                        if this.current_frame.as_ref().is_some_and(|old| old.tag == frame.sequence) {
                            return None;
                        }
                        Some(RenderedFrame {
                            tag: frame.sequence,
                            pixel_buffer: frame.pixel_buffer.0.clone(),
                            width: frame.width,
                            height: frame.height,
                        })
                    }).flatten();
                    if let Some(rendered) = latest
                        && session.current_epoch() == Some(rendered.epoch())
                    {
                        this.current_frame = Some(rendered);
                        cx.notify();
                    }
                }).is_err() {
                    break;
                }
            }
            #[cfg(test)]
            frame_polling_task.store(false, std::sync::atomic::Ordering::Release);
        });

        let (presentation_wake, presented) = async_channel::bounded(1);
        cx.spawn(async move |weak, cx| {
            while presented.recv().await.is_ok() {
                if weak.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }).detach();

        event_task.detach();
        frame_task.detach();

        Self {
            controller,
            session,
            summary,
            focus_handle,
            window_active: window.is_window_active(),
            embedded_cursor_epoch: None,
            presentation: WindowPresentation::default(),
            presentation_wake,
            cursor: Default::default(),
            current_frame: None,
            displayed: None,
            canvas_size: SizeF {
                width: 960.0,
                height: 640.0,
            },
            resize: ResizeThrottle::default(),
            disconnected_reason: None,
            last_os_title: None,
            #[cfg(test)]
            frame_polling,
            quit_confirm_open: false,
            quit_notice: None,
            info_open: false,
            _subscriptions: vec![act_sub, bounds_sub, release_sub],
        }
    }

    fn set_cursor_hidden(&mut self, hidden: bool, cx: &mut App) {
        if self.cursor.hidden.replace(hidden) != hidden {
            self.controller.update(cx, |ctrl, _| {
                ctrl.set_remote_cursor_hidden(&self.cursor, self.session.host_id(), hidden);
            });
        }
    }

    fn confirm_quit(&mut self, cx: &mut Context<Self>) {
        self.quit_confirm_open = false;
        if self.quit_notice.is_none() && self.session.request_quit(true).is_ok() {
            self.info_open = false;
            let timer = cx.spawn(async move |weak, cx| {
                cx.background_executor().timer(crate::remote_app::session::QUIT_TIMEOUT).await;
                let _ = weak.update(cx, |this, cx| {
                    if this.session.quit_pending()
                        && let Some(notice) = &mut this.quit_notice
                    {
                        notice.timed_out = true;
                        cx.notify();
                    }
                });
            });
            self.quit_notice = Some(QuitNotice { timed_out: false, _timer: timer });
        }
        cx.notify();
    }

    pub(super) fn apply_event(&mut self, event: RemoteAppSessionEvent, cx: &mut Context<Self>) {
        if matches!(event, RemoteAppSessionEvent::Ready(_)) {
            self.session.set_control_active(self.window_active, "window_focus");
            if self.window_active {
                let _ = self.session.focus(false);
            }
        }
        match event {
            RemoteAppSessionEvent::Connecting => {
                self.disconnected_reason = None;
            }
            RemoteAppSessionEvent::Ready(summary)
            | RemoteAppSessionEvent::StateUpdated(summary) => {
                self.summary = summary;
                if !self.can_resize() {
                    self.resize.pending = None;
                }
                if self.summary.lifecycle != RemoteAppLifecycleState::Active {
                    self.presentation.clear();
                    self.current_frame = None;
                }
                if self.summary.lifecycle == RemoteAppLifecycleState::Closed {
                    self.quit_notice = None;
                    self.disconnected_reason = Some(tr::app_window_closed().into());
                }
                self.controller.update(cx, |_, cx| cx.notify());
            }
            RemoteAppSessionEvent::VideoStatus(status) => {
                self.summary = self.session.summary();
                if status.state != deskpane_protocol::VideoStreamState::Running {
                    self.presentation.clear();
                    self.current_frame = None;
                    self.embedded_cursor_epoch = None;
                } else {
                    // A WGC fallback applies to this capture generation only.
                    self.embedded_cursor_epoch = status.window_epoch.filter(|_| {
                        status.cursor_mode == Some(deskpane_protocol::StreamCursorMode::RemoteOnly)
                    });
                }
            }
            RemoteAppSessionEvent::AudioStatus(_) | RemoteAppSessionEvent::Metrics(_) => {
                self.summary = self.session.summary();
            }
            RemoteAppSessionEvent::QuitResult(res) => {
                self.quit_notice = None;
                self.quit_confirm_open = false;
                if !res.accepted {
                    self.summary.status_reason = res
                        .reason
                        .map(|r| tr::peer_message(&r).to_string())
                        .or_else(|| Some(tr::app_quit_unconfirmed().into()));
                } else if res.closed {
                    self.summary.lifecycle = RemoteAppLifecycleState::Closed;
                    self.disconnected_reason = Some(tr::app_window_closed().into());
                }
            }
            RemoteAppSessionEvent::Disconnected { reason, .. } => {
                // Do not blindly close the Mac window on a (possibly
                // transient) disconnect: keep it open with the error
                // banner so the user sees what happened. Disconnecting
                // never kills the remote application; the window closes
                // only via the explicit disconnect button or OS close.
                self.quit_notice = None;
                self.current_frame = None;
                self.disconnected_reason = Some(reason.clone());
                if self.summary.lifecycle != RemoteAppLifecycleState::Closed {
                    let reason = reason.clone();
                    self.controller.update(cx, |ctrl, cx| {
                        ctrl.push_notice(super::controller::NoticeLevel::Warning, reason);
                        cx.notify();
                    });
                }
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn frame_polling_alive(&self) -> bool {
        self.frame_polling.load(std::sync::atomic::Ordering::Acquire)
    }

    fn can_resize(&self) -> bool {
        self.disconnected_reason.is_none()
            && !self.summary.read_only
            && self.summary.lifecycle == RemoteAppLifecycleState::Active
    }

    fn maybe_send_resize(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.can_resize() {
            return;
        }
        let vp = window.viewport_size();
        let w = f64::from(vp.width).round().max(160.0) as u32;
        let h = (f64::from(vp.height) - BAR_HEIGHT).round().max(120.0) as u32;
        let Some((w, h)) = self.resize.request((w, h)) else { return };
        let _ = self.session.resize(w, h);
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(RESIZE_INTERVAL).await;
                let again = weak.update(cx, |this, _| {
                    if !this.can_resize() {
                        this.resize = ResizeThrottle::default();
                        return false;
                    }
                    let Some((w, h)) = this.resize.tick() else { return false };
                    let _ = this.session.resize(w, h);
                    true
                });
                if !matches!(again, Ok(true)) { break; }
            }
        }).detach();
    }

    fn point_to_canvas(&self, pos: Point<Pixels>) -> PointF {
        PointF {
            x: f64::from(pos.x),
            y: f64::from(pos.y) - BAR_HEIGHT,
        }
    }

    pub(super) fn input_frame(&self) -> Option<(u32, u32, u32)> {
        self.displayed.filter(|(epoch, _, _)| {
            !self.quit_confirm_open && !self.info_open
                && Some(*epoch) == self.session.current_epoch()
                && !self.summary.read_only && self.disconnected_reason.is_none()
                && self.summary.lifecycle == RemoteAppLifecycleState::Active
        })
    }

    fn handle_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window) {
        let Some((epoch, vw, vh)) = self.input_frame() else { return };
        let pt = self.point_to_canvas(ev.position);
        if pt.y < 0.0 {
            return;
        }
        let dragging = ev.pressed_button.is_some();
        if let Some(norm) =
            normalized_video_point(pt, self.canvas_size, vw, vh, ScaleMode::FitWindow, dragging)
        {
            self.send_gesture(epoch, window.modifiers(), [
                InputEvent::MouseMoveAbs { x: norm.x, y: norm.y },
            ]);
        }
    }

    fn handle_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let pt = self.point_to_canvas(ev.position);
        if pt.y < 0.0 {
            return;
        }
        window.focus(&self.focus_handle, cx);
        let Some((epoch, vw, vh)) = self.input_frame() else { return };
        if let (Some(btn), Some(norm)) = (
            map_wire_button(ev.button),
            normalized_video_point(pt, self.canvas_size, vw, vh, ScaleMode::FitWindow, false),
        ) {
            self.send_gesture(epoch, window.modifiers(), [
                InputEvent::MouseMoveAbs { x: norm.x, y: norm.y },
                InputEvent::MouseButton { button: btn, pressed: true },
            ]);
        }
    }

    fn handle_mouse_up(&mut self, ev: &MouseUpEvent) {
        if let (Some((epoch, _, _)), Some(button)) = (self.displayed, map_wire_button(ev.button)) {
            let _ = self.session.send_frame_input(epoch, [InputEvent::MouseButton { button, pressed: false }]);
        }
    }

    fn handle_scroll(&mut self, ev: &ScrollEvent, window: &Window) {
        let Some((epoch, vw, vh)) = self.input_frame() else { return };
        let Some(point) = normalized_video_point(
            self.point_to_canvas(ev.position), self.canvas_size, vw, vh, ScaleMode::FitWindow, false,
        ) else { return };
        let (dx, dy) = match ev.delta {
            ScrollDelta::Pixels(p) => (
                (f64::from(p.x) * 3.0).round() as i32,
                (f64::from(p.y) * 3.0).round() as i32,
            ),
            ScrollDelta::Lines(l) => ((l.x * 120.0).round() as i32, (l.y * 120.0).round() as i32),
        };
        if dx != 0 || dy != 0 {
            self.send_gesture(epoch, window.modifiers(), [
                InputEvent::MouseMoveAbs { x: point.x, y: point.y },
                InputEvent::MouseWheel { delta_x: dx, delta_y: dy },
            ]);
        }
    }

    fn send_gesture<const N: usize>(&self, epoch: u32, modifiers: Modifiers, events: [InputEvent; N]) {
        let physical = AppModifiers {
            shift: modifiers.shift,
            control: modifiers.control,
            alt: modifiers.alt,
        };
        let _ = self.session.send_modified_input(epoch, Some(physical), events);
    }

    fn handle_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.quit_confirm_open && ev.keystroke.key == "escape" {
            self.quit_confirm_open = false;
            cx.notify();
            return;
        }
        if super::chrome::is_close_shortcut(&ev.keystroke) {
            self.disconnect_and_close(window, cx);
            return;
        }
        // Command shortcuts belong to the local Mac. Never synthesize the
        // Windows key or leak a shortcut's letter into the remote window.
        let Some((epoch, _, _)) = self.input_frame() else { return };
        if ev.keystroke.modifiers.platform {
            return;
        }
        if let Some(code) = map_gpui_key(&ev.keystroke.key) {
            self.send_gesture(epoch, window.modifiers(), [InputEvent::Key { key: code, pressed: true, repeat: ev.is_held }]);
        }
    }

    fn handle_key_up(&mut self, ev: &KeyUpEvent, window: &mut Window) {
        let Some((epoch, _, _)) = self.input_frame() else { return };
        if let Some(code) = map_gpui_key(&ev.keystroke.key) {
            self.send_gesture(epoch, window.modifiers(), [InputEvent::Key { key: code, pressed: false, repeat: false }]);
        }
    }

    fn disconnect_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.session.disconnect();
        let sid = self.session.session_id().to_string();
        self.controller.update(cx, |ctrl, cx| {
            ctrl.remote_app_windows.remove(&sid);
            ctrl.remote_app_window_hosts.remove(&sid);
            cx.notify();
        });
        window.remove_window();
    }

    fn render_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let quitting = self.quit_notice.is_some() || self.session.quit_pending();
        let audio_available = self.summary.audio_active && matches!(
            self.summary.audio_isolation,
            RemoteAppAudioIsolation::Available { .. }
        );
        let retry_audio = !audio_available && self.session.can_retry_audio();
        let audio_tooltip = match &self.summary.audio_isolation {
            RemoteAppAudioIsolation::Available { .. } if audio_available => tr::remote_app_audio_isolated().to_string(),
            RemoteAppAudioIsolation::Available { .. } => self.summary.audio_error.clone()
                .unwrap_or_else(|| tr::remote_app_audio_unavailable().into()),
            RemoteAppAudioIsolation::Unavailable { reason } => tr::peer_message(reason).to_string(),
        };
        let title = remote_app_display_title(&self.summary.window);

        div()
            .h(px(BAR_HEIGHT as f32))
            .w_full()
            .flex_shrink_0()
            .px(px(12.0))
            .bg(rgb(0x18181B))
            .border_b_1()
            .border_color(rgb(0x27272A))
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Icon::new(LucideIcon::AppWindow)
                            .size(px(14.0))
                            .text_color(rgb(0xA1A1AA)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.0))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFAFAFA))
                            .child(tr::remote_app_window_title(&title, &self.summary.host_name)),
                    ),
            )
            .when(self.summary.read_only, |row| {
                row.child(
                    Button::new("btn-rapp-takeover")
                        .label(tr::remote_app_takeover())
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let _ = this.session.request_takeover();
                            cx.notify();
                        })),
                )
            })
            .when(self.summary.lifecycle == RemoteAppLifecycleState::Minimized, |row| {
                row.child(
                    Button::new("btn-rapp-restore")
                        .label(tr::remote_app_restore())
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let _ = this.session.focus(true);
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new("btn-rapp-audio")
                    .icon(Icon::new(if audio_available && !self.summary.audio_muted {
                        LucideIcon::Volume2
                    } else {
                        LucideIcon::VolumeX
                    })
                    .size(px(14.0)))
                    .when(self.canvas_size.width >= 720.0, |b| b.label(if retry_audio {
                        tr::retry()
                    } else if audio_available {
                        tr::remote_app_audio_isolated()
                    } else {
                        tr::remote_app_audio_unavailable()
                    }))
                    .tooltip(audio_tooltip)
                    .ghost()
                    .small()
                    .when(retry_audio, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| {
                            this.session.retry_audio();
                            cx.notify();
                        }))
                    })
                    .when(audio_available, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| {
                            let next = !this.summary.audio_muted;
                            this.summary.audio_muted = next;
                            this.session.set_audio_muted(next);
                            cx.notify();
                        }))
                    }),
            )
            .child(
                Button::new("btn-rapp-info")
                    .debug_selector(|| "rapp-info".into())
                    .icon(Icon::new(LucideIcon::Shield).size(px(14.0)))
                    .disabled(self.quit_notice.is_some())
                    .when(self.quit_notice.is_none(), |button| button.tooltip(tr::remote_app_isolated_notice()))
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.session.release_all_input("window_info");
                        this.info_open = !this.info_open;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("btn-rapp-disconnect")
                    .debug_selector(|| "rapp-disconnect".into())
                    .label(tr::remote_app_disconnect())
                    .tooltip(if quitting {
                        tr::remote_app_disconnect_during_quit()
                    } else {
                        tr::remote_app_disconnect_hint()
                    })
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.disconnect_and_close(window, cx);
                    })),
            )
            .child(
                Button::new("btn-rapp-quit")
                    .debug_selector(|| "rapp-quit".into())
                    .label(tr::remote_app_quit())
                    .disabled(quitting)
                    .danger()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.session.release_all_input("confirm_quit");
                        this.quit_confirm_open = true;
                        cx.notify();
                    })),
            )
    }
}

impl Focusable for RemoteAppWindowView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn remote_frame() -> gpui_kit::Stateful<gpui_kit::Div> {
    div().id("remote-app-frame")
        .hover_listener_mode(gpui_kit::HoverListenerMode::InputModalityIndependent)
}

#[cfg(test)]
#[test]
fn remote_cursor_stays_over_the_frame_while_typing_and_leaves_with_the_pointer() {
    use gpui_kit::{TestAppContext, point};
    use std::rc::Rc;
    use std::cell::Cell;
    struct Frame(Rc<Cell<bool>>);
    impl Render for Frame {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let over = self.0.clone();
            div().size_full().child(remote_frame().size(px(80.)).on_hover(move |value, _, _| {
                over.set(*value);
            }))
        }
    }
    let over = Rc::new(Cell::new(false));
    let mut app = TestAppContext::single();
    let (_, cx) = app.add_window_view(|_, _| Frame(over.clone()));
    cx.simulate_mouse_move(point(px(20.), px(20.)), None, Modifiers::default());
    assert!(over.get());
    cx.simulate_keystrokes("a");
    assert!(over.get());
    cx.simulate_mouse_move(point(px(120.), px(20.)), None, Modifiers::default());
    assert!(!over.get());
}

impl Render for RemoteAppWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keep the macOS title bar in sync with the remote window's live
        // title (e.g. `Orca — DRACO-PC`) instead of the launch-time
        // placeholder (raw app:/win: id). Render runs after every state
        // update, so this tracks `summary.window.title` changes.
        let os_title = tr::remote_app_window_title(
            remote_app_display_title(&self.summary.window),
            &self.summary.host_name,
        )
        .to_string();
        if self.last_os_title.as_deref() != Some(os_title.as_str()) {
            self.last_os_title = Some(os_title.clone());
            window.set_window_title(&os_title);
        }
        let vp = window.viewport_size();
        self.canvas_size = SizeF {
            width: f64::from(vp.width).max(1.0),
            height: (f64::from(vp.height) - BAR_HEIGHT).max(1.0),
        };
        // The decoder may have queued another frame before the next paint.
        // Keep input tied to the frame submitted by this render.
        let visible = self.current_frame.as_ref()
            .filter(|f| Some(f.epoch()) == self.session.current_epoch());
        self.displayed = visible.map(|f| (f.epoch(), f.width, f.height));
        let frame_pb = visible.map(|f| (f.pixel_buffer.clone(), f.width, f.height));

        if let Some(frame) = visible.filter(|_| self.window_active) {
            let id = crate::bridge::display::frame_id(&frame.pixel_buffer);
            self.presentation.select(id, frame.tag, &self.presentation_wake);
        } else {
            self.presentation.clear();
        }
        let hide = self.window_active
            && self.cursor.over_frame.get()
            && self.input_frame().is_some()
            && self.presentation.embedded(self.embedded_cursor_epoch);
        self.set_cursor_hidden(hide, cx);

        let banner_text = self.disconnected_reason.clone().or_else(|| {
            if let Some(notice) = &self.quit_notice {
                Some(if notice.timed_out {
                    tr::remote_app_quit_unknown().into()
                } else {
                    tr::remote_app_quit_waiting().into()
                })
            } else if self.summary.lifecycle == RemoteAppLifecycleState::Launching {
                Some(tr::remote_app_connecting(&self.summary.window.app_name))
            } else if self.summary.lifecycle != RemoteAppLifecycleState::Active {
                self.summary.status_reason.clone().or_else(|| {
                    Some(match self.summary.lifecycle {
                        RemoteAppLifecycleState::Minimized => tr::app_window_minimized().into(),
                        RemoteAppLifecycleState::Closed => tr::app_window_closed().into(),
                        _ => tr::app_capture_failed().into(),
                    })
                })
            } else {
                self.summary.status_reason.clone()
            }
        });

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(tokens::VIDEO_BLACK))
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, window, _| {
                if let Some((epoch, _, _)) = this.input_frame().filter(|_| window.is_window_active()) {
                    this.send_gesture(epoch, ev.modifiers, []);
                }
            }))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_key_up(cx.listener(|this, ev: &KeyUpEvent, window, _| {
                this.handle_key_up(ev, window);
            }))
            .child(self.render_bar(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .bg(rgb(tokens::VIDEO_SURFACE))
                    .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, _| {
                        this.handle_mouse_move(ev, window);
                    }))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::handle_mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, ev: &MouseUpEvent, _, _| {
                        this.handle_mouse_up(ev);
                    }))
                    .on_mouse_up(MouseButton::Right, cx.listener(|this, ev: &MouseUpEvent, _, _| {
                        this.handle_mouse_up(ev);
                    }))
                    .on_mouse_up(MouseButton::Middle, cx.listener(|this, ev: &MouseUpEvent, _, _| {
                        this.handle_mouse_up(ev);
                    }))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(|this, ev, _, _| this.handle_mouse_up(ev)))
                    .on_mouse_up_out(MouseButton::Right, cx.listener(|this, ev, _, _| this.handle_mouse_up(ev)))
                    .on_mouse_up_out(MouseButton::Middle, cx.listener(|this, ev, _, _| this.handle_mouse_up(ev)))
                    .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, _| {
                        this.handle_scroll(ev, window);
                    }))
                    .when_some(frame_pb, |canvas, (pb, w, h)| {
                        let rect = effective_video_rect(self.canvas_size, w, h, ScaleMode::FitWindow);
                        canvas.child(
                            remote_frame()
                                .on_hover(cx.listener(|this, over: &bool, _, cx| {
                                    this.cursor.hover(*over);
                                    cx.notify();
                                }))
                                .on_mouse_move(cx.listener(|this, _, _, cx| {
                                    this.controller.update(cx, |ctrl, _| ctrl.consume_pending_cursor_restore());
                                    if this.cursor.moved_inside() {
                                        cx.notify();
                                    }
                                }))
                                .absolute()
                                .left(px(rect.x as f32))
                                .top(px(rect.y as f32))
                                .w(px(rect.width as f32))
                                .h(px(rect.height as f32))
                                .child(video_surface(pb).object_fit(ObjectFit::Contain).size_full()),
                        )
                    })
                    .when_some(banner_text, |canvas, text| {
                        canvas.child(
                            div()
                                .id("rapp-status")
                                .when_some(self.quit_notice.as_ref(), |banner, notice| {
                                    banner
                                        .role(if notice.timed_out { Role::Alert } else { Role::Status })
                                        .aria_label(text.clone())
                                        .debug_selector(|| if notice.timed_out {
                                            "rapp-quit-unknown".into()
                                        } else {
                                            "rapp-quit-waiting".into()
                                        })
                                })
                                .line_height(px(18.0))
                                .absolute()
                                .top(px(12.0))
                                .left(px(12.0))
                                .right(px(12.0))
                                .px(px(12.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(rgba(0x18181BE6))
                                .border_1()
                                .border_color(rgb(0x3F3F46))
                                .text_size(px(12.0))
                                .text_color(rgb(0xF4F4F5))
                                .child(text),
                        )
                    })
                    .when(self.info_open, |canvas| {
                        let mut lines = vec![tr::remote_app_isolated_notice().to_string()];
                        for feature in &self.summary.disabled_features {
                            lines.push(format!("• {}", tr::peer_message(feature)));
                        }
                        if let RemoteAppAudioIsolation::Unavailable { reason } =
                            &self.summary.audio_isolation
                        {
                            lines.push(format!("• {}", tr::peer_message(reason)));
                        } else if let Some(error) = &self.summary.audio_error {
                            lines.push(format!("• {error}"));
                        }
                        canvas.child(
                            div()
                                .debug_selector(|| "rapp-info-panel".into())
                                .absolute()
                                .top(px(12.0))
                                .right(px(12.0))
                                .w(px(340.0))
                                .p(px(12.0))
                                .rounded(px(8.0))
                                .bg(rgba(0x18181BF2))
                                .border_1()
                                .border_color(rgb(0x3F3F46))
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .text_size(px(12.0))
                                .text_color(rgb(0xE4E4E7))
                                .children(lines.into_iter().map(|line| div().child(line))),
                        )
                    })
                    .when(self.quit_confirm_open, |canvas| {
                        let app_label = self.summary.window.app_name.clone();
                        canvas.child(
                            div()
                                .id("rapp-quit-backdrop")
                                .role(Role::Dialog)
                                .absolute()
                                .inset_0()
                                .bg(rgba(0x09090BB8))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .w(px(400.0))
                                        .p(px(20.0))
                                        .rounded(px(12.0))
                                        .bg(rgb(0x18181B))
                                        .border_1()
                                        .border_color(rgb(0x3F3F46))
                                        .flex()
                                        .flex_col()
                                        .gap(px(12.0))
                                        .child(
                                            div()
                                                .text_size(px(15.0))
                                                .font_weight(gpui_kit::FontWeight::BOLD)
                                                .text_color(rgb(0xFAFAFA))
                                                .child(tr::remote_app_quit_confirm_title(
                                                    &app_label,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .text_color(rgb(0xD4D4D8))
                                                .child(tr::remote_app_quit_confirm_body()),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .justify_end()
                                                .gap(px(8.0))
                                                .child(
                                                    Button::new("btn-rapp-quit-cancel")
                                                        .label(tr::cancel())
                                                        .ghost()
                                                        .small()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.quit_confirm_open = false;
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new("btn-rapp-quit-confirm")
                                                        .debug_selector(|| "rapp-quit-confirm".into())
                                                        .label(tr::remote_app_quit_confirm_action())
                                                        .danger()
                                                        .small()
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_quit(cx);
                                                        })),
                                                ),
                                        ),
                                ),
                        )
                    }),
            )
    }
}
