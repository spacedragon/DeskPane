mod app_settings;
mod pairing;
mod presence;
mod unpair;
mod visit;

use unpair::UnpairDialog;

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
use crate::ui::controller::{AppController, NoticeLevel, transport_kind_for_host};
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenPopover {
    None,
    DeviceMore(String),
    Notifications,
}

pub struct MainWindowView {
    controller: Entity<AppController>,
    local_host: Entity<LocalHostPanel>,
    nav: SidebarNav,
    #[cfg(target_os = "linux")]
    access_title: bool,
    language_save: app_settings::LanguageSave,
    popover: OpenPopover,
    search_input: Entity<InputState>,
    search_query: String,
    mcp_agent_input: Entity<InputState>,

    pairing: pairing::Pairing,
    lan_hosts: std::collections::BTreeMap<deskpane_iroh::EndpointId, deskpane_iroh::LanHost>,
    lan_error: Option<String>,
    presence: presence::Presence,

    // Unpair confirmation modal (spec §13 secondary confirmation)
    unpair: Option<UnpairDialog>,

    // Remote app launcher modal (`+` tile) and right-click context menu
    app_launcher_host_id: Option<String>,
    app_launcher_search: Entity<InputState>,
    app_launcher_query: String,
    tile_context_menu: Option<super::remote_apps_panel::AppTileContextMenu>,
    tile_menu_focus: FocusHandle,

    // Power segment dropdown and its confirmation modal.
    power_menu_open: bool,
    power_menu_opened: Option<(String, PowerSegment)>,
    power_confirm: Option<PowerConfirm>,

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
    PowerShutdown,
    PowerSleep,
    PowerOn,
}

/// What the power segment offers for the selected Host. Online and Wake
/// open the menu; NoWakeInfo and UnknownCapability explain themselves
/// under the bar instead of showing a button that could do nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerSegment {
    Hidden,
    Online,
    Wake,
    NoWakeInfo,
    UnknownCapability,
}

/// Decides the power segment from presence, not from the desktop
/// session: exiting the desktop disconnects, but the Host is still
/// reachable and can be shut down or put to sleep. Wake is offered
/// only when the Host is confirmed unreachable (`NotFound`), never
/// while connecting or unknown.
fn power_segment_for(status: HostStatus, capable: Option<bool>, has_wake_interfaces: bool) -> PowerSegment {
    match status {
        HostStatus::Connected | HostStatus::Online => match capable {
            Some(true) => PowerSegment::Online,
            Some(false) => PowerSegment::Hidden,
            None => PowerSegment::UnknownCapability,
        },
        HostStatus::NotFound => {
            if has_wake_interfaces {
                PowerSegment::Wake
            } else {
                PowerSegment::NoWakeInfo
            }
        }
        HostStatus::Connecting | HostStatus::Checking | HostStatus::Unknown | HostStatus::Failed => {
            PowerSegment::Hidden
        }
    }
}

/// What the page of a device offers most prominently if there is no picture.
fn tcp_entries<V: 'static>(
    cx: &mut Context<V>,
    activate: fn(&mut V, DeviceAction, &mut Window, &mut Context<V>),
) -> Div {
    let entry = |id: &'static str, label: &'static str, icon, action| {
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
            .h(px(48.))
            .px(px(24.))
            .rounded(px(8.))
            .bg(rgb(0xFFFFFF))
            .text_color(rgb(tokens::FG))
            .text_size(px(16.))
            .font_weight(FontWeight::SEMIBOLD)
            .flex()
            .items_center()
            .gap(px(10.))
            .cursor_pointer()
            .shadow_md()
            .hover(|h| h.bg(rgb(0xF4F4F5)))
            .on_click(cx.listener(move |view, _, window, cx| activate(view, action, window, cx)))
            .child(Icon::new(icon).size(px(18.)))
            .child(label)
    };
    let terminal =
        entry("hero-terminal", tr::terminal(), LucideIcon::SquareTerminal, DeviceAction::Terminal);
    let files =
        entry("hero-files", tr::file_transfer(), LucideIcon::ArrowUpDown, DeviceAction::Files);
    let line = |text: &'static str| {
        div().max_w(px(560.)).px(px(18.)).text_center().text_color(rgb(0xD4D4D8)).child(text)
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(14.))
        .child(line(tr::tcp_only()).text_size(px(14.)))
        .child(div().flex().gap(px(12.)).child(terminal).child(files))
        .child(line(tr::tcp_only_picture()).text_size(px(13.)))
}

