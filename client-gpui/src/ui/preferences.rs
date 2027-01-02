//! Shared selectors for Settings and the in-session control center.
use deskpane_i18n as tr;
use gpui_kit::component::{
    Disableable as _,
    Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    slider::{SliderEvent, SliderState},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{controller::AppController, theme::tokens};
use crate::bridge::VideoDeviceInfo;
use crate::model::{store::PairedHostRecord, virtual_display};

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

/// What to say about the clipboard next to its switch, if anything is wrong.
pub fn clipboard_problem(ctrl: &AppController, host: &PairedHostRecord) -> Option<&'static str> {
    if !ctrl.is_host_connected_for(&host.host_id) {
        None
    } else if !ctrl.desktop_access.clipboard {
        Some(tr::no_clipboard())
    } else {
        ctrl.clipboard_off_on_host().then(tr::clipboard_off_on_host)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GamepadNotice {
    Hint,
    NeedsNetworkVideo,
    RefusedByHost,
}

fn gamepad_notice(
    enabled: bool,
    connected: bool,
    host_gamepad: bool,
    network_video_available: bool,
) -> GamepadNotice {
    if !enabled || !connected {
        return GamepadNotice::Hint;
    }
    if !network_video_available {
        return GamepadNotice::NeedsNetworkVideo;
    }
    if !host_gamepad {
        return GamepadNotice::RefusedByHost;
    }
    GamepadNotice::Hint
}

/// The gamepad of this computer, and why this Host does not take it.
/// Nothing on Linux, where this application does not read gamepads.
pub fn gamepad_row(
    controller: &Entity<AppController>,
    host: &PairedHostRecord,
    surface: Surface,
    cx: &App,
) -> Option<Div> {
    if cfg!(target_os = "linux") {
        return None;
    }
    let dark = surface == Surface::Session;
    let ctrl = controller.read(cx);
    let enabled = ctrl.profile(surface).gamepad;
    let connected = ctrl.is_host_connected_for(&host.host_id);
    let capture_card_selected = !ctrl.network_video_active()
        && (ctrl.active_video_device_id().is_some()
            || matches!(
                ctrl.profile(surface).source,
                crate::model::state::VideoSourcePreference::LocalDevice { .. }
            ));
    let notice = gamepad_notice(
        enabled,
        connected,
        ctrl.host_gamepad,
        ctrl.host_supports_video_stream && !capture_card_selected,
    );
    let controller = controller.clone();
    let warn = notice == GamepadNotice::RefusedByHost;
    let color = match (warn, dark) {
        (true, true) => 0xFDE68A,
        (true, false) => tokens::WARNING_FG,
        (false, true) => 0xA1A1AA,
        (false, false) => tokens::MUTED_FG,
    };
    let subtitle = match notice {
        GamepadNotice::Hint => tr::use_gamepad_hint(),
        GamepadNotice::NeedsNetworkVideo => tr::gamepad_needs_network_video(),
        GamepadNotice::RefusedByHost => tr::gamepad_refused(),
    };
    Some(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(tr::use_gamepad())
                    .child(
                        div()
                            .text_size(px(if dark { 11. } else { 12. }))
                            .text_color(rgb(color))
                            .child(subtitle),
                    ),
            )
            .child(
                Switch::new("use-gamepad")
                    .accessibility_label(tr::use_gamepad())
                    .checked(enabled)
                    .color(rgb(0x3B82F6))
                    .on_change(move |checked, _, cx| {
                        let on = *checked;
                        controller.update(cx, |ctrl, cx| {
                            ctrl.edit_profile(surface, |p| p.gamepad = on);
                            cx.notify();
                        });
                    }),
            ),
    )
}

/// Shared per-device VSync toggle for Settings and the in-session
/// Control Center. macOS only: it controls whether new decoded frames
/// wait for a refresh cycle or are submitted at once. Other platforms
/// have no display-link gate to bypass.
pub fn vsync_row(
    controller: &Entity<AppController>,
    surface: Surface,
    cx: &App,
) -> Div {
    let dark = surface == Surface::Session;
    let enabled = controller.read(cx).profile(surface).vsync;
    let controller = controller.clone();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(tr::vsync())
                .child(
                    div()
                        .text_size(px(if dark { 11. } else { 12. }))
                        .text_color(rgb(if dark { 0xA1A1AA } else { tokens::MUTED_FG }))
                        .child(tr::vsync_hint()),
                ),
        )
        .child(
            Switch::new("vsync")
                .accessibility_label(tr::vsync())
                .checked(enabled)
                .color(rgb(0x3B82F6))
                .on_change(move |checked, _, cx| {
                    let on = *checked;
                    controller.update(cx, |ctrl, cx| {
                        ctrl.edit_profile(surface, |p| p.vsync = on);
                        cx.notify();
                    });
                }),
        )
}

