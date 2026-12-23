mod app_settings;
mod presence;

use deskpane_i18n as tr;
use super::preferences::{self, Surface};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    slider::{Slider, SliderState},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::bridge::{NativeBridge, display::video_surface};
use crate::model::state::{ControlState, HostLink, NetworkVideoAvailability, VideoSignal};
use crate::model::store::{CaptureInput, PairedHostRecord, format_fingerprint_short};
use crate::ui::controller::{AppController, HomePicture, NoticeLevel, transport_kind_for_host};
use crate::ui::local_host::{LocalHostEvent, LocalHostPanel};
use presence::HostStatus;
use crate::ui::theme::{
    deskpane_logo, format_duration, format_relative_time, status_dot, tokens,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarNav {
    LocalHost,
    DeviceDetail,
    CaptureCard,
    DeviceSettings,
    AppSettings,
}

impl SidebarNav {
    fn shows_device(self) -> bool {
        matches!(self, Self::DeviceDetail | Self::CaptureCard | Self::DeviceSettings)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenPopover {
    None,
    DeviceMore,
    Notifications,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairMethod {
    Lan,
    Ticket,
    Manual,
}

pub struct MainWindowView {
    controller: Entity<AppController>,
    local_host: Entity<LocalHostPanel>,
    nav: SidebarNav,
    language_save: app_settings::LanguageSave,
    popover: OpenPopover,
    search_input: Entity<InputState>,
    search_query: String,

    // Pairing modal
    pair_modal_open: bool,
    pair_method: PairMethod,
    pair_ticket_input: Entity<InputState>,
    lan_hosts: std::collections::BTreeMap<deskpane_iroh::EndpointId, deskpane_iroh::LanHost>,
    lan_selection: Option<deskpane_iroh::EndpointId>,
    lan_error: Option<String>,
    presence: presence::Presence,
    pair_addr_input: Entity<InputState>,
    pair_port_input: Entity<InputState>,
    pair_code_input: Entity<InputState>,
    pair_fp_input: Entity<InputState>,

    // Unpair confirmation modal (spec §13 secondary confirmation)
    confirm_unpair_host: Option<(String, String)>,

    // Audio volume slider in Capture Card / Settings view
    audio_volume_slider: Entity<SliderState>,

    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeviceAction {
    Terminal,
    Files,
    Watch,
    Settings,
}

fn device_actions<V: 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    activate: fn(&mut V, DeviceAction, &mut Context<V>),
) -> Div {
    let mut button = |id: &'static str,
                      label: &'static str,
                      description: &'static str,
                      icon,
                      action: Option<DeviceAction>| {
        let focus = window
            .use_keyed_state(id, cx, |_, cx| cx.focus_handle().tab_stop(true))
            .read(cx)
            .clone();
        let focused = focus.is_focused(window) && window.last_input_was_keyboard();
        div()
            .id(id)
            .group(id)
            .relative()
            .role(Role::Button)
            .aria_label(label)
            .aria_description(description)
            .track_focus(&focus)
            .tab_index(0)
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .text_size(px(16.))
            .font_weight(FontWeight::SEMIBOLD)
            .when(action.is_none(), |b| b.text_color(rgb(tokens::MUTED_FG)))
            .when_some(action, |b, action| {
                b.cursor_pointer()
                    .hover(|s| {
                        s.bg(rgb(tokens::PRIMARY_SOFT_BG))
                            .text_color(rgb(tokens::PRIMARY))
                    })
                    .active(|s| s.bg(rgb(tokens::PRIMARY_SOFT_BORDER)))
                    .on_click(cx.listener(move |view, _, _, cx| activate(view, action, cx)))
            })
            .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
            .when(action == Some(DeviceAction::Watch), |b| {
                b.rounded_bl(px(11.))
            })
            .when(action == Some(DeviceAction::Settings), |b| {
                b.rounded_br(px(11.))
            })
            .child(Icon::new(icon).size(px(21.)))
            .child(label)
            .child(
                div()
                    .absolute()
                    .bottom(px(72.))
                    .whitespace_nowrap()
                    .when(action == Some(DeviceAction::Settings), |tip| {
                        tip.right(px(12.))
                    })
                    .when(action == Some(DeviceAction::Watch), |tip| tip.left(px(12.)))
                    .when(!focused, |tip| {
                        tip.invisible().group_hover(id, |s| s.visible())
                    })
                    .rounded(px(6.))
                    .bg(rgb(0x18181B))
                    .text_color(rgb(0xffffff))
                    .text_size(px(12.))
                    .font_weight(FontWeight::NORMAL)
                    .px(px(10.))
                    .py(px(5.))
                    .child(description),
            )
    };
    let divider = || div().h(px(24.)).w(px(1.)).bg(rgb(tokens::BORDER));
    div()
        .h(px(64.))
        .w_full()
        .border_t_1()
        .border_color(rgb(tokens::BORDER))
        .flex()
        .items_center()
        .child(button(
            "qa-view-only",
            tr::view_only(),
            tr::view_only_hint(),
            LucideIcon::Eye,
            Some(DeviceAction::Watch),
        ))
        .child(divider())
        .child(button(
            "qa-terminal",
            tr::terminal(),
            tr::terminal_hint(),
            LucideIcon::SquareTerminal,
            Some(DeviceAction::Terminal),
        ))
        .child(divider())
        .child(button(
            "qa-files",
            tr::file_transfer(),
            tr::file_transfer_hint(),
            LucideIcon::ArrowUpDown,
            Some(DeviceAction::Files),
        ))
        .child(divider())
        .child(button(
            "device-settings",
            tr::device_settings(),
            tr::settings_hint(),
            LucideIcon::Settings,
            Some(DeviceAction::Settings),
        ))
}

/// Fitted like the live picture. `img` would grow past the card instead.
fn still_picture(image: std::sync::Arc<RenderImage>) -> Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let target = ObjectFit::Contain.get_bounds(bounds, image.size(0));
            if let Err(error) =
                window.paint_image(target, target, Corners::default(), image, 0, false)
            {
                tracing::warn!(%error, "the last picture was not drawn");
            }
        },
    )
}

fn settings_card() -> Div {
    div()
        .flex_shrink_0()
        .rounded(px(12.))
        .border_1()
        .border_color(rgb(tokens::BORDER))
        .p(px(20.))
        .flex()
        .flex_col()
        .gap(px(18.))
}

fn section_title(icon: LucideIcon, label: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .text_size(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(
            Icon::new(icon)
                .size(px(17.))
                .text_color(rgb(tokens::SECONDARY_FG)),
        )
        .child(label)
}

fn setting_hint(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.))
        .text_color(rgb(tokens::MUTED_FG))
        .child(text.into())
}

fn network_hint(ctrl: &AppController) -> Option<String> {
    if let Some(missing) = ctrl.missing_source(Surface::Settings) {
        return Some(
            if ctrl.video_availability(Surface::Settings).is_selectable() {
                tr::missing_switch(&missing)
            } else {
                missing
            },
        );
    }
    match ctrl.video_availability(Surface::Settings) {
        NetworkVideoAvailability::Unavailable { reason } => {
            Some(tr::video_unavailable(&reason))
        }
        NetworkVideoAvailability::ReadyOnConnect { .. }
            if ctrl.selected_router().active_video_device_id.as_deref()
                == Some(crate::model::state::NETWORK_VIDEO_DEVICE_ID) =>
        {
            let prefs = ctrl.profile(Surface::Settings);
            if let Some(name) = &prefs.capture_name {
                Some(tr::remembered_card(name))
            } else {
                Some(tr::auto_av().into())
            }
        }
        _ => None,
    }
}

