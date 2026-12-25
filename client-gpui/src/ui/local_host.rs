//! The Host side of the main window: this computer's own page, the page shown
//! while someone controls it, and the notice kept visible on the client side.
//!
//! One entity holds the state, so the rest of the client needs only a few
//! hooks in `main_window.rs` and knows nothing about pipes or services.

#[cfg(windows)]
use deskpane_host::gamepad_driver::{self, Driver};
use deskpane_i18n as tr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use deskpane_host::display_driver::{Detection, Outcome, PINNED, fetch::Step};
use parking_lot::Mutex;

use deskpane_host::local::{
    DesktopSharing, Device, DisconnectTarget, Request, SharingFailure, SharingUnavailable, Snapshot,
    Unidentified,
};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    switch::Switch,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

#[cfg(not(target_os = "linux"))]
use crate::bridge::NativeBridge;
use crate::model::display_driver::{self, Helper, Job};
use crate::model::local_host::{HostOwner, Incoming, RoleRouter, waiting};
use crate::platform::local_host::{LocalHostControl, ServiceTask, Status};
use crate::ui::theme::{format_duration_hms, status_dot, tokens};

const POLL: Duration = Duration::from_millis(500);

/// The system already tells the local user: Windows through the notice of the
/// active tray, Linux through the indicator of its desktop portal. The banner
/// stays, but no page or focus changes under their hands.
const QUIET: bool = cfg!(any(windows, target_os = "linux"));

/// Work that leaves the UI thread. UAC prompts can keep it waiting.
#[derive(Clone)]
enum Action {
    Request(fn(String) -> Request, String),
    Disconnect(DisconnectTarget),
    Service(ServiceTask),
    StartApplication,
    StopApplication,
    /// Run on their own, see `LocalHostPanel::install_driver`.
    InstallDisplayDriver,
    ReuseDisplayDriver,
    RepairDisplayDriver,
}

impl Action {
    fn plain(request: fn(String) -> Request) -> Self {
        Self::Request(request, String::new())
    }

    fn run(self, control: &LocalHostControl) -> std::io::Result<()> {
        match self {
            Self::Request(make, id) => control.request(make(id)),
            Self::Disconnect(target) => control.disconnect(target),
            Self::Service(task) => control.service(task),
            Self::StartApplication => control.turn_on(),
            Self::StopApplication => control.turn_off(),
            Self::InstallDisplayDriver | Self::ReuseDisplayDriver | Self::RepairDisplayDriver => Ok(()),
        }
    }
}

struct Confirm {
    title: String,
    detail: SharedString,
    button: &'static str,
    danger: bool,
    action: Action,
}

pub enum LocalHostEvent {
    /// A visitor just took control of this computer.
    Controlled(String),
    /// Remote access was on but could not be turned on again.
    NotRestored(String),
}

pub struct LocalHostPanel {
    control: Arc<LocalHostControl>,
    status: Status,
    router: RoleRouter,
    busy: bool,
    error: Option<String>,
    confirm: Option<Confirm>,
    #[cfg(windows)]
    gamepad_driver: Driver,
    #[cfg(windows)]
    installing_gamepad: bool,
    driver: Option<Detection>,
    /// Whether this computer may get the driver at all, see
    /// `platform_support`.
    driver_support: Result<(), Outcome>,
    driver_job: Arc<Mutex<Job>>,
    driver_cancel: Arc<AtomicBool>,
    _poll: Task<()>,
}

impl EventEmitter<LocalHostEvent> for LocalHostPanel {}