fn office_chroma_444_switch(
    surface: Surface,
    state: &crate::model::chroma::ChromaDisplayState,
) -> Switch {
    let disabled = state.switch_disabled(surface == Surface::Settings);
    let checked = state.requested && state.client_supported && (!state.connected || state.host_supported);
    Switch::new("office-chroma-444")
        .accessibility_label(tr::office_chroma_444())
        .checked(checked)
        .color(rgb(0x3B82F6))
        .disabled(disabled)
}

/// Shared per-device Office 4:4:4 toggle + actual effective format / fallback reason
/// row for Settings and the in-session Control Center.
pub fn office_chroma_444_row(
    controller: &Entity<AppController>,
    host: &PairedHostRecord,
    surface: Surface,
    cx: &App,
) -> Div {
    let dark = surface == Surface::Session;
    let ctrl = controller.read(cx);
    let state = ctrl.chroma_display_state(&host.host_id);
    let host_id = host.host_id.clone();
    let controller = controller.clone();
    let status_color = if state.is_fallback_warning() {
        if dark { 0xFDE68A } else { tokens::WARNING_FG }
    } else if state.effective_chroma() == Some(deskpane_protocol::VideoChroma::Yuv444) {
        if dark { 0x86EFAC } else { tokens::PRIMARY_HOVER }
    } else if dark {
        0xA1A1AA
    } else {
        tokens::MUTED_FG
    };

    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(if dark { 12. } else { 13. }))
                                .text_color(rgb(if dark { 0xF4F4F5 } else { tokens::FG }))
                                .font_weight(FontWeight::MEDIUM)
                                .child(tr::office_chroma_444()),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(status_color))
                                .child(state.status_line()),
                        ),
                )
                .child(
                    office_chroma_444_switch(surface, &state)
                        .flex_shrink_0()
                        .on_change(move |checked, _, cx| {
                            controller.update(cx, |ctrl, cx| {
                                ctrl.set_office_chroma_444(&host_id, *checked, cx);
                            });
                        }),
                ),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(if dark { 0xA1A1AA } else { tokens::MUTED_FG }))
                .child(tr::office_chroma_444_hint()),
        )
}

fn virtual_display_switch(
    surface: Surface,
    connected: bool,
    host_supported: bool,
    status: Option<&deskpane_protocol::VirtualDisplayStatus>,
    can_manage: bool,
    checked: bool,
) -> Switch {
    let busy = status.map(|s| s.state) == Some(deskpane_protocol::VirtualDisplayState::Starting);
    let unavailable = connected && (!host_supported || virtual_display::is_unavailable(status));
    let blocked_live = connected && (unavailable || !can_manage || busy);
    let effective_checked = checked && !unavailable;
    let disabled = match surface {
        // Offline Settings allows pre-setting intent for next connect.
        Surface::Settings if !connected => false,
        _ => blocked_live,
    };
    Switch::new("virtual-display-enable")
        .accessibility_label(tr::vd_enable())
        .checked(effective_checked)
        .color(rgb(0x3B82F6))
        .disabled(disabled)
}