impl MainWindowView {
    pub fn new(
        controller: Entity<AppController>,
        local_host: Entity<LocalHostPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder(tr::search_devices()));
        let pair_ticket_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr::paste_ticket()));
        let pair_addr_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr::address_hint()));
        let pair_port_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("39450")
                .default_value("39450")
        });
        let pair_code_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr::pairing_code_hint()));
        let pair_fp_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr::fingerprint_hint())
        });

        let (audio_volume_slider, ctrl_obs, vol_sub) =
            preferences::bind_volume(&controller, Surface::Settings, window, cx);

        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.search_query = state.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );

        let focus_sub = cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();
            this.controller.update(cx, |ctrl, cx| {
                ctrl.bridge.set_window_active(active);
                cx.notify();
            });
            if active {
                this.refresh_presence(cx);
            }
        });
        let visibility_sub = cx.observe_window_visibility(window, |this, visibility, _, cx| {
            this.watch_network(visibility.is_visible(), cx);
        });

        // Incoming control is a separate role. It never touches the outgoing
        // session, only tells its window that somebody arrived.
        let host_obs = cx.observe(&local_host, |_, _, cx| cx.notify());
        let host_sub = cx.subscribe_in(
            &local_host,
            window,
            |this, _, LocalHostEvent::Controlled(name), window, cx| {
                let outgoing = this.controller.update(cx, |ctrl, cx| {
                    ctrl.push_session_toast(NoticeLevel::Warning, tr::control_started(name));
                    cx.notify();
                    ctrl.session_window.is_some()
                });
                // Taking the focus would interrupt typing in that session.
                if !cfg!(windows) && !outgoing {
                    super::chrome::activate(window);
                }
            },
        );

        let updates = controller.read(cx).updates.clone();
        let updates_obs = cx.observe(&updates, |_, _, cx| cx.notify());
        updates.update(cx, |updates, _| {
            // Visitors of this computer count as well.
            let (ctrl, host) = (controller.downgrade(), local_host.clone());
            updates.set_busy(move |cx| {
                ctrl.upgrade().is_some_and(|ctrl| ctrl.read(cx).in_use(cx))
                    || host.read(cx).incoming() != crate::model::local_host::Incoming::Idle
            });
        });

        let ctrl_release = controller.clone();
        let handle = window.window_handle();
        let release_sub = cx.on_release(move |_, cx| {
            ctrl_release.update(cx, |ctrl, _| ctrl.release_main_window(handle));
        });

        Self {
            controller,
            local_host,
            nav: SidebarNav::DeviceDetail,
            language_save: app_settings::LanguageSave::Idle,
            popover: OpenPopover::None,
            search_input,
            search_query: String::new(),
            pair_modal_open: false,
            pair_method: PairMethod::Lan,
            pair_ticket_input,
            lan_hosts: Default::default(),
            lan_selection: None,
            lan_error: None,
            presence: presence::Presence::start(window, cx),
            pair_addr_input,
            pair_port_input,
            pair_code_input,
            pair_fp_input,
            confirm_unpair_host: None,
            audio_volume_slider,
            _subscriptions: vec![
                ctrl_obs, search_sub, vol_sub, focus_sub, visibility_sub, release_sub, host_obs, host_sub, updates_obs,
            ],
        }
    }

    pub fn show_settings(&mut self, cx: &mut Context<Self>) {
        self.nav = SidebarNav::AppSettings;
        self.popover = OpenPopover::None;
        cx.notify();
    }

    fn activate_device_action(&mut self, action: DeviceAction, cx: &mut Context<Self>) {
        match action {
            DeviceAction::Terminal => {
                let id = self.controller.read(cx).selected_host_id.clone();
                if let Some(id) = id {
                    self.controller
                        .update(cx, |ctrl, cx| ctrl.open_terminal_window(Some(id), cx));
                } else {
                    self.open_pair_modal(cx);
                }
            }
            DeviceAction::Files => {
                let id = self.controller.read(cx).selected_host_id.clone();
                if let Some(id) = id {
                    self.controller
                        .update(cx, |ctrl, cx| ctrl.open_file_transfer_window(Some(id), cx));
                } else {
                    self.open_pair_modal(cx);
                }
            }
            DeviceAction::Settings => {
                self.nav = SidebarNav::DeviceSettings;
                self.popover = OpenPopover::None;
                cx.notify();
            }
            DeviceAction::Watch => self.controller.update(cx, |ctrl, cx| {
                ctrl.open_or_focus_session_window(ControlState::ViewOnly, cx);
            }),
        }
    }

    fn toggle_popover(&mut self, target: OpenPopover, cx: &mut Context<Self>) {
        self.popover = if self.popover == target {
            OpenPopover::None
        } else {
            target
        };
        cx.notify();
    }

    fn open_pair_modal(&mut self, cx: &mut Context<Self>) {
        self.popover = OpenPopover::None;
        self.pair_method = PairMethod::Lan;
        self.pair_modal_open = true;
        self.lan_selection = None;
        self.controller.update(cx, |ctrl, _| {
            ctrl.pairing_status = None;
        });
        cx.notify();
    }

    fn submit_pairing(&mut self, cx: &mut Context<Self>) {
        let code = self
            .pair_code_input
            .read(cx)
            .value()
            .trim()
            .replace([' ', '-'], "");
        let target = match self.pair_method {
            PairMethod::Lan => self
                .lan_selection
                .and_then(|id| {
                    self.lan_hosts
                        .get(&id)
                        .map(|host| (format!("iroh:{}", host.ticket), 0, Some(id.to_string())))
                })
                .ok_or(tr::choose_lan()),
            PairMethod::Ticket => {
                let raw = self.pair_ticket_input.read(cx).value().trim().to_string();
                deskpane_iroh::parse_ticket(&raw)
                    .map(|_| (format!("iroh:{raw}"), 0, None))
                    .map_err(|_| tr::invalid_ticket())
            }
            PairMethod::Manual => {
                let addr = self.pair_addr_input.read(cx).value().trim().to_string();
                let port = self.pair_port_input.read(cx).value().trim().parse::<u16>();
                let fp = self.pair_fp_input.read(cx).value().trim().to_string();
                match port {
                    Ok(port)
                        if port > 0
                            && !addr.is_empty()
                            && !addr.starts_with(deskpane_iroh::PREFIX) =>
                    {
                        Ok((addr, port, (!fp.is_empty()).then_some(fp)))
                    }
                    _ => Err(tr::invalid_address()),
                }
            }
        };
        self.controller.update(cx, |ctrl, cx| {
            match target {
                Err(e) => ctrl.pairing_status = Some(Err(e.into())),
                Ok((addr, port, fp)) if self.pair_method == PairMethod::Lan => {
                    ctrl.start_pairing(addr, port, None, fp)
                }
                Ok(_) if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) => {
                    ctrl.pairing_status = Some(Err(tr::enter_six_digits().into()));
                }
                Ok((addr, port, fp)) => ctrl.start_pairing(addr, port, Some(code), fp),
            }
            cx.notify();
        });
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl = self.controller.read(cx);
        let update_offered = ctrl.updates.read(cx).phase.offer().is_some();
        let query = self.search_query.trim().to_lowercase();
        let hosts: Vec<PairedHostRecord> = ctrl
            .store_data
            .hosts
            .iter()
            .filter(|h| query.is_empty() || h.host_name.to_lowercase().contains(&query))
            .cloned()
            .collect();
        let selected_id = ctrl.selected_host_id.as_deref().filter(|_| self.nav.shows_device());
        div()
            .w(px(248.0))
            .flex_shrink_0()
            .h_full()
            .bg(rgb(tokens::SIDEBAR))
            .border_r_1()
            .border_color(rgb(tokens::BORDER))
            .flex()
            .flex_col()
            .px(px(12.0))
            .pb(px(12.0))
            // 1. macOS window buttons (52px, spec §6)
            .child(div().h(px(super::chrome::button_space(52.0, 14.0))).w_full().flex_shrink_0())
            // 2. Brand row: Logo + DeskPane
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .px(px(8.0))
                    .pt(px(4.0))
                    .pb(px(16.0))
                    .child(deskpane_logo(26.0))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(tokens::FG))
                            .child("DeskPane"),
                    ),
            )
            // 3. Search box (height 32, spec §6)
            .child(
                div().px(px(4.0)).pb(px(16.0)).child(
                    Input::new(&self.search_input).small().prefix(
                        Icon::new(LucideIcon::Search)
                            .size(px(15.0))
                            .text_color(rgb(tokens::MUTED_FG)),
                    ),
                ),
            )
            // 4. Device list section header + "+" button
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(8.0))
                    .pb(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(tokens::MUTED_FG))
                            .child(tr::my_devices()),
                    )
                    .child(
                        Button::new("btn-pair-plus")
                            .accessibility_label(tr::pair_new_device())
                            .icon(Icon::new(LucideIcon::Plus).size(px(14.0)))
                            .ghost()
                            .xsmall()
                            .tooltip(tr::pair_new_device())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_pair_modal(cx);
                            })),
                    ),
            )
            // 5. Paired device list
            .child(
                div()
                    .id("host-list")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .when(hosts.is_empty(), |col| {
                        col.child(
                            div()
                                .px(px(10.0))
                                .py(px(8.0))
                                .text_size(px(12.0))
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::no_devices()),
                        )
                    })
                    .children(hosts.into_iter().map(|host| {
                        let is_selected = selected_id == Some(host.host_id.as_str());
                        let status = self.host_status(&host.host_id, ctrl);
                        let host_id = host.host_id.clone();

                        div()
                            .id(SharedString::from(format!("sidebar-host-{}", host.host_id)))
                            .role(Role::Button)
                            .aria_label(host.host_name.clone())
                            .aria_description(status.label())
                            .tab_index(0)
                            .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                            .flex_shrink_0()
                            .h(px(36.0))
                            .px(px(10.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .cursor_pointer()
                            .when(is_selected, |el| {
                                el.bg(rgb(tokens::LIST_ACTIVE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(tokens::FG))
                            })
                            .when(!is_selected, |el| {
                                el.text_color(rgb(if status.reachable() {
                                    tokens::FG
                                } else {
                                    tokens::SECONDARY_FG
                                }))
                                .hover(|h| h.bg(rgb(tokens::LIST_ACTIVE)))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.nav = SidebarNav::DeviceDetail;
                                this.popover = OpenPopover::None;
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.select_host(host_id.clone());
                                    cx.notify();
                                });
                                cx.notify();
                            }))
                            .child(
                                Icon::new(LucideIcon::Monitor)
                                    .size(px(16.0))
                                    .text_color(rgb(if is_selected {
                                        tokens::FG
                                    } else {
                                        tokens::SECONDARY_FG
                                    })),
                            )
                            .child(div().flex_1().truncate().child(host.host_name.clone()))
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(6.0))
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(rgb(status.colors().1))
                                    .child(status_dot(status.colors().2, 7.0))
                                    .child(status.label()),
                            )
                    }))
                    .children(self.render_nearby(&query, cx)),
            )
            .children(self.render_local_group(cx))
            // 6. Connection group
            .child(
                div()
                    .px(px(8.0))
                    .pt(px(20.0))
                    .pb(px(6.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(tokens::MUTED_FG))
                    .child(tr::connect()),
            )
            .child(
                div().flex().flex_col().gap(px(2.0)).child(
                    div()
                        .id("nav-connect-by-addr")
                        .role(Role::Button)
                        .aria_label(tr::by_address())
                        .tab_index(0)
                        .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                        .h(px(36.0))
                        .px(px(10.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_pointer()
                        .text_color(rgb(tokens::FG))
                        .hover(|h| h.bg(rgb(tokens::LIST_ACTIVE)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_pair_modal(cx);
                        }))
                        .child(
                            Icon::new(LucideIcon::Link)
                                .size(px(16.0))
                                .text_color(rgb(tokens::SECONDARY_FG)),
                        )
                        .child(tr::by_address()),
                ),
            )
            .child(div().flex_1())
            .child(app_settings::sidebar_entry(
                self.nav == SidebarNav::AppSettings,
                update_offered,
                cx,
                Self::show_settings,
            ))
    }

    /// Only where this computer can be controlled at all.
    fn render_local_group(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let panel = self.local_host.read(cx);
        if !panel.supported() {
            return None;
        }
        let tag = panel.incoming().label();
        Some(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(8.0))
                        .pt(px(20.0))
                        .pb(px(6.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(tokens::MUTED_FG))
                        .child(tr::this_computer()),
                )
                .child(
                    div()
                        .id("nav-local-host")
                        .h(px(36.0))
                        .px(px(10.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_pointer()
                        .when(self.nav == SidebarNav::LocalHost, |el| {
                            el.bg(rgb(tokens::LIST_ACTIVE))
                                .font_weight(FontWeight::SEMIBOLD)
                        })
                        .hover(|h| h.bg(rgb(tokens::LIST_ACTIVE)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.nav = SidebarNav::LocalHost;
                            this.popover = OpenPopover::None;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(LucideIcon::MonitorSmartphone)
                                .size(px(16.0))
                                .text_color(rgb(tokens::SECONDARY_FG)),
                        )
                        .child(div().flex_1().child(tr::remote_access()))
                        .children(tag.map(|tag| {
                            div()
                                .px(px(6.0))
                                .rounded(px(4.0))
                                .bg(rgb(tokens::CONTROL_TAG_BG))
                                .text_color(rgb(tokens::CONTROL_TAG_FG))
                                .text_size(px(11.0))
                                .child(tag)
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_device_detail(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let height = window.viewport_size().height;
        let actions = device_actions(window, cx, Self::activate_device_action);
        let ctrl = self.controller.read(cx);
        let selected_host = ctrl.selected_host().cloned();
        let host_link = ctrl.current_host_link_for_selected();
        let video_signal = ctrl.video_signal.clone();
        let audio = ctrl.selected_audio();
        let display_label = selected_host
            .as_ref()
            .map(|h| ctrl.display_label_for(h))
            .unwrap_or_default();
        let router = ctrl.selected_router();
        let active_video_dev = ctrl
            .video_devices
            .iter()
            .find(|d| Some(&d.id) == router.active_video_device_id.as_ref());
        let active_video_name = active_video_dev
            .as_ref()
            .map(|d| d.display_name().to_owned())
            .unwrap_or_else(|| tr::no_source().to_string());
        let network_selected =
            router.is_network_selected(&ctrl.video_availability(Surface::Settings));
        let network_active = router.network_video_active;
        let audio_detail = if network_selected && !network_active && !host_link.is_connecting() {
            tr::audio_on_link().to_string()
        } else if !ctrl.selected_is_live() {
            tr::on_open().into()
        } else {
            ctrl.main_audio_detail()
        };
        let notices_count = ctrl.notices.len();
        let session_open = ctrl.is_session_open();
        let last_error = ctrl.last_error_for_selected_host().map(ToString::to_string);

        let status = selected_host.as_ref().map(|h| self.host_status(&h.host_id, ctrl));
        let (status_bg, status_fg, status_dot_hex) =
            status.map_or(HostStatus::Unknown.colors(), HostStatus::colors);
        let status_text = status.map_or(tr::unpaired(), HostStatus::label);

        let host_title = selected_host
            .as_ref()
            .map_or_else(|| tr::local_preview().to_string(), |h| h.host_name.clone());
        let source = if network_selected {
            tr::network_video().to_string()
        } else {
            active_video_name
        };
        let video_spec_line = if !ctrl.selected_is_live() {
            tr::exit_other(&source)
        } else if ctrl.awaiting_desktop {
            tr::checking_desktop().into()
        } else if selected_host.as_ref().is_some_and(|h| {
            ctrl.cached_displays_by_host.get(&h.host_id).is_some_and(Vec::is_empty)
        }) && last_error.is_none() {
            tr::terminal_only().into()
        } else if let Some(missing) = ctrl.missing_source(Surface::Settings) {
            missing
        } else if selected_host.is_none() {
            tr::pair_for_desktop().to_string()
        } else if last_error.is_some() && !host_link.is_connected() && !host_link.is_connecting() {
            tr::check_online().to_string()
        } else if network_selected && !network_active {
            format!("{display_label} · {source}")
        } else if let VideoSignal::Signal {
            width, height, fps, ..
        } = video_signal
        {
            format!("{source} · {width} × {height} · {fps:.0} Hz")
        } else {
            tr::waiting_signal(&source)
        };

        let picture = ctrl.home_picture();
        // Why there is no picture. A local source says so in its own line.
        let empty_hint = (picture.is_none() && network_selected && selected_host.is_some())
            .then(|| {
                if !ctrl.selected_was_opened() {
                    tr::never_opened_hint()
                } else if ctrl.keeps_last_picture() {
                    tr::no_last_picture_hint()
                } else {
                    tr::standby_video_hint()
                }
            });
        let picture_tag = match &picture {
            Some(HomePicture::Live(_)) if network_selected => Some(tr::live_picture().to_string()),
            Some(HomePicture::Last(_, at)) => {
                Some(tr::last_session_image(format_relative_time(*at)))
            }
            _ => None,
        };
        let recent_sessions: Vec<_> = ctrl
            .session_history
            .iter()
            .filter(|e| {
                selected_host
                    .as_ref()
                    .map(|h| h.host_id == e.host_id)
                    .unwrap_or(true)
            })
            .take(4)
            .cloned()
            .collect();

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(tokens::BG))
            // Header bar (56px, spec §6)
            .child(
                div()
                    .h(px(56.0))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .pl(px(32.0))
                    .pr(px(20.0))
                    .child(
                        div()
                            .h(px(22.0))
                            .px(px(8.0))
                            .rounded(px(11.0))
                            .bg(rgb(status_bg))
                            .text_color(rgb(status_fg))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(status_dot(status_dot_hex, 6.0))
                            .child(status_text),
                    )
                    .child(
                        div()
                            .text_size(px(18.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(tokens::FG))
                            .min_w_0().truncate().child(host_title),
                    )
                    .when(selected_host.is_some(), |row| row.child(
                        Button::new("btn-device-more").accessibility_label(tr::device_actions())
                            .icon(Icon::new(LucideIcon::Ellipsis).size(px(16.0)))
                            .ghost()
                            .small()
                            .tooltip(tr::device_actions())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_popover(OpenPopover::DeviceMore, cx);
                            }))),
                    )
                    .child(div().flex_1())
                    .when(session_open, |row| row.child(
                        Button::new("btn-open-session-window")
                            .icon(Icon::new(LucideIcon::AppWindow).size(px(16.0)))
                            .label(if ctrl.awaiting_desktop { tr::cancel_connection() } else { tr::return_session() })
                            .ghost()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |ctrl, cx| {
                                    if ctrl.awaiting_desktop {
                                        ctrl.exit_desktop_session("cancel_desktop", cx);
                                    } else {
                                        ctrl.focus_session_window(cx);
                                    }
                                });
                            })),
                    ))
                    .child(
                        Button::new("btn-notifications").accessibility_label(tr::notifications())
                            .icon(Icon::new(LucideIcon::Bell).size(px(18.0)))
                            .ghost()
                            .small()
                            .tooltip(tr::count_notifications(notices_count))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_popover(OpenPopover::Notifications, cx);
                            })),
                    ),
            )
            // Scrollable Content Body (padding 28 32 32, gap 24)
            .child(
                div().id("device-scroll").min_h_0().overflow_y_scroll()
                    .flex_1()
                    .px(px(32.0))
                    .pt(px(28.0))
                    .pb(px(32.0))
                    .flex()
                    .flex_col()
                    .gap(px(24.0))
                    // Hero Preview Card (spec §6)
                    .child(
                        div().flex_shrink_0()
                            .w_full()
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(rgb(tokens::BORDER))
                            .bg(rgb(tokens::BG))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            // Keep the full action row visible even at minimum height.
                            .child(
                                div()
                                    .relative()
                                    .h((height - px(398.)).clamp(px(220.), px(336.)))
                                    .rounded_t(px(11.))
                                    .w_full()
                                    .bg(rgb(tokens::VIDEO_SURFACE))
                                    .overflow_hidden()
                                    .when_some(picture, |box_el, picture| match picture {
                                        HomePicture::Live(frame) => box_el.child(
                                            video_surface(frame)
                                                .object_fit(ObjectFit::Contain)
                                                .size_full(),
                                        ),
                                        HomePicture::Last(image, _) => {
                                            box_el.child(still_picture(image).size_full())
                                        }
                                    })
                                    // Scrim overlay rgba(9,11,16,0.55)
                                    .child(
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .rounded_t(px(11.)).bg(tokens::hero_scrim())
                                            .when(empty_hint.is_some(), |el| el.bg(rgb(0x203453))),
                                    )
                                    .when_some(picture_tag, |el, tag| el.child(
                                        div().absolute().top(px(14.)).left(px(14.))
                                            .rounded(px(6.)).px(px(10.)).py(px(5.))
                                            .bg(tokens::hud_bg()).text_color(rgb(tokens::BG))
                                            .text_size(px(13.)).child(tag),
                                    ))
                                    // Center CTA: enter the desktop + display/capture subtitle
                                    .child(
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .justify_center()
                                            .gap(px(12.0))
                                            .when_some(empty_hint, |el, hint| el.child(
                                                div().flex().items_center().gap(px(8.))
                                                    .text_color(rgb(tokens::CONTROL_TAG_BG))
                                                    .text_size(px(14.))
                                                    .child(Icon::new(LucideIcon::Monitor).size(px(20.)))
                                                    .child(div().min_w_0().child(hint)),
                                            ))
                                            .child(
                                                div()
                                                    .id("btn-enter-desktop")
                                                    .role(Role::Button)
                                                    .aria_label(tr::open_desktop())
                                                    .tab_index(0)
                                                    .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                                                    .h(px(48.0))
                                                    .px(px(24.0))
                                                    .rounded(px(8.0))
                                                    .bg(rgb(0xFFFFFF))
                                                    .text_color(rgb(tokens::FG))
                                                    .text_size(px(16.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(10.0))
                                                    .cursor_pointer()
                                                    .shadow_md()
                                                    .hover(|h| h.bg(rgb(0xF4F4F5)))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        let has_host = this
                                                            .controller
                                                            .read(cx)
                                                            .selected_host()
                                                            .is_some();
                                                        if !has_host {
                                                            this.controller.update(cx, |ctrl, cx| {
                                                                ctrl.push_notice(
                                                                    NoticeLevel::Info,
                                                                    tr::preview_card()
                                                                        .to_string(),
                                                                );
                                                                cx.notify();
                                                            });
                                                            this.open_pair_modal(cx);
                                                            return;
                                                        }
                                                        this.controller.update(cx, |ctrl, cx| {
                                                            ctrl.open_or_focus_session_window(
                                                                ControlState::Controlling,
                                                                cx,
                                                            );
                                                        });
                                                    }))
                                                    .child(tr::open_desktop())
                                                    .child(
                                                        Icon::new(LucideIcon::ArrowRight)
                                                            .size(px(18.0))
                                                            .text_color(rgb(tokens::FG)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(13.0))
                                                    .text_color(rgb(0xD4D4D8))
                                                    .px(px(18.)).max_w_full().truncate().child(video_spec_line),
                                            ),
                                    ),
                            )
                            // Whole segments are clickable, including the padding.
                            .child(actions),
                    )
                    // Info Cards Row (2 equal columns, gap 24px, spec §6)
                    .child(
                        div()
                            .flex()
                            .gap(px(24.0))
                            .w_full()
                            // Left Card: connection details
                            .child(self.render_connection_info_card(
                                selected_host.as_ref(),
                                &host_link,
                                status,
                                last_error.as_deref(),
                                &audio,
                                (
                                    if network_selected || audio.is_network_audio() {
                                        tr::network_audio()
                                    } else {
                                        tr::passthrough()
                                    },
                                    audio_detail.as_str(),
                                ),
                                cx,
                            ))
                            // Right Card: recent sessions
                            .child(self.render_recent_sessions_card(&recent_sessions)),
                    ),
            )
    }

    fn render_connection_info_card(
        &self,
        host: Option<&PairedHostRecord>,
        link: &HostLink,
        status: Option<HostStatus>,
        last_error: Option<&str>,
        audio: &crate::bridge::AudioSnapshot,
        audio_row: (&'static str, &str),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (addr_val, fp_val, proto_val) = match host {
            Some(h) => {
                let kind = transport_kind_for_host(h);
                let rtt_part = match link {
                    HostLink::Connected { quality, .. } => quality.rtt_ms
                        .map_or_else(|| tr::connected_suffix().to_string(), tr::latency_suffix),
                    HostLink::Connecting => tr::connecting_suffix().to_string(),
                    HostLink::Disconnected if last_error.is_some() => tr::failed_suffix().to_string(),
                    HostLink::Disconnected => {
                        status.map(|s| format!(" · {}", s.label())).unwrap_or_default()
                    }
                    HostLink::Error(_) => tr::failed_suffix().to_string(),
                };
                if kind == crate::model::state::TransportKind::Iroh {
                    (
                        h.route_label(),
                        h.cert_fingerprint.clone(),
                        format!("v1 · QUIC{rtt_part}"),
                    )
                } else {
                    (
                        format!("{} · {}", h.route_label(), kind.label()),
                        format_fingerprint_short(&h.cert_fingerprint),
                        format!("v1 · TLS 1.3{rtt_part}"),
                    )
                }
            }
            None => (
                tr::unpaired_label().to_string(),
                "—".to_string(),
                tr::protocol_v1().to_string(),
            ),
        };
        let last_err_owned = last_error.map(ToString::to_string);

        let row = |label: &'static str, value: String, mono: bool| {
            div()
                .flex()
                .items_baseline()
                .gap(px(12.0))
                .text_size(px(13.0))
                .child(
                    div()
                        .w(px(96.0))
                        .flex_shrink_0()
                        .text_color(rgb(tokens::MUTED_FG))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(mono, |el| el.truncate())
                        .text_color(rgb(tokens::FG))
                        .when(mono, |el| el.font_family(crate::ui::chrome::MONOSPACE).text_size(px(12.0)))
                        .child(value),
                )
        };

        div()
            .flex_1()
            .min_w_0()
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(tokens::BORDER))
            .px(px(20.0))
            .py(px(18.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(tokens::FG))
                    .child(tr::connection_info()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(row(tr::address(), addr_val, false))
                    .child(row(tr::identity(), fp_val, true))
                    .child(row(audio_row.0, audio_row.1.to_string(), false))
                    .child(row(tr::protocol(), proto_val, false)),
            )
            .children(status.and_then(HostStatus::detail).map(setting_hint))
            .when_some(last_err_owned, |card, err_msg| {
                card.child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(rgb(0xFEF2F2))
                        .border_1()
                        .border_color(rgb(0xFECACA))
                        .text_size(px(12.0))
                        .text_color(rgb(tokens::DANGER_FG))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(tr::last_failure(&err_msg)),
                        )
                        .child(
                            div()
                                .id("btn-dismiss-last-connect-err")
                                .cursor_pointer()
                                .text_color(rgb(tokens::DANGER_FG))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.controller.update(cx, |ctrl, cx| {
                                        ctrl.clear_last_connect_error();
                                        cx.notify();
                                    });
                                }))
                                .child(Icon::new(LucideIcon::X).size(px(13.0))),
                        ),
                )
            })
            .when_some(audio.hdmi_silence_warning(), |card, msg| {
                card.child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(rgb(tokens::WARNING_BG))
                        .border_1()
                        .border_color(rgb(tokens::WARNING_BORDER))
                        .text_size(px(12.0))
                        .text_color(rgb(tokens::WARNING_FG))
                        .child(msg),
                )
            })
            .when_some(audio.monitor_output_warning(), |card, msg| {
                card.child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(rgb(tokens::PRIMARY_SOFT_BG))
                        .border_1()
                        .border_color(rgb(tokens::PRIMARY_SOFT_BORDER))
                        .text_size(px(12.0))
                        .text_color(rgb(tokens::CONTROL_TAG_FG))
                        .child(msg),
                )
            })
    }

    fn render_recent_sessions_card(
        &self,
        sessions: &[crate::model::store::SessionHistoryEntry],
    ) -> impl IntoElement {
        div()
            .flex_1()
            .min_w_0()
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(tokens::BORDER))
            .px(px(20.0))
            .py(px(18.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(tokens::FG))
                            .child(tr::recent_sessions()),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(rgb(tokens::PRIMARY))
                            .child(tr::local_history()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .text_size(px(13.0))
                    .when(sessions.is_empty(), |col| {
                        col.child(
                            div()
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::empty_history()),
                        )
                    })
                    .children(sessions.iter().map(|entry| {
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_color(rgb(tokens::FG)).child(format!(
                                "{} · {}",
                                format_relative_time(entry.started_at_unix),
                                tr::history_mode(&entry.mode_label)
                            )))
                            .child(
                                div()
                                    .text_color(rgb(tokens::MUTED_FG))
                                    .child(format_duration(entry.duration_secs)),
                            )
                    })),
            )
    }

    fn render_capture_and_audio_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl = self.controller.read(cx);
        let audio = ctrl.selected_audio();
        let audio_summary = if ctrl.selected_is_live() {
            ctrl.main_audio_summary()
        } else {
            tr::next_use().into()
        };
        let recv = ctrl.received_frames;
        let pres = ctrl.presented_frames;
        let drop_cnt = ctrl.dropped_frames;
        let render_fps = ctrl.render_fps;
        let cap_fps = ctrl.capture_fps;
        let frame_info = ctrl.current_frame.as_ref().map(|f| {
            tr::frame_details(
                f.width,
                f.height,
                crate::bridge::format_fourcc(f.pixel_format),
                f.capture_to_ui_us
            )
        });

        let (in_db, out_db, lat_ms) = match &audio.telemetry {
            Some(t) => (
                t.input_peak_dbfs,
                t.output_peak_dbfs,
                t.estimated_total_latency_ms,
            ),
            None => (-96.0, -96.0, 0.0),
        };
        let in_meter_pct = (((in_db + 60.0) / 60.0).clamp(0.0, 1.0) * 100.0) as f32;
        let out_meter_pct = (((out_db + 60.0) / 60.0).clamp(0.0, 1.0) * 100.0) as f32;

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(tokens::BG))
            .child(
                div()
                    .h(px(56.0))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(32.0))
                    .child(
                        div()
                            .text_size(px(18.0))
                            .font_weight(FontWeight::BOLD)
                            .truncate().child(tr::capture_title(ctrl.selected_host().map_or(tr::local_preview(), |h| &h.host_name))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("back-settings")
                            .label(tr::back_settings())
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.nav = SidebarNav::DeviceSettings;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("btn-refresh-audio")
                            .label(tr::refresh_devices())
                            .small()
                            .outline()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.update_video_devices(ctrl.bridge.list_video_devices());
                                    ctrl.bridge.refresh_audio_devices();
                                    ctrl.audio_snapshot = ctrl.bridge.audio_snapshot();
                                    cx.notify();
                                });
                            })),
                    ),
            )
            .child(
                div().id("capture-scroll").min_h_0().overflow_y_scroll()
                    .flex_1()
                    .px(px(32.0))
                    .py(px(24.0))
                    .flex()
                    .flex_col()
                    .gap(px(20.0))
                    // Video Capture Devices Card
                    .child(
                        div().flex_shrink_0()
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(rgb(tokens::BORDER))
                            .p(px(20.0))
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(tr::video_source()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_family(crate::ui::chrome::MONOSPACE)
                                            .text_color(rgb(tokens::MUTED_FG))
                                            .when(ctrl.selected_is_live(), |d| d.child(tr::frame_stats(
                                                frame_info.unwrap_or_else(|| tr::waiting_frame().to_string()),
                                                render_fps, cap_fps, recv, pres, drop_cnt
                                            ))),
                                    ),
                            )
                            .child(preferences::video_sources(&self.controller, Surface::Settings, cx))
                            .when_some(network_hint(ctrl), |card,hint|card.child(setting_hint(hint))),
                    )
                    // CoreAudio AUHAL Passthrough Card
                    .child(
                        div().flex_shrink_0()
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(rgb(tokens::BORDER))
                            .p(px(20.0))
                            .flex()
                            .flex_col()
                            .gap(px(14.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(tr::audio()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(rgb(tokens::SECONDARY_FG))
                                            .child(if audio.is_running {
                                                tr::audio_delay(&audio_summary, lat_ms)
                                            } else {
                                                audio_summary
                                            }),
                                    ),
                            )
                            // Live dBFS level meters
                            .child(
                                div()
                                    .flex()
                                    .gap(px(16.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.0))
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_family(crate::ui::chrome::MONOSPACE)
                                                    .text_color(rgb(tokens::MUTED_FG))
                                                    .child(tr::input_peak(in_db)),
                                            )
                                            .child(
                                                div()
                                                    .h(px(6.0))
                                                    .w_full()
                                                    .rounded(px(3.0))
                                                    .bg(rgb(0xE4E4E7))
                                                    .overflow_hidden()
                                                    .child(
                                                        div()
                                                            .h_full()
                                                            .w(relative(in_meter_pct / 100.0))
                                                            .bg(rgb(tokens::SUCCESS)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.0))
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_family(super::chrome::MONOSPACE)
                                                    .text_color(rgb(tokens::MUTED_FG))
                                                    .child(tr::output_peak(out_db)),
                                            )
                                            .child(
                                                div()
                                                    .h(px(6.0))
                                                    .w_full()
                                                    .rounded(px(3.0))
                                                    .bg(rgb(0xE4E4E7))
                                                    .overflow_hidden()
                                                    .child(
                                                        div()
                                                            .h_full()
                                                            .w(relative(out_meter_pct / 100.0))
                                                            .bg(rgb(tokens::PRIMARY)),
                                                    ),
                                            ),
                                    ),
                            )
                            .child(self.volume_controls(cx))
                            // Input device selector
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(rgb(tokens::MUTED_FG))
                                            .child(tr::card_input()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(6.0))
                                            .child(
                                                Button::new("ain-auto")
                                                    .label(tr::follow_card())
                                                    .xsmall()
                                                    .when(audio.input_selection_mode == "auto", |b| {
                                                        b.primary()
                                                    })
                                                    .when(audio.input_selection_mode != "auto", |b| {
                                                        b.outline()
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.controller.update(cx, |ctrl, cx| {
                                                            ctrl.edit_profile(Surface::Settings, |p| p.audio.input = CaptureInput::Auto);
                                                            cx.notify();
                                                        });
                                                    })),
                                            )
                                            .child(
                                                Button::new("ain-off")
                                                    .label(tr::off())
                                                    .xsmall()
                                                    .when(audio.input_selection_mode == "off", |b| {
                                                        b.primary()
                                                    })
                                                    .when(audio.input_selection_mode != "off", |b| {
                                                        b.outline()
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.controller.update(cx, |ctrl, cx| {
                                                            ctrl.edit_profile(Surface::Settings, |p| p.audio.input = CaptureInput::Off);
                                                            cx.notify();
                                                        });
                                                    })),
                                            )
                                            .children(audio.inputs.iter().map(|dev| {
                                                let selected = audio.input_selection_mode == "device"
                                                    && audio.input_selection_uid.as_deref()
                                                        == Some(dev.uid.as_str());
                                                let uid = dev.uid.clone();
                                                Button::new(SharedString::from(format!(
                                                    "ain-{}",
                                                    dev.id
                                                )))
                                                .label(dev.name.clone())
                                                .xsmall()
                                                .when(selected, |b| b.primary())
                                                .when(!selected, |b| b.outline())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.update(cx, |ctrl, cx| {
                                                        ctrl.edit_profile(Surface::Settings, |p| p.audio.input = CaptureInput::Device(uid.clone()));
                                                        cx.notify();
                                                    });
                                                }))
                                            })),
                                    ),
                            )
                            // Output device selector
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(rgb(tokens::MUTED_FG))
                                            .child(tr::audio_output()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(6.0))
                                            .child(
                                                Button::new("aout-default")
                                                    .label(tr::system_default())
                                                    .xsmall()
                                                    .when(
                                                        audio.output_selection_mode
                                                            == "system_default",
                                                        |b| b.primary(),
                                                    )
                                                    .when(
                                                        audio.output_selection_mode
                                                            != "system_default",
                                                        |b| b.outline(),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.controller.update(cx, |ctrl, cx| {
                                                            ctrl.edit_profile(Surface::Settings, |p| p.audio.output_uid = None);
                                                            cx.notify();
                                                        });
                                                    })),
                                            )
                                            .children(audio.outputs.iter().map(|dev| {
                                                let selected = audio.output_selection_mode == "device"
                                                    && audio.output_selection_uid.as_deref()
                                                        == Some(dev.uid.as_str());
                                                let uid = dev.uid.clone();
                                                Button::new(SharedString::from(format!(
                                                    "aout-{}",
                                                    dev.id
                                                )))
                                                .label(dev.name.clone())
                                                .xsmall()
                                                .when(selected, |b| b.primary())
                                                .when(!selected, |b| b.outline())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.controller.update(cx, |ctrl, cx| {
                                                        ctrl.edit_profile(Surface::Settings, |p| p.audio.output_uid = Some(uid.clone()));
                                                        cx.notify();
                                                    });
                                                }))
                                            })),
                                    ),
                            )
                            .when(audio.is_permission_denied, |card| {
                                card.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .p(px(10.0))
                                        .rounded(px(8.0))
                                        .bg(rgb(tokens::WARNING_BG))
                                        .border_1()
                                        .border_color(rgb(tokens::WARNING_BORDER))
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(rgb(tokens::WARNING_FG))
                                                .child(tr::mic_required()),
                                        )
                                        .child(
                                            Button::new("btn-retry-mic")
                                                .label(tr::retry_permission())
                                                .xsmall()
                                                .primary()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.controller.update(cx, |ctrl, cx| {
                                                        ctrl.retry_audio_permission();
                                                        cx.notify();
                                                    });
                                                })),
                                        ),
                                )
                            })
                            .when_some(audio.hdmi_silence_warning(), |card, msg| {
                                card.child(
                                    div()
                                        .p(px(10.0))
                                        .rounded(px(8.0))
                                        .bg(rgb(tokens::WARNING_BG))
                                        .border_1()
                                        .border_color(rgb(tokens::WARNING_BORDER))
                                        .text_size(px(12.0))
                                        .text_color(rgb(tokens::WARNING_FG))
                                        .child(msg),
                                )
                            })
                            .when_some(audio.monitor_output_warning(), |card, msg| {
                                card.child(
                                    div()
                                        .p(px(10.0))
                                        .rounded(px(8.0))
                                        .bg(rgb(tokens::PRIMARY_SOFT_BG))
                                        .border_1()
                                        .border_color(rgb(tokens::PRIMARY_SOFT_BORDER))
                                        .text_size(px(12.0))
                                        .text_color(rgb(tokens::CONTROL_TAG_FG))
                                        .child(msg),
                                )
                            }),
                    ),
            )
    }

    fn volume_controls(&self, cx: &Context<Self>) -> Div {
        let audio = self.controller.read(cx).selected_audio();
        div()
            .flex()
            .items_center()
            .gap(px(16.0))
            .child(
                Button::new("btn-audio-mute")
                    .label({
                        let action = if audio.is_muted_pref { tr::unmute() } else { tr::mute() };
                        if self.controller.read(cx).selected_is_live() {
                            format!("{action} ({})", super::chrome::MUTE.label)
                        } else {
                            action.to_owned()
                        }
                    })
                    .small()
                    .when(audio.is_muted_pref, |b| b.danger())
                    .when(!audio.is_muted_pref, |b| b.outline())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.controller.update(cx, |ctrl, cx| {
                            ctrl.edit_profile(Surface::Settings, |p| {
                                p.audio.muted = !p.audio.muted
                            });
                            cx.notify();
                        });
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(tokens::MUTED_FG))
                            .child(tr::volume_value((audio.volume * 100.0).round() as u32)),
                    )
                    .child(
                        div().flex_1().child(
                            Slider::new(&self.audio_volume_slider)
                                .bg(rgb(tokens::PRIMARY))
                                .accessibility_label(tr::volume()),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(rgb(tokens::SECONDARY_FG))
                            .child(tr::mute_unfocused()),
                    )
                    .child(
                        Switch::new("sw-mute-inactive")
                            .color(rgb(0x3b82f6))
                            .accessibility_label(tr::mute_unfocused())
                            .checked(audio.mute_when_window_inactive)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                let v = *checked;
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.edit_profile(Surface::Settings, |p| {
                                        p.audio.mute_inactive = v
                                    });
                                    cx.notify();
                                });
                            })),
                    ),
            )
    }

    fn render_settings_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl = self.controller.read(cx);
        let prefs = ctrl.profile(Surface::Settings);
        let hide_cursor = prefs.hide_cursor;

        let forward_sys = prefs.forward_shortcuts;
        let auto_reconn = prefs.auto_reconnect;
        let client_id = ctrl.store_data.client_id.clone();
        let client_name = ctrl.store_data.client_name.clone();

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(tokens::BG))
            .child(
                div()
                    .h(px(56.0))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .items_center()
                    .px(px(32.0))
                    .child(
                        div()
                            .text_size(px(18.0))
                            .font_weight(FontWeight::BOLD)
                            .truncate()
                            .child(tr::settings_title(ctrl.selected_host().map_or(tr::local_preview(), |h| &h.host_name))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("back-device")
                            .label(tr::back_home())
                            .small()
                            .outline()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.nav = SidebarNav::DeviceDetail;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("settings-scroll")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex_1()
                    .px(px(32.0))
                    .py(px(24.0))
                    .flex()
                    .flex_col()
                    .gap(px(20.0))
                    .child(
                        settings_card()
                            .child(
                                section_title(LucideIcon::Monitor, tr::display_clipboard()).when(
                                    !ctrl.selected_is_live(),
                                    |title| {
                                        title.child(setting_hint(tr::saved_device()))
                                    },
                                ),
                            )
                            .when(ctrl.selected_host().is_none(), |card| {
                                card.child(setting_hint(
                                    tr::pair_for_display(),
                                ))
                            })
                            .when_some(ctrl.selected_host(), |card, host| {
                                card.child(
                                    div()
                                        .flex()
                                        .gap(px(16.))
                                        .items_center()
                                        .child(div().w(px(100.)).flex_shrink_0().child(tr::display()))
                                        .child(preferences::displays(
                                            &self.controller,
                                            host,
                                            Surface::Settings,
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(16.))
                                        .child(div().w(px(100.)).child(tr::sync_clipboard()))
                                        .child(setting_hint(
                                            if ctrl.is_host_connected_for(&host.host_id) && !ctrl.desktop_access.clipboard {
                                                tr::no_clipboard()
                                            } else if ctrl.is_host_connected_for(&host.host_id) {
                                                tr::sync_text()
                                            } else {
                                                tr::next_connection()
                                            },
                                        ))
                                        .child(div().flex_1())
                                        .child(preferences::clipboard(
                                            &self.controller,
                                            host,
                                            Surface::Settings,
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .pt(px(10.))
                                        .border_t_1()
                                        .border_color(rgb(tokens::BORDER_SUBTLE))
                                        .child(preferences::virtual_display_panel(
                                            &self.controller,
                                            host,
                                            Surface::Settings,
                                            cx,
                                        )),
                                )
                            }),
                    )
                    .child(
                        settings_card()
                            .child(
                                section_title(LucideIcon::Video, tr::video_audio())
                                    .child(div().flex_1())
                                    .child(
                                        Button::new("capture-details")
                                            .small()
                                            .outline()
                                            .label(tr::capture_details())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.nav = SidebarNav::CaptureCard;
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(16.))
                                    .items_center()
                                    .child(div().w(px(100.)).flex_shrink_0().child(tr::video_source()))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.))
                                            .child(preferences::video_sources(
                                                &self.controller,
                                                Surface::Settings,
                                                cx,
                                            ))
                                            .when_some(network_hint(ctrl), |col, hint| {
                                                col.child(setting_hint(hint))
                                            }),
                                    ),
                            )
                            .when_some(ctrl.selected_host(), |card, host| {
                                card.child(
                                    div()
                                        .pt(px(10.))
                                        .border_t_1()
                                        .border_color(rgb(tokens::BORDER_SUBTLE))
                                        .child(preferences::office_chroma_444_row(
                                            &self.controller,
                                            host,
                                            Surface::Settings,
                                            cx,
                                        )),
                                )
                            })
                            .child(self.volume_controls(cx)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(rgb(tokens::BORDER))
                            .px(px(20.0))
                            .py(px(8.0))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .py(px(12.0))
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(section_title(LucideIcon::Mouse, tr::remote_control())),
                            )
                            .child(
                                div()
                                    .py(px(12.0))
                                    .border_t_1()
                                    .border_color(rgb(tokens::BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(tr::hide_cursor_control())
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .text_color(rgb(tokens::MUTED_FG))
                                                    .child(
                                                        tr::restore_cursor(),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Switch::new("set-hide-cursor")
                                            .color(rgb(0x3b82f6))
                                            .accessibility_label(tr::hide_cursor_control())
                                            .checked(hide_cursor)
                                            .on_change(cx.listener(|this, checked, _, cx| {
                                                let v = *checked;
                                                this.controller.update(cx, |ctrl, cx| {
                                                    ctrl.edit_profile(Surface::Settings, |p| {
                                                        p.hide_cursor = v
                                                    });
                                                    cx.notify();
                                                });
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .py(px(12.0))
                                    .border_t_1()
                                    .border_color(rgb(tokens::BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(tr::forward_keys_hint(super::chrome::SYSTEM_KEYS))
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .text_color(rgb(tokens::MUTED_FG))
                                                    .child(super::chrome::system_keys_note()),
                                            ),
                                    )
                                    .child(
                                        Switch::new("set-fwd-sys")
                                            .color(rgb(0x3b82f6))
                                            .accessibility_label(tr::forward_keys())
                                            .checked(forward_sys)
                                            .on_change(cx.listener(|this, checked, _, cx| {
                                                let v = *checked;
                                                this.controller.update(cx, |ctrl, cx| {
                                                    ctrl.edit_profile(Surface::Settings, |p| {
                                                        p.forward_shortcuts = v
                                                    });
                                                    cx.notify();
                                                });
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .py(px(12.0))
                                    .border_t_1()
                                    .border_color(rgb(tokens::BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(tr::auto_reconnect())
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .text_color(rgb(tokens::MUTED_FG))
                                                    .child(tr::reconnect_hint()),
                                            ),
                                    )
                                    .child(
                                        Switch::new("set-auto-reconn")
                                            .color(rgb(0x3b82f6))
                                            .accessibility_label(tr::auto_reconnect())
                                            .checked(auto_reconn)
                                            .on_change(cx.listener(|this, checked, _, cx| {
                                                let v = *checked;
                                                this.controller.update(cx, |ctrl, cx| {
                                                    ctrl.edit_profile(Surface::Settings, |p| {
                                                        p.auto_reconnect = v
                                                    });
                                                    cx.notify();
                                                });
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .rounded(px(12.0))
                            .border_1()
                            .border_color(rgb(tokens::BORDER))
                            .p(px(20.0))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr::about_client()),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(rgb(tokens::SECONDARY_FG))
                                    .child(tr::client_identity(&client_name, &client_id)),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(rgb(tokens::SECONDARY_FG))
                                    .child(tr::network_path()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(tokens::MUTED_FG))
                                    .child(tr::config_path()),
                            ),
                    ),
            )
    }

    fn render_popovers(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ctrl = self.controller.read(cx);
        match self.popover {
            OpenPopover::None => None,
            OpenPopover::DeviceMore => {
                let host = ctrl.selected_host().cloned()?;
                let ticket = host.address.strip_prefix(deskpane_iroh::PREFIX);
                let addr_full = ticket
                    .map(str::to_owned)
                    .unwrap_or_else(|| host.route_label());
                let copy_label = if ticket.is_some() {
                    tr::copy_ticket()
                } else {
                    tr::copy_address()
                };
                let host_id = host.host_id.clone();
                let host_name = host.host_name.clone();
                Some(
                    div()
                        .absolute()
                        .left(px(412.0))
                        .top(px(52.0))
                        .w(px(190.0))
                        .p(px(6.0))
                        .rounded(px(8.0))
                        .bg(rgb(tokens::BG))
                        .border_1()
                        .border_color(rgb(tokens::BORDER))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            Button::new("pop-copy-addr")
                                .label(copy_label)
                                .ghost()
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    NativeBridge::clipboard_write_string(&addr_full);
                                    this.popover = OpenPopover::None;
                                    this.controller.update(cx, |c, cx| {
                                        c.push_notice(
                                            NoticeLevel::Info,
                                            tr::copy_success(copy_label),
                                        );
                                        cx.notify();
                                    });
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("pop-unpair")
                                .label(tr::unpair())
                                .ghost()
                                .small()
                                .danger()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.popover = OpenPopover::None;
                                    this.confirm_unpair_host =
                                        Some((host_id.clone(), host_name.clone()));
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                )
            }
            OpenPopover::Notifications => {
                let notices = ctrl.notices.clone();
                Some(
                    div()
                        .absolute()
                        .right(px(20.0))
                        .top(px(52.0))
                        .w(px(340.0))
                        .p(px(12.0))
                        .rounded(px(10.0))
                        .bg(rgb(tokens::BG))
                        .border_1()
                        .border_color(rgb(tokens::BORDER))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(tr::recent_notifications()),
                                )
                                .child(
                                    Button::new("pop-close-notif")
                                        .icon(Icon::new(LucideIcon::X).size(px(14.0)))
                                        .ghost()
                                        .xsmall()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.popover = OpenPopover::None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .when(notices.is_empty(), |col| {
                            col.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(tokens::MUTED_FG))
                                    .child(tr::empty_notifications()),
                            )
                        })
                        .children(notices.into_iter().take(6).map(|n| {
                            let color = match n.level {
                                NoticeLevel::Success => tokens::SUCCESS_TAG_FG,
                                NoticeLevel::Warning => tokens::WARNING_FG,
                                NoticeLevel::Error => tokens::DANGER_FG,
                                NoticeLevel::Info => tokens::SECONDARY_FG,
                            };
                            div()
                                .text_size(px(12.0))
                                .text_color(rgb(color))
                                .py(px(4.0))
                                .border_t_1()
                                .border_color(rgb(tokens::BORDER_SUBTLE))
                                .child(n.message)
                        }))
                        .into_any_element(),
                )
            }
        }
    }

    fn render_pair_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.pair_modal_open {
            return None;
        }
        let ctrl = self.controller.read(cx);
        let in_progress = ctrl.pairing_in_progress;
        let status = ctrl.pairing_status.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .bg(rgba(0x00000066))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .w(px(440.0))
                        .p(px(24.0))
                        .rounded(px(12.0))
                        .bg(rgb(tokens::BG))
                        .border_1()
                        .border_color(rgb(tokens::BORDER))
                        .shadow_xl()
                        .flex()
                        .flex_col()
                        .gap(px(14.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(16.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(tr::pair_host()),
                                )
                                .child(
                                    Button::new("btn-close-pair")
                                        .icon(Icon::new(LucideIcon::X).size(px(16.0)))
                                        .ghost()
                                        .xsmall()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, _| ctrl.cancel_pairing());
                                            this.pair_modal_open = false;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(div().flex().gap(px(8.0)).children([
                            (PairMethod::Lan, tr::discover()),
                            (PairMethod::Ticket, tr::connection_code()),
                            (PairMethod::Manual, tr::manual_ip()),
                        ].into_iter().map(|(method, label)| {
                            Button::new(label).label(label).small().disabled(in_progress)
                                .when(method == self.pair_method, |b| b.primary())
                                .when(method != self.pair_method, |b| b.outline())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pair_method = method;
                                    this.controller.update(cx, |ctrl, _| ctrl.pairing_status = None);
                                    cx.notify();
                                }))
                        })))
                        .when(self.pair_method == PairMethod::Lan, |modal| {
                            modal.child(div().id("lan-hosts").flex().flex_col().gap(px(6.0))
                                .max_h(px(135.0)).overflow_y_scroll()
                                .text_size(px(12.0)).text_color(rgb(tokens::MUTED_FG))
                                .child(tr::discover_hint())
                                .when(self.lan_hosts.is_empty(), |list| {
                                    list.child(self.lan_error.clone().unwrap_or_else(||
                                        tr::discovering().into()))
                                })
                                .children(self.lan_hosts.iter().map(|(&id, host)| {
                                    let key = id.to_string();
                                    let label = format!("{}…{} · {}", &key[..10], &key[58..], host.name);
                                    Button::new(SharedString::from(id.to_string())).label(label).small()
                                        .disabled(in_progress)
                                        .when(self.lan_selection == Some(id), |b| b.primary())
                                        .when(self.lan_selection != Some(id), |b| b.outline())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.lan_selection = Some(id);
                                            this.submit_pairing(cx);
                                            cx.notify();
                                        }))
                                })))
                        })
                        .when(self.pair_method == PairMethod::Ticket, |modal| {
                            modal.child(Input::new(&self.pair_ticket_input).small())
                        })
                        .when(self.pair_method == PairMethod::Manual, |modal| {
                            modal.child(
                            div()
                                .flex()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(rgb(tokens::MUTED_FG))
                                                .child(tr::host_address()),
                                        )
                                        .child(Input::new(&self.pair_addr_input).small()),
                                )
                                .child(
                                    div()
                                        .w(px(96.0))
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(rgb(tokens::MUTED_FG))
                                                .child(tr::port()),
                                        )
                                        .child(Input::new(&self.pair_port_input).small()),
                                ),
                        )
                        })
                        .when(self.pair_method != PairMethod::Lan, |modal| modal.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(tokens::MUTED_FG))
                                        .child(tr::one_time_code()),
                                )
                                .child(Input::new(&self.pair_code_input).small()),
                        ))
                        .when(self.pair_method == PairMethod::Manual, |modal| {
                            modal.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(tokens::MUTED_FG))
                                        .child(tr::optional_fingerprint()),
                                )
                                .child(Input::new(&self.pair_fp_input).small()),
                        )
                        })
                        .when_some(status, |modal, res| {
                            let (bg, fg, text) = match res {
                                Ok(ok) => (tokens::SUCCESS_TAG_BG, tokens::SUCCESS_TAG_FG, ok),
                                Err(err) => (0xFEF2F2, tokens::DANGER_FG, err),
                            };
                            modal.child(
                                div()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(bg))
                                    .text_color(rgb(fg))
                                    .text_size(px(12.0))
                                    .child(text),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(8.0))
                                .pt(px(4.0))
                                .child(
                                    Button::new("btn-cancel-pair")
                                        .label(if in_progress { tr::cancel_request() } else { tr::close() })
                                        .outline()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.controller.update(cx, |ctrl, _| ctrl.cancel_pairing());
                                            this.pair_modal_open = false;
                                            cx.notify();
                                        })),
                                )
                                .when(self.pair_method != PairMethod::Lan, |buttons| buttons.child(
                                    Button::new("btn-submit-pair")
                                        .label(if in_progress { tr::pairing() } else { tr::pair() })
                                        .primary()
                                        .small()
                                        .disabled(in_progress)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_pairing(cx);
                                        })),
                                )),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_unpair_confirm_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (host_id, host_name) = self.confirm_unpair_host.clone()?;
        Some(
            div()
                .absolute()
                .inset_0()
                .bg(rgba(0x00000066))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .w(px(380.0))
                        .p(px(22.0))
                        .rounded(px(12.0))
                        .bg(rgb(tokens::BG))
                        .border_1()
                        .border_color(rgb(tokens::BORDER))
                        .shadow_xl()
                        .flex()
                        .flex_col()
                        .gap(px(14.0))
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(tr::confirm_unpair(&host_name)),
                        )
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(tr::unpair_warning()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(8.0))
                                .child(
                                    Button::new("btn-cancel-unpair")
                                        .label(tr::cancel())
                                        .outline()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_unpair_host = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("btn-confirm-unpair")
                                        .label(tr::do_unpair())
                                        .danger()
                                        .small()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_unpair_host = None;
                                            this.controller.update(cx, |ctrl, cx| {
                                                ctrl.remove_host(&host_id, cx);
                                                cx.notify();
                                            });
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for MainWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keep the selected device and any dialogs intact behind incoming control.
        if self.local_host.read(cx).covers_client() {
            return div().size_full().child(self.local_host.clone());
        }
        let content: AnyElement = match self.nav {
            SidebarNav::LocalHost => div().flex_1().min_w_0().h_full()
                .child(self.local_host.clone()).into_any_element(),
            SidebarNav::DeviceDetail => self.render_device_detail(window, cx).into_any_element(),
            SidebarNav::CaptureCard => self.render_capture_and_audio_view(cx).into_any_element(),
            SidebarNav::DeviceSettings => self.render_settings_view(cx).into_any_element(),
            SidebarNav::AppSettings => self.render_app_settings(cx).into_any_element(),
        };

        let content = if let Some(banner) = LocalHostPanel::render_banner(&self.local_host, cx) {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .child(banner)
                .child(div().flex_1().min_h_0().flex().child(content))
                .into_any_element()
        } else {
            content
        };

        div()
            .relative()
            .size_full()
            .bg(rgb(tokens::BG))
            .text_color(rgb(tokens::FG))
            .text_size(px(14.0))
            .flex()
            .overflow_hidden()
            .child(self.render_sidebar(cx))
            .child(content)
            .children(self.render_popovers(cx))
            .children(self.render_pair_modal(cx))
            .children(self.render_unpair_confirm_modal(cx))
    }
}

#[cfg(test)]
mod tests;