impl LocalHostPanel {
    /// `updated` is the first start after an update.
    pub fn new(control: Arc<LocalHostControl>, updated: bool, cx: &mut Context<Self>) -> Self {
        let poll = {
            let control = control.clone();
            cx.spawn(async move |this, cx| {
                let mut round = 0u32;
                loop {
                    // The driver changes rarely and enumerating it costs more.
                    let driver = round.is_multiple_of(20);
                    round = round.wrapping_add(1);
                    let control = control.clone();
                    let (status, detection) = cx
                        .background_spawn(async move {
                            (
                                control.status(),
                                driver.then(|| (
                                    control.display_driver(),
                                    control.display_driver_support(),
                                    #[cfg(windows)]
                                    gamepad_driver::detect(),
                                )),
                            )
                        })
                        .await;
                    // Unsupported platforms start with an empty panel. Avoid waking
                    // and redrawing the Mac client for a Host that cannot run here.
                    if matches!(status.owner, HostOwner::Unsupported) {
                        return;
                    }
                    let applied = this.update(cx, |this, cx| {
                        if let Some(drivers) = detection {
                            this.driver = drivers.0;
                            this.driver_support = drivers.1;
                            #[cfg(windows)]
                            if !this.installing_gamepad {
                                this.gamepad_driver = this.gamepad_driver.refreshed(drivers.2);
                            }
                        }
                        this.apply(status, cx)
                    });
                    if applied.is_err() {
                        return;
                    }
                    cx.background_executor().timer(POLL).await;
                }
            })
        };
        let restoring = control.remembered();
        if restoring {
            let control = control.clone();
            cx.spawn(async move |this, cx| {
                let result = cx.background_spawn(async move { control.restore(updated) }).await;
                let _ = this.update(cx, |this, cx| {
                    this.busy = false;
                    this.error = result.err().map(|e| e.to_string());
                    if let Some(error) = &this.error {
                        cx.emit(LocalHostEvent::NotRestored(error.clone()));
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        Self {
            control,
            status: Status {
                owner: HostOwner::Unsupported,
                snapshot: None,
                upgrade: false,
                earlier: None,
            },
            router: RoleRouter::default(),
            busy: restoring,
            error: None,
            confirm: None,
            #[cfg(windows)]
            gamepad_driver: Driver::Unknown,
            #[cfg(windows)]
            installing_gamepad: false,
            driver: None,
            driver_support: Ok(()),
            driver_job: Arc::default(),
            driver_cancel: Arc::default(),
            _poll: poll,
        }
    }

    fn apply(&mut self, status: Status, cx: &mut Context<Self>) {
        // A Host that was stopped on purpose ends its sessions at once.
        // Only a running one can be late with an answer.
        let running = matches!(
            status.owner,
            HostOwner::Service(true) | HostOwner::Application(true)
        );
        let took_control = if running {
            if QUIET {
                self.router.observe_quietly(status.snapshot.as_ref())
            } else {
                self.router.observe(status.snapshot.as_ref())
            }
        } else {
            self.router = RoleRouter::default();
            false
        };
        if took_control && !QUIET {
            let name = status.snapshot.as_ref().and_then(|s| s.controller.clone());
            cx.emit(LocalHostEvent::Controlled(name.unwrap_or_default()));
        }
        if status.snapshot.is_some() || !running || self.router.incoming() == Incoming::Idle {
            self.status = status;
        }
        cx.notify();
    }

    pub fn supported(&self) -> bool {
        self.status.owner != HostOwner::Unsupported
    }

    /// This computer announces itself on the LAN as well.
    pub fn endpoint_id(&self) -> Option<&str> {
        let iroh = self.status.snapshot.as_ref()?.iroh.as_ref()?;
        Some(&iroh.endpoint_id)
    }

    pub fn incoming(&self) -> Incoming {
        self.router.incoming()
    }

    #[cfg(windows)]
    pub fn service_tray(&self) -> bool {
        matches!(self.status.owner, HostOwner::Service(_))
    }

    /// The icon belongs to whoever answers visitors. With the service
    /// installed that is the service's own tray process.
    #[cfg(windows)]
    pub fn tray(&self) -> crate::platform::tray::TrayState {
        use crate::platform::tray::{IconLook, TrayState};
        let snapshot = self.status.snapshot.as_ref();
        let incoming = self.incoming();
        let enabled = snapshot.is_some_and(|s| s.enabled);
        let name = snapshot
            .and_then(|s| s.controller.as_deref())
            .unwrap_or_default();
        TrayState {
            visible: self.status.owner == HostOwner::Application(true)
                && !crate::ui::chrome::hidden(),
            look: IconLook {
                enabled,
                active: incoming != Incoming::Idle,
                warning: snapshot.is_some_and(|s| s.pending.is_some()),
            },
            tip: match incoming {
                Incoming::Controlled => tr::tip_controlled(&name),
                Incoming::Viewing => tr::tip_viewed(&name),
                Incoming::Terminals => tr::tip_terminals().into(),
                Incoming::Idle if enabled => tr::tip_waiting().into(),
                Incoming::Idle => tr::tip_paused().into(),
            },
            disconnect: snapshot.and_then(Snapshot::disconnect_target),
            notice: snapshot.and_then(Snapshot::control_notice),
        }
    }

    /// On Linux the application owns its own StatusNotifierItem icon whenever a
    /// desktop tray watcher is available, reflecting the foreground Host state.
    #[cfg(target_os = "linux")]
    pub fn tray(&self) -> crate::platform::tray::TrayState {
        use crate::platform::tray::{IconLook, MenuLabels, TrayState};
        let host_running = self.status.owner == HostOwner::Application(true);
        let snapshot = host_running.then_some(self.status.snapshot.as_ref()).flatten();
        let incoming = if host_running {
            self.incoming()
        } else {
            Incoming::Idle
        };
        let enabled = !host_running || snapshot.is_some_and(|s| s.enabled);
        let name = snapshot
            .and_then(|s| s.controller.as_deref())
            .unwrap_or_default();
        TrayState {
            look: IconLook {
                enabled,
                active: incoming != Incoming::Idle,
                warning: snapshot.is_some_and(|s| s.pending.is_some()),
            },
            tip: if !host_running {
                tr::tip_idle().into()
            } else {
                match incoming {
                    Incoming::Controlled => tr::tip_controlled(name),
                    Incoming::Viewing => tr::tip_viewed(name),
                    Incoming::Terminals => tr::tip_terminals().into(),
                    Incoming::Idle if enabled => tr::tip_waiting().into(),
                    Incoming::Idle => tr::tip_paused().into(),
                }
            },
            disconnect: snapshot.and_then(Snapshot::disconnect_target),
            labels: MenuLabels::current(),
        }
    }

    /// The page for a controlled computer covers the client.
    pub fn covers_client(&self) -> bool {
        self.router.shows_host()
    }

    pub fn show_visitor(&mut self, cx: &mut Context<Self>) {
        self.router.reopen();
        cx.notify();
    }

    pub fn back_to_client(&mut self, cx: &mut Context<Self>) {
        self.router.dismiss();
        cx.notify();
    }

    fn snapshot(&self) -> Snapshot {
        self.status.snapshot.clone().unwrap_or_default()
    }

    // Capture what the user sees at render time. A refresh must never turn a
    // desktop button into a general disconnect, even on an older service.
    fn disconnect_action(snapshot: &Snapshot) -> Option<Action> {
        if cfg!(any(windows, target_os = "linux")) {
            snapshot.disconnect_target().map(Action::Disconnect)
        } else {
            Some(Action::plain(|_| Request::Disconnect {}))
        }
    }

    /// GPUI keeps a press by element ID and then runs the handler of the latest
    /// frame. An ID per visit drops a press that began on another visit.
    fn disconnect_button(id: &'static str, action: &Option<Action>) -> Button {
        let visit = match action {
            Some(Action::Disconnect(DisconnectTarget::Desktop(visit))) => visit.as_str(),
            _ => "",
        };
        Button::new(SharedString::from(format!("{id}:{visit}"))).disabled(action.is_none())
    }

    fn run(&mut self, action: Action, cx: &mut Context<Self>) {
        // Ending a session must work even while a UAC prompt is open.
        let urgent = matches!(&action, Action::Disconnect(_))
            || matches!(&action, Action::Request(make, id)
            if matches!(make(id.clone()), Request::Disconnect {} | Request::Pause {} | Request::Deny { .. }));
        if self.busy && !urgent {
            return;
        }
        self.busy |= !urgent;
        self.error = None;
        let control = self.control.clone();
        cx.spawn(async move |this, cx| {
            let status = cx.background_spawn({
                async move {
                    let result = action.run(&control);
                    (result, control.status())
                }
            });
            let (result, status) = status.await;
            let _ = this.update(cx, |this, cx| {
                if !urgent {
                    this.busy = false;
                }
                // The user closing the UAC prompt is an answer, not an error.
                const CANCELLED: i32 = 1223;
                this.error = result
                    .err()
                    .filter(|e| e.raw_os_error() != Some(CANCELLED))
                    .map(|e| e.to_string());
                this.apply(status, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn ask(&mut self, confirm: Confirm, cx: &mut Context<Self>) {
        self.confirm = Some(confirm);
        cx.notify();
    }

    fn button(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        cx: &mut Context<Self>,
        click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> Button {
        Button::new(id)
            .label(label)
            .outline()
            .small()
            .on_click(cx.listener(move |this, _, _, cx| click(this, cx)))
    }

    fn copy_button(&self, id: &'static str, label: &'static str, text: String) -> Button {
        Button::new(id)
            .label(label)
            .outline()
            .small()
            .on_click(move |_, _, _cx| {
                #[cfg(target_os = "linux")]
                _cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                #[cfg(not(target_os = "linux"))]
                NativeBridge::local_clipboard_write_string(&text);
            })
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.snapshot();
        let (tag, color) = match self.status.owner {
            HostOwner::Unsupported => (tr::unsupported_here(), tokens::MUTED_FG),
            HostOwner::Service(false) => (tr::service_stopped(), tokens::WARNING),
            HostOwner::Application(false) => (tr::turned_off(), tokens::MUTED_FG),
            _ if self.status.snapshot.is_none() => (tr::connecting_dots(), tokens::WARNING),
            _ if !s.enabled => (tr::paused(), tokens::WARNING),
            HostOwner::Service(true) => (tr::service_running(), tokens::SUCCESS),
            HostOwner::Application(true) => (tr::running_with_app(), tokens::SUCCESS),
        };
        let detail = match self.status.owner {
            HostOwner::Unsupported => tr::unsupported_detail(),
            HostOwner::Service(_) => {
                tr::service_detail()
            }
            #[cfg(target_os = "linux")]
            HostOwner::Application(_) => tr::linux_host_detail(),
            #[cfg(not(target_os = "linux"))]
            HostOwner::Application(_) => {
                tr::foreground_detail()
            }
        };
        let running = self.status.snapshot.is_some();
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(tokens::BG))
            .child(
                div()
                    .px(px(32.0))
                    .py(px(16.0))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .text_size(px(18.0))
                                            .font_weight(FontWeight::BOLD)
                                            .child(tr::remote_access()),
                                    )
                                    .child(status_dot(color, 8.0))
                                    .child(div().text_size(px(13.0)).child(tag)),
                            )
                            .child(muted(detail)),
                    )
                    .child(self.render_main_switch(&s, running, cx)),
            )
            .children(self.error.clone().map(|text| {
                div()
                    .mx(px(32.0))
                    .mt(px(16.0))
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(tokens::DANGER_BORDER))
                    .text_color(rgb(tokens::DANGER_FG))
                    .text_size(px(13.0))
                    .child(text)
            }))
            .child(
                div()
                    .id("local-host-page")
                    .w_full()
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(32.0))
                    .py(px(24.0))
                    .flex()
                    .flex_col()
                    .gap(px(20.0))
                    .children(self.render_request(&s, cx))
                    .when(running, |page| {
                        page.children(s.desktop_sharing.map(|sharing| self.render_sharing(&s, sharing, cx)))
                            .child(self.render_pairing(&s, cx))
                            .child(self.render_devices(&s, cx))
                    })
                    .children(self.render_gamepad_driver(cx))
                    .child(self.render_owner(cx))
                    .children(self.render_driver(cx)),
            )
    }

    fn render_main_switch(
        &self,
        s: &Snapshot,
        running: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let on = running && s.enabled;
        let usable = running || self.status.owner == HostOwner::Application(false);
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .flex_shrink_0()
            .child(tr::allow_remote_control())
            .child(
                Switch::new("local-host-enabled")
                    .checked(on)
                    .disabled(self.busy || !usable)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        match (this.status.owner, *checked) {
                            (HostOwner::Application(false), true) => {
                                this.run(Action::StartApplication, cx)
                            }
                            (_, true) => this.run(Action::plain(|_| Request::Resume {}), cx),
                            (_, false) => this.ask(
                                Confirm {
                                    title: tr::pause_question().into(),
                                    detail: tr::pause_detail().into(),
                                    button: tr::disconnect_and_pause(),
                                    danger: true,
                                    action: Action::plain(|_| Request::Pause {}),
                                },
                                cx,
                            ),
                        }
                    })),
            )
    }

    /// A pairing request is the one thing that needs an answer, so it comes first.
    fn render_request(&self, s: &Snapshot, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (id, name) = s.pending.clone()?;
        let deny = id.clone();
        let by_service = matches!(self.status.owner, HostOwner::Service(_));
        Some(
            div()
                .p(px(16.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(rgb(tokens::WARNING_BORDER))
                .bg(rgb(tokens::WARNING_BG))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(16.0))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(tokens::WARNING_FG))
                                .child(tr::wants_to_pair(&name)),
                        )
                        .children(s.comparison.clone().map(|code| {
                            div()
                                .text_size(px(13.0))
                                .child(tr::compare_code(&code))
                        }))
                        .children(
                            s.peer_key
                                .clone()
                                .map(|key| muted(tr::device_key(&key))),
                        )
                        .child(muted(tr::cancels_in(s.approval_seconds))),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .flex_shrink_0()
                        .child(self.button("local-deny", tr::deny(), cx, move |this, cx| {
                            this.run(Action::Request(|id| Request::Deny { id }, deny.clone()), cx)
                        }))
                        .child(
                            Button::new("local-approve")
                                .label(if by_service {
                                    tr::review_and_approve()
                                } else {
                                    tr::allow_pairing()
                                })
                                .primary()
                                .small()
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.run(
                                        Action::Request(|id| Request::Approve { id }, id.clone()),
                                        cx,
                                    )
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_pairing(&self, s: &Snapshot, cx: &mut Context<Self>) -> impl IntoElement {
        let lines = [
            s.code.clone(),
            s.addresses.lan.clone(),
            s.addresses.ticket.clone(),
            Some(format!("SHA256 {}", s.fingerprint)),
        ];
        let everything = lines.into_iter().flatten().collect::<Vec<_>>().join("\r\n");
        let generate = if s.code.is_some() {
            tr::generate_again()
        } else {
            tr::generate_code()
        };
        card(tr::pair_new_device())
            .child(match &s.code {
                Some(code) => div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(16.0))
                    .h(px(64.0))
                    .rounded(px(8.0))
                    .bg(rgb(tokens::BORDER_SUBTLE))
                    .child(
                        div()
                            .text_size(px(30.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(code.clone()),
                    )
                    .child(muted(tr::expires_in(s.seconds / 60, s.seconds % 60))),
                None => muted(tr::pair_hint()),
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(
                        self.button("local-generate", generate, cx, |this, cx| {
                            this.run(Action::plain(|_| Request::Generate {}), cx)
                        })
                        .disabled(!s.enabled || self.busy),
                    )
                    .when(s.code.is_some(), |row| {
                        row.child(self.copy_button("local-copy", tr::copy_pairing_info(), everything))
                    })
                    .children(
                        s.addresses
                            .ticket
                            .clone()
                            .map(|t| self.copy_button("local-copy-ticket", tr::copy_ticket(), t)),
                    ),
            )
            .children(s.addresses.lan.clone().map(|lan| row(tr::lan_address(), lan)))
            .child(row(tr::computer_name(), s.host.clone()))
            .child(row(
                tr::certificate_fingerprint(),
                crate::model::store::format_fingerprint_short(&s.fingerprint),
            ))
    }

    fn render_devices(&self, s: &Snapshot, cx: &mut Context<Self>) -> impl IntoElement {
        let clipboard = s.clipboard_allowed;
        card(tr::permissions_and_devices())
            .when(!cfg!(target_os = "linux"), |card| card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(tr::allow_clipboard())
                            .child(muted(tr::clipboard_hint())),
                    )
                    .child(Switch::new("local-clipboard").checked(clipboard).on_change(
                        cx.listener(|this, checked: &bool, _, cx| {
                            let request: fn(String) -> Request = if *checked {
                                |_| Request::SetClipboard { allowed: true }
                            } else {
                                |_| Request::SetClipboard { allowed: false }
                            };
                            this.run(Action::plain(request), cx)
                        }),
                    )),
            ))
            .when(s.devices.is_empty(), |card| {
                card.child(muted(tr::no_paired_devices()))
            })
            .children(self.status.earlier.as_ref().map(|earlier| {
                muted(tr::earlier_pairings(earlier.names(), earlier.dir.display()))
            }))
            .children(
                s.devices
                    .iter()
                    .enumerate()
                    .map(|(index, device)| {
                        self.render_device(index, device, s, cx)
                    }),
            )
    }

    fn render_sharing(&self, s: &Snapshot, sharing: DesktopSharing, cx: &mut Context<Self>) -> Div {
        // Whatever the state, a permission that was given can be withdrawn.
        let button = match sharing.always {
            _ if sharing.withdrawing => {
                Some(self.button("local-ask-kde-again", tr::retry(), cx, |this, cx| {
                    this.run(Action::plain(|_| Request::AskToShareDesktop {}), cx)
                }))
            }
            Some(true) => Some(self.button("local-ask-kde", tr::ask_to_share(), cx, |this, cx| {
                this.ask(
                    Confirm {
                        title: tr::ask_to_share_question().into(),
                        detail: tr::ask_to_share_detail().into(),
                        button: tr::ask_to_share(),
                        danger: false,
                        action: Action::plain(|_| Request::AskToShareDesktop {}),
                    },
                    cx,
                )
            })),
            Some(false) => Some(self.button("local-always-share", tr::always_share(), cx, |this, cx| {
                this.ask(
                    Confirm {
                        title: tr::always_share_question().into(),
                        detail: tr::always_share_detail().into(),
                        button: tr::always_share(),
                        danger: false,
                        action: Action::plain(|_| Request::AlwaysShareDesktop {}),
                    },
                    cx,
                )
            })),
            None => None,
        };
        sharing_card(s, sharing)
            .children(button.map(|button| div().flex().child(button.disabled(self.busy))))
    }

    /// Allowing asks first, taking away works at once and always.
    fn desktop_buttons(
        &self,
        index: usize,
        device: &Device,
        grantable: bool,
        cx: &mut Context<Self>,
    ) -> Vec<Button> {
        let mut buttons = Vec::new();
        for input in [false, true] {
            let allowed = if input { device.desktop_input } else { device.desktop_view };
            if !allowed && !grantable {
                continue;
            }
            let (id, allow, deny): (_, _, fn(String) -> Request) = if input {
                ("local-desktop-input", tr::allow_desktop_input(), |id| Request::DenyDesktopInput { id })
            } else {
                ("local-desktop-view", tr::allow_desktop_view(), |id| Request::DenyDesktopView { id })
            };
            let label = match (allowed, input) {
                (false, _) => allow,
                (true, false) => tr::deny_desktop_view(),
                (true, true) => tr::deny_desktop_input(),
            };
            let device = device.clone();
            buttons.push(
                self.button((id, index), label, cx, move |this, cx| {
                    let id = device.id.clone();
                    if allowed {
                        return this.run(Action::Request(deny, id), cx);
                    }
                    let (title, detail, request): (_, _, fn(String) -> Request) = if input {
                        (
                            tr::allow_desktop_input_question(&device.name, device.short_id()),
                            tr::allow_desktop_input_detail(),
                            |id| Request::AllowDesktopInput { id },
                        )
                    } else {
                        (
                            tr::allow_desktop_view_question(&device.name, device.short_id()),
                            tr::allow_desktop_view_detail(),
                            |id| Request::AllowDesktopView { id },
                        )
                    };
                    this.ask(
                        Confirm {
                            title,
                            detail: detail.into(),
                            button: allow,
                            danger: false,
                            action: Action::Request(request, id),
                        },
                        cx,
                    );
                })
                .disabled(self.busy),
            );
        }
        buttons
    }

    fn render_device(
        &self,
        index: usize,
        device: &Device,
        s: &Snapshot,
        cx: &mut Context<Self>,
    ) -> Div {
        let sharing = s.desktop_sharing;
        let desktop = if sharing.is_some() {
            self.desktop_buttons(index, device, can_grant_desktop(s, device), cx)
        } else {
            Vec::new()
        };
        let gamepad = device.clone();
        let (terminal, files, revoke) = (device.clone(), device.clone(), device.clone());
        div()
            .pt(px(12.0))
            .border_t_1()
            .border_color(rgb(tokens::BORDER_SUBTLE))
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        Icon::new(LucideIcon::Monitor)
                            .size(px(16.0))
                            .text_color(rgb(tokens::SECONDARY_FG)),
                    )
                    .child(div().truncate().child(device.name.clone()))
                    .child(muted(device.short_id()))
                    .when(sharing.is_some_and(|s| s.unavailable.is_none()) && !device.over_iroh(), |el| {
                        el.child(muted(tr::desktop_needs_connection_code()))
                    })
                    .when(device.desktop_view, |el| {
                        el.child(muted(if device.desktop_input {
                            tr::can_control_desktop()
                        } else {
                            tr::can_view_desktop()
                        }))
                    })
                    .when(device.terminal, |el| el.child(muted(tr::can_open_terminal())))
                    .when(device.file_transfer, |el| {
                        el.child(muted(tr::can_transfer_files()))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.0))
                    .when(!cfg!(target_os = "linux"), |row| row.flex_shrink_0())
                    .children(desktop)
                    .child(
                        self.button(
                            ("local-gamepad", index),
                            if device.gamepad {
                                tr::deny_gamepad()
                            } else {
                                tr::allow_gamepad()
                            },
                            cx,
                            move |this, cx| {
                                let id = gamepad.id.clone();
                                if gamepad.gamepad {
                                    this.run(
                                        Action::Request(|id| Request::DenyGamepad { id }, id),
                                        cx,
                                    );
                                } else {
                                    this.ask(
                                        Confirm {
                                            title: tr::allow_gamepad_question(&gamepad.name, gamepad.short_id()),
                                            detail: tr::allow_gamepad_detail().into(),
                                            button: tr::allow_gamepad(),
                                            danger: false,
                                            action: Action::Request(
                                                |id| Request::AllowGamepad { id },
                                                id,
                                            ),
                                        },
                                        cx,
                                    );
                                }
                            },
                        )
                        .disabled(self.busy),
                    )
                    .child(
                        self.button(
                            ("local-terminal", index),
                            if device.terminal {
                                tr::deny_terminal()
                            } else {
                                tr::allow_terminal()
                            },
                            cx,
                            move |this, cx| {
                                let id = terminal.id.clone();
                                if terminal.terminal {
                                    this.run(
                                        Action::Request(|id| Request::DenyTerminal { id }, id),
                                        cx,
                                    );
                                } else {
                                    this.ask(
                                        Confirm {
                                            title: tr::allow_terminal_question(&terminal.name, terminal.short_id()),
                                            detail: tr::allow_terminal_detail().into(),
                                            button: tr::allow_terminal(),
                                            danger: false,
                                            action: Action::Request(
                                                |id| Request::AllowTerminal { id },
                                                id,
                                            ),
                                        },
                                        cx,
                                    );
                                }
                            },
                        )
                        .disabled(self.busy),
                    )
                    .child(
                        self.button(
                            ("local-files", index),
                            if device.file_transfer {
                                tr::deny_file_transfer()
                            } else {
                                tr::allow_file_transfer()
                            },
                            cx,
                            move |this, cx| {
                                let id = files.id.clone();
                                if files.file_transfer {
                                    this.run(
                                        Action::Request(|id| Request::DenyFileTransfer { id }, id),
                                        cx,
                                    );
                                } else {
                                    this.ask(
                                        Confirm {
                                            title: tr::allow_file_transfer_question(
                                                &files.name,
                                                files.short_id(),
                                            ),
                                            detail: tr::allow_file_transfer_detail().into(),
                                            button: tr::allow_file_transfer(),
                                            danger: false,
                                            action: Action::Request(
                                                |id| Request::AllowFileTransfer { id },
                                                id,
                                            ),
                                        },
                                        cx,
                                    );
                                }
                            },
                        )
                        .disabled(self.busy),
                    )
                    .child(
                        self.button(("local-revoke", index), tr::revoke_pairing(), cx, move |this, cx| {
                            this.ask(
                                Confirm {
                                    title: tr::revoke_question(&revoke.name, revoke.short_id()),
                                    detail: tr::revoke_detail().into(),
                                    button: tr::revoke_pairing(),
                                    danger: true,
                                    action: Action::Request(
                                        |id| Request::Revoke { id },
                                        revoke.id.clone(),
                                    ),
                                },
                                cx,
                            )
                        })
                        .disabled(self.busy),
                    ),
            )
    }

    #[cfg(not(windows))]
    fn render_gamepad_driver(&self, _: &mut Context<Self>) -> Option<Div> {
        None
    }

    #[cfg(windows)]
    fn render_gamepad_driver(&self, cx: &mut Context<Self>) -> Option<Div> {
        let message = match self.gamepad_driver {
            _ if self.installing_gamepad => tr::gamepad_installing(),
            Driver::Installed => tr::gamepad_installed(),
            Driver::Missing => tr::gamepad_missing(),
            Driver::Restart => tr::gamepad_restart(),
            Driver::Cancelled => tr::gamepad_cancelled(),
            Driver::Failed => tr::gamepad_failed(),
            Driver::Unknown => tr::gamepad_unknown(),
        };
        Some(card(tr::gamepad_driver_title())
            .child(muted(message))
            .when(self.gamepad_driver.can_install() && !self.installing_gamepad, |card| {
                let button = self.button("install-gamepad-driver", tr::gamepad_install(), cx, |this, cx| {
                    if this.installing_gamepad || !this.gamepad_driver.can_install() || this.busy {
                        return;
                    }
                    this.installing_gamepad = true;
                    cx.notify();
                    cx.spawn(async move |this, cx| {
                        let result = cx.background_spawn(async { gamepad_driver::install() }).await;
                        let _ = this.update(cx, |this, cx| {
                            this.installing_gamepad = false;
                            this.gamepad_driver = result;
                            cx.notify();
                        });
                    }).detach();
                }).disabled(self.busy);
                card.child(muted(tr::gamepad_install_hint()))
                    .child(div().flex().child(button))
            }))
    }

    /// How the Host runs is a property of this computer, not of a session.
    fn render_owner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(target_os = "linux")]
        if let HostOwner::Application(running) = self.status.owner {
            return card(tr::how_it_runs())
                .child(muted(tr::close_ends_sessions()))
                .when(running, |card| card.child(div().flex().child(
                    self.button("local-close", tr::stop_local_host(), cx, |this, cx| {
                        this.run(Action::StopApplication, cx)
                    }).disabled(self.busy)
                )))
                .into_any_element();
        }
        let service = |this: &Self, id: &'static str, label, task, cx: &mut Context<Self>| {
            this.button(id, label, cx, move |this, cx| {
                this.run(Action::Service(task), cx)
            })
            .disabled(this.busy)
        };
        let buttons = match self.status.owner {
            HostOwner::Unsupported => return div().into_any_element(),
            HostOwner::Service(running) => {
                let mut buttons = Vec::new();
                if self.status.upgrade {
                    buttons.push(
                        self.button("local-upgrade", tr::update_service(), cx, |this, cx| {
                            this.ask(
                                Confirm {
                                    title: tr::update_service_question().into(),
                                    detail: tr::update_service_detail().into(),
                                    button: tr::update_service(),
                                    danger: false,
                                    action: Action::Service(ServiceTask::Upgrade),
                                },
                                cx,
                            )
                        })
                        .disabled(self.busy),
                    );
                }
                buttons.extend([
                    if running {
                        self.button("local-stop", tr::stop_service(), cx, |this, cx| {
                            this.ask(
                                Confirm {
                                    title: tr::stop_service_question().into(),
                                    detail: tr::stop_service_detail().into(),
                                    button: tr::stop_service(),
                                    danger: true,
                                    action: Action::Service(ServiceTask::Stop),
                                },
                                cx,
                            )
                        })
                        .disabled(self.busy)
                    } else {
                        service(self, "local-start", tr::start_service(), ServiceTask::Start, cx)
                    },
                    self.button("local-uninstall", tr::uninstall_service(), cx, |this, cx| {
                        this.ask(
                            Confirm {
                                title: tr::uninstall_service_question().into(),
                                detail: tr::uninstall_service_detail().into(),
                                button: tr::uninstall_service(),
                                danger: true,
                                action: Action::Service(ServiceTask::Uninstall),
                            },
                            cx,
                        )
                    })
                    .disabled(self.busy),
                ]);
                buttons
            }
            HostOwner::Application(running) => {
                let mut buttons = vec![service(
                    self,
                    "local-install",
                    tr::install_service(),
                    ServiceTask::Install,
                    cx,
                )];
                if running {
                    buttons.push(
                        self.button("local-close", tr::stop_local_host(), cx, |this, cx| {
                            this.run(Action::StopApplication, cx)
                        })
                        .disabled(self.busy),
                    );
                }
                buttons
            }
        };
        card(tr::how_it_runs())
            .child(muted(match self.status.owner {
                HostOwner::Service(_) => tr::run_mode_service(),
                _ => tr::run_mode_app(),
            }))
            .child(div().flex().gap(px(8.0)).children(buttons))
            .into_any_element()
    }

    /// Downloads and installs the driver on a background thread. Progress
    /// goes through `driver_job`, which the next poll draws.
    fn install_driver(&mut self, helper: Helper, cx: &mut Context<Self>) {
        if self.driver_job.lock().running() || self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        *self.driver_job.lock() = if helper == Helper::Download { Job::Downloading(0) } else { Job::WaitingForWindows };
        self.driver_cancel.store(false, Ordering::Relaxed);
        let (control, job, cancel) = (self.control.clone(), self.driver_job.clone(), self.driver_cancel.clone());
        cx.spawn(async move |this, cx| {
            let (outcome, detection, status) = cx
                .background_spawn(async move {
                    let mut step = |step| {
                        *job.lock() = match step {
                            Step::Downloading(percent) => Job::Downloading(percent),
                            Step::WaitingForWindows => Job::WaitingForWindows,
                        };
                    };
                    let outcome = match helper {
                        Helper::Reuse => control.reuse_display_driver(),
                        Helper::Repair => control.repair_display_driver(),
                        Helper::Download => control.install_display_driver(&mut step, &cancel),
                    };
                    *job.lock() = Job::Finished(outcome);
                    // Check what Windows actually has now.
                    (outcome, control.display_driver(), control.status())
                })
                .await;
            tracing::info!(?outcome, "virtual display driver installation finished");
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.driver = detection;
                this.apply(status, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn render_driver(&self, cx: &mut Context<Self>) -> Option<Div> {
        let service = matches!(self.status.owner, HostOwner::Service(_));
        let job = *self.driver_job.lock();
        let card_state = display_driver::card(self.driver, self.driver_support, service, job)?;
        let reuse = card_state.reuse;
        let install = card_state.install.map(|label| {
            Button::new("local-driver-install")
                .label(label)
                .outline()
                .small()
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let confirm = if reuse {
                        Confirm {
                            title: tr::vd_reuse_title().into(),
                            detail: tr::vd_reuse_detail().into(),
                            button: tr::vd_reuse(),
                            danger: false,
                            action: Action::ReuseDisplayDriver,
                        }
                    } else {
                        Confirm {
                            title: tr::vd_install_title().into(),
                            detail: tr::vd_install_detail(PINNED.tag).into(),
                            button: tr::vd_install(),
                            danger: false,
                            action: Action::InstallDisplayDriver,
                        }
                    };
                    this.ask(confirm, cx)
                }))
        });
        let repair = card_state.repair.then(|| {
            self.button("local-driver-repair", tr::vd_repair(), cx, |this, cx| {
                let confirm = Confirm {
                    title: tr::vd_repair_title().into(),
                    detail: tr::vd_repair_detail().into(),
                    button: tr::vd_repair(),
                    danger: false,
                    action: Action::RepairDisplayDriver,
                };
                this.ask(confirm, cx)
            })
            .disabled(self.busy)
        });
        let cancel = card_state.cancel.then(|| {
            self.button("local-driver-cancel", tr::cancel(), cx, |this, cx| {
                this.driver_cancel.store(true, Ordering::Relaxed);
                cx.notify();
            })
        });
        Some(
            card(tr::vd_driver_title())
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(if card_state.warning { tokens::WARNING_FG } else { tokens::MUTED_FG }))
                        .child(card_state.text),
                )
                .when(install.is_some() || cancel.is_some() || repair.is_some(), |c| {
                    c.child(div().flex().gap(px(8.0)).children(install).children(repair).children(cancel))
                }),
        )
    }

