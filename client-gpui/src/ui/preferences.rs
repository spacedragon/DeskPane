//! Shared selectors for Settings and the in-session control center.
use deskpane_i18n as tr;
use gpui_kit::component::{
    Disableable as _,
    slider::{SliderEvent, SliderState},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{controller::AppController, theme::tokens};
use crate::model::store::PairedHostRecord;

#[derive(Clone, Copy, PartialEq)]
pub enum Surface {
    Settings,
    Session,
}

fn choice(
    id: impl Into<ElementId>,
    label: String,
    selected: bool,
    surface: Surface,
) -> Stateful<Div> {
    let dark = surface == Surface::Session;
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .aria_toggled(if selected {
            Toggled::True
        } else {
            Toggled::False
        })
        .tab_index(0)
        .cursor_pointer()
        .flex()
        .items_center()
        .max_w_full()
        .h(px(31.))
        .px(px(10.))
        .rounded(px(7.))
        .border_1()
        .text_size(px(if dark { 12. } else { 13. }))
        .when(selected, |b| {
            b.bg(rgb(if dark {
                0xFAFAFA
            } else {
                tokens::PRIMARY_SOFT_BG
            }))
            .border_color(rgb(if dark {
                0xFAFAFA
            } else {
                tokens::PRIMARY_SOFT_BORDER
            }))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(if dark {
                tokens::FG
            } else {
                tokens::PRIMARY_HOVER
            }))
        })
        .when(!selected, |b| {
            b.bg(rgb(if dark { 0x303034 } else { tokens::BG }))
                .border_color(if dark {
                    tokens::hud_border()
                } else {
                    rgb(tokens::BORDER)
                })
                .text_color(rgb(if dark { 0xE4E4E7 } else { tokens::SECONDARY_FG }))
        })
        .hover(|s| s.border_color(rgb(0x60A5FA)))
        .focus_visible(|s| s.border_2().border_color(rgb(0x3B82F6)))
        .child(div().truncate().child(label))
}

pub fn displays(
    controller: &Entity<AppController>,
    host: &PairedHostRecord,
    surface: Surface,
    cx: &App,
) -> Div {
    let ctrl = controller.read(cx);
    let displays = ctrl.displays_for(host);
    let selected = displays
        .iter()
        .position(|d| Some(d.id.as_str()) == ctrl.display_id_for(host))
        .unwrap_or(0);
    div()
        .flex()
        .flex_wrap()
        .gap(px(6.))
        .when(displays.is_empty(), |row| {
            row.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(if surface == Surface::Session {
                        0xD4D4D8
                    } else {
                        tokens::MUTED_FG
                    }))
                    .child(if ctrl.is_host_connected_for(&host.host_id) {
                        tr::enable_sharing().to_string()
                    } else {
                        tr::display_on_connect(ctrl.display_label_for(host))
                    }),
            )
        })
        .children(displays.iter().enumerate().map(|(i, d)| {
            let id = d.id.clone();
            let host_id = host.host_id.clone();
            let controller = controller.clone();
            let label = format!(
                "{} · {} × {}",
                crate::transport::client::format_display_label(i, d),
                d.width,
                d.height
            );
            choice(("display", i), label, i == selected, surface)
                .when(surface == Surface::Session, |b| b.w_full())
                .on_click(move |_, _, cx| {
                    controller.update(cx, |ctrl, cx| {
                        ctrl.select_remote_display(&host_id, id.clone());
                        cx.notify();
                    });
                })
        }))
}

pub fn clipboard(
    controller: &Entity<AppController>,
    host: &PairedHostRecord,
    surface: Surface,
    cx: &App,
) -> Switch {
    let ctrl = controller.read(cx);
    let connected = ctrl.is_host_connected_for(&host.host_id);
    let enabled = if connected {
        ctrl.clipboard_state.is_on()
    } else {
        host.clipboard_enabled
    };
    let host_id = host.host_id.clone();
    let controller = controller.clone();
    clipboard_switch(surface, connected, ctrl.desktop_access.clipboard, enabled).on_change(move |checked, _, cx| {
        controller.update(cx, |ctrl, cx| {
            ctrl.set_clipboard_sync(&host_id, *checked);
            cx.notify();
        })
    })
}

fn clipboard_switch(surface: Surface, connected: bool, supported: bool, enabled: bool) -> Switch {
    let blocked = connected && !supported;
    Switch::new("clipboard-sync")
        .accessibility_label(if blocked { tr::no_clipboard() } else { tr::sync_clipboard() })
        .checked(enabled && !blocked)
        .color(rgb(0x3B82F6))
        .disabled(blocked || (surface == Surface::Session && !connected))
}

