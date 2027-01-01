use deskpane_i18n as tr;
use super::preferences::{self, Surface};
use deskpane_protocol::{MouseButton as WireMouseButton, Scene};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    kbd::Kbd,
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::bridge::display::video_surface;
use crate::model::frame_rate::{CUSTOM_MAX_FPS, CUSTOM_MIN_FPS, FrameRate, display_hz, step_mbps};
use crate::model::state::{ControlState, HostLink, NetworkVideoAvailability, ScaleMode};
use crate::model::virtual_display;
use crate::model::viewport::{
    PointF, SizeF, effective_video_rect, normalized_video_point, window_point_in_video_rect,
};
use crate::sync::{EffectiveSyncMode, SyncModePolicy};
use crate::ui::controller::{AppController, NoticeLevel};
use crate::ui::visit_card::{self, Actions};
use crate::ui::theme::{format_duration_hms, status_dot, tokens};

#[cfg(test)]
mod tests;

#[cfg(target_os = "linux")]
fn navigation_buttons<V: 'static>(
    canvas: Stateful<Div>,
    cx: &Context<V>,
    down: fn(&mut V, &MouseDownEvent, &mut Window, &mut Context<V>),
    up: fn(&mut V, &MouseUpEvent, &mut Window, &mut Context<V>),
) -> Stateful<Div> {
    [NavigationDirection::Back, NavigationDirection::Forward]
        .into_iter()
        .fold(canvas, |canvas, direction| {
            let button = MouseButton::Navigate(direction);
            canvas
                .on_mouse_down(button, cx.listener(down))
                .on_mouse_up(button, cx.listener(up))
                .on_mouse_up_out(button, cx.listener(up))
        })
}

const TITLEBAR_HEIGHT: f64 = 44.0;
const HUD_WIDTH: f64 = 340.0;
const HUD_MARGIN: f64 = 16.0;
const BANNER_TOP: f32 = 16.0;
const BANNER_HEIGHT: f32 = 36.0;

fn picture_hint(holding: bool, delayed: bool) -> Option<&'static str> {
    if delayed {
        Some(tr::waiting_for_display())
    } else {
        holding.then(tr::picture_stalled)
    }
}

fn render_picture_hint(message: &'static str) -> Div {
    div()
        .absolute()
        .left(px(16.))
        .top(px(BANNER_TOP))
        .bg(tokens::hud_bg())
        .text_color(rgb(0xf8fafc))
        .rounded(px(12.))
        .px(px(12.))
        .py(px(6.))
        .text_size(px(13.))
        .child(message)
}

/// Centers a connection or notice capsule at the top of the canvas.
fn top_banner(capsule: Div) -> Div {
    div()
        .absolute()
        .top(px(BANNER_TOP))
        .left_0()
        .right_0()
        .flex()
        .justify_center()
        .child(
            capsule
                .h(px(BANNER_HEIGHT))
                .px(px(14.0))
                .rounded(px(18.0))
                .bg(tokens::hud_bg())
                .border_1()
                .border_color(tokens::hud_border())
                .text_color(rgb(0xF4F4F5))
                .text_size(px(13.0))
                .flex()
                .items_center()
                .gap(px(10.0)),
        )
}

// Keep the backdrop in place through mouse-up. A press inside the occluding
// panel (including a slider drag) never arms a click on the backdrop.
fn hud_layer<V: 'static>(
    panel: Stateful<Div>,
    corner: Option<&corner::Corner>,
    titlebar_visible: bool,
    cx: &Context<V>,
    dismiss: fn(&mut V, &mut Context<V>),
) -> impl IntoElement {
    let panel = if let Some(corner) = corner {
        corner.place_panel(panel)
    } else {
        let title_height = if titlebar_visible {
            TITLEBAR_HEIGHT
        } else {
            0.
        };
        panel
            .right(px(HUD_MARGIN as f32))
            .top(px((title_height + HUD_MARGIN) as f32))
            .w(px(HUD_WIDTH as f32))
    };
    let close = move |view: &mut V, _: &ClickEvent, _: &mut Window, cx: &mut Context<V>| {
        cx.stop_propagation();
        dismiss(view, cx);
    };
    div()
        .id("session-hud-backdrop")
        .absolute()
        .inset_0()
        .block_mouse_except_scroll()
        .on_click(cx.listener(close))
        .on_aux_click(cx.listener(close))
        .child(panel.absolute().occlude())
}
mod corner;
mod fps;
mod stats_overlay;

const FILE_DROP_GROUP: &str = "session-canvas";

/// Accepts files from this computer. GPUI reports their drag as a pressed mouse,
/// which must not reach `on_move` and become remote input.
fn accept_files<V: 'static>(
    canvas: Stateful<Div>,
    cx: &Context<V>,
    on_move: fn(&mut V, &MouseMoveEvent, &mut Window, &mut Context<V>),
    on_exit: fn(&mut V, &mut Context<V>),
    accept: fn(&mut V, Vec<std::path::PathBuf>, &mut Context<V>),
) -> Stateful<Div> {
    let canvas = canvas.on_mouse_move(cx.listener(move |view, ev, window, cx| {
        if !cx.has_active_drag() {
            on_move(view, ev, window, cx);
        }
    }));
    // Leaving the canvas (title bar, HUD, or outside the window) delivers no
    // mouse-move to `on_move`; without this exit, the last in-video position
    // would keep the local macOS cursor hidden.
    let canvas = canvas.on_mouse_exit(cx.listener(move |view, _, _, cx| on_exit(view, cx)));
    canvas.on_drop(cx.listener(move |view, files: &ExternalPaths, _, cx| {
        accept(view, files.paths().to_vec(), cx);
    }))
}

/// Explains the drop while files are over the picture.
fn file_drop_hint(content: impl IntoElement) -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .border_2()
        .border_color(rgb(tokens::PRIMARY))
        .bg(rgba(0x00000080))
        .flex()
        .items_center()
        .justify_center()
        .invisible()
        // GPUI tests the drag only for elements with a hitbox. A group adds one.
        .group("file-drop-hint")
        .group_drag_over::<ExternalPaths>(FILE_DROP_GROUP, |s| s.visible())
        .child(
            div()
                .px(px(18.0))
                .py(px(10.0))
                .rounded(px(18.0))
                .bg(tokens::hud_bg())
                .text_color(rgb(0xF4F4F5))
                .text_size(px(14.0))
                .child(content),
        )
}

pub struct SessionWindowView {
    controller: Entity<AppController>,
    focus_handle: FocusHandle,
    brightness_slider: Entity<SliderState>,
    audio_volume_slider: Entity<SliderState>,
    bitrate_slider: Entity<SliderState>,
    fps: fps::Editor,
    canvas_size: SizeF,
    corner: corner::Corner,
    stats_cache: stats_overlay::StatsOverlayCache,
    saved_hud: bool,
    _subscriptions: Vec<Subscription>,
}

/// Reports the refresh rate of the display the window is on, now and whenever
/// the window moves to another display or the mode of its display changes.
fn follow_display(
    window: &mut Window,
    cx: &mut App,
    mut report: impl FnMut(u32, &mut App) + 'static,
) -> Subscription {
    report(display_hz(window.refresh_interval(cx)), cx);
    window.observe_window_display(move |window, cx| {
        report(display_hz(window.refresh_interval(cx)), cx)
    })
}

/// One of several equal-width choices in the control center.
fn hud_choice(
    id: impl Into<ElementId>,
    name: String,
    label: impl IntoElement,
    selected: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(name)
        .aria_toggled(if selected {
            Toggled::True
        } else {
            Toggled::False
        })
        .tab_index(0)
        .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
        .flex_1()
        .h(px(26.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(px(11.0))
        .bg(rgba(if selected { 0xFFFFFF40 } else { 0xFFFFFF14 }))
        .hover(|s| s.bg(rgba(0xFFFFFF33)))
        .child(label)
}

// Keep the platform shortcuts on their own line and reserve the switch's full hit area.
fn system_shortcuts_row(keys: &'static str, switch: Switch) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(tr::forward_keys())
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(0xA1A1AA))
                        .child(keys),
                ),
        )
        .child(switch.flex_shrink_0().accessibility_label(tr::forward_keys()))
}

impl SessionWindowView {
    const VISIT: Actions<Self> = Actions {
        cancel: |view, cx| {
            view.controller.update(cx, |ctrl, cx| {
                // The message in its place offers to try again.
                ctrl.push_session_toast(NoticeLevel::Info, tr::desktop_in_use_later());
                ctrl.leave_guest(cx);
            });
        },
        take_over: |view, request, cx| {
            view.controller.update(cx, |ctrl, cx| ctrl.take_over(request, cx));
        },
        end: |view, cx| {
            view.controller.update(cx, |ctrl, cx| {
                if let Some(id) = ctrl.session_host_id().map(str::to_owned) {
                    ctrl.end_visit(&id, cx);
                    ctrl.focus_main_window(cx);
                }
            });
        },
        stop: |view, cx| {
            view.controller.update(cx, |ctrl, cx| {
                ctrl.stop_waiting();
                cx.notify();
            });
        },
        reconnect: |view, cx| {
            view.controller.update(cx, |ctrl, cx| {
                if let Some(id) = ctrl.session_host_id().map(str::to_owned) {
                    ctrl.reconnect_visit(&id, cx);
                }
            });
        },
    };

    pub fn new(
        controller: Entity<AppController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        #[cfg(target_os = "linux")]
        let blur = cx.on_blur(&focus_handle, window, |this, _, cx| {
            this.controller.update(cx, |ctrl, _| ctrl.release_linux_input("session_root_blur"));
        });

        let init_brightness = (controller.read(cx).brightness * 100.0).clamp(20.0, 100.0);
        let brightness_slider = cx.new(|_| {
            SliderState::new()
                .min(20.0)
                .max(100.0)
                .default_value(init_brightness)
                .step(1.0)
        });

        let (audio_volume_slider, ctrl_obs, vol_sub) =
            preferences::bind_volume(&controller, Surface::Session, window, cx);
        let (bitrate_slider, bitrate_obs, bitrate_sub) =
            super::bitrate::bind_bitrate_slider(&controller, window, cx);
        let fps = fps::Editor::new(window, cx);
        let custom_fps_sub = cx.subscribe_in(
            &fps.input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                let ctrl = this.controller.read(cx);
                if !ctrl.hud_visible {
                    return;
                }
                let host = ctrl.session_host_id().map(str::to_owned);
                let result = this.fps.event(event, host.as_deref(), ctrl.frame_rate(), window, cx);
                if let Some(rate) = result {
                    this.controller.update(cx, |ctrl, cx| ctrl.set_frame_rate(rate, cx));
                }
                cx.notify();
            },
        );