/// `picture` is false if there is nothing to watch.
fn device_actions<V: 'static>(
    picture: bool,
    power: PowerSegment,
    power_open: bool,
    window: &mut Window,
    cx: &mut Context<V>,
    activate: fn(&mut V, DeviceAction, &mut Window, &mut Context<V>),
    toggle_power: fn(&mut V, &mut Window, &mut Context<V>),
) -> Div {
    let first = if picture { DeviceAction::Watch } else { DeviceAction::Terminal };
    let power_button = |id: &'static str, window: &mut Window, cx: &mut Context<V>| {
        let focus = window
            .use_keyed_state(id, cx, |_, cx| cx.focus_handle().tab_stop(true))
            .read(cx)
            .clone();
        let menu_item = |action: DeviceAction, label: &'static str, icon| {
            let activate = activate;
            div()
                .id(SharedString::from(format!("power-menu-{action:?}")))
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(36.))
                .px(px(12.))
                .rounded(px(6.))
                .text_size(px(14.))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(tokens::PRIMARY_SOFT_BG)))
                .on_click(cx.listener(move |view, _, window, cx| activate(view, action, window, cx)))
                .child(Icon::new(icon).size(px(16.)))
                .child(label)
        };
        let dropdown = if power_open {
            let items: Vec<_> = match power {
                PowerSegment::Online => vec![
                    menu_item(DeviceAction::PowerShutdown, tr::power_shutdown(), LucideIcon::PowerOff),
                    menu_item(DeviceAction::PowerSleep, tr::power_sleep(), LucideIcon::Moon),
                ],
                PowerSegment::Wake => vec![menu_item(DeviceAction::PowerOn, tr::power_on(), LucideIcon::Power)],
                PowerSegment::Hidden | PowerSegment::NoWakeInfo | PowerSegment::UnknownCapability => Vec::new(),
            };
            Some(deferred(
                div()
                    .id("power-menu-dropdown")
                    .absolute()
                    .bottom(px(72.))
                    .right(px(0.))
                    .w(px(220.))
                    .p(px(6.))
                    .rounded(px(8.))
                    .bg(rgb(tokens::BG))
                    .border_1()
                    .border_color(rgb(tokens::BORDER))
                    .shadow_lg()
                    .occlude()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .children(items),
            ).with_priority(1))
        } else {
            None
        };
        div()
            .id(id)
            .group(id)
            .relative()
            .role(Role::Button)
            .aria_label(tr::power())
            .aria_description(tr::power_hint())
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
            .cursor_pointer()
            .hover(|s| s.bg(rgb(tokens::PRIMARY_SOFT_BG)).text_color(rgb(tokens::PRIMARY)))
            .active(|s| s.bg(rgb(tokens::PRIMARY_SOFT_BORDER)))
            .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
            .on_click(cx.listener(move |view, _, window, cx| toggle_power(view, window, cx)))
            .child(Icon::new(LucideIcon::Power).size(px(21.)))
            .child(tr::power())
            .child(Icon::new(LucideIcon::ChevronDown).size(px(14.)))
            .children(dropdown)
    };
    let power_el = power_button("qa-power", window, cx);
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
                    .on_click(cx.listener(move |view, _, window, cx| activate(view, action, window, cx)))
            })
            .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
            .when(action == Some(first), |b| {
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
                    .when(action == Some(first), |tip| tip.left(px(12.)))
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
    // Build the row first, so the `button` closure's borrow of `cx`
    // ends before the key handler below borrows it again.
    let row = div()
        .h(px(64.))
        .w_full()
        .border_t_1()
        .border_color(rgb(tokens::BORDER))
        .flex()
        .items_center()
        .when(picture, |row| {
            row.child(button(
                "qa-view-only",
                tr::view_only(),
                tr::view_only_hint(),
                LucideIcon::Eye,
                Some(DeviceAction::Watch),
            ))
            .child(divider())
        })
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
        .when(matches!(power, PowerSegment::Online | PowerSegment::Wake), |row| {
            row.child(divider()).child(power_el)
        })
        .child(divider())
        .child(button(
            "device-settings",
            tr::device_settings(),
            tr::settings_hint(),
            LucideIcon::Settings,
            Some(DeviceAction::Settings),
        ));
    row
}

/// Cover bounds for the frosted preview only. The Host-blurred field is a
/// fixed 16:10 color field, narrower than the card, so `Contain` left black
/// bars at the sides. Live pictures keep `Contain`; only this still fills
/// the card edge to edge.
fn frosted_preview_image_bounds(
    bounds: Bounds<Pixels>,
    image_size: Size<DevicePixels>,
) -> Bounds<Pixels> {
    ObjectFit::Cover.get_bounds(bounds, image_size)
}

/// Draws the frosted preview cropped to the card with rounded `corners` so
/// images never bleed past the card's rounded border radius.
pub(super) fn still_picture(
    image: std::sync::Arc<RenderImage>,
    corners: Corners<Pixels>,
) -> Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let target = frosted_preview_image_bounds(bounds, image.size(0));
            if let Err(error) =
                window.paint_image(bounds, target, corners, image, 0, false)
            {
                tracing::warn!(%error, "the frosted preview was not drawn");
            } else {
                static FIRST_DRAW: std::sync::Once = std::sync::Once::new();
                FIRST_DRAW.call_once(|| tracing::debug!("drew a blurred desktop preview"));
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

/// A power action awaiting the user's confirmation in the modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerChoice {
    Shutdown,
    Sleep,
    Wake,
}

struct PowerConfirm {
    host_id: String,
    /// Captured when the dialog opens, so it never names another device
    /// if the selection changes underneath it.
    host_name: String,
    choice: PowerChoice,
}

impl PowerChoice {
    fn label(&self) -> &'static str {
        match self {
            Self::Shutdown => tr::power_shutdown(),
            Self::Sleep => tr::power_sleep(),
            Self::Wake => tr::power_on(),
        }
    }
    fn consequence(&self) -> &'static str {
        match self {
            Self::Shutdown => tr::power_confirm_shutdown(),
            Self::Sleep => tr::power_confirm_sleep(),
            Self::Wake => tr::power_confirm_wake(),
        }
    }
    fn confirm_label(&self) -> &'static str {
        match self {
            Self::Shutdown => tr::power_shutdown(),
            Self::Sleep => tr::power_sleep(),
            Self::Wake => tr::power_on(),
        }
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
        let app_launcher_search =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr::remote_apps_launcher_search_placeholder()));
        let mcp_agent_input = cx.new(|cx| InputState::new(window, cx).placeholder(tr::mcp_agent_placeholder()));
        let pairing = pairing::Pairing::new(&controller, window, cx);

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
        let launcher_search_sub = cx.subscribe_in(
            &app_launcher_search,
            window,
            |this, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.app_launcher_query = state.read(cx).value().to_string();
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
            |this, _, event, window, cx| {
                let LocalHostEvent::Controlled(name) = event else {
                    this.navigate(SidebarNav::LocalHost, cx);
                    this.popover = OpenPopover::None;
                    cx.notify();
                    return;
                };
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
            #[cfg(target_os = "linux")]
            access_title: false,
            language_save: app_settings::LanguageSave::Idle,
            popover: OpenPopover::None,
            search_input,
            search_query: String::new(),
            mcp_agent_input,
            pairing,
            lan_hosts: Default::default(),
            lan_error: None,
            presence: presence::Presence::start(window, cx),
            unpair: None,
            app_launcher_host_id: None,
            app_launcher_search,
            app_launcher_query: String::new(),
            tile_context_menu: None,
            tile_menu_focus: cx.focus_handle(),
            power_menu_open: false,
            power_menu_opened: None,
            power_confirm: None,
            audio_volume_slider,
            _subscriptions: vec![
                ctrl_obs,
                search_sub,
                launcher_search_sub,
                vol_sub,
                focus_sub,
                visibility_sub,
                release_sub,
                host_obs,
                host_sub,
                updates_obs,
            ],
        }
    }

    fn open_app_launcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pairing.open || self.unpair.is_some() {
            return;
        }
        let Some(host_id) = self
            .controller
            .read(cx)
            .selected_host()
            .map(|h| h.host_id.clone())
        else {
            return;
        };
        self.popover = OpenPopover::None;
        self.power_menu_open = false;
        self.power_menu_opened = None;
        self.tile_context_menu = None;
        self.app_launcher_host_id = Some(host_id);
        self.app_launcher_query.clear();
        self.app_launcher_search.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn close_app_launcher(&mut self, cx: &mut Context<Self>) {
        if self.app_launcher_host_id.take().is_some() {
            cx.notify();
        }
    }

    fn open_tile_context_menu(
        &mut self,
        menu: super::remote_apps_panel::AppTileContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.popover = OpenPopover::None;
        self.power_menu_open = false;
        self.power_menu_opened = None;
        self.tile_context_menu = Some(menu);
        window.focus(&self.tile_menu_focus, cx);
        cx.notify();
    }

    fn close_tile_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.tile_context_menu.take().is_some() {
            cx.notify();
        }
    }

    fn power_segment_for_host(&self, host: &PairedHostRecord, ctrl: &AppController) -> PowerSegment {
        let status = self.host_status(&host.host_id, ctrl);
        // The just-negotiated capability is fresher; the
        // persisted one survives a client restart.
        let capable = ctrl
            .power_capable_by_host
            .get(&host.host_id)
            .copied()
            .or(host.power_capable);
        power_segment_for(status, capable, !host.wake_interfaces.is_empty())
    }

    pub(super) fn dismiss_remote_app_overlays_for_host(&mut self, host_id: &str) {
        if self.app_launcher_host_id.as_deref() == Some(host_id) {
            self.app_launcher_host_id = None;
        }
        if self
            .tile_context_menu
            .as_ref()
            .is_some_and(|menu| menu.host_id == host_id)
        {
            self.tile_context_menu = None;
        }
        if self
            .power_menu_opened
            .as_ref()
            .is_some_and(|(id, _)| id == host_id)
        {
            self.power_menu_open = false;
            self.power_menu_opened = None;
        }
        if self
            .power_confirm
            .as_ref()
            .is_some_and(|c| c.host_id == host_id)
        {
            self.power_confirm = None;
        }
    }

    fn reconcile_remote_app_overlays(&mut self, cx: &App) {
        let ctrl = self.controller.read(cx);
        let selected_host = ctrl.selected_host();
        let selected_id = selected_host.map(|h| h.host_id.as_str());
        let is_valid = |id: &str| {
            self.nav == SidebarNav::DeviceDetail
                && selected_id == Some(id)
                && ctrl.store_data.hosts.iter().any(|h| h.host_id == id)
                && self.host_status(id, ctrl) != HostStatus::NotFound
        };
        let keep_launcher = self.app_launcher_host_id.as_deref().is_some_and(&is_valid);
        let keep_menu = self
            .tile_context_menu
            .as_ref()
            .is_some_and(|menu| is_valid(&menu.host_id));
        let keep_power_menu = self.power_menu_open
            && self.nav == SidebarNav::DeviceDetail
            && self.power_menu_opened.as_ref().is_some_and(|(id, opened_seg)| {
                selected_host.is_some_and(|host| {
                    host.host_id == *id
                        && ctrl.store_data.hosts.iter().any(|h| h.host_id == *id)
                        && self.power_segment_for_host(host, ctrl) == *opened_seg
                        && matches!(*opened_seg, PowerSegment::Online | PowerSegment::Wake)
                })
            });
        let keep_power_confirm = self.power_confirm.as_ref().is_some_and(|confirm| {
            self.nav == SidebarNav::DeviceDetail
                && selected_id == Some(confirm.host_id.as_str())
                && ctrl.store_data.hosts.iter().any(|h| h.host_id == confirm.host_id)
                && (confirm.choice == PowerChoice::Wake
                    || self.host_status(&confirm.host_id, ctrl) != HostStatus::NotFound)
        });
        if !keep_launcher {
            self.app_launcher_host_id = None;
        }
        if !keep_menu {
            self.tile_context_menu = None;
        }
        if !keep_power_menu {
            self.power_menu_open = false;
            self.power_menu_opened = None;
        }
        if !keep_power_confirm {
            self.power_confirm = None;
        }
    }

    fn navigate(&mut self, next: SidebarNav, cx: &mut Context<Self>) {
        if self.nav == SidebarNav::LocalHost && next != SidebarNav::LocalHost {
            self.local_host.update(cx, |panel, _| panel.leave_access());
        }
        self.app_launcher_host_id = None;
        self.tile_context_menu = None;
        self.power_menu_open = false;
        self.power_menu_opened = None;
        self.power_confirm = None;
        self.nav = next;
    }

    pub fn show_settings(&mut self, cx: &mut Context<Self>) {
        self.navigate(SidebarNav::AppSettings, cx);
        self.popover = OpenPopover::None;
        cx.notify();
    }

    fn activate_device_action(&mut self, action: DeviceAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            DeviceAction::Terminal => {
                let id = self.controller.read(cx).selected_host_id.clone();
                if let Some(id) = id {
                    self.controller
                        .update(cx, |ctrl, cx| ctrl.open_terminal_window(Some(id), cx));
                } else {
                    self.open_pair_modal(window, cx);
                }
            }
            DeviceAction::Files => {
                let id = self.controller.read(cx).selected_host_id.clone();
                if let Some(id) = id {
                    self.controller
                        .update(cx, |ctrl, cx| ctrl.open_file_transfer_window(Some(id), cx));
                } else {
                    self.open_pair_modal(window, cx);
                }
            }
            DeviceAction::Settings => {
                self.navigate(SidebarNav::DeviceSettings, cx);
                self.popover = OpenPopover::None;
                cx.notify();
            }
            DeviceAction::Watch => self.controller.update(cx, |ctrl, cx| {
                ctrl.open_or_focus_session_window(ControlState::ViewOnly, cx);
            }),
            DeviceAction::PowerShutdown | DeviceAction::PowerSleep | DeviceAction::PowerOn => {
                self.power_menu_open = false;
                self.power_menu_opened = None;
                let choice = match action {
                    DeviceAction::PowerShutdown => PowerChoice::Shutdown,
                    DeviceAction::PowerSleep => PowerChoice::Sleep,
                    _ => PowerChoice::Wake,
                };
                if let Some(host) = self.controller.read(cx).selected_host().cloned() {
                    self.power_confirm = Some(PowerConfirm {
                        host_id: host.host_id,
                        host_name: host.host_name,
                        choice,
                    });
                }
                cx.notify();
            }
        }
    }

    fn toggle_power(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.power_menu_open {
            self.power_menu_open = false;
            self.power_menu_opened = None;
        } else {
            let ctrl = self.controller.read(cx);
            if let Some(host) = ctrl.selected_host() {
                let seg = self.power_segment_for_host(host, ctrl);
                if matches!(seg, PowerSegment::Online | PowerSegment::Wake) {
                    self.popover = OpenPopover::None;
                    self.app_launcher_host_id = None;
                    self.tile_context_menu = None;
                    self.power_menu_open = true;
                    self.power_menu_opened = Some((host.host_id.clone(), seg));
                }
            }
        }
        cx.notify();
    }

    fn toggle_popover(&mut self, target: OpenPopover, cx: &mut Context<Self>) {
        self.popover = if self.popover == target {
            OpenPopover::None
        } else {
            target
        };
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ctrl = self.controller.read(cx);
        let update_offered = ctrl.updates.read(cx).phase.offer().is_some();
        let query = self.search_query.trim().to_lowercase();
        let hosts: Vec<_> = ctrl
            .store_data
            .hosts
            .iter()
            .filter(|h| query.is_empty() || h.host_name.to_lowercase().contains(&query))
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
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_pair_modal(window, cx);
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
                        unpair::device_row(
                            &host.host_id,
                            unpair::device_label(host, &ctrl.store_data.hosts),
                            self.host_status(&host.host_id, ctrl),
                            selected_id == Some(host.host_id.as_str()),
                            cx,
                            Self::select_device,
                        )
                    }))
                    .children(ctrl.visits().map(|host| {
                        self.visit_row(host, selected_id == Some(host.host_id.as_str()), cx)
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
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_pair_modal(window, cx);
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
            .children(self.mcp_sidebar_banner(cx))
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
                            this.navigate(SidebarNav::LocalHost, cx);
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
        let no_picture = self.controller.read(cx).has_no_picture();
        let power_segment = {
            let ctrl = self.controller.read(cx);
            match ctrl.selected_host() {
                None => PowerSegment::Hidden,
                Some(host) => {
                    let status = self.host_status(&host.host_id, ctrl);
                    // The just-negotiated capability is fresher; the
                    // persisted one survives a client restart.
                    let capable = ctrl
                        .power_capable_by_host
                        .get(&host.host_id)
                        .copied()
                        .or(host.power_capable);
                    power_segment_for(status, capable, !host.wake_interfaces.is_empty())
                }
            }
        };
        let actions = device_actions(
            !no_picture,
            power_segment,
            self.power_menu_open,
            window,
            cx,
            Self::activate_device_action,
            Self::toggle_power,
        );
        let tcp_entries = no_picture.then(|| tcp_entries(cx, Self::activate_device_action));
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
            .map_or_else(|| tr::local_preview().to_string(), |h| {
                unpair::device_label(h, &ctrl.store_data.hosts)
            });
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
        } else if let Some(reason) = &last_error
            && !host_link.is_connected() && !host_link.is_connecting() {
            reason.clone()
        } else if network_selected
            && !(network_active && matches!(video_signal, VideoSignal::Signal { .. })) {
            format!("{display_label} · {source}")
        } else if let VideoSignal::Signal {
            width, height, fps, ..
        } = video_signal
        {
            format!("{source} · {width} × {height} · {fps:.0} Hz")
        } else {
            tr::waiting_signal(&source)
        };

        // Without a capture card this could only be a camera of this computer.
        let picture = ctrl.local_preview().filter(|_| !no_picture);
        // A local capture card shows its own picture.
        let preview = if picture.is_none() && (network_selected || no_picture
            || (active_video_dev.is_none()
                && !matches!(router.preference, crate::model::state::VideoSourcePreference::LocalDevice { .. })))
        {
            ctrl.home_preview()
        } else {
            None
        };
        let empty_hint = (network_selected && selected_host.is_some() && preview.is_none())
            .then(|| if ctrl.keeps_last_picture() { tr::no_preview_hint() } else { tr::standby_video_hint() });
        let paired_remote_app_host = selected_host.clone().filter(|host| {
            cfg!(target_os = "macos")
                && !no_picture
                && status != Some(HostStatus::NotFound)
                && ctrl
                    .store_data
                    .hosts
                    .iter()
                    .any(|paired| paired.host_id == host.host_id)
        });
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
        let awaiting_desktop = ctrl.awaiting_desktop;
        let hero_app_strip = paired_remote_app_host.as_ref().and_then(|host| {
            super::remote_apps_panel::render_hero_app_strip(
                host,
                &self.controller,
                cx,
                Self::open_app_launcher,
                Self::open_tile_context_menu,
            )
        });
        let hero_height = if hero_app_strip.is_some() {
            (height - px(370.)).clamp(px(264.), px(352.))
        } else {
            (height - px(398.)).clamp(px(220.), px(336.))
        };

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
                            .flex_shrink_0()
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
                    .when_some(selected_host.as_ref(), |row, host| {
                        row.child(unpair::device_more(&host.host_id, cx, Self::toggle_popover))
                    })
                    .child(div().flex_1())
                    .when(session_open, |row| row.child(
                        Button::new("btn-open-session-window")
                            .icon(Icon::new(LucideIcon::AppWindow).size(px(16.0)))
                            .label(if awaiting_desktop { tr::cancel_connection() } else { tr::return_session() })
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
                                    .h(hero_height)
                                    .rounded_t(px(11.))
                                    .w_full()
                                    .bg(rgb(tokens::VIDEO_SURFACE))
                                    .overflow_hidden()
                                    .when_some(picture, |box_el, frame| {
                                        box_el.child(
                                            video_surface(frame)
                                                .object_fit(ObjectFit::Contain)
                                                .size_full(),
                                        )
                                    })
                                    .when_some(preview, |el, (image, _)| {
                                        el.child(
                                            still_picture(
                                                image,
                                                Corners {
                                                    top_left: px(11.),
                                                    top_right: px(11.),
                                                    bottom_left: px(0.),
                                                    bottom_right: px(0.),
                                                },
                                            )
                                            .size_full(),
                                        )
                                    })
                                    // Scrim overlay for CTA and caption contrast
                                    .child(
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .rounded_t(px(11.)).bg(tokens::hero_scrim())
                                            .when(empty_hint.is_some(), |el| el.bg(rgb(0x203453))),
                                    )
                                    // Center CTA (shifted upward when app tiles occupy the bottom) + bottom app tiles
                                    .child(if let Some(entries) = tcp_entries {
                                        div().absolute().inset_0().child(entries)
                                    } else {
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_h_0()
                                                    .flex()
                                                    .flex_col()
                                                    .items_center()
                                                    .justify_center()
                                                    .gap(px(10.0))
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
                                                            .on_click(cx.listener(|this, _, window, cx| {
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
                                                                    this.open_pair_modal(window, cx);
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
                                                            .text_color(rgb(0xE4E4E7))
                                                            .px(px(18.)).max_w_full().child(video_spec_line),
                                                    ),
                                            )
                                            .children(hero_app_strip)
                                    }),
                            )
                            // Whole segments are clickable, including the padding.
                            .child(actions)
                            .when(matches!(power_segment, PowerSegment::NoWakeInfo | PowerSegment::UnknownCapability), |card| {
                                card.child(
                                    div()
                                        .px(px(18.))
                                        .pb(px(12.))
                                        .text_center()
                                        .text_size(px(13.))
                                        .text_color(rgb(tokens::MUTED_FG))
                                        .child(match power_segment {
                                            PowerSegment::UnknownCapability => tr::power_unknown(),
                                            _ => tr::power_no_wake_info(),
                                        }),
                                )
                            }),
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
                        .items_start()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(tr::last_failure(&err_msg)),
                        )
                        .child(
                            div()
                                .id("btn-dismiss-last-connect-err")
                                .flex_shrink_0()
                                .pt(px(2.0))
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
                                this.navigate(SidebarNav::DeviceSettings, cx);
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
                            let muted = !ctrl.profile(Surface::Settings).audio.muted;
                            ctrl.set_audio_muted(muted, Surface::Settings);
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

    fn host_software_card(&self, id: &str, cx: &Context<Self>) -> Div {
        use deskpane_protocol::HostUpdate;
        let (version, message, action) = self.controller.read(cx).host_software(id);
        let mut heading = section_title(LucideIcon::Monitor, tr::host_update_title());
        if let Some(action) = action {
            let host_id = id.to_owned();
            let controller = self.controller.clone();
            let install = action == HostUpdate::Install;
            let button = Button::new("update-host")
                .label(if install { tr::host_update_now() } else { tr::check_for_updates() })
                .small()
                .when(!install, |button| button.outline())
                .on_click(move |_, _, cx| controller.update(cx, |ctrl, cx| {
                    ctrl.request_host_update(&host_id, action, cx);
                }));
            heading = heading.child(div().flex_1()).child(button);
        }
        settings_card()
            .child(heading)
            .when_some(version, |card, version| card.child(div().text_size(px(13.)).child(version)))
            .when_some(message, |card, message| card.child(setting_hint(message)))
            .when(action == Some(HostUpdate::Install), |card| card.child(setting_hint(tr::host_update_interrupts())))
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
                                this.navigate(SidebarNav::DeviceDetail, cx);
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
                    .when_some(ctrl.selected_host(), |column, host| {
                        column.child(self.host_software_card(&host.host_id, cx))
                    })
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
                                            if let Some(problem) = preferences::clipboard_problem(ctrl, host) {
                                                problem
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
                                .when(ctrl.clipboard_off_unsaved(&host.host_id), |card| {
                                    card.child(setting_hint(tr::clipboard_off_unsaved()))
                                })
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
                                                this.navigate(SidebarNav::CaptureCard, cx);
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
                                .when(cfg!(target_os = "macos"), |card| {
                                    card.child(
                                        div()
                                            .pt(px(10.))
                                            .border_t_1()
                                            .border_color(rgb(tokens::BORDER_SUBTLE))
                                            .child(preferences::vsync_row(
                                                &self.controller,
                                                Surface::Settings,
                                                cx,
                                            )),
                                    )
                                })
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
                            .children(ctrl.selected_host().and_then(|host| {
                                preferences::gamepad_row(&self.controller, host, Surface::Settings, cx)
                            }).map(|row| {
                                row.py(px(12.0))
                                    .border_t_1()
                                    .border_color(rgb(tokens::BORDER_SUBTLE))
                            }))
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
        match &self.popover {
            OpenPopover::None => None,
            OpenPopover::DeviceMore(id) => {
                let host = ctrl.selected_host().filter(|h| &h.host_id == id)?;
                Some(unpair::device_menu(
                    host,
                    cx,
                    |this, address, label, cx| {
                        let copied = NativeBridge::local_clipboard_write_string(address);
                        this.popover = OpenPopover::None;
                        this.controller.update(cx, |c, cx| {
                            if copied {
                                c.push_notice(NoticeLevel::Info, tr::copy_success(label));
                            } else {
                                c.push_notice(NoticeLevel::Warning, tr::copy_failed().into());
                            }
                            cx.notify();
                        });
                        cx.notify();
                    },
                    Self::request_unpair,
                ).into_any_element())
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

    fn select_device(&mut self, host_id: String, cx: &mut Context<Self>) {
        self.navigate(SidebarNav::DeviceDetail, cx);
        self.popover = OpenPopover::None;
        self.app_launcher_host_id = None;
        self.tile_context_menu = None;
        self.power_menu_open = false;
        self.power_menu_opened = None;
        self.power_confirm = None;
        self.controller.update(cx, |ctrl, cx| {
            ctrl.select_host(host_id);
            cx.notify();
        });
        cx.notify();
    }

    fn request_unpair(&mut self, host_id: String, cx: &mut Context<Self>) {
        if self.pairing.open || self.unpair.is_some() {
            return;
        }
        self.popover = OpenPopover::None;
        self.app_launcher_host_id = None;
        self.tile_context_menu = None;
        self.power_menu_open = false;
        self.power_menu_opened = None;
        self.power_confirm = None;
        self.unpair = UnpairDialog::new(host_id, &self.controller.read(cx).store_data.hosts);
        cx.notify();
    }

    fn render_tile_context_menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.tile_context_menu.as_ref()?;
        Some(super::remote_apps_panel::render_tile_context_menu(
            menu,
            &self.tile_menu_focus,
            window,
            &self.controller,
            cx,
            Self::close_tile_context_menu,
        ))
    }

    fn render_app_launcher_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let expected_host = self.app_launcher_host_id.as_deref()?;
        let host = self
            .controller
            .read(cx)
            .selected_host()
            .filter(|h| h.host_id == expected_host)
            .cloned()?;
        Some(super::remote_apps_panel::render_app_launcher_modal(
            &host,
            &self.controller,
            &self.app_launcher_search,
            &self.app_launcher_query,
            cx,
            Self::close_app_launcher,
        ))
    }

    fn render_unpair_confirm_modal(&self, cx: &Context<Self>) -> Option<Div> {
        let dialog = self.unpair.as_ref()?;
        Some(dialog.render(
            self.host_status(dialog.host_id(), self.controller.read(cx)),
            cx,
            |view, cx| {
                view.unpair = None;
                cx.notify();
            },
            |view, target, cx| {
                let current = target.matches(&view.controller.read(cx).store_data.hosts);
                if UnpairDialog::confirm(&mut view.unpair, target, current) {
                    view.controller.update(cx, |ctrl, cx| ctrl.remove_host(&target.host_id, cx));
                }
                cx.notify();
            },
        ))
    }

    fn render_power_confirm_modal(&self, cx: &mut Context<Self>) -> Option<Div> {
        let confirm = self.power_confirm.as_ref()?;
        let title = tr::power_confirm_title(confirm.choice.label(), confirm.host_name.clone());
        let choice = confirm.choice;
        let host_id = confirm.host_id.clone();
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .bg(rgba(0x00000066))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id("power-confirm-dialog")
                        .role(Role::AlertDialog)
                        .aria_label(title.clone())
                        .w(px(380.))
                        .p(px(22.))
                        .rounded(px(12.))
                        .bg(rgb(tokens::BG))
                        .border_1()
                        .border_color(rgb(tokens::BORDER))
                        .shadow_xl()
                        .flex()
                        .flex_col()
                        .gap(px(14.))
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(choice.consequence()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(8.))
                                .child(
                                    Button::new("btn-cancel-power")
                                        .label(tr::power_cancel())
                                        .outline()
                                        .small()
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.power_confirm = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("btn-confirm-power")
                                        .label(choice.confirm_label())
                                        .danger()
                                        .small()
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            view.power_confirm = None;
                                            view.controller.update(cx, |ctrl, cx| {
                                                match choice {
                                                    PowerChoice::Shutdown => ctrl.request_power(
                                                        host_id.clone(),
                                                        deskpane_protocol::PowerAction::Shutdown,
                                                        cx,
                                                    ),
                                                    PowerChoice::Sleep => ctrl.request_power(
                                                        host_id.clone(),
                                                        deskpane_protocol::PowerAction::Sleep,
                                                        cx,
                                                    ),
                                                    PowerChoice::Wake => {
                                                        ctrl.request_wake(host_id.clone(), cx)
                                                    }
                                                }
                                            });
                                            cx.notify();
                                        })),
                                ),
                        ),
                ),
        )
    }

    fn unpaired(
        &mut self,
        _: &Entity<AppController>,
        event: &crate::ui::controller::Unpaired,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_remote_app_overlays_for_host(&event.host_id);
        UnpairDialog::finish(&mut self.unpair, &event.host_id, event.saved);
        if let Some(dialog) = &mut self.unpair {
            dialog.refresh(&self.controller.read(cx).store_data.hosts);
        }
        cx.notify();
    }
}