pub fn video_sources(controller: &Entity<AppController>, surface: Surface, cx: &App) -> Div {
    let ctrl = controller.read(cx);
    let router = match surface {
        Surface::Settings => ctrl.selected_router(),
        Surface::Session => ctrl.video_router.clone(),
    };
    let availability = ctrl.video_availability(surface);
    let network = router.is_network_selected(&availability);
    div()
        .flex()
        .flex_wrap()
        .gap(px(6.))
        .when(availability.is_selectable(), |row| {
            let controller = controller.clone();
            row.child(
                choice("network-video", tr::network_video().into(), network, surface).on_click(
                    move |_, _, cx| {
                        controller.update(cx, |ctrl, cx| {
                            ctrl.choose_source(surface, None);
                            cx.notify();
                        })
                    },
                ),
            )
        })
        .children(ctrl.video_devices.iter().map(|dev| {
            let label = if dev.is_test_pattern {
                tr::test_pattern().to_string()
            } else if dev.is_external {
                tr::card_name(&dev.name)
            } else {
                dev.name.clone()
            };
            let label = if ctrl
                .video_devices
                .iter()
                .filter(|d| d.name == dev.name)
                .count()
                > 1
            {
                let suffix = dev
                    .id
                    .chars()
                    .rev()
                    .take(8)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<String>();
                format!("{label} · {suffix}")
            } else {
                label
            };
            let selected =
                !network && router.active_video_device_id.as_deref() == Some(dev.id.as_str());
            let controller = controller.clone();
            let id = dev.id.clone();
            choice(
                SharedString::from(format!("video-{id}")),
                label,
                selected,
                surface,
            )
            .on_click(move |_, _, cx| {
                controller.update(cx, |ctrl, cx| {
                    ctrl.choose_source(surface, Some(&id));
                    cx.notify();
                })
            })
        }))
}

/// Each window owns its own thumb and drag state. Mirror the controller's
/// snapshot without emitting a second change event back to the audio bridge.
pub fn bind_volume<V: 'static>(
    controller: &Entity<AppController>,
    surface: Surface,
    window: &mut Window,
    cx: &mut Context<V>,
) -> (Entity<SliderState>, Subscription, Subscription) {
    let percent = move |ctrl: &AppController| ctrl.profile(surface).audio.volume_percent as f32;
    let initial = percent(controller.read(cx));
    let slider = cx.new(|_| {
        SliderState::new()
            .min(0.)
            .max(100.)
            .default_value(initial)
            .step(1.)
    });
    let thumb = slider.clone();
    let observe = cx.observe_in(controller, window, move |_, ctrl, window, cx| {
        let volume = percent(ctrl.read(cx));
        if (thumb.read(cx).value().end() - volume).abs() > 0.01 {
            thumb.update(cx, |state, cx| state.set_value(volume, window, cx));
        }
        cx.notify();
    });
    let controller = controller.clone();
    let change = cx.subscribe_in(&slider, window, move |_, _, event: &SliderEvent, _, cx| {
        if let SliderEvent::Change(value) = event {
            controller.update(cx, |ctrl, cx| {
                ctrl.edit_profile(surface, |p| {
                    p.audio.volume_percent = value.end().clamp(0., 100.).round() as u8
                });
                cx.notify();
            });
        }
    });
    (slider, observe, change)
}

#[cfg(test)]
mod tests {
    use super::{Surface, clipboard_switch};
    use gpui_kit::{Context, IntoElement, Modifiers, Render, TestAppContext, Window, point, px};

    struct ClipboardProbe {
        surface: Surface,
        connected: bool,
        supported: bool,
        enabled: bool,
    }

    impl Render for ClipboardProbe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            clipboard_switch(self.surface, self.connected, self.supported, self.enabled).on_change(cx.listener(
                |this, enabled, _, cx| {
                    this.enabled = *enabled;
                    cx.notify();
                },
            ))
        }
    }

    #[test]
    fn clipboard_can_be_preset_in_settings_but_only_toggled_live_in_connected_hud() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| ClipboardProbe {
            surface: Surface::Settings,
            connected: false,
            supported: false,
            enabled: false,
        });
        for (surface, connected, supported, expected) in [
            (Surface::Settings, false, false, true),
            (Surface::Session, false, false, true),
            (Surface::Session, true, true, false),
            (Surface::Session, true, false, false),
            (Surface::Settings, true, false, false),
            (Surface::Settings, true, true, true),
        ] {
            view.update(cx, |probe, cx| {
                probe.surface = surface;
                probe.connected = connected;
                probe.supported = supported;
                cx.notify();
            });
            cx.run_until_parked();
            cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
            view.read_with(cx, |probe, _| assert_eq!(probe.enabled, expected));
        }
    }
}