        let bright_sub = cx.subscribe_in(
            &brightness_slider,
            window,
            |this, _, event: &SliderEvent, _, cx| {
                if let SliderEvent::Change(val) = event {
                    let b = (val.end() / 100.0).clamp(0.2, 1.0);
                    this.controller.update(cx, |ctrl, cx| {
                        ctrl.edit_profile(Surface::Session, |p| {
                            p.brightness_percent = (b * 100.).round() as u8
                        });
                        cx.notify();
                    });
                }
            },
        );

        let is_active = window.is_window_active();
        let is_fs = corner::fullscreen(window);
        let saved_hud = controller.read(cx).hud_visible;
        controller.update(cx, |ctrl, _| {
            if is_fs {
                ctrl.fullscreen_chrome.on_enter_fullscreen();
                ctrl.hud_visible = false;
            }
            ctrl.set_session_window_focused(is_active);
            ctrl.set_session_visible(window.is_visible());
        });

        #[cfg(target_os = "macos")]
        let screen_sub = {
            let view = cx.weak_entity();
            window.observe_window_display(move |_, cx| {
                let _ = view.update(cx, |this, _| this.stats_cache.invalidate_screen());
            })
        };
        let display_controller = controller.downgrade();
        let display_sub = follow_display(window, cx, move |hz, cx| {
            let _ = display_controller.update(cx, |ctrl, cx| {
                ctrl.set_display_hz(hz);
                cx.notify();
            });
        });

        // GPUI can dispose of a previous viewer after the next dial has started.
        // Only the current window owns desktop focus, visibility and teardown.
        let owner = window.window_handle();
        let visibility_sub = cx.observe_window_visibility(window, move |this, visibility, _, cx| {
            this.controller.update(cx, |ctrl, cx| {
                if ctrl.session_window != Some(owner) { return; }
                ctrl.set_session_visible(visibility.is_visible());
                cx.notify();
            });
        });

        let act_sub = cx.observe_window_activation(window, move |this, window, cx| {
            if this.controller.read(cx).session_window != Some(owner) { return; }
            let active = window.is_window_active();
            if !active {
                this.corner.cancel_press();
            }
            this.controller.update(cx, |ctrl, cx| {
                ctrl.set_session_window_focused(active);
                cx.notify();
            });
        });

