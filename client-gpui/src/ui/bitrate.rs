//! Slider binding for the session HUD video bitrate control.
//!
//! Keeps slider state synchronization separate from `session_window.rs`.

use deskpane_protocol::VideoPolicy;
use gpui_kit::{
    AppContext as _, Context, Entity, Subscription, Window,
    component::slider::{SliderEvent, SliderState},
};

use super::controller::AppController;

/// Binds the session HUD bitrate slider to `AppController`.
///
/// In Auto mode, dragging adjusts the Auto-mode starting reference
/// (`video_start_mbps`) without imposing a fixed cap. When a manual cap is
/// active, dragging updates that manual cap (`video_limits_mbps`).
pub fn bind_bitrate_slider<V: 'static>(
    controller: &Entity<AppController>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> (Entity<SliderState>, Subscription, Subscription) {
    let current = |ctrl: &AppController| f32::from(ctrl.bitrate_state().slider_mbps());
    let initial = current(controller.read(cx));
    let slider = cx.new(|_| {
        SliderState::new()
            .min(f32::from(VideoPolicy::MIN))
            .max(f32::from(VideoPolicy::MAX))
            .default_value(initial)
            .step(1.0)
    });
    let thumb = slider.clone();
    let observe = cx.observe_in(controller, window, move |_, ctrl, window, cx| {
        let mbps = current(ctrl.read(cx));
        if (thumb.read(cx).value().end() - mbps).abs() > 0.01 {
            thumb.update(cx, |state, cx| state.set_value(mbps, window, cx));
        }
    });
    let controller = controller.clone();
    let change = cx.subscribe_in(&slider, window, move |_, _, event: &SliderEvent, _, cx| {
        if let SliderEvent::Change(value) = event {
            let mbps = value
                .end()
                .round()
                .clamp(f32::from(VideoPolicy::MIN), f32::from(VideoPolicy::MAX))
                as u16;
            controller.update(cx, |ctrl, cx| {
                ctrl.set_video_bitrate_slider(mbps, cx);
            });
        }
    });
    (slider, observe, change)
}