impl Render for MainWindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.reconcile_remote_app_overlays(cx);
        #[cfg(target_os = "linux")]
        if self.access_title != (self.nav == SidebarNav::LocalHost) {
            self.access_title = !self.access_title;
            let title = if self.access_title { format!("DeskPane · {}", tr::remote_access()) } else { "DeskPane".into() };
            window.set_window_title(&title);
        }
        // Keep the selected device and any dialogs intact behind incoming control.
        if self.local_host.read(cx).covers_client() {
            return div().size_full().child(self.local_host.clone());
        }
        let content: AnyElement = match self.nav {
            SidebarNav::LocalHost => div().flex_1().min_w_0().h_full()
                .child(self.local_host.clone()).into_any_element(),
            _ if self.visit_selected(cx) => self.render_visit(cx).unwrap_or_else(div).into_any_element(),
            SidebarNav::DeviceDetail => self.render_device_detail(window, cx).into_any_element(),
            SidebarNav::CaptureCard => self.render_capture_and_audio_view(cx).into_any_element(),
            SidebarNav::DeviceSettings => self.render_settings_view(cx).into_any_element(),
            SidebarNav::AppSettings => self.render_app_settings(cx).into_any_element(),
        };

        let notice = self.controller.read(cx).main_notice;
        let banner = LocalHostPanel::render_banner(&self.local_host, cx);
        let content = if banner.is_some() || notice.is_some() {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .when_some(notice, |col, text| col.child(
                    div().flex().items_center().justify_between()
                        .px(px(14.)).py(px(8.))
                        .bg(rgb(tokens::WARNING_BG)).text_color(rgb(tokens::WARNING_FG))
                        .child(text)
                        .child(Button::new("dismiss-main-notice").small().ghost()
                            .label(tr::close()).on_click(cx.listener(|this, _, _, cx| {
                                this.controller.update(cx, |ctrl, cx| {
                                    ctrl.main_notice = None;
                                    cx.notify();
                                });
                            })))
                ))
                .children(banner)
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
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key.as_str() == "escape" {
                    let closed = if this.power_confirm.take().is_some() {
                        true
                    } else if this.tile_context_menu.take().is_some() {
                        true
                    } else if this.app_launcher_host_id.take().is_some() {
                        true
                    } else if this.power_menu_open {
                        this.power_menu_open = false;
                        this.power_menu_opened = None;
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
            .child(self.render_sidebar(cx))
            .child(content)
            .when(self.power_menu_open, |root| {
                // Full-window dismiss backdrop ABOVE content (including hero app tiles
                // and action buttons) and BELOW the deferred power dropdown (priority 1),
                // so clicking outside the power menu ONLY closes it and never clicks
                // through to app tiles or buttons underneath.
                root.child(
                    div()
                        .id("power-menu-dismiss")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.power_menu_open = false;
                                this.power_menu_opened = None;
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.power_menu_open = false;
                                this.power_menu_opened = None;
                                cx.notify();
                            }),
                        ),
                )
            })
            .children(self.render_popovers(cx))
            .children(self.render_tile_context_menu(window, cx))
            .children(self.render_app_launcher_modal(cx))
            .children(self.render_pair_modal(cx))
            .children(self.render_guest_question(cx))
            .children(self.render_unpair_confirm_modal(cx))
            .children(self.render_power_confirm_modal(cx))
    }
}

#[cfg(test)]
mod tests;