        let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
            this.stats_cache.invalidate_screen();
            this.sync_fullscreen(window, cx);
            if corner::fullscreen(window) && this.controller.read(cx).status_open {
                this.dismiss_status(cx);
            }
            cx.notify();
        });

        let ctrl_close = controller.clone();
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            if ctrl_close.read(cx).session_window != Some(owner) { return true; }
            let _ = view.update(cx, |this, cx| this.finish_custom_fps(window, false, cx));
            ctrl_close.update(cx, |ctrl, cx| {
                ctrl.exit_desktop_session("session_window_closed", cx);
                ctrl.focus_main_window(cx);
            });
            true
        });

        let ctrl_release = controller.clone();
        let release_sub = cx.on_release(move |_this, cx| {
            ctrl_release.update(cx, |ctrl, cx| {
                if ctrl.session_window == Some(owner) {
                    ctrl.exit_desktop_session("session_window_released", cx);
                }
            });
        });

        let vp = window.viewport_size();
        let canvas_size = SizeF {
            width: f64::from(vp.width).max(1.0),
            height: (f64::from(vp.height) - TITLEBAR_HEIGHT).max(1.0),
        };

        let language_sub = cx.subscribe_in(&controller, window, |_, _, _: &super::controller::LanguageChanged, window, _| {
            window.set_window_title(tr::session_window_title());
        });
        Self {
            controller,
            focus_handle,
            brightness_slider,
            audio_volume_slider,
            bitrate_slider,
            fps,
            canvas_size,
            corner: Default::default(),
            stats_cache: Default::default(),
            saved_hud,
            _subscriptions: vec![
                language_sub,
                ctrl_obs,
                bright_sub,
                vol_sub,
                bitrate_obs,
                bitrate_sub,
                custom_fps_sub,
                act_sub,
                visibility_sub,
                bounds_sub,
                display_sub,
                #[cfg(target_os = "macos")]
                screen_sub,
                release_sub,
                #[cfg(target_os = "linux")]
                blur,
            ],
        }
    }

    fn dismiss_hud(&mut self, cx: &mut Context<Self>) {
        self.controller.update(cx, |ctrl, cx| {
            ctrl.hud_visible = false;
            ctrl.sync_native_control_hooks();
            cx.notify();
        });
    }

    fn finish_custom_fps(&mut self, window: &mut Window, return_focus: bool, cx: &mut Context<Self>) {
        let ctrl = self.controller.read(cx);
        let focus = return_focus.then_some(&self.focus_handle);
        let host = ctrl.session_host_id().map(str::to_owned);
        match self.fps.finish(host.as_deref(), ctrl.frame_rate(), focus, window, cx) {
            Ok(Some(rate)) => self.controller.update(cx, |ctrl, cx| ctrl.set_frame_rate(rate, cx)),
            Err(()) if return_focus => self.controller.update(cx, |ctrl, _| ctrl.push_session_toast(
                NoticeLevel::Warning,
                tr::frame_rate_custom_range_error(CUSTOM_MIN_FPS, CUSTOM_MAX_FPS),
            )),
            _ => {}
        }
    }

    fn window_point_to_canvas(&self, pos: Point<Pixels>, titlebar_visible: bool) -> PointF {
        let top_offset = if titlebar_visible {
            TITLEBAR_HEIGHT
        } else {
            0.0
        };
        PointF {
            x: f64::from(pos.x),
            y: f64::from(pos.y) - top_offset,
        }
    }

    fn map_wire_button(button: MouseButton) -> Option<WireMouseButton> {
        match button {
            MouseButton::Left => Some(WireMouseButton::Left),
            MouseButton::Right => Some(WireMouseButton::Right),
            MouseButton::Middle => Some(WireMouseButton::Middle),
            MouseButton::Navigate(NavigationDirection::Back) => Some(WireMouseButton::X1),
            MouseButton::Navigate(NavigationDirection::Forward) => Some(WireMouseButton::X2),
        }
    }

    /// Real canvas boundary: map a window point into canvas coordinates and
    /// test it against the displayed video rect. `on_mouse_exit` cannot do
    /// this — GPUI only delivers `MouseExited` for the window, so moving
    /// within the window onto the title bar or HUD fires no exit at all.
    fn canvas_pointer_state(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (bool, PointF) {
        let titlebar_vis = self
            .controller
            .read(cx)
            .fullscreen_chrome
            .titlebar_visible();
        let vp = window.viewport_size();
        self.canvas_size = SizeF {
            width: f64::from(vp.width).max(1.0),
            height: (f64::from(vp.height) - if titlebar_vis { TITLEBAR_HEIGHT } else { 0.0 })
                .max(1.0),
        };
        let pt = self.window_point_to_canvas(position, titlebar_vis);
        let (vw, vh, scale_mode) = {
            let ctrl = self.controller.read(cx);
            match &ctrl.current_frame {
                Some(f) => (f.width, f.height, ctrl.scale_mode),
                None => (0, 0, ctrl.scale_mode),
            }
        };
        let in_video = window_point_in_video_rect(
            PointF {
                x: f64::from(position.x),
                y: f64::from(position.y),
            },
            if titlebar_vis { TITLEBAR_HEIGHT } else { 0.0 },
            self.canvas_size,
            vw,
            vh,
            scale_mode,
        );
        (in_video, pt)
    }

    fn handle_canvas_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (in_video, pt) = self.canvas_pointer_state(event.position, window, cx);
        let local_drag = event.pressed_button.is_some()
            && !self.controller.read(cx).input_controller.pointer_down();

        let (vw, vh, scale_mode) = {
            let ctrl = self.controller.read(cx);
            match &ctrl.current_frame {
                Some(f) => (f.width, f.height, ctrl.scale_mode),
                None => (0, 0, ctrl.scale_mode),
            }
        };

        self.controller.update(cx, |ctrl, _| {
            ctrl.update_pointer_state(in_video, false);
            if local_drag || pt.y < 0.0 {
                return;
            }
            let dragging = event.pressed_button.is_some();
            if let Some(norm) =
                normalized_video_point(pt, self.canvas_size, vw, vh, scale_mode, dragging)
            {
                if let Some(msg) = ctrl.input_controller.handle_mouse_move_abs(norm.x, norm.y) {
                    ctrl.note_pointer_move(norm.x, norm.y, dragging);
                    ctrl.host_client.send(msg);
                }
            }
        });
    }

    fn handle_canvas_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let titlebar_vis = self
            .controller
            .read(cx)
            .fullscreen_chrome
            .titlebar_visible();
        let pt = self.window_point_to_canvas(event.position, titlebar_vis);
        if pt.y < 0.0 {
            return;
        }
        window.focus(&self.focus_handle, cx);

        let (vw, vh, scale_mode) = {
            let ctrl = self.controller.read(cx);
            match &ctrl.current_frame {
                Some(f) => (f.width, f.height, ctrl.scale_mode),
                None => (0, 0, ctrl.scale_mode),
            }
        };

        self.controller.update(cx, |ctrl, cx| {
            // A click resumes a temporary ⌃⌥ release only. The click itself
            // stays local, as does the unmatched release.
            if ctrl.desired_control_state() == ControlState::ViewOnly {
                if ctrl.resume_on_canvas_click
                    && ctrl.host_link().is_connected()
                    && ctrl.video_signal.has_signal()
                    && event.button == MouseButton::Left
                {
                    ctrl.set_control_state(ControlState::Controlling);
                    cx.notify();
                }
                return;
            }

            // The displays changed and no new picture confirmed control. This
            // click does; it was meant for whatever was there before.
            if ctrl.input_controller.display_paused {
                if ctrl.can_manage_virtual_display() && event.button == MouseButton::Left {
                    ctrl.set_control_state(ControlState::Controlling);
                    cx.notify();
                }
                return;
            }

            if let Some(wire_btn) = Self::map_wire_button(event.button) {
                if let Some(norm) =
                    normalized_video_point(pt, self.canvas_size, vw, vh, scale_mode, false)
                {
                    let msgs = ctrl.input_controller.handle_mouse_button(
                        wire_btn,
                        true,
                        Some((norm.x, norm.y)),
                    );
                    if !msgs.is_empty() {
                        ctrl.note_pointer_button(true);
                    }
                    ctrl.host_client.send_batch(msgs);
                }
            }
        });
    }

    fn handle_canvas_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let titlebar_vis = self
            .controller
            .read(cx)
            .fullscreen_chrome
            .titlebar_visible();
        let pt = self.window_point_to_canvas(event.position, titlebar_vis);

        let (vw, vh, scale_mode) = {
            let ctrl = self.controller.read(cx);
            match &ctrl.current_frame {
                Some(f) => (f.width, f.height, ctrl.scale_mode),
                None => (0, 0, ctrl.scale_mode),
            }
        };

        self.controller.update(cx, |ctrl, _| {
            if let Some(wire_btn) = Self::map_wire_button(event.button) {
                let pos = normalized_video_point(pt, self.canvas_size, vw, vh, scale_mode, true)
                    .map(|p| (p.x, p.y));
                let msgs = ctrl
                    .input_controller
                    .handle_mouse_button(wire_btn, false, pos);
                if !msgs.is_empty() {
                    ctrl.note_pointer_button(false);
                }
                ctrl.host_client.send_batch(msgs);
            }
        });
    }

    fn handle_canvas_scroll(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let titlebar_vis = self
            .controller
            .read(cx)
            .fullscreen_chrome
            .titlebar_visible();
        let pt = self.window_point_to_canvas(event.position, titlebar_vis);
        if pt.y < 0.0 {
            return;
        }
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(p) => ((p.x * 120.0).round() as i32, (p.y * 120.0).round() as i32),
            ScrollDelta::Pixels(p) => (
                (f32::from(p.x) * 4.0).round() as i32,
                (f32::from(p.y) * 4.0).round() as i32,
            ),
        };
        self.controller.update(cx, |ctrl, _| {
            if let Some(msg) = ctrl.input_controller.handle_mouse_wheel(dx, dy) {
                ctrl.note_scroll();
                ctrl.host_client.send(msg);
            }
        });
    }

    fn render_titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl = self.controller.read(cx);
        let host = ctrl.session_host();
        let host_name = host.map_or_else(|| tr::local_preview().to_string(), |h| h.host_name.clone());
        let displays = host.map_or(&[][..], |host| ctrl.displays_for(host));
        let selected_disp_id = host.and_then(|host| ctrl.display_id_for(host));
        let fallback_disp_label = host.map(|h| ctrl.display_label_for(h)).unwrap_or_default();
        let (signal, color, level) = link_summary(ctrl);
        let hud_open = ctrl.hud_visible;
        let is_fs = ctrl.fullscreen_chrome.is_fullscreen;

        div()
            .h(px(TITLEBAR_HEIGHT as f32))
            .w_full()
            .flex_shrink_0()
            .bg(rgb(tokens::TITLEBAR_SESSION))
            .border_b_1()
            .border_color(rgb(tokens::BORDER))
            .flex()
            .items_center()
            .gap(px(14.0))
            .pl(px(if is_fs { 16.0 } else { super::chrome::button_space(80.0, 16.0) }))
            .pr(px(14.0))
            // Return to Main Window (auto-disconnects Host)
            .child(
                Button::new("sess-btn-exit-desktop")
                    .icon(Icon::new(LucideIcon::ArrowLeft).size(px(14.0)))
                    .label(tr::back())
                    .ghost()
                    .small()
                    .tooltip(tr::exit_disconnect())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.finish_custom_fps(window, false, cx);
                        this.controller.update(cx, |ctrl, cx| {
                            ctrl.exit_desktop_session("return_to_main", cx);
                            ctrl.focus_main_window(cx);
                        });
                        window.remove_window();
                    })),
            )
            // Device name
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(tokens::FG))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .when(host.is_some(), |name| name.w(px(86.)).truncate())
                    .child(host_name),
            )
            .child(
                div()
                    .id("session-signal")
                    .role(Role::Button)
                    .aria_label(tr::status_aria(signal))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tr::status_tooltip(signal))
                            .build(window, cx)
                    })
                    .aria_expanded(ctrl.status_open)
                    .tab_index(0)
                    .tab_stop(true)
                    .cursor_pointer()
                    .flex_shrink_0()
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .hover(|s| s.bg(rgb(tokens::BORDER)))
                    .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                    .when(ctrl.status_open, |b| b.bg(rgb(tokens::BORDER)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.controller.update(cx, |ctrl, cx| {
                            ctrl.set_status_open(!ctrl.status_open);
                            cx.notify();
                        });
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_end()
                            .gap(px(2.))
                            .children((0..3).map(|i| {
                                div()
                                    .w(px(3.5))
                                    .h(px(5. + i as f32 * 4.))
                                    .rounded(px(1.))
                                    .bg(rgb(if i < level { color } else { 0xd4d4d8 }))
                            })),
                    )
                    .when(level < 3, |b| {
                        b.child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(color))
                                .child(signal),
                        )
                    }),
            )
            .when_some(host, |row, host| {
                let (add_enabled, add_tip) = virtual_display::add_extend_button(
                    ctrl.host_link().is_connected(),
                    ctrl.host_virtual_display,
                    ctrl.virtual_display.as_ref(),
                    ctrl.can_manage_virtual_display(),
                );
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .when(displays.is_empty(), |bar| {
                                    bar.child(
                                        div()
                                            .h(px(32.0))
                                            .px(px(12.0))
                                            .rounded(px(8.0))
                                            .bg(rgb(tokens::BG))
                                            .border_1()
                                            .border_color(rgb(tokens::BORDER))
                                            .text_size(px(13.0))
                                            .text_color(rgb(tokens::FG))
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(Icon::new(LucideIcon::Monitor).size(px(14.0)))
                                            .child(fallback_disp_label),
                                    )
                                })
                                .children(displays.iter().enumerate().map(|(i, disp)| {
                                    let host_id = host.host_id.clone();
                                    let is_active = selected_disp_id == Some(disp.id.as_str())
                                        || (selected_disp_id.is_none() && i == 0);
                                    let disp_id = disp.id.clone();
                                    let label = tr::display_number(i + 1);
                                    div()
                                        .id(SharedString::from(format!("sess-tab-disp-{i}")))
                                        .role(Role::Button)
                                        .aria_label(label.clone())
                                        .tab_index(0)
                                        .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                                        .h(px(32.0))
                                        .px(px(12.0))
                                        .rounded(px(8.0))
                                        .cursor_pointer()
                                        .text_size(px(13.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .when(is_active, |t| {
                                            t.bg(rgb(tokens::BG))
                                                .border_1()
                                                .border_color(rgb(tokens::BORDER))
                                                .text_color(rgb(tokens::FG))
                                        })
                                        .when(!is_active, |t| {
                                            t.text_color(rgb(tokens::SECONDARY_FG))
                                                .hover(|h| h.bg(rgb(0xE4E4E7)))
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.select_remote_display(&host_id, disp_id.clone());
                                                cx.notify();
                                            });
                                        }))
                                        .child(Icon::new(LucideIcon::Monitor).size(px(14.0)))
                                        .child(label)
                                }))
                                .min_w_0()
                                .overflow_hidden(),
                        )
                        .child(
                            Button::new("sess-btn-add-virtual-display")
                                .accessibility_label(tr::vd_add_extend())
                                .icon(Icon::new(LucideIcon::Plus).size(px(14.0)))
                                .ghost()
                                .small()
                                .h(px(32.0))
                                .w(px(32.0))
                                .flex_shrink_0()
                                .disabled(!add_enabled)
                                .tooltip(add_tip)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.controller.update(cx, |ctrl, cx| {
                                        ctrl.add_extended_virtual_display();
                                        cx.notify();
                                    });
                                })),
                        )
                        .min_w_0(),
                )
            })
            .child(div().flex_1())
            // File transfer quick button (opens independent file transfer window)
            .when_some(
                ctrl.file_clipboard_controller.remote_offer.as_ref()
                    .filter(|_| ctrl.file_clipboard_controller.is_authorized())
                    .map(|o| o.items.len()),
                |bar, count| {
                    bar.child(
                        Button::new("sess-btn-clip-files")
                            .label(tr::ft_clipboard_paste_now())
                            .icon(Icon::new(LucideIcon::ArrowUpDown).size(px(14.0)))
                            .small()
                            .tooltip(tr::ft_clipboard_banner(count))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.fetch_remote_clipboard_files(cx);
                                });
                            })),
                    )
                },
            )
            .when_some(
                (ctrl.file_clipboard_controller.is_authorized()
                    && !ctrl.file_clipboard_controller.local_offer_paths.is_empty())
                    .then_some(ctrl.file_clipboard_controller.local_offer_paths.len()),
                |bar, count| {
                    bar.child(
                        Button::new("sess-btn-clip-send-files")
                            .label(tr::ft_clipboard_send_local(count))
                            .icon(Icon::new(LucideIcon::ArrowUpDown).size(px(14.0)))
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.send_local_clipboard_files(cx);
                                });
                            })),
                    )
                },
            )
            .when_some(ctrl.paired_session_host().map(|h| h.host_id.clone()), |bar, host_id| {
                bar.child(
                    Button::new("sess-btn-file-transfer")
                        .accessibility_label(tr::file_transfer())
                        .icon(Icon::new(LucideIcon::ArrowUpDown).size(px(14.0)))
                        .ghost()
                        .small()
                        .tooltip(tr::file_transfer_hint())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = host_id.clone();
                            this.controller.update(cx, |ctrl, cx| {
                                ctrl.open_file_transfer_window(Some(id), cx);
                            });
                        })),
                )
            })
            // Fullscreen quick button (⌃⌘F)
            .child(
                Button::new("sess-btn-fullscreen")
                    .accessibility_label(tr::fullscreen())
                    .icon(Icon::new(LucideIcon::Maximize2).size(px(14.0)))
                    .ghost()
                    .small()
                    .tooltip(tr::fullscreen_hint(super::chrome::FULLSCREEN.label))
                    .on_click(cx.listener(|_, _, window, _| {
                        corner::toggle(window);
                    })),
            )
            // Control Center HUD toggle button (spec §8)
            .child(
                Button::new("sess-btn-hud-toggle")
                    .accessibility_label(tr::controls())
                    .icon(Icon::new(LucideIcon::SlidersHorizontal).size(px(16.)))
                    .ghost()
                    .small()
                    .tooltip(tr::controls_hint(super::chrome::CONTROLS.label))
                    .when(hud_open, |b| b.bg(rgb(tokens::BORDER)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.controller.update(cx, |ctrl, cx| {
                            ctrl.toggle_control_center();
                            cx.notify();
                        });
                    })),
            )
    }

    fn dismiss_status(&mut self, cx: &mut Context<Self>) {
        self.controller.update(cx, |c, cx| {
            c.set_status_open(false);
            cx.notify();
        });
        cx.notify();
    }

    fn connection_details(&self, cx: &Context<Self>) -> impl IntoElement {
        let c = self.controller.read(cx);
        let (label, color, _) = link_summary(c);
        let host = c.session_host();
        let network = c.is_network_video_selected();
        let chroma_state = host.map(|h| c.chroma_display_state(&h.host_id));
        let effective_chroma = chroma_state.as_ref().and_then(|s| s.effective_chroma());
        let chroma_fallback = chroma_state
            .as_ref()
            .filter(|s| s.requested && s.is_fallback_warning())
            .and_then(|s| s.fallback_reason())
            .map(tr::chroma_fallback_status);
        let source = if network {
            match (c.network_video_codec, effective_chroma) {
                (Some(codec), Some(chroma)) => {
                    tr::network_video_from(format!("{} · {}", codec.label(), chroma.label()))
                }
                (Some(codec), None) => tr::network_video_from(codec.label()),
                (None, _) => tr::network_video().into(),
            }
        } else {
            c.active_video_device()
                .map_or_else(|| tr::no_signal().into(), |d| d.display_name().to_owned())
        };
        let video = c.current_frame.as_ref().map_or_else(
            || tr::waiting_video(&source),
            |f| format!("{source} · {} × {}", f.width, f.height),
        );
        let active = network && c.network_video_active() && c.host_link().is_connected();
        let encoder = c.network_video_encoder_diagnostics.as_ref().filter(|_| active)
            .and_then(|diag| {
                let backend = diag.backend.as_deref()?;
                let format = match diag.pixel_format.as_str() {
                    "nv12" => "NV12",
                    "ayuv" => "AYUV",
                    _ => return None,
                };
                if !matches!(backend, "MFT-HW" | "MFT-SW" | "NVENC" | "AMF" | "INTEL-QSV") {
                    return None;
                }
                let label = format!("{backend} · {format}");
                Some(match diag.last_failure.as_ref().filter(|_| diag.fallback_used) {
                    Some(failure) => format!("{label} · {}", tr::peer_message(&failure.diagnostic_id)),
                    None => label,
                })
            });
        let rate = if active {
            c.stream.received_mbps().map_or_else(String::new, tr::video_receive_rate)
        } else if !network && c.current_frame.is_some() && c.capture_fps > 0. {
            format!("{:.1} fps", c.capture_fps)
        } else {
            String::new()
        };
        let rates = c.stream.frame_rates.filter(|_| active).map(frame_rate_line);
        let (link, rtt) = match c.host_link() {
            HostLink::Connected { quality, transport } => (
                format!(
                    "{} · {}",
                    transport.label(),
                    host.map_or_else(String::new, |h| h.route_label())
                ),
                quality.rtt_ms.map_or_else(String::new, |ms| format!("RTT {ms} ms")),
            ),
            HostLink::Connecting => (tr::connecting_now().into(), String::new()),
            HostLink::Disconnected => (tr::not_connected().into(), String::new()),
            HostLink::Error(_) => (tr::connection_failed().into(), String::new()),
        };
        let network_stats = match c.host_link() {
            HostLink::Connected { quality, .. } => {
                let mut stats = Vec::new();
                if let Some(ms) = quality.variation_ms {
                    stats.push(tr::rtt_change(ms));
                }
                if let Some(n) = quality.tx_lost {
                    stats.push(tr::quic_tx_loss(n));
                }
                (!stats.is_empty()).then(|| stats.join("  ·  "))
            }
            _ => None,
        };
        let action = if matches!(c.host_link(), HostLink::Error(_)) {
            tr::retry_connection()
        } else if c.desired_control_state() == ControlState::Controlling {
            tr::switch_view()
        } else {
            tr::start_control()
        };
        let input_unavailable = c.host_link().is_connected() && !c.desktop_access.input;
        let input = match c.effective_control_state() {
            _ if input_unavailable => tr::no_input(),
            ControlState::Controlling => tr::controlling(),
            ControlState::ViewOnly => tr::view_only(),
            ControlState::Paused => tr::control_on_hold(),
        };
        let row = |title: &'static str, description: String, metric: String| {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .py(px(10.))
                .border_t_1()
                .border_color(rgb(0xf4f4f5))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(title)
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(tokens::MUTED_FG))
                                .truncate()
                                .child(description),
                        ),
                )
                .child(div().flex_shrink_0().child(metric))
        };
        let audio_delay = c
            .audio_snapshot
            .telemetry
            .as_ref()
            .map_or_else(String::new, |t| {
                format!("{:.0} ms", t.estimated_total_latency_ms)
            });
        let detail = |text: String| {
            div().text_size(px(12.)).text_color(rgb(tokens::MUTED_FG)).pb(px(8.)).child(text)
        };
        let panel = div()
            .id("connection-details")
            .absolute()
            .left(px(254.))
            .top(px(50.))
            .w(px(392.))
            // Leave room below the title bar for wrapped metrics and peer errors.
            .max_h(px((self.canvas_size.height - HUD_MARGIN).max(0.) as f32))
            .overflow_y_scroll()
            .occlude()
            .bg(rgb(tokens::BG))
            .text_color(rgb(tokens::FG))
            .text_size(px(13.))
            .shadow_lg()
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(tokens::BORDER))
            .px(px(16.))
            .pb(px(4.))
            .child(
                div()
                    .flex()
                    .py(px(12.))
                    .items_center()
                    .justify_between()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr::connection_status())
                    .child(div().text_color(rgb(color)).child(label)),
            )
            .child(row(tr::video(), video, rate))
            .when_some(encoder, |d, line| d.child(detail(line)))
            .when_some(chroma_fallback, |d, line| d.child(detail(line)))
            .when_some(rates, |d, line| d.child(detail(line)))
            .child(row(tr::audio(), c.session_audio_summary(), audio_delay))
            .child(row(tr::host(), link, rtt))
            .when_some(network_stats, |d, line| d.child(detail(line)))
            .when_some(
                if let HostLink::Error(err) = c.host_link() {
                    Some(err.clone())
                } else {
                    None
                },
                |d, e| {
                    d.child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(tokens::DANGER_FG))
                            .child(e),
                    )
                },
            )
            .child(
                row(tr::input_devices(), input.into(), String::new()).when(host.is_some() && !input_unavailable, |r| {
                    r.child(
                        Button::new("session-control")
                            .label(action)
                            .outline()
                            .small()
                            .disabled(c.host_link().is_connecting())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |ctrl, cx| {
                                    if matches!(ctrl.host_link(), HostLink::Error(_)) {
                                        ctrl.retry_host_connection();
                                    } else if !ctrl.host_link().is_connecting() {
                                        let next = if ctrl.desired_control_state()
                                            == ControlState::Controlling
                                        {
                                            ControlState::ViewOnly
                                        } else {
                                            ControlState::Controlling
                                        };
                                        ctrl.set_control_state(next);
                                    }
                                    cx.notify();
                                });
                                this.dismiss_status(cx);
                            })),
                    )
                }),
            )
            .child(row(
                tr::duration(),
                host.map_or(tr::local_preview(), |h| &h.host_name).into(),
                format_duration_hms(c.session_elapsed_secs()),
            ));
        let close = |this: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
            cx.stop_propagation();
            this.dismiss_status(cx)
        };
        div()
            .id("connection-shield")
            .absolute()
            .inset_0()
            .block_mouse_except_scroll()
            .on_click(cx.listener(close))
            .on_aux_click(cx.listener(close))
            .child(panel)
    }

    fn render_hud_panel(&self, cx: &mut Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let host_link = ctrl.host_link().clone();
        let host_connected = host_link.is_connected();
        let host_connecting = host_link.is_connecting();
        let scale_mode = ctrl.scale_mode;
        let brightness_pct = (ctrl.brightness * 100.0).round() as u32;
        let forward_sys = ctrl.forward_system_shortcuts;
        let rel_mouse = ctrl.relative_mouse_mode;
        let hide_cursor = ctrl.cursor_state.hide_local_cursor_enabled;

        let network_active = ctrl.network_video_active();
        let network_selected = ctrl.is_network_video_selected();
        let network_avail = ctrl.network_video_availability();
        let network_status_note = ctrl.network_video_status_note.clone();

        let audio = ctrl.audio_snapshot.clone();
        let audio_detail = ctrl.session_audio_detail();
        let quality = ctrl.audio_quality();
        let actual_audio = ctrl
            .actual_audio
            .clone()
            .unwrap_or_else(|| tr::waiting_audio().into());
        let bitrate_state = ctrl.bitrate_state();
        let limit = bitrate_state.manual_limit_mbps;
        let show_start_controls = bitrate_state.host_supports_start_mbps;
        let limit_label = if show_start_controls {
            match limit {
                Some(v) => tr::bitrate_cap_value(v),
                None => tr::bitrate_auto_value(bitrate_state.auto_start_mbps()),
            }
        } else {
            limit.map_or_else(|| tr::auto().to_owned(), |v| format!("{v} Mbps"))
        };
        let bitrate_range_hint = if !show_start_controls {
            tr::bitrate_hint(bitrate_state.host_max_mbps)
        } else if let Some(cap) = limit {
            tr::bitrate_manual_hint(
                bitrate_state.recommended_mbps,
                cap,
                bitrate_state.host_max_mbps,
            )
        } else {
            tr::bitrate_recommended_hint(
                bitrate_state.recommended_mbps,
                bitrate_state.host_max_mbps,
            )
        };
        let limit_hint = if network_active && !ctrl.host_video_policy {
            tr::limit_unsupported()
        } else if ctrl.video_policy().game {
            tr::game_priority()
        } else if ctrl.sync_snapshot.effective_mode == EffectiveSyncMode::Office {
            tr::office_priority()
        } else {
            tr::media_priority()
        };
        let host_limits = ctrl.host_limits;
        let frame_rate = ctrl.frame_rate();
        let hz = ctrl.display_hz();
        let requested_fps = ctrl.requested_fps();
        let effective_requested = host_limits.start_fps(requested_fps);
        let legacy = network_active && (!ctrl.host_video_policy || host_limits.max_fps.is_none());
        let fps_label = match (ctrl.effective_fps(), ctrl.stream.start_fps) {
            (Some(actual), _) => tr::effective_fps(actual),
            (None, Some(start)) if legacy => tr::frame_rate_start_request(start),
            (None, Some(_)) => tr::frame_rate_requested(
                host_limits.start_fps(ctrl.stream.decoder_limit.current(effective_requested)),
            ),
            (None, None) => tr::fps_value(requested_fps),
        };
        let mut fps_hint = match frame_rate {
            FrameRate::Custom(fps) => tr::frame_rate_fixed(fps),
            FrameRate::Half if hz.div_ceil(2) < u32::from(CUSTOM_MIN_FPS) => {
                tr::frame_rate_minimum(CUSTOM_MIN_FPS)
            }
            _ => tr::frame_rate_hint(hz),
        };
        if legacy {
            fps_hint.push_str(" · ");
            fps_hint.push_str(tr::frame_rate_restart());
        }
        let custom_selected = frame_rate.is_custom() || self.fps.editing;
        let custom_error = self.fps.rejected.as_ref()
            .map(|_| tr::frame_rate_custom_range_error(CUSTOM_MIN_FPS, CUSTOM_MAX_FPS));
        let app_scene = ctrl
            .app_scene
            .filter(|_| ctrl.effective_control_state() == ControlState::Controlling);
        let sync_snap = ctrl.sync_snapshot;
        let sync_policy = sync_snap.policy;
        let sync_status_right = match (sync_snap.validity.is_valid(), sync_snap.offset_ms) {
            (true, Some(off)) => tr::offset(off),
            _ => sync_snap.validity.label().to_string(),
        };
        let sync_hint = match (sync_policy, sync_snap.effective_mode) {
            (SyncModePolicy::Auto, EffectiveSyncMode::Office) => {
                tr::auto_office()
            }
            (SyncModePolicy::Auto, EffectiveSyncMode::Game) if ctrl.host_scene => {
                tr::auto_game()
            }
            (SyncModePolicy::Auto, EffectiveSyncMode::Game) => tr::auto_relative(),
            (SyncModePolicy::Auto, EffectiveSyncMode::Media) if ctrl.host_scene => {
                tr::auto_media()
            }
            (SyncModePolicy::Auto, EffectiveSyncMode::Media) => {
                tr::auto_sync()
            }
            (SyncModePolicy::Game, _) => tr::locked_game(),
            (SyncModePolicy::Media, _) => tr::locked_media(),
        };
        div()
            .w_full()
            .p(px(16.0))
            .text_color(rgb(0xF4F4F5))
            .text_size(px(13.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .when_some(ctrl.session_host(), |panel, host| {
                panel.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(0xA1A1AA))
                                .child(tr::display()),
                        )
                        .child(preferences::displays(
                            &self.controller,
                            host,
                            Surface::Session,
                            cx,
                        )),
                )
            })
            .when_some(ctrl.paired_session_host(), |panel, host| {
                panel
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(preferences::clipboard_problem(ctrl, host).unwrap_or_else(tr::sync_clipboard))
                            .child(preferences::clipboard(
                                &self.controller,
                                host,
                                Surface::Session,
                                cx,
                            )),
                    )
                    .child(preferences::virtual_display_panel(
                        &self.controller,
                        host,
                        Surface::Session,
                        cx,
                    ))
            })
            // Video source
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(0xA1A1AA))
                            .child(tr::video_source()),
                    )
                    .child(preferences::video_sources(
                        &self.controller,
                        Surface::Session,
                        cx,
                    ))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(if network_status_note.is_some() {
                                0xFDE68A
                            } else {
                                0xA1A1AA
                            }))
                            .child(
                                if let Some(missing) = ctrl.missing_source(Surface::Session) {
                                    missing
                                } else if let Some(note) = network_status_note {
                                    note
                                } else if network_active {
                                    tr::hardware_decode().to_string()
                                } else if network_selected {
                                    if host_connecting {
                                        tr::connecting_av().to_string()
                                    } else {
                                        tr::start_connected().to_string()
                                    }
                                } else {
                                    match &network_avail {
                                        NetworkVideoAvailability::ReadyConnected { .. } => {
                                            tr::switch_source().to_string()
                                        }
                                        NetworkVideoAvailability::ReadyOnConnect { .. } => {
                                            tr::click_video().to_string()
                                        }
                                        NetworkVideoAvailability::Unavailable { reason } => {
                                            reason.clone()
                                        }
                                    }
                                },
                            ),
                    ),
            )
            // 3. Picture: Fit / 1:1 + Brightness Slider (spec §8)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(0xA1A1AA))
                            .child(tr::picture()),
                    )
                    .child(
                        div()
                            .p(px(3.0))
                            .rounded(px(8.0))
                            .bg(rgba(0xFFFFFF14))
                            .flex()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id("hud-scale-fit")
                                    .role(Role::Button)
                                    .aria_label(tr::fit())
                                    .tab_index(0)
                                    .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                                    .flex_1()
                                    .h(px(30.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .when(scale_mode == ScaleMode::FitWindow, |el| {
                                        el.bg(rgba(0xFFFFFFEB))
                                            .text_color(rgb(tokens::FG))
                                            .font_weight(FontWeight::MEDIUM)
                                    })
                                    .when(scale_mode != ScaleMode::FitWindow, |el| {
                                        el.text_color(rgb(0xE4E4E7))
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.edit_profile(Surface::Session, |p| {
                                                p.original_scale = false
                                            });
                                            cx.notify();
                                        });
                                    }))
                                    .child(tr::fit()),
                            )
                            .child(
                                div()
                                    .id("hud-scale-1to1")
                                    .role(Role::Button)
                                    .aria_label(tr::actual_pixels())
                                    .tab_index(0)
                                    .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                                    .flex_1()
                                    .h(px(30.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .when(scale_mode == ScaleMode::Original1to1, |el| {
                                        el.bg(rgba(0xFFFFFFEB))
                                            .text_color(rgb(tokens::FG))
                                            .font_weight(FontWeight::MEDIUM)
                                    })
                                    .when(scale_mode != ScaleMode::Original1to1, |el| {
                                        el.text_color(rgb(0xE4E4E7))
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.edit_profile(Surface::Session, |p| {
                                                p.original_scale = true
                                            });
                                            cx.notify();
                                        });
                                    }))
                                    .child(tr::one_to_one()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(div().flex_none().text_color(rgb(0xD4D4D8)).child(tr::brightness()))
                            .child(
                                div().flex_1().child(
                                    Slider::new(&self.brightness_slider)
                                        .bg(rgb(0x93c5fd))
                                        .accessibility_label(tr::brightness()),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(38.0))
                                    .text_right()
                                    .font_family(crate::ui::chrome::MONOSPACE)
                                    .text_color(rgb(0xD4D4D8))
                                    .child(format!("{brightness_pct}%")),
                            ),
                    ),
            )
            // 4. Audio Passthrough Strip (Mute + Volume + Live dB + Warnings)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(px(12.0)).text_color(rgb(0xA1A1AA)).child(
                                if audio.is_network_audio() || network_selected {
                                    tr::network_audio()
                                } else {
                                    tr::passthrough()
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xD4D4D8))
                                    .truncate()
                                    .max_w(px(245.0))
                                    .child(audio_detail),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("hud-audio-mute")
                                    .role(Role::Button)
                                    .aria_label(tr::toggle_mute())
                                    .tab_index(0)
                                    .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                                    .h(px(28.0))
                                    .px(px(8.0))
                                    .rounded(px(6.0))
                                    .bg(rgba(if audio.effective_muted {
                                        0xDC2626B0
                                    } else {
                                        0xFFFFFF18
                                    }))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.toggle_audio_mute();
                                            cx.notify();
                                        });
                                    }))
                                    .child(
                                        Icon::new(if audio.effective_muted {
                                            LucideIcon::VolumeX
                                        } else {
                                            LucideIcon::Volume2
                                        })
                                        .size(px(14.0)),
                                    ),
                            )
                            .child(
                                div().flex_1().child(
                                    Slider::new(&self.audio_volume_slider)
                                        .bg(rgb(0x93c5fd))
                                        .accessibility_label(tr::volume()),
                                ),
                            )
                            .child(
                                div()
                                    .w(px(36.0))
                                    .text_right()
                                    .font_family(crate::ui::chrome::MONOSPACE)
                                    .text_size(px(12.0))
                                    .text_color(rgb(0xD4D4D8))
                                    .child(format!("{}%", (audio.volume * 100.0).round() as u32)),
                            ),
                    )
                    .when_some(
                        audio
                            .hdmi_silence_warning()
                            .or_else(|| audio.monitor_output_warning()),
                        |col, warn| {
                            col.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(rgba(0xFBBF2426))
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xFDE68A))
                                    .child(warn),
                            )
                        },
                    ),
            )
            // Network audio quality, saved for this Host
            .when(network_selected, |hud| {
                use crate::model::store::NetworkAudioQuality as Quality;
                let choices = [
                    (tr::auto(), Quality::Auto),
                    ("PCM", Quality::Pcm),
                    ("Opus 128", Quality::Opus),
                    ("Opus 256", Quality::OpusHigh),
                ];
                hud.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xA1A1AA))
                                        .child(tr::quality()),
                                )
                                .child(div().text_size(px(11.0)).child(actual_audio)),
                        )
                        .child(div().flex().gap(px(4.0)).children(
                            choices.into_iter().enumerate().map(|(index, (label, value))| {
                                hud_choice(
                                    ("audio-quality", index),
                                    tr::quality_label(label),
                                    label,
                                    quality == value,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.set_audio_quality(value, cx)
                                        });
                                    },
                                ))
                            }),
                        ))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(0xA1A1AA))
                                .child(tr::pcm_hint()),
                        ),
                )
            })
            // 4b. AV Sync Mode Selector (Auto default + manual Game / Media lock; Chinese UI, zero library names)
            .when(network_selected, |hud| {
                hud.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xA1A1AA))
                                        .child(tr::sync_mode()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_family(crate::ui::chrome::MONOSPACE)
                                        .text_color(rgb(if sync_snap.validity.is_valid() {
                                            0x86EFAC
                                        } else {
                                            0xA1A1AA
                                        }))
                                        .child(sync_status_right),
                                ),
                        )
                        .child(
                            div()
                                .p(px(3.0))
                                .rounded(px(8.0))
                                .bg(rgba(0xFFFFFF14))
                                .flex()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .id("hud-sync-auto")
                                        .role(Role::Button)
                                        .aria_label(tr::auto_sync_label())
                                        .tab_index(0)
                                        .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                                        .flex_1()
                                        .h(px(30.0))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .when(sync_policy == SyncModePolicy::Auto, |el| {
                                            el.bg(rgba(0xFFFFFFEB))
                                                .text_color(rgb(tokens::FG))
                                                .font_weight(FontWeight::MEDIUM)
                                        })
                                        .when(sync_policy != SyncModePolicy::Auto, |el| {
                                            el.text_color(rgb(0xE4E4E7))
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.set_sync_mode_policy(SyncModePolicy::Auto, cx);
                                            });
                                        }))
                                        .child(tr::auto()),
                                )
                                .child(
                                    div()
                                        .id("hud-sync-game")
                                        .role(Role::Button)
                                        .aria_label(tr::game_mode())
                                        .tab_index(0)
                                        .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                                        .flex_1()
                                        .h(px(30.0))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .when(sync_policy == SyncModePolicy::Game, |el| {
                                            el.bg(rgba(0xFFFFFFEB))
                                                .text_color(rgb(tokens::FG))
                                                .font_weight(FontWeight::MEDIUM)
                                        })
                                        .when(sync_policy != SyncModePolicy::Game, |el| {
                                            el.text_color(rgb(0xE4E4E7))
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.set_sync_mode_policy(SyncModePolicy::Game, cx);
                                            });
                                        }))
                                        .child(tr::scene_game()),
                                )
                                .child(
                                    div()
                                        .id("hud-sync-media")
                                        .role(Role::Button)
                                        .aria_label(tr::media_mode())
                                        .tab_index(0)
                                        .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                                        .flex_1()
                                        .h(px(30.0))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .when(sync_policy == SyncModePolicy::Media, |el| {
                                            el.bg(rgba(0xFFFFFFEB))
                                                .text_color(rgb(tokens::FG))
                                                .font_weight(FontWeight::MEDIUM)
                                        })
                                        .when(sync_policy != SyncModePolicy::Media, |el| {
                                            el.text_color(rgb(0xE4E4E7))
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.set_sync_mode_policy(
                                                    SyncModePolicy::Media,
                                                    cx,
                                                );
                                            });
                                        }))
                                        .child(tr::scene_media()),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(0xA1A1AA))
                                .child(sync_hint),
                        )
                        .when_some(app_scene, |col, app| {
                            let choices = [
                                (tr::scene_office(), Some(Scene::Office)),
                                (tr::scene_game(), Some(Scene::Game)),
                                (tr::scene_media(), Some(Scene::Media)),
                                (tr::forget(), None),
                            ];
                            col.child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xA1A1AA))
                                    .child(tr::remember_app()),
                            )
                            .child(div().flex().gap(px(4.0)).children(
                                choices.into_iter().enumerate().map(|(index, (label, mode))| {
                                    hud_choice(
                                        ("app-scene", index),
                                        tr::current_app(label),
                                        label,
                                        mode.is_some() && app.mode == mode,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.controller.read(cx).remember_scene(app.token, mode);
                                    }))
                                }),
                            ))
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .pt(px(6.0))
                                .child(tr::bitrate())
                                .child(div().text_size(px(12.0)).child(limit_label)),
                        )
                        .when(show_start_controls, |el| {
                            let cap_target = bitrate_state.slider_mbps();
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div().flex_1().child(
                                            Slider::new(&self.bitrate_slider)
                                                .accessibility_label(tr::bitrate()),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(4.0))
                                    .child(
                                        hud_choice(
                                            ("video-bitrate-mode", 0usize),
                                            tr::bitrate_label(tr::bitrate_mode_auto()),
                                            tr::bitrate_mode_auto(),
                                            bitrate_state.is_auto(),
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.set_video_limit(None, cx);
                                            });
                                        })),
                                    )
                                    .child(
                                        hud_choice(
                                            ("video-bitrate-mode", 1usize),
                                            tr::bitrate_label(tr::bitrate_mode_cap()),
                                            tr::bitrate_mode_cap(),
                                            !bitrate_state.is_auto(),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.set_video_limit(Some(cap_target), cx);
                                            });
                                        })),
                                    ),
                            )
                        })
                        .child(
                            div().flex().gap(px(4.0)).children(
                                (!show_start_controls)
                                    .then(|| (tr::auto().to_owned(), None, false))
                                    .into_iter()
                                    .chain(
                                        host_limits
                                            .presets()
                                            .into_iter()
                                            .map(|n| (n.to_string(), Some(n), false)),
                                    )
                                    .chain([("−", false), ("+", true)].map(|(label, up)| {
                                        let base = if show_start_controls {
                                            bitrate_state.slider_mbps()
                                        } else {
                                            limit.unwrap_or(45)
                                        };
                                        (label.to_owned(), Some(step_mbps(base, up)), true)
                                    }))
                                    .enumerate()
                                    .map(|(index, (label, value, is_step))| {
                                        let selected = !is_step && limit == value;
                                        div()
                                            .id(("video-limit", index))
                                            .role(Role::Button)
                                            .aria_label(tr::bitrate_label(
                                                value.map_or_else(
                                                    || label.clone(),
                                                    |n| n.to_string(),
                                                ),
                                            ))
                                            .tab_index(0)
                                            .focus_visible(|s| {
                                                s.border_2().border_color(rgb(0x60a5fa))
                                            })
                                            .flex_1()
                                            .h(px(26.0))
                                            .text_size(px(12.0))
                                            .rounded(px(6.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .bg(rgba(if selected {
                                                0xFFFFFF40
                                            } else {
                                                0xFFFFFF14
                                            }))
                                            .hover(|s| s.bg(rgba(0xFFFFFF33)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.controller.update(cx, |ctrl, cx| {
                                                    if is_step && show_start_controls {
                                                        if let Some(v) = value {
                                                            ctrl.set_video_bitrate_slider(v, cx);
                                                        }
                                                    } else {
                                                        ctrl.set_video_limit(value, cx);
                                                    }
                                                });
                                            }))
                                            .child(label)
                                    }),
                            ),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(0xA1A1AA))
                                .child(bitrate_range_hint),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(0xA1A1AA))
                                .child(limit_hint),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .pt(px(6.0))
                                .child(tr::frame_rate())
                                .child(div().text_size(px(12.0)).child(fps_label)),
                        )
                        .child({
                            let half_label = tr::fps_value(FrameRate::Half.on(hz));
                            let follow_label = format!(
                                "{} · {}",
                                tr::fps_value(FrameRate::Auto.on(hz)),
                                tr::follow_display()
                            );
                            div()
                                .flex()
                                .gap(px(4.0))
                                .child(
                                    hud_choice(
                                        ("frame-rate", 0usize),
                                        tr::frame_rate_label(&half_label),
                                        half_label,
                                        !self.fps.editing && frame_rate == FrameRate::Half,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fps.cancel();
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.set_frame_rate(FrameRate::Half, cx)
                                        });
                                    })),
                                )
                                .child(
                                    hud_choice(
                                        ("frame-rate", 1usize),
                                        tr::frame_rate_label(&follow_label),
                                        follow_label,
                                        !self.fps.editing && frame_rate == FrameRate::Auto,
                                    )
                                    .flex_grow(2.0)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fps.cancel();
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.set_frame_rate(FrameRate::Auto, cx)
                                        });
                                    })),
                                )
                        })
                        .child({
                            let higher_label = tr::fps_value(FrameRate::Higher.on(hz));
                            let double_label = tr::fps_value(FrameRate::Double.on(hz));
                            let custom_label = tr::frame_rate_custom();
                            div()
                                .flex()
                                .gap(px(4.0))
                                .child(
                                    hud_choice(
                                        ("frame-rate", 2usize),
                                        tr::frame_rate_label(&higher_label),
                                        higher_label,
                                        !self.fps.editing && frame_rate == FrameRate::Higher,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fps.cancel();
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.set_frame_rate(FrameRate::Higher, cx)
                                        });
                                    })),
                                )
                                .child(
                                    hud_choice(
                                        ("frame-rate", 3usize),
                                        tr::frame_rate_label(&double_label),
                                        double_label,
                                        !self.fps.editing && frame_rate == FrameRate::Double,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fps.cancel();
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.set_frame_rate(FrameRate::Double, cx)
                                        });
                                    })),
                                )
                                .child(
                                    hud_choice(
                                        ("frame-rate", 4usize),
                                        tr::frame_rate_label(custom_label),
                                        custom_label,
                                        custom_selected,
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let requested = this.controller.read(cx).requested_fps();
                                        this.fps.edit(requested, window, cx);
                                        cx.notify();
                                    })),
                                )
                        })
                        .when(custom_selected, |col| {
                            col.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .pt(px(2.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(Input::new(&self.fps.input).small()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(rgb(0xA1A1AA))
                                            .child(format!("fps ({CUSTOM_MIN_FPS}–{CUSTOM_MAX_FPS})")),
                                    ),
                            )
                            .when_some(custom_error, |col, err| {
                                col.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(rgb(0xF87171))
                                        .child(err),
                                )
                            })
                        })
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(0xA1A1AA))
                                .child(fps_hint),
                        )
                        .when_some(ctrl.session_host(), |col, host| {
                            col.child(
                                div()
                                    .pt(px(8.0))
                                    .mt(px(4.0))
                                    .border_t_1()
                                    .border_color(tokens::hud_border())
                                    .child(preferences::office_chroma_444_row(
                                        &self.controller,
                                        host,
                                        Surface::Session,
                                        cx,
                                    )),
                            )
                        }),
                )
            })
            // 5. Input Switches (spec §8)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(0xA1A1AA))
                            .pb(px(4.0))
                            .child(tr::input()),
                    )
                    .child(system_shortcuts_row(
                        super::chrome::SYSTEM_KEYS,
                        Switch::new("hud-sw-syskeys")
                            .checked(forward_sys)
                            .color(rgb(0x3B82F6))
                            .disabled(!host_connected || !ctrl.desktop_access.input)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                let v = *checked;
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.edit_profile(Surface::Session, |p| {
                                        p.forward_shortcuts = v
                                    });
                                    cx.notify();
                                });
                            })),
                    ))
                    .children(ctrl.paired_session_host().and_then(|host| {
                        preferences::gamepad_row(&self.controller, host, Surface::Session, cx)
                    }))
                    .child(
                        div()
                            .h(px(32.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(tr::hide_local())
                            .child(
                                Switch::new("hud-sw-hidecursor")
                                    .accessibility_label(tr::hide_pointer())
                                    .checked(hide_cursor)
                                    .color(rgb(0x3B82F6))
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        let v = *checked;
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.edit_profile(Surface::Session, |p| {
                                                p.hide_cursor = v
                                            });
                                            cx.notify();
                                        });
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .h(px(32.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(tr::relative_game())
                            .child(
                                Switch::new("hud-sw-relmouse")
                                    .accessibility_label(tr::relative_mouse())
                                    .checked(rel_mouse)
                                    .color(rgb(0x3B82F6))
                                    .disabled(!host_connected || !ctrl.desktop_access.input)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        let v = *checked;
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.set_relative_mouse_mode(v, cx);
                                        });
                                    })),
                            ),
                    ),
            )
            .when(network_selected, |hud| {
                let profile = ctrl.profile(Surface::Session);
                hud.child(stats_overlay::render_controls(
                    profile.stats_mode(),
                    profile.stats_position(),
                    cx,
                ))
            })
            .when(
                ctrl.effective_control_state() == ControlState::Controlling,
                |panel| {
                    panel.child(
                        div()
                            .id("hud-btn-cad")
                            .role(Role::Button)
                            .aria_label("Ctrl + Alt + Del")
                            .tab_index(0)
                            .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                            .w_full()
                            .h(px(32.0))
                            .rounded(px(6.0))
                            .bg(rgba(0xFFFFFF10))
                            .border_1()
                            .border_color(rgba(0xFFFFFF29))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(13.0))
                            .cursor_pointer()
                            .hover(|h| h.bg(rgba(0xFFFFFF20)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.send_ctrl_alt_del();
                                    cx.notify();
                                });
                            }))
                            .child("Ctrl + Alt + Del"),
                    )
                },
            )
            .when(
                ctrl.fullscreen_chrome.is_fullscreen && ctrl.session_host().is_some()
                    && (!host_connected || ctrl.desktop_access.input),
                |panel| {
                    let retry = matches!(ctrl.host_link(), HostLink::Error(_));
                    let controlling = ctrl.desired_control_state() == ControlState::Controlling;
                    panel.child(
                        Button::new("fullscreen-control")
                            .w_full()
                            .outline()
                            .label(if retry {
                                tr::retry_connection()
                            } else if controlling {
                                tr::switch_view()
                            } else {
                                tr::start_control()
                            })
                            .disabled(host_connecting)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.controller.update(cx, |c, cx| {
                                    if retry {
                                        c.retry_host_connection();
                                    } else {
                                        c.set_control_state(if controlling {
                                            ControlState::ViewOnly
                                        } else {
                                            ControlState::Controlling
                                        });
                                    }
                                    cx.notify();
                                });
                            })),
                    )
                },
            )
    }

    fn exit_footer(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let connected = ctrl.host_link().is_connected() || ctrl.host_link().is_connecting();
        div()
            .flex_none()
            .p(px(14.))
            .border_t_1()
            .border_color(tokens::hud_border())
            .child(
                div()
                    .id("hud-btn-exit-desktop")
                    .role(Role::Button)
                    .aria_label(if connected {
                        tr::exit_disconnect()
                    } else {
                        tr::exit_desktop()
                    })
                    .tab_index(0)
                    .tab_stop(true)
                    .cursor_pointer()
                    .w_full()
                    .h(px(36.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .bg(rgb(tokens::DANGER))
                    .text_color(rgb(0xffffff))
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .hover(|s| s.bg(rgb(tokens::DANGER_FG)))
                    .focus_visible(|s| s.border_2().border_color(rgb(0x60a5fa)))
                    .child(if connected {
                        tr::exit_disconnect()
                    } else {
                        tr::exit_desktop()
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.finish_custom_fps(window, false, cx);
                        this.controller.update(cx, |ctrl, cx| {
                            ctrl.exit_desktop_session("hud_exit_desktop", cx);
                            ctrl.focus_main_window(cx);
                        });
                        window.remove_window();
                    })),
            )
    }
}