    fn render_controlled(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.snapshot();
        let viewing = self.router.incoming() == Incoming::Viewing;
        let disconnect = Self::disconnect_action(&s);
        let name = s.controller.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| tr::paired_device().into());
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(tokens::BG))
            .child(
                div()
                    .px(px(40.0))
                    .pt(px(52.0))
                    .pb(px(28.0))
                    .bg(rgb(tokens::PRIMARY))
                    .text_color(rgb(0xFFFFFF))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(16.0))
                                    .child(
                                        div()
                                            .text_size(px(32.0))
                                            .font_weight(FontWeight::BOLD)
                                            .child(if viewing {
                                                tr::now_viewed()
                                            } else {
                                                tr::now_controlled()
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(18.0))
                                            .child(format_duration_hms(s.elapsed)),
                                    ),
                            )
                            .child(tr::visitor_connected(&name, &s.host)),
                    )
                    .child(
                        Self::disconnect_button("local-disconnect", &disconnect)
                            .label(tr::disconnect_now())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(action) = disconnect.clone() {
                                    this.run(action, cx);
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .id("controlled-page")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(40.0))
                    .py(px(24.0))
                    .flex()
                    .flex_col()
                    .gap(px(20.0))
                    .children(self.render_request(&s, cx))
                    .child(
                        card(tr::current_session())
                            .child(row(tr::device(), name))
                            .child(row(
                                tr::permission(),
                                if viewing {
                                    tr::view_only()
                                } else {
                                    tr::view_and_control()
                                },
                            ))
                            .child(row(
                                tr::clipboard(),
                                match (s.clipboard_allowed, s.clipboard_active) {
                                    (false, _) => tr::not_allowed(),
                                    (true, true) => tr::syncing_text(),
                                    (true, false) => tr::not_used(),
                                },
                            ))
                            .when(s.terminals > 0, |card| {
                                card.child(row(tr::terminal(), tr::running_count(s.terminals)))
                            })
                            .children(s.input_error.clone().map(|text| row(tr::input_limited(), tr::peer_message(&text).to_owned()))),
                    )
                    .children(
                        self.error
                            .clone()
                            .map(|text| div().text_color(rgb(tokens::DANGER_FG)).child(text)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(40.0))
                    .py(px(16.0))
                    .border_t_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .child(muted(tr::back_to_client_hint()).flex_1().min_w_0())
                    .child(
                        div()
                            .flex()
                            .gap(px(8.0))
                            .child(self.button(
                                "controlled-pause",
                                tr::disconnect_and_pause_control(),
                                cx,
                                |this, cx| this.run(Action::plain(|_| Request::Pause {}), cx),
                            ))
                            .child(self.button(
                                "controlled-back",
                                tr::back_to_client(),
                                cx,
                                |this, cx| this.back_to_client(cx),
                            )),
                    ),
            )
    }

    /// Stays on the client side for as long as anyone uses this computer.
    pub fn render_banner(panel: &Entity<Self>, cx: &App) -> Option<AnyElement> {
        let this = panel.read(cx);
        let incoming = this.incoming();
        if this.covers_client() {
            return None;
        }
        let s = this.snapshot();
        let name = s.controller.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| tr::paired_device().into());
        let waiting = waiting(&s);
        if incoming == Incoming::Idle && !waiting {
            // A pending request expires. Show it wherever the user is.
            let (_, name) = s.pending.clone()?;
            return Some(
                banner(
                    tokens::WARNING,
                    tr::pairing_banner(&name),
                )
                .into_any_element(),
            );
        }
        let text = match incoming {
            _ if waiting => tr::sharing_waiting(&name),
            Incoming::Controlled => {
                tr::controlled_banner(&name, format_duration_hms(s.elapsed))
            }
            Incoming::Viewing => {
                tr::viewed_banner(&name, format_duration_hms(s.elapsed))
            }
            _ => tr::terminals_banner(s.terminals),
        };
        let (show, stop) = (panel.clone(), panel.clone());
        let disconnect = Self::disconnect_action(&s);
        Some(
            banner(if waiting { tokens::WARNING } else { tokens::PRIMARY }, text)
                .when(incoming >= Incoming::Viewing, |bar| {
                    bar.child(Button::new("banner-show").label(tr::show()).xsmall().on_click(
                        move |_, _, cx| show.update(cx, |this, cx| this.show_visitor(cx)),
                    ))
                })
                .child(
                    Self::disconnect_button("banner-disconnect", &disconnect)
                        .label(tr::disconnect())
                        .xsmall()
                        .on_click(move |_, _, cx| {
                            if let Some(action) = disconnect.clone() {
                                stop.update(cx, |this, cx| this.run(action, cx));
                            }
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_confirm(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let confirm = self.confirm.as_ref()?;
        let button = Button::new("local-confirm")
            .label(confirm.button)
            .small()
            .on_click(cx.listener(|this, _, _, cx| {
                match this.confirm.take().map(|c| c.action) {
                    Some(Action::InstallDisplayDriver) => this.install_driver(Helper::Download, cx),
                    Some(Action::ReuseDisplayDriver) => this.install_driver(Helper::Reuse, cx),
                    Some(Action::RepairDisplayDriver) => this.install_driver(Helper::Repair, cx),
                    Some(action) => this.run(action, cx),
                    None => {}
                }
            }));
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
                        .w(px(400.0))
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
                                .child(confirm.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(13.0))
                                .text_color(rgb(tokens::MUTED_FG))
                                .child(confirm.detail.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(8.0))
                                .child(self.button("local-cancel", tr::cancel(), cx, |this, cx| {
                                    this.confirm = None;
                                    cx.notify();
                                }))
                                .child(if confirm.danger {
                                    button.danger()
                                } else {
                                    button.primary()
                                }),
                        ),
                ),
        )
    }
}