/// Shared virtual display controls for both per-device Settings and the
/// in-session Control Center. Both surfaces read and persist the same
/// per-host intent and show the authoritative live status when connected.
pub fn virtual_display_panel(
    controller: &Entity<AppController>,
    host: &PairedHostRecord,
    surface: Surface,
    cx: &App,
) -> Div {
    use deskpane_protocol::{VirtualDisplayLayout as Layout, VirtualDisplayState as State};
    let dark = surface == Surface::Session;
    let ctrl = controller.read(cx);
    let host_id = host.host_id.clone();
    let connected = ctrl.is_host_connected_for(&host.host_id);
    let host_supported = !connected || ctrl.host_virtual_display;
    let status = connected.then_some(ctrl.virtual_display.as_ref()).flatten();
    let can_manage = connected && ctrl.can_manage_virtual_display();
    let busy = status.map(|s| s.state) == Some(State::Starting);
    let shown = virtual_display::removable(status);
    let unavailable = connected && (!host_supported || virtual_display::is_unavailable(status));
    let pref = ctrl.virtual_display_pref(&host.host_id);
    // Keep the switch and its controls available while the Host still
    // has a display to remove, including a pending cleanup.
    let switch_checked = !unavailable && (pref.enabled || shown);
    let can_edit_offline = surface == Surface::Settings && !connected;
    let can_apply = virtual_display::can_activate(connected, host_supported, status, can_manage);

    let status_text = if !connected && pref.enabled {
        tr::vd_on_connect().to_owned()
    } else if !connected {
        tr::vd_off().to_owned()
    } else if !host_supported {
        tr::vd_unavailable().to_owned()
    } else {
        virtual_display::status_line(status)
    };
    let status_color = if unavailable || status.map(|s| s.state) == Some(State::Failed) {
        if dark { 0xFDE68A } else { tokens::WARNING_FG }
    } else if dark {
        0xD4D4D8
    } else {
        tokens::SECONDARY_FG
    };
    let label_color = if dark { 0xA1A1AA } else { tokens::MUTED_FG };
    let toggle_ctrl = controller.clone();
    let toggle_host_id = host_id.clone();

    let panel = div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .debug_selector(|| "virtual-display-row".into())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(if dark { 12. } else { 13. }))
                                .text_color(rgb(if dark { 0xF4F4F5 } else { tokens::FG }))
                                .font_weight(FontWeight::MEDIUM)
                                .child(tr::vd_enable()),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(status_color))
                                .child(status_text),
                        ),
                )
                .child(
                    virtual_display_switch(
                        surface,
                        connected,
                        host_supported,
                        status,
                        can_manage,
                        switch_checked,
                    )
                    .on_change(move |checked, _, cx| {
                        toggle_ctrl.update(cx, |ctrl, cx| {
                            ctrl.set_virtual_display_enabled(&toggle_host_id, *checked);
                            cx.notify();
                        });
                    }),
                ),
        );
    if !switch_checked {
        return panel;
    }

    let note = if connected && host_supported {
        virtual_display::note(status)
    } else {
        None
    };

    let chosen_choice = virtual_display::Choice::from_mode(&pref.mode).unwrap_or_default();
    let shown_layout = virtual_display::shown_layout(status, pref.layout);
    let layout_hint = match shown_layout {
        Layout::Replace | Layout::ReplaceOnly => tr::vd_replace_only_hint(),
        Layout::Mirror => tr::vd_mirror_hint(),
        Layout::Extend => tr::vd_extend_hint(),
    };
    let layout_choices = [
        (Layout::ReplaceOnly, tr::vd_layout_replace_only()),
        (Layout::Mirror, tr::vd_layout_mirror()),
        (Layout::Extend, tr::vd_layout_extend()),
    ]
    .into_iter()
    .enumerate()
    .fold(div().flex().flex_wrap().gap(px(4.)), |line, (index, (layout, label))| {
        let controller = controller.clone();
        let host_id = host_id.clone();
        line.child(
            choice(("vd-layout", index), label.to_owned(), shown_layout == layout, surface).on_click(
                move |_, _, cx| {
                    if can_edit_offline || (can_manage && !unavailable && !busy) {
                        controller.update(cx, |ctrl, cx| {
                            ctrl.set_virtual_display_layout_for(&host_id, layout);
                            cx.notify();
                        });
                    }
                },
            ),
        )
    });

    let sizes = virtual_display::SIZES.chunks(4).enumerate().fold(
        div().flex().flex_col().gap(px(4.)),
        |column, (row, chunk)| {
            column.child(chunk.iter().enumerate().fold(
                div().flex().flex_wrap().gap(px(4.)),
                |line, (offset, &(w, h, label))| {
                    let index = row * 4 + offset;
                    let controller = controller.clone();
                    let host_id = host_id.clone();
                    let mode = deskpane_protocol::DisplayMode::new(w, h, pref.mode.refresh_hz);
                    line.child(
                        choice(("vd-size", index), label.to_owned(), chosen_choice.size == index, surface)
                            .on_click(move |_, _, cx| {
                                if can_edit_offline || (can_manage && !unavailable && !busy) {
                                    controller.update(cx, |ctrl, cx| {
                                        ctrl.set_virtual_display_mode(&host_id, mode);
                                        cx.notify();
                                    });
                                }
                            }),
                    )
                },
            ))
        },
    );

    let rates = virtual_display::RATES.iter().enumerate().fold(
        div().flex().flex_wrap().gap(px(4.)),
        |line, (index, &(hz, label))| {
            let controller = controller.clone();
            let host_id = host_id.clone();
            let mode = deskpane_protocol::DisplayMode::new(pref.mode.width, pref.mode.height, hz);
            line.child(
                choice(
                    ("vd-rate", index),
                    format!("{label} Hz"),
                    chosen_choice.rate == index,
                    surface,
                )
                .on_click(move |_, _, cx| {
                    if can_edit_offline || (can_manage && !unavailable && !busy) {
                        controller.update(cx, |ctrl, cx| {
                            ctrl.set_virtual_display_mode(&host_id, mode);
                            cx.notify();
                        });
                    }
                }),
            )
        },
    );

    let hint = if !connected {
        tr::vd_apply_on_connect()
    } else if !host_supported {
        tr::vd_unavailable()
    } else if unavailable {
        tr::vd_controller_hint()
    } else if can_manage {
        tr::vd_hz_hint()
    } else {
        tr::vd_controller_hint()
    };

    let apply_mode = pref.mode;
    let apply_layout = pref.layout;
    let apply_ctrl = controller.clone();
    let remove_ctrl = controller.clone();
    let remove_host_id = host_id.clone();
    panel
        .children(note.map(|n| {
            div()
                .text_size(px(11.))
                .text_color(rgb(label_color))
                .child(n)
        }))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(11.)).text_color(rgb(label_color)).child(tr::vd_layout()))
                .child(layout_choices)
                .child(div().text_size(px(11.)).text_color(rgb(label_color)).child(layout_hint)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(11.)).text_color(rgb(label_color)).child(tr::vd_resolution()))
                .child(sizes),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(11.)).text_color(rgb(label_color)).child(tr::vd_refresh_rate()))
                .child(rates),
        )
        .when(connected && host_supported, |col| {
            col.child(
                div()
                    .flex()
                    .gap(px(6.))
                    .child(
                        Button::new("vd-apply")
                            .label(tr::vd_apply())
                            .small()
                            .flex_1()
                            .disabled(!can_apply)
                            .on_click(move |_, _, cx| {
                                apply_ctrl.update(cx, |ctrl, cx| {
                                    ctrl.request_virtual_display_in(Some(apply_mode), apply_layout);
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("vd-remove")
                            .label(tr::vd_remove())
                            .small()
                            .ghost()
                            .flex_1()
                            .disabled(!can_manage || !shown)
                            .on_click(move |_, _, cx| {
                                remove_ctrl.update(cx, |ctrl, cx| {
                                    ctrl.remove_virtual_display(&remove_host_id);
                                    cx.notify();
                                });
                            }),
                    ),
            )
        })
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgb(label_color))
                .child(hint),
        )
}

fn input_choices(devices: &[VideoDeviceInfo]) -> Vec<(String, String)> {
    let inputs = devices.iter().filter(|d| !d.is_test_pattern);
    inputs.clone().map(|dev| {
        let mut label = dev.name.clone();
        if inputs.clone().filter(|d| d.name == dev.name).nth(1).is_some() {
            let suffix = dev.id.char_indices().rev().nth(7).map_or(0, |(i, _)| i);
            label.push_str(" · ");
            label.push_str(&dev.id[suffix..]);
        }
        (dev.id.clone(), label)
    }).collect()
}

fn external_input_menu(
    inputs: Vec<(String, String)>,
    selected: Option<&str>,
    surface: Surface,
    select: impl Fn(&str, &mut App) + Clone + 'static,
) -> impl IntoElement {
    let selected = inputs.iter().position(|(id, _)| Some(id.as_str()) == selected);
    let label = match selected {
        Some(i) => tr::external_input_name(&inputs[i].1),
        None => tr::external_input().to_owned(),
    };
    let dark = surface == Surface::Session;
    Button::new("external-input")
        .accessibility_label(label.clone())
        .tooltip(if inputs.is_empty() { tr::no_external_input().to_owned() } else { label.clone() })
        .disabled(inputs.is_empty())
        .aria_selected(selected.is_some())
        .with_size(px(31.))
        .when(selected.is_some() && !dark, |b| b.primary().outline())
        .when(dark && selected.is_none(), |b| b.bg(rgb(0x303034)).text_color(rgb(0xE4E4E7)))
        .dropdown_caret(true)
        .child(div().max_w(px(if dark { 206. } else { 288. })).truncate().child(label))
        .dropdown_menu(move |menu, _, _| {
            let menu = menu.min_w(px(180.)).max_h(px(288.)).scrollable(true);
            inputs.iter().enumerate().fold(menu, |menu, (i, (id, name))| {
                let select = select.clone();
                let id = id.clone();
                menu.item(PopupMenuItem::new(name.clone())
                    .checked(selected == Some(i))
                    .on_click(move |_, _, cx| select(&id, cx)))
            })
        })
}

pub fn video_sources(controller: &Entity<AppController>, surface: Surface, cx: &App) -> Div {
    let ctrl = controller.read(cx);
    let router = match surface {
        Surface::Settings => ctrl.selected_router(),
        Surface::Session => ctrl.video_router.clone(),
    };
    let availability = ctrl.video_availability(surface);
    let network = router.is_network_selected(&availability);
    let active = router.active_video_device_id.as_deref().filter(|_| !network);
    let target = ctrl.profile_id(surface).map(str::to_owned);
    let choose = {
        let controller = controller.clone();
        move |device: Option<&str>, cx: &mut App| {
            controller.update(cx, |ctrl, cx| {
                // The user may have switched hosts while the menu was open.
                if ctrl.profile_id(surface) == target.as_deref() {
                    ctrl.choose_source(surface, device);
                    cx.notify();
                }
            })
        }
    };
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .when(availability.is_selectable(), |row| {
            let choose = choose.clone();
            row.child(
                choice("network-video", tr::network_video().into(), network, surface)
                    .on_click(move |_, _, cx| choose(None, cx)),
            )
        })
        .child(external_input_menu(input_choices(&ctrl.video_devices), active, surface, {
            let choose = choose.clone();
            move |id, cx| choose(Some(id), cx)
        }))
        .when_some(ctrl.video_devices.iter().find(|d| d.is_test_pattern), |row, test| {
            let id = test.id.clone();
            row.child(
                choice("test-pattern", tr::test_pattern().into(), active == Some(&id), surface)
                    .on_click(move |_, _, cx| choose(Some(&id), cx)),
            )
        })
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
    use super::{Surface, clipboard_switch, office_chroma_444_switch, virtual_display_switch};
    use deskpane_protocol::{VirtualDisplayState, VirtualDisplayStatus};
    use gpui_kit::{Context, IntoElement, Modifiers, ParentElement as _, Render, TestAppContext, Window, point, px};

    #[test]
    fn gamepad_refusal_only_applies_to_an_enabled_network_session() {
        use super::{GamepadNotice::*, gamepad_notice};
        assert_eq!(gamepad_notice(false, true, false, true), Hint);
        assert_eq!(gamepad_notice(true, false, false, true), Hint);
        assert_eq!(gamepad_notice(false, true, false, false), Hint);
        assert_eq!(gamepad_notice(true, true, false, false), NeedsNetworkVideo);
        assert_eq!(gamepad_notice(true, true, false, true), RefusedByHost);
        assert_eq!(gamepad_notice(true, true, true, true), Hint);
    }

    #[test]
    fn external_inputs_group_cameras_and_cards_but_not_patterns() {
        use crate::bridge::VideoDeviceInfo;
        let devices = [
            VideoDeviceInfo { id: "usb-a".into(), name: "HDMI".into(), is_external: true, ..Default::default() },
            VideoDeviceInfo { id: "usb-b".into(), name: "HDMI".into(), is_external: true, ..Default::default() },
            VideoDeviceInfo { id: "cam".into(), name: "Camera".into(), ..Default::default() },
            VideoDeviceInfo { id: "test".into(), is_test_pattern: true, ..Default::default() },
        ];
        assert_eq!(super::input_choices(&devices), [
            ("usb-a".into(), "HDMI · usb-a".into()),
            ("usb-b".into(), "HDMI · usb-b".into()),
            ("cam".into(), "Camera".into()),
        ]);
        assert!(super::input_choices(&devices[3..]).is_empty());
    }

    struct InputProbe(Surface, Option<String>);

    impl Render for InputProbe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let view = cx.entity().downgrade();
            gpui_kit::div().child(super::external_input_menu(
                vec![("usb".into(), "HDMI".into()), ("cam".into(), "Camera".into())],
                self.1.as_deref(),
                self.0,
                move |id, cx| {
                    view.update(cx, |probe, cx| {
                        probe.1 = Some(id.to_owned());
                        cx.notify();
                    }).unwrap();
                },
            ))
        }
    }

    #[test]
    fn external_input_menu_selects_by_id_on_both_surfaces() {
        for surface in [Surface::Settings, Surface::Session] {
            let mut app = TestAppContext::single();
            app.update(gpui_kit::init);
            let (view, cx) = app.add_window_view(|_, _| InputProbe(surface, None));
            cx.simulate_resize(gpui_kit::size(px(340.), px(270.)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.simulate_mouse_move(point(px(22.), px(80.)), None, Modifiers::none());
            cx.simulate_click(point(px(22.), px(80.)), Modifiers::none());
            cx.run_until_parked();
            view.read_with(cx, |probe, _| assert_eq!(probe.1.as_deref(), Some("cam")));
        }
    }

    struct VdSwitchProbe {
        surface: Surface,
        connected: bool,
        host_supported: bool,
        status: Option<VirtualDisplayStatus>,
        can_manage: bool,
        enabled: bool,
    }

    impl Render for VdSwitchProbe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            virtual_display_switch(
                self.surface,
                self.connected,
                self.host_supported,
                self.status.as_ref(),
                self.can_manage,
                self.enabled,
            )
            .on_change(cx.listener(|this, enabled, _, cx| {
                this.enabled = *enabled;
                cx.notify();
            }))
        }
    }

    #[test]
    fn virtual_display_switch_presets_offline_and_gates_live() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let unavail = VirtualDisplayStatus {
            state: VirtualDisplayState::Unavailable,
            requested: None,
            requested_layout: None,
            actual: None,
            display_id: None,
            reason: Some("deskpane:vd_driver_missing".into()),
            modes: Vec::new(),
            layout: None,
            alone: false,
        };
        let off = VirtualDisplayStatus {
            state: VirtualDisplayState::Off,
            ..unavail.clone()
        };
        let (view, cx) = app.add_window_view(|_, _| VdSwitchProbe {
            surface: Surface::Settings,
            connected: false,
            host_supported: false,
            status: None,
            can_manage: false,
            enabled: false,
        });
        for (surface, connected, supported, status, can_manage, expected) in [
            (Surface::Settings, false, false, None, false, true),
            (Surface::Session, true, false, None, true, true),
            (Surface::Session, true, true, Some(unavail), true, true),
            (Surface::Settings, true, true, Some(off.clone()), false, true),
            (Surface::Session, true, true, Some(off.clone()), true, false),
            (Surface::Settings, true, true, Some(off), true, true),
        ] {
            view.update(cx, |probe, cx| {
                probe.surface = surface;
                probe.connected = connected;
                probe.host_supported = supported;
                probe.status = status;
                probe.can_manage = can_manage;
                cx.notify();
            });
            cx.run_until_parked();
            cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
            view.read_with(cx, |probe, _| assert_eq!(probe.enabled, expected));
        }
    }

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

    struct ChromaSwitchProbe {
        surface: Surface,
        state: crate::model::chroma::ChromaDisplayState,
    }

    impl Render for ChromaSwitchProbe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            office_chroma_444_switch(self.surface, &self.state).on_change(cx.listener(
                |this, enabled, _, cx| {
                    this.state.requested = *enabled;
                    cx.notify();
                },
            ))
        }
    }

    #[test]
    fn office_chroma_444_switch_presets_offline_and_gates_unsupported_peers() {
        use crate::model::chroma::ChromaDisplayState;
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let initial = ChromaDisplayState {
            requested: false,
            client_supported: true,
            host_supported: false,
            connected: false,
            network_video_active: false,
            is_game_mode: false,
            runtime_decode_fallback: false,
            host_reported_chroma: None,
            host_reported_reason: None,
            decoded_pixel_format: None,
        };
        let (view, cx) = app.add_window_view(|_, _| ChromaSwitchProbe {
            surface: Surface::Settings,
            state: initial.clone(),
        });
        for (surface, client_ok, host_ok, connected, expected) in [
            // Capable client offline in Settings: can preset ON.
            (Surface::Settings, true, false, false, true),
            // Unsupported client: cannot toggle (remains true from previous step because disabled).
            (Surface::Settings, false, true, true, true),
            // Connected unsupported Host: disabled (remains true).
            (Surface::Session, true, false, true, true),
            // Connected capable Host: can toggle OFF live.
            (Surface::Session, true, true, true, false),
            // Connected capable Host in Settings: can toggle ON live.
            (Surface::Settings, true, true, true, true),
        ] {
            view.update(cx, |probe, cx| {
                probe.surface = surface;
                probe.state.client_supported = client_ok;
                probe.state.host_supported = host_ok;
                probe.state.connected = connected;
                cx.notify();
            });
            cx.run_until_parked();
            cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
            view.read_with(cx, |probe, _| assert_eq!(probe.state.requested, expected));
        }
    }
}