fn frame_rate_line(rates: super::stream::FrameRates) -> String {
    let fps = |v: Option<f64>| v.map_or_else(|| "—".to_owned(), |v| format!("{v:.1}"));
    tr::stream_frame_rates(
        fps(rates.source),
        fps(rates.sent),
        rates.decoded,
        fps(rates.presented),
    )
}

fn link_summary(c: &AppController) -> (&'static str, u32, usize) {
    signal_bars(
        c.host_link(),
        c.desired_control_state() == ControlState::ViewOnly && !c.is_network_video_selected(),
    )
}

// The canvas reports waiting for a picture and recovery separately. Neither
// a held image nor the producer's update rate measures the control link.
pub(super) fn signal_bars(link: &HostLink, local_preview: bool) -> (&'static str, u32, usize) {
    match link {
        HostLink::Error(_) => (tr::disconnected(), tokens::DANGER_FG, 1),
        HostLink::Connecting => (tr::connecting(), tokens::WARNING_FG, 2),
        HostLink::Disconnected if local_preview => (tr::local_view(), tokens::SECONDARY_FG, 2),
        HostLink::Disconnected => (tr::disconnected(), tokens::DANGER_FG, 1),
        HostLink::Connected { quality, .. } if quality.unstable => {
            (tr::unstable(), tokens::WARNING_FG, 2)
        }
        HostLink::Connected { quality, .. } if quality.rtt_ms.is_none() => {
            (tr::connected(), tokens::SECONDARY_FG, 0)
        }
        HostLink::Connected { .. } => (tr::good(), 0x15803d, 3),
    }
}