impl Render for LocalHostPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = if self.covers_client() {
            self.render_controlled(cx).into_any_element()
        } else {
            self.render_settings(cx).into_any_element()
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .text_size(px(14.0))
            .text_color(rgb(tokens::FG))
            .child(page)
            .children(self.render_confirm(cx))
    }
}

fn muted(text: impl Into<SharedString>) -> Div {
    div().min_w_0()
        .text_size(px(12.0))
        .text_color(rgb(tokens::MUTED_FG))
        .child(text.into())
}

/// Whether allowing this device the desktop would have any effect now.
fn can_grant_desktop(s: &Snapshot, device: &Device) -> bool {
    s.desktop_sharing.is_some_and(|sharing| sharing.unavailable.is_none())
        && s.iroh.is_some()
        && device.over_iroh()
}

/// Why the desktop cannot be shared, or what the local user has to do for it.
fn sharing_card(s: &Snapshot, sharing: DesktopSharing) -> Div {
    let state = match (sharing.unavailable, sharing.failed) {
        (Some(reason), _) => match reason {
            SharingUnavailable::GamingMode => tr::sharing_gaming_mode(),
            SharingUnavailable::X11 => tr::sharing_x11(),
            SharingUnavailable::OtherDesktop => tr::sharing_other_desktop(),
            SharingUnavailable::Root => tr::sharing_root(),
            SharingUnavailable::InUse => tr::sharing_in_use(),
            SharingUnavailable::Storage => tr::sharing_storage(),
        }
        .to_owned(),
        _ if s.iroh.is_none() => tr::sharing_without_network_video().into(),
        _ if sharing.withdrawing => tr::sharing_withdrawing().into(),
        _ if sharing.waiting => {
            let name = s.controller.as_deref().filter(|name| !name.is_empty());
            tr::sharing_waiting(name.unwrap_or(tr::paired_device()))
        }
        (_, Some(failure)) => match failure {
            SharingFailure::Denied => tr::sharing_denied(),
            SharingFailure::TimedOut => tr::sharing_timed_out(),
            SharingFailure::Components => tr::sharing_components(),
            SharingFailure::Storage => tr::sharing_state_unreadable(),
            SharingFailure::Other => tr::sharing_failed(),
        }
        .into(),
        _ if sharing.always == Some(true) => tr::kde_never_asks().into(),
        _ => tr::sharing_hint().into(),
    };
    card(tr::desktop_sharing())
        .child(muted(state))
        .when(
            match sharing.unavailable {
                Some(reason) => reason != SharingUnavailable::Root,
                None => s.iroh.is_none(),
            },
            |card| card.child(muted(tr::sharing_terminals_work())),
        )
        .children(sharing.unidentified.map(|reason| muted(unidentified(reason))))
}