impl Focusable for SessionWindowView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SessionWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_fullscreen(window, cx);
        let ctrl = self.controller.read(cx);
        let current_viewer = ctrl.session_window == Some(window.window_handle());
        if ctrl.hud_visible {
            if !self.fps.visible || self.fps.host.as_deref() != ctrl.session_host_id() {
                let host = ctrl.session_host_id().map(str::to_owned);
                self.fps.show(host, ctrl.frame_rate(), window, cx);
            }
        } else if self.fps.visible {
            self.finish_custom_fps(window, true, cx);
        }
        if current_viewer {
            self.controller.update(cx, |ctrl, _| ctrl.draw_paced_frame(window));
        }
        let ctrl = self.controller.read(cx);
        let is_fs = ctrl.fullscreen_chrome.is_fullscreen;
        let titlebar_visible = ctrl.fullscreen_chrome.titlebar_visible();
        let hud_visible = ctrl.hud_visible;
        let status_open = ctrl.status_open && !hud_visible && !is_fs;
        let show_release_hint = ctrl.release_hint_visible();
        let scale_mode = ctrl.scale_mode;
        let brightness = ctrl.brightness;
        let panel = ctrl.session_panel();
        // The card says why there is no connection, and has its own button.
        let toast = ctrl.session_toast.clone().filter(|_| panel.is_none());
        // A pause of a second between two dials is not shown.
        let waits = ctrl.visit_waits();
        let host_connecting = ctrl.host_link().is_connecting() || waits;
        let host_disconnected_error = matches!(ctrl.host_link(), HostLink::Error(_)) && !waits;
        let host_name = ctrl
            .session_host()
            .map(|h| h.host_name.clone())
            .unwrap_or_else(|| "Host".to_string());
        let connecting = (host_connecting && toast.is_none() && panel.is_none()).then(|| tr::connecting_name(&host_name));
        let drop_hint = if ctrl.paired_session_host().is_some() {
            tr::ft_drop_hint(&host_name)
        } else {
            tr::ft_drop_no_host().to_owned()
        };
        let frame_pb = ctrl
            .current_frame
            .as_ref()
            .filter(|_| current_viewer)
            .map(|f| (f.pixel_buffer.clone(), f.width, f.height));
        let network_selected = ctrl.is_network_video_selected();
        let network_active = ctrl.network_video_active();
        let hint = picture_hint(
            network_active && ctrl.stream.holding,
            current_viewer && network_active && ctrl.stream.presentation_delayed(),
        );
        let stats_profile = ctrl.profile(Surface::Session);
        let stats_state = network_active
            .then(|| stats_profile.stats_mode().detail())
            .flatten()
            .map(|detail| {
                let mut snapshot = ctrl.stream.stats;
                if !snapshot.sampled {
                    snapshot.av_sync = ctrl.sync_snapshot;
                    snapshot.route =
                        crate::model::stats_overlay::StatsRoute::from_path(ctrl.stream.metrics.path);
                    snapshot.rtt_ms = match ctrl.host_link() {
                        HostLink::Connected { quality, .. } => quality.rtt_ms,
                        _ => None,
                    };
                }
                (snapshot, detail, stats_profile.stats_position())
            });
        if current_viewer && network_active
            && let Some(f) = &ctrl.current_frame
            && let Some(trace) = ctrl.stream.surface_trace(
                f.sequence,
                f.pts_us,
                f.hold_ms,
                &ctrl.host_client,
                &ctrl.av_sync,
                &ctrl.bridge,
                ctrl.shared_video.frame_wakeup_tx.clone(),
            )
        {
            crate::bridge::display::trace_surface(Some((
                crate::bridge::display::frame_id(&f.pixel_buffer),
                trace,
            )));
        }
        let no_desktop = ctrl.host_link().is_connected() && !ctrl.desktop_access.available;
        let signal_desc = if no_desktop {
            tr::connected_no_desktop().into()
        } else if let Some(missing) = ctrl.missing_source(Surface::Session) {
            missing
        } else if network_selected {
            if host_connecting {
                tr::starting_video(&host_name)
            } else if network_active && ctrl.host_without_display() {
                virtual_display::no_display_note(ctrl.virtual_display.as_ref(), ctrl.can_manage_virtual_display())
            } else if network_active {
                ctrl.network_video_status_note
                    .clone()
                    .unwrap_or_else(|| tr::waiting_host().into())
            } else {
                tr::video_selected().to_string()
            }
        } else {
            ctrl.video_signal.short_tag()
        };
        let empty_hint = if no_desktop {
            tr::share_or_terminal()
        } else if network_selected {
            tr::switch_controls()
        } else {
            tr::switch_settings()
        };

        let vp = window.viewport_size();
        self.canvas_size = SizeF {
            width: f64::from(vp.width).max(1.0),
            height: (f64::from(vp.height)
                - if titlebar_visible {
                    TITLEBAR_HEIGHT
                } else {
                    0.0
                })
            .max(1.0),
        };

        let dim_alpha = ((1.0 - brightness).clamp(0.0, 0.8) * 255.0).round() as u32;
        let dim_color = rgba(dim_alpha);

        // The bounds observer also runs sync_fullscreen, but only render
        // has a current GPUI view for the corner's animation frame request.
        if is_fs {
            self.corner.sync(window, hud_visible, cx);
        }

        div()
            .id("session-window-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(tokens::VIDEO_BLACK))
            .map(|root| {
                #[cfg(target_os = "linux")]
                let root = root
                    .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, window, cx| {
                        if window.is_window_active() && this.focus_handle.is_focused(window) {
                            this.controller.update(cx, |ctrl, cx| ctrl.linux_input(ev.modifiers, None, cx));
                        }
                    }))
                    .on_key_up(cx.listener(|this, ev: &KeyUpEvent, window, cx| {
                        if window.is_window_active() && this.focus_handle.is_focused(window) {
                            this.controller.update(cx, |ctrl, cx| ctrl.linux_input(window.modifiers(), Some((&ev.keystroke.key, false, false)), cx));
                        }
                    }));
                root
            })
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                #[cfg(target_os = "linux")]
                if window.is_window_active() && this.focus_handle.is_focused(window) {
                    this.controller.update(cx, |ctrl, cx| ctrl.linux_input(window.modifiers(), Some((&ev.keystroke.key, true, ev.is_held)), cx));
                }
                if ev.keystroke.key == "escape" && this.controller.read(cx).status_open {
                    this.dismiss_status(cx);
                    window.focus(&this.focus_handle, cx);
                    return;
                }
                // Esc closes HUD when HUD is open (spec §8).
                if ev.keystroke.key == "escape" && this.controller.read(cx).hud_visible {
                    this.dismiss_hud(cx);
                    window.focus(&this.focus_handle, cx);
                    return;
                }
                // The HUD owns the keyboard even if remote control is still enabled.
                let ctrl = this.controller.read(cx);
                if super::chrome::is_close_shortcut(&ev.keystroke)
                    && (ctrl.hud_visible || !ctrl.input_controller.is_forwarding_active())
                {
                    this.finish_custom_fps(window, false, cx);
                    this.controller.update(cx, |ctrl, cx| {
                        ctrl.exit_desktop_session("cmd_w_close", cx);
                        ctrl.focus_main_window(cx);
                    });
                    window.remove_window();
                }
            }))
            // Every move inside the window, including onto the title bar
            // and HUD, which no canvas handler or MouseExited ever sees.
            // Only the video-rect flag is updated here; the HUD flag is
            // owned by the HUD hover handler.
            .on_mouse_move(cx.listener(
                |this, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>| {
                    let (in_video, _) = this.canvas_pointer_state(ev.position, window, cx);
                this.controller
                    .update(cx, |ctrl, _| ctrl.set_pointer_in_video(in_video));
            }))
            // Leaving the window entirely (another monitor, another app, or
            // a pop-up outside it) must restore the local cursor even if no
            // canvas or activation event reports the exit.
            .on_mouse_exit(cx.listener(|this, _, _, cx| {
                this.controller.update(cx, |ctrl, _| ctrl.pointer_left_window())
            }))
            .when(titlebar_visible, |root| {
                root.child(self.render_titlebar(cx))
            })
            // Main Video Canvas Surface
            .child(
                div()
                    .group(FILE_DROP_GROUP)
                    .relative()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .bg(rgb(if frame_pb.is_some() {
                        tokens::VIDEO_BLACK
                    } else {
                        tokens::VIDEO_SURFACE
                    }))
                    // Draw inside the exact desktop rect used for hit testing.
                    // The canvas clips 1:1 overflow without shrinking the surface.
                    .child(match frame_pb {
                        Some((pb, w, h)) => {
                            let rect = effective_video_rect(self.canvas_size, w, h, scale_mode);
                            video_surface(pb)
                                .object_fit(ObjectFit::Contain)
                                .absolute()
                                .left(px(rect.x as f32))
                                .top(px(rect.y as f32))
                                .w(px(rect.width as f32))
                                .h(px(rect.height as f32))
                                .into_any_element()
                        }
                        None => div()
                            .size_full()
                            .when(
                                hud_visible && !is_fs && self.canvas_size.width < 1000.,
                                |empty| empty.pr(px((HUD_WIDTH + HUD_MARGIN) as f32)),
                            )
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(px(10.0))
                            .text_color(rgb(0xA1A1AA))
                            .child(
                                Icon::new(LucideIcon::Video)
                                    .size(px(32.0))
                                    .text_color(rgb(0x71717A)),
                            )
                            .child(div().text_size(px(15.0)).child(signal_desc))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(0x71717A))
                                    .child(empty_hint),
                            )
                            .into_any_element(),
                    })
                    // 2. Local brightness dimmer scrim (local display only)
                    .when(dim_alpha > 0, |canvas| {
                        canvas.child(div().absolute().inset_0().bg(dim_color))
                    })
                    .child(
                        div()
                            .id("session-input")
                            .absolute()
                            .inset_0()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::handle_canvas_mouse_down),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(Self::handle_canvas_mouse_down),
                            )
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(Self::handle_canvas_mouse_down),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(Self::handle_canvas_mouse_up),
                            )
                            .on_mouse_up(
                                MouseButton::Right,
                                cx.listener(Self::handle_canvas_mouse_up),
                            )
                            .on_mouse_up(
                                MouseButton::Middle,
                                cx.listener(Self::handle_canvas_mouse_up),
                            )
                            // Released on the title bar, HUD, or outside the
                            // window: the input layer is not hovered, so
                            // on_mouse_up never fires. handle_mouse_button
                            // only releases a held button, so a release that
                            // already landed cannot be sent twice.
                            .on_mouse_up_out(
                                MouseButton::Left,
                                cx.listener(Self::handle_canvas_mouse_up),
                            )
                            .on_mouse_up_out(
                                MouseButton::Right,
                                cx.listener(Self::handle_canvas_mouse_up),
                            )
                            .on_mouse_up_out(
                                MouseButton::Middle,
                                cx.listener(Self::handle_canvas_mouse_up),
                            )
                            .map(|canvas| {
                                #[cfg(target_os = "linux")]
                                let canvas = navigation_buttons(canvas, cx,
                                    Self::handle_canvas_mouse_down, Self::handle_canvas_mouse_up);
                                canvas
                            })
                            .on_scroll(cx.listener(Self::handle_canvas_scroll))
                            .map(|canvas| {
                                accept_files(
                                    canvas,
                                    cx,
                                    Self::handle_canvas_mouse_move,
                                    |this, cx| {
                                        this.controller.update(cx, |ctrl, _| {
                                            ctrl.pointer_left_window()
                                        })
                                    },
                                    |this, paths, cx| {
                                    this.controller.update(cx, |ctrl, cx| {
                                        ctrl.drop_files_on_desktop(paths, cx);
                                    });
                                })
                            }),
                    )
                    // Below the session hints, so they always stay readable.
                    .when_some(stats_state, |canvas, (snapshot, detail, position)| {
                        let titlebar_offset = if titlebar_visible {
                            TITLEBAR_HEIGHT
                        } else {
                            0.0
                        };
                        let banner = match toast.as_ref() {
                            Some(notice) => Some(stats_overlay::Banner::Toast(&notice.message, host_disconnected_error)),
                            None => connecting.as_deref().map(stats_overlay::Banner::Connecting),
                        };
                        let obstacle = is_fs.then(|| self.corner.occupied_bounds());
                        canvas.children(stats_overlay::render_overlay(
                            stats_overlay::OverlayRenderArgs {
                                snapshot: &snapshot,
                                detail,
                                position,
                                canvas_size: self.canvas_size,
                                titlebar_offset,
                                is_fullscreen: is_fs,
                                banner,
                                picture_hint: hint,
                                obstacle,
                            },
                            &mut self.stats_cache,
                            window,
                        ))
                    })
                    .child(file_drop_hint(drop_hint))
                    .children(hint.map(render_picture_hint))
                    // 3a. Live connecting status banner (visible EVEN in fullscreen pure mode!)
                    .when_some(connecting, |canvas, message| {
                        canvas.child(top_banner(
                            div()
                                .child(status_dot(tokens::WARNING_BRIGHT, 7.0))
                                .child(message),
                        ))
                    })
                    // 3b. Lightweight disconnect / error toast with Retry (visible EVEN in fullscreen!)
                    .when_some(toast, |canvas, notice| {
                        let accent = match notice.level {
                            NoticeLevel::Error => tokens::DANGER,
                            NoticeLevel::Warning => tokens::WARNING,
                            NoticeLevel::Success => tokens::SUCCESS,
                            NoticeLevel::Info => tokens::PRIMARY,
                        };
                        canvas.child(top_banner(
                            div()
                                .child(status_dot(accent, 7.0))
                                .child(notice.message)
                                .when(host_disconnected_error, |pill| {
                                    pill.child(
                                        div()
                                            .id("toast-btn-reconnect")
                                            .px(px(10.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(tokens::PRIMARY))
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.controller.update(cx, |ctrl, cx| {
                                                    ctrl.retry_host_connection();
                                                    cx.notify();
                                                });
                                            }))
                                            .child(tr::retry()),
                                    )
                                })
                                .child(
                                    div()
                                        .id("toast-btn-dismiss")
                                        .cursor_pointer()
                                        .text_color(rgb(0xA1A1AA))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.session_toast = None;
                                                cx.notify();
                                            });
                                        }))
                                        .child(Icon::new(LucideIcon::X).size(px(14.0))),
                                ),
                        ))
                    })
                    // 5. Release Hint Capsule (bottom: 64px, 3s after entering Controlling, spec §8)
                    .when(show_release_hint, |canvas| {
                        canvas.child(
                            div()
                                .absolute()
                                .bottom(px(64.0))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .h(px(36.0))
                                        .px(px(14.0))
                                        .rounded(px(18.0))
                                        .bg(tokens::hud_bg())
                                        .border_1()
                                        .border_color(tokens::hud_border())
                                        .text_color(rgb(0xE4E4E7))
                                        .text_size(px(13.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(tr::press())
                                        .children(super::chrome::RELEASE_KEYS.map(Kbd::label))
                                        .child(tr::release_hint(if cfg!(target_os = "macos") { " " } else { "" }, super::chrome::this_computer())),
                                ),
                        )
                    })
                    .when_some(panel, |canvas, panel| {
                        canvas.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(visit_card::card(&panel, Self::VISIT, cx)),
                        )
                    })
                    // Local controls are occluding siblings of the input
                    // surface, never children of the forwarding listener.
                    .when(is_fs, |canvas| canvas.child(self.corner_button(cx))),
            )
            .when(status_open, |root| root.child(self.connection_details(cx)))
            .when(hud_visible, |root| {
                let max_h = (self.canvas_size.height - 2. * HUD_MARGIN).max(100.) as f32;
                root.child(hud_layer(
                    div()
                        .id("session-control-center")
                        .max_h(px(max_h))
                        .rounded(px(12.))
                        .shadow_xl()
                        .bg(tokens::hud_bg())
                        .border_1()
                        .border_color(tokens::hud_border())
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .on_hover(cx.listener(|this, inside: &bool, _, cx| {
                            if *inside {
                                this.controller
                                    .update(cx, |ctrl, _| ctrl.enter_local_controls());
                            }
                        }))
                        .when(!is_fs, |panel| {
                            panel.child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .px(px(16.))
                                    .h(px(44.))
                                    .border_b_1()
                                    .border_color(tokens::hud_border())
                                    .text_color(rgb(0xfafafa))
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr::controls())
                                    .child(
                                        div()
                                            .id("close-controls")
                                            .role(Role::Button)
                                            .aria_label(tr::close_controls())
                                            .tab_index(0)
                                            .size(px(26.))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgba(0xffffff29)))
                                            .focus_visible(|s| s.bg(rgb(tokens::PRIMARY)))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.dismiss_hud(cx);
                                                window.focus(&this.focus_handle, cx);
                                            }))
                                            .child(Icon::new(LucideIcon::X).size(px(15.))),
                                    ),
                            )
                        })
                        .when(is_fs, |panel| {
                            panel.child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .px(px(16.))
                                    .h(px(52.))
                                    .border_b_1()
                                    .border_color(tokens::hud_border())
                                    .text_color(rgb(0xfafafa))
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr::controls())
                                    .child(
                                        div()
                                            .id("exit-fullscreen")
                                            .role(Role::Button)
                                            .aria_label(tr::exit_fullscreen())
                                            .tab_index(0)
                                            .focus_visible(|s| {
                                                s.border_2().border_color(rgb(0x60a5fa))
                                            })
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .h(px(30.))
                                            .px(px(10.))
                                            .rounded(px(7.))
                                            .bg(rgb(0xf1f5f9))
                                            .text_color(rgb(0x172033))
                                            .text_size(px(13.))
                                            .cursor_pointer()
                                            .hover(|b| b.bg(rgb(0xffffff)))
                                            .on_click(cx.listener(|_, _, window, cx| {
                                                cx.stop_propagation();
                                                if corner::fullscreen(window) {
                                                    corner::toggle(window);
                                                }
                                            }))
                                            .child(Icon::new(LucideIcon::Minimize2).size(px(14.)))
                                            .child(tr::exit_fullscreen()),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .id("session-control-body")
                                .w_full()
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(self.render_hud_panel(cx)),
                        )
                        .child(self.exit_footer(cx)),
                    is_fs.then_some(&self.corner),
                    titlebar_visible,
                    cx,
                    Self::dismiss_hud,
                ))
            })
    }
}