/// Why **Always allow** is missing and what helps.
fn unidentified(reason: Unidentified) -> String {
    #[cfg(target_os = "linux")]
    let entry = deskpane_host::linux::identity_entry();
    #[cfg(not(target_os = "linux"))]
    let entry: Option<(std::path::PathBuf, bool)> = None;
    match (reason, entry) {
        (Unidentified::Refused, Some((file, true))) => tr::kde_entry_refused(file.display()),
        (Unidentified::Refused, Some((file, false))) => tr::kde_entry_missing(file.display()),
        _ => tr::kde_portal_too_old().into(),
    }
}

fn card(title: &'static str) -> Div {
    div()
        .w_full()
        .flex_shrink_0()
        .p(px(20.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(rgb(tokens::BORDER))
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
}

fn row(name: &'static str, value: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .justify_between()
        .gap(px(16.0))
        .child(
            div()
                .flex_shrink_0()
                .text_color(rgb(tokens::MUTED_FG))
                .child(name),
        )
        .child(div().truncate().child(value.into()))
}

fn banner(color: u32, text: String) -> Div {
    div()
        .h(px(36.0))
        .flex_shrink_0()
        .px(px(16.0))
        .bg(rgb(color))
        .text_color(rgb(0xFFFFFF))
        .text_size(px(13.0))
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(status_dot(0xFFFFFF, 7.0))
        .child(div().flex_1().truncate().child(text))
}

#[cfg(test)]
mod tests {
    // `gpui_kit::*` would replace `#[test]`.
    use super::{Action, Device, DisconnectTarget, LocalHostPanel, Snapshot, can_grant_desktop};
    use gpui_kit::{
        Context, IntoElement, Modifiers, MouseButton, Render, TestAppContext, Window, point, px,
    };

    struct Probe {
        visit: &'static str,
        ended: Vec<DisconnectTarget>,
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let target = DisconnectTarget::Desktop(self.visit.into());
            let action = Some(Action::Disconnect(target.clone()));
            LocalHostPanel::disconnect_button("disconnect", &action)
                .label("Disconnect")
                .on_click(cx.listener(move |this, _, _, _| this.ended.push(target.clone())))
        }
    }

    #[test]
    fn the_desktop_is_only_offered_where_it_can_be_shown() {
        let device = |id: &str| Device {
            id: id.into(),
            name: "fixture".into(),
            gamepad: false,
            terminal: false,
            file_transfer: false,
            desktop_view: false,
            desktop_input: false,
        };
        let mut s = Snapshot {
            desktop_sharing: Some(Default::default()),
            ..Default::default()
        };
        // Without network video a grant would promise what cannot work.
        assert!(!can_grant_desktop(&s, &device("iroh:a")));
        s.iroh = Some(deskpane_host::iroh_server::IrohStatus {
            endpoint_id: String::new(),
            ticket: None,
            relay_url: None,
            mdns: false,
        });
        assert!(can_grant_desktop(&s, &device("iroh:a")));
        assert!(!can_grant_desktop(&s, &device("tls")));
        s.desktop_sharing = None;
        assert!(!can_grant_desktop(&s, &device("iroh:a")));
    }

    #[test]
    fn a_held_disconnect_button_is_cancelled_when_the_visit_is_replaced() {
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe {
            visit: "first",
            ended: Vec::new(),
        });
        let at = point(px(10.0), px(10.0));
        for (next, expected) in [("first", vec!["first"]), ("second", vec!["first"])] {
            cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
            // A status refresh redraws the button while it is held.
            view.update(cx, |probe, cx| {
                probe.visit = next;
                cx.notify();
            });
            cx.run_until_parked();
            cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
            let expected: Vec<_> = expected
                .into_iter()
                .map(|id: &str| DisconnectTarget::Desktop(id.into()))
                .collect();
            view.read_with(cx, |probe, _| assert_eq!(probe.ended, expected));
        }
        // The button still works for the new visit.
        cx.simulate_click(at, Modifiers::none());
        view.read_with(cx, |probe, _| {
            assert_eq!(
                probe.ended.last(),
                Some(&DisconnectTarget::Desktop("second".into()))
            );
        });
    }
}
