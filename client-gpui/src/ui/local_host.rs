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

mod access;
use deskpane_host::local::{OfferId, Use, Device, DisconnectTarget, Request, SharingSetup, Snapshot, SystemSharing};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    switch::Switch,
    menu::{DropdownMenu as _, PopupMenuItem},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::bridge::NativeBridge;
use crate::model::display_driver::{self, Helper, Job};
use crate::model::local_host::{HostOwner, Incoming, RoleRouter};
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
    Create(Use, bool, OfferId),
    Void(OfferId),
    Revoke(String),
    Disconnect(DisconnectTarget),
    Service(ServiceTask),
    /// The main switch.
    TurnOn,
    TurnOff,
    /// Run on their own, see `LocalHostPanel::install_driver`.
    InstallDisplayDriver,
    ReuseDisplayDriver,
    RepairDisplayDriver,
}

fn sharing_action(setup: SharingSetup, retry_revoke: bool) -> (&'static str, fn(String) -> Request) {
    if retry_revoke {
        (tr::sharing_retry_revoke(), |_| Request::RevokeSharing {})
    } else if setup == SharingSetup::Done {
        (tr::system_sharing_set_up_again(), |_| Request::SetUpSharing {})
    } else {
        (tr::system_sharing_set_up(), |_| Request::SetUpSharing {})
    }
}

impl Action {
    fn plain(request: fn(String) -> Request) -> Self {
        Self::Request(request, String::new())
    }

    fn run(self, control: &LocalHostControl) -> std::io::Result<()> {
        match self {
            Self::Request(make, id) => control.request(make(id)),
            Self::Void(expected) => control.request(Request::VoidCode { expected }),
            Self::Create(purpose, audio, expected) =>
                control.request(Request::ReplaceCode { purpose, audio: audio && purpose == Use::Temporary, expected }),
            Self::Revoke(id) => control.revoke(id),
            Self::Disconnect(target) => control.disconnect(target),
            Self::Service(task) => control.service(task),
            Self::TurnOn => control.turn_on(),
            Self::TurnOff => control.turn_off(),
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
    Manage,
    /// A visitor just took control of this computer.
    Controlled(String),
}

pub struct LocalHostPanel {
    control: Arc<LocalHostControl>,
    status: Status,
    router: RoleRouter,
    busy: bool,
    error: Option<String>,
    offer: crate::model::local_host::OfferControls,
    tray_only: bool,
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

#[cfg(windows)]
pub struct TrayCheck;
#[cfg(windows)]
impl EventEmitter<TrayCheck> for LocalHostPanel {}

impl LocalHostPanel {
    pub fn new(control: Arc<LocalHostControl>, cx: &mut Context<Self>) -> Self {
        let start = cx.background_spawn({
            let control = control.clone();
            async move { control.start_by_default() }
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = start.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(error.to_string());
                    cx.notify();
                });
            }
        })
        .detach();
        let poll = {
            let control = control.clone();
            cx.spawn(async move |this, cx| {
                let mut round = 0u32;
                loop {
                    // The driver changes rarely and enumerating it costs more.
                    let Ok((revision, hidden)) = this.update(cx, |this, _| (this.offer.revision(), this.tray_only)) else { return };
                    let driver = !hidden && round.is_multiple_of(20);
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
                        if !this.offer.observe(revision, status.snapshot.as_ref()) { return; }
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
                    // Keep the tray live without polling driver state or
                    // repainting a closed window twice per second.
                    cx.background_executor().timer(if hidden { Duration::from_secs(1) } else { POLL }).await;
                }
            })
        };
        Self {
            control,
            status: Status {
                earlier: None,
                owner: HostOwner::Unsupported,
                snapshot: None,
                starting: false,
                saved_devices: Vec::new(),
                state_error: None,
                upgrade: false,
            },
            router: RoleRouter::default(),
            busy: false,
            error: None,
            offer: Default::default(),
            tray_only: false,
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
        #[cfg(any(target_os = "linux", windows))]
        let old_tray = self.tray_only.then(|| self.tray());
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
        #[cfg(windows)]
        if self.tray_only { cx.emit(TrayCheck); }
        #[cfg(any(target_os = "linux", windows))]
        if old_tray.is_some_and(|old| old == self.tray()) { return; }
        cx.notify();
    }

    pub fn leave_access(&mut self) {
        self.offer.reset();
        self.confirm = None;
    }

    #[cfg(any(windows, test))]
    pub fn window_visibility(&mut self, visible: bool, hide_minimized: impl FnOnce() -> bool) -> bool {
        if visible {
            self.tray_only(false);
            false
        } else if self.incoming() >= Incoming::Viewing && hide_minimized() {
            self.tray_only(true);
            true
        } else {
            self.tray_only
        }
    }

    pub fn tray_only(&mut self, hidden: bool) {
        if self.tray_only != hidden { self.offer.invalidate(); }
        self.tray_only = hidden;
        if hidden { self.leave_access(); }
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
            access: self.tray_access(),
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
            labels: MenuLabels { access: self.tray_access(), ..MenuLabels::current() },
        }
    }

    /// The page for a controlled computer covers the client.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn manage(&mut self, cx: &mut Context<Self>) {
        self.router.dismiss();
        cx.emit(LocalHostEvent::Manage);
        cx.notify();
    }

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
        if cfg!(windows) {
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
        let urgent = matches!(&action, Action::Disconnect(_) | Action::Void(_) | Action::TurnOff)
            || matches!(&action, Action::Request(make, id)
            if matches!(make(id.clone()), Request::Disconnect {}
                | Request::VoidCode { .. } | Request::EndVisit { .. }
                | Request::CancelCode {}
                | Request::WithdrawKey {}
                | Request::EndSession {}
                | Request::Deny { .. }));
        if self.busy && !urgent {
            return;
        }
        self.busy |= !urgent;
        let revision = self.offer.invalidate();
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
                if !this.offer.observe(revision, status.snapshot.as_ref()) {
                    cx.notify();
                    return;
                }
                this.offer.invalidate();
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

    /// Keeps the text out of the clipboard history where the system can.
    fn copy_private(text: &str) -> Result<(), ()> {
        #[cfg(windows)]
        if !crate::platform::local_host::mock() {
            return deskpane_host::desktop::windows::copy_pairing_text(text).map_err(|_| ());
        }
        NativeBridge::local_clipboard_write_string(text).then_some(()).ok_or(())
    }

    /// The key goes from the Host to the clipboard. No window ever shows it.
    fn share_session(&mut self, request: Request, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        self.error = None;
        let control = self.control.clone();
        cx.spawn(async move |this, cx| {
            let offering = control.clone();
            let offered = cx.background_spawn(async move { offering.offer_session(request) }).await;
            let copied = offered.map(|key| key.is_none_or(|key| Self::copy_private(&key).is_ok()));
            let failed = matches!(copied, Ok(false));
            let status = cx
                .background_spawn(async move {
                    if failed {
                        let _ = control.request(Request::WithdrawKey {});
                    }
                    control.status()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                const CANCELLED: i32 = 1223;
                this.error = match copied {
                    Ok(true) => None,
                    Ok(false) => Some(tr::copy_failed().into()),
                    Err(e) => (e.raw_os_error() != Some(CANCELLED)).then(|| e.to_string()),
                };
                this.apply(status, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn copy_pairing(&mut self, cx: &mut Context<Self>) {
        let result = self.snapshot().copy_pairing_info(|text| Self::copy_private(&text));
        self.error = result.err().map(String::from);
        cx.notify();
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.snapshot();
        let (tag, color) = match self.status.owner {
            HostOwner::Unsupported => (tr::unsupported_here(), tokens::MUTED_FG),
            HostOwner::Service(false) => (tr::service_stopped(), tokens::WARNING),
            HostOwner::Application(false) if self.status.starting => {
                (tr::remote_access_starting(), tokens::WARNING)
            }
            HostOwner::Application(false) => (tr::turned_off(), tokens::MUTED_FG),
            _ if self.status.snapshot.is_none() => (tr::connecting_dots(), tokens::WARNING),
            _ if !s.enabled => (tr::turned_off(), tokens::MUTED_FG),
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
        let error = self.error.clone().or_else(|| self.status.state_error.clone());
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
                    .child(self.render_main_switch(cx)),
            )
            .children(error.map(|text| {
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
                        page.when_some(s.access.as_ref(), |page, access| {
                            page.child(self.render_access(&s, access, cx))
                                .children(self.render_visitors(access, cx))
                        }).children(
                            s.system_sharing
                                .as_ref()
                                .map(|sharing| self.render_system_sharing(&s, sharing, cx)),
                        )
                        .when(s.access.is_none(), |page| page
                            .children(self.render_session(&s, cx))
                            .child(self.render_pairing(&s, cx)))
                    })
                    .when(
                        running
                            || (self.status.owner == HostOwner::Application(false)
                                && !self.status.starting
                                && self.status.state_error.is_none()),
                        |page| {
                            let devices = if running {
                                &s.devices
                            } else {
                                &self.status.saved_devices
                            };
                            page.child(self.render_devices(devices, running && s.withholds(), cx))
                        },
                    )
                    .children(self.render_gamepad_driver(cx))
                    .child(self.render_owner(cx))
                    .children(self.render_driver(cx)),
            )
    }

    fn switch_on(&self) -> bool {
        self.status.starting || self.status.snapshot.as_ref().is_some_and(|s| s.enabled)
    }

    fn change_switch(&mut self, checked: bool, cx: &mut Context<Self>) {
        if checked {
            self.run(Action::TurnOn, cx);
        } else {
            self.ask(
                Confirm {
                    title: tr::pause_question().into(),
                    detail: tr::pause_detail().into(),
                    button: tr::disconnect_and_pause(),
                    danger: true,
                    action: Action::TurnOff,
                },
                cx,
            );
        }
    }

    fn render_main_switch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let usable = self.status.snapshot.is_some() || self.status.owner == HostOwner::Application(false);
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .flex_shrink_0()
            .child(
                Switch::new("local-host-enabled")
                    .accessibility_label(tr::remote_access())
                    .checked(self.switch_on())
                    .disabled(self.busy || !usable)
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.change_switch(*checked, cx)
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
                        .child(div().text_size(px(13.0)).child(tr::pairing_is_trust()))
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

    fn render_system_sharing(
        &self,
        s: &Snapshot,
        sharing: &SystemSharing,
        cx: &mut Context<Self>,
    ) -> Div {
        let setup = sharing.setup;
        let highlight = setup == SharingSetup::Missing || sharing.wanted || sharing.failed;
        let (dot_color, status_text) = match setup {
            SharingSetup::Unknown => (tokens::MUTED_FG, tr::system_sharing_checking()),
            SharingSetup::Missing => (tokens::WARNING, tr::system_sharing_missing_status()),
            SharingSetup::Done if sharing.failed => {
                (tokens::WARNING, tr::system_sharing_done_status())
            }
            SharingSetup::Done => (tokens::SUCCESS, tr::system_sharing_done_status()),
            SharingSetup::GamingMode
            | SharingSetup::X11
            | SharingSetup::OtherDesktop
            | SharingSetup::Root
            | SharingSetup::OldPortal => (tokens::MUTED_FG, tr::system_sharing_unsupported_status()),
        };
        let detail = match setup {
            SharingSetup::Unknown | SharingSetup::Missing => tr::system_sharing_missing_detail(),
            SharingSetup::Done => tr::system_sharing_done_detail(),
            SharingSetup::GamingMode => tr::sharing_gaming_mode(),
            SharingSetup::X11 => tr::sharing_x11(),
            SharingSetup::OtherDesktop => tr::sharing_other_desktop(),
            SharingSetup::Root => tr::sharing_root(),
            SharingSetup::OldPortal => tr::sharing_old_portal(),
        };
        let problem = sharing
            .problem
            .as_ref()
            .filter(|msg| setup != SharingSetup::OldPortal || msg.as_str() != tr::sharing_old_portal())
            .cloned();
        let retry_revoke = sharing.retry_revoke;
        let retry = setup == SharingSetup::OldPortal || problem.is_some() || retry_revoke;
        let revoke = !retry_revoke && (setup == SharingSetup::Done || sharing.failed || retry);
        let button = (setup.supported() || retry).then(|| {
            let (label, make) = sharing_action(setup, retry_revoke);
            let mut btn = Button::new("local-setup-sharing")
                .label(label)
                .small()
                .disabled(self.busy || sharing.busy || (!s.enabled && !retry_revoke))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run(Action::plain(make), cx)
                }));
            btn = if setup == SharingSetup::Done {
                btn.outline()
            } else {
                btn.primary()
            };
            btn
        });
        div()
            .w_full()
            .flex_shrink_0()
            .p(px(20.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(if highlight {
                tokens::WARNING_BORDER
            } else if problem.is_some() {
                tokens::DANGER_BORDER
            } else {
                tokens::BORDER
            }))
            .when(highlight, |card| card.bg(rgb(tokens::WARNING_BG)))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr::system_sharing()),
                    )
                    .child(status_dot(dot_color, 8.0))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(rgb(if highlight {
                                tokens::WARNING_FG
                            } else {
                                tokens::MUTED_FG
                            }))
                            .child(status_text),
                    ),
            )
            .when(sharing.wanted, |card| {
                card.child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(tokens::WARNING_FG))
                        .child(tr::system_sharing_wanted()),
                )
            })
            .when(sharing.failed && setup == SharingSetup::Done, |card| {
                card.child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(tokens::WARNING_FG))
                        .child(tr::system_sharing_last_failed()),
                )
            })
            .child(if setup == SharingSetup::Missing {
                div()
                    .min_w_0()
                    .text_size(px(13.0))
                    .text_color(rgb(tokens::FG))
                    .child(detail)
            } else {
                muted(detail)
            })
            .when(!setup.supported() && setup != SharingSetup::Root, |card| {
                card.child(muted(tr::sharing_terminals_work()))
            })
            .when(setup.supported() && s.iroh.is_none(), |card| {
                card.child(muted(tr::sharing_without_network_video()))
                    .child(muted(tr::sharing_terminals_work()))
            })
            .when(sharing.busy, |card| {
                card.child(muted(tr::system_sharing_busy()))
            })
            .children(problem.map(|text| {
                div()
                    .min_w_0()
                    .text_size(px(12.0))
                    .text_color(rgb(tokens::DANGER_FG))
                    .child(text)
            }))
            .children(button.map(|btn| {
                div().flex().gap(px(8.)).child(btn).when(revoke, |row| {
                    row.child(Button::new("local-revoke-sharing")
                        .label(tr::sharing_revoke())
                        .small()
                        .outline()
                        .disabled(self.busy || sharing.busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.run(Action::plain(|_| Request::RevokeSharing {}), cx)
                        })))
                })
            }))
    }

    /// `None` with a service of an earlier version.
    fn render_session(&self, s: &Snapshot, cx: &mut Context<Self>) -> Option<Div> {
        let session = s.temporary.as_ref()?;
        let waiting = session.seconds > 0;
        let create = if waiting { tr::session_create_again() } else { tr::session_create() };
        #[cfg(target_os = "linux")]
        let sound = s.system_sharing.as_ref().map(|_| {
            div().flex().flex_col().gap(px(6.0))
                .child(muted(tr::session_audio_scope()))
                .child(self.button("local-session-audio", tr::session_create_audio(), cx, |this, cx| {
                    this.share_session(Request::OfferSessionWithAudio {}, cx)
                }).disabled(!s.enabled || self.busy))
        });
        #[cfg(not(target_os = "linux"))]
        let sound: Option<Div> = None;
        Some(
            card(tr::session_title())
                .child(muted(tr::session_detail()))
                .children(session.visitor.as_ref().map(|name| muted(tr::session_open(name))))
                .child(muted(if waiting {
                    tr::session_ready(session.seconds / 60, session.seconds % 60)
                } else {
                    tr::session_secret().into()
                }))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.0))
                        .child(
                            self.button("local-session", create, cx, |this, cx| {
                                this.share_session(Request::OfferSession {}, cx)
                            })
                                .disabled(!s.enabled || self.busy),
                        )
                        .when(waiting, |row| {
                            row.child(self.button("local-session-withdraw", tr::session_revoke_key(), cx, |this, cx| {
                                this.run(Action::plain(|_| Request::WithdrawKey {}), cx)
                            }))
                        })
                        .when(session.visitor.is_some(), |row| {
                            row.child(self.button("local-session-end", tr::session_end(), cx, |this, cx| {
                                this.run(Action::plain(|_| Request::EndSession {}), cx)
                            }))
                        }),
                )
                .children(sound),
        )
    }

    fn render_pairing(&self, s: &Snapshot, cx: &mut Context<Self>) -> impl IntoElement {
        let generate = if s.seconds > 0 {
            tr::generate_again()
        } else {
            tr::generate_code()
        };
        card(tr::pair_new_device())
            .child(muted(
                if matches!(self.status.owner, HostOwner::Service(_)) {
                    tr::service_code_warning()
                } else {
                    tr::pairing_is_trust()
                },
            ))
            .child(muted(tr::code_secret()))
            .when(matches!(self.status.owner, HostOwner::Service(_)) && s.devices.len() >= deskpane_host::local::MAX_DEVICES, |card| {
                card.child(muted(tr::pairing_device_limit()))
            })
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
                None if s.seconds > 0 => muted(format!("{} · {}", tr::code_still_valid(), tr::expires_in(s.seconds / 60, s.seconds % 60))),
                None => muted(s.retry_seconds.map(tr::code_retry).unwrap_or_else(|| tr::pair_hint().into())),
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
                        .disabled(!s.enabled || self.busy || s.retry_seconds.is_some()),
                    )
                    .when(s.code.is_some(), |row| {
                        row.child(self.button("local-copy", tr::copy_pairing_info(), cx, Self::copy_pairing))
                    })
                    .when(s.seconds > 0, |row| {
                        row.child(self.button("local-cancel-code", tr::cancel_code(), cx, |this, cx| {
                            this.run(Action::plain(|_| Request::CancelCode {}), cx)
                        }))
                    })
                    .children(
                        s.addresses
                            .ticket
                            .clone()
                            .map(|t| self.button("local-copy-ticket", tr::copy_ticket(), cx, move |this, cx| {
                                this.error = (!NativeBridge::local_clipboard_write_string(&t))
                                    .then(|| tr::copy_failed().into());
                                cx.notify();
                            })),
                    ),
            )
            .child(row(tr::lan_address(), s.addresses.lan.clone().unwrap_or_else(|| tr::no_address().into())))
            .child(row(tr::computer_name(), s.host.clone()))
            .child(row(
                tr::certificate_fingerprint(),
                crate::model::store::format_fingerprint_short(&s.fingerprint),
            ))
    }

    fn render_devices(
        &self,
        devices: &[Device],
        withholds: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        card(tr::paired_devices())
            .when(withholds, |card| {
                card.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(tokens::WARNING_FG))
                        .child(tr::service_withholds()),
                )
            })
            .when(devices.is_empty(), |card| {
                card.child(muted(tr::no_paired_devices()))
            })
            .children(self.status.earlier.as_ref().map(|earlier| {
                muted(tr::earlier_pairings(earlier.names(), earlier.dir.display()))
            }))
            .children(
                devices
                    .iter()
                    .map(|device| self.render_device(device, device.removal_name(devices), cx)),
            )
    }

    fn device_removal(device: &Device, name: &str) -> Confirm {
        Confirm {
            title: tr::remove_device(name),
            detail: tr::remove_effect().into(),
            button: tr::remove_access(),
            danger: true,
            action: Action::Revoke(device.id.clone()),
        }
    }

    fn render_device(&self, device: &Device, name: String, cx: &mut Context<Self>) -> Div {
        let (kind, _) = device.description();
        let handle = cx.weak_entity();
        let revoke = device.clone();
        let needs_connection_code = self.status.snapshot.as_ref()
            .and_then(|s| s.system_sharing.as_ref())
            .is_some_and(|sh| sh.setup.supported())
            && !device.over_iroh();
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
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        Icon::new(LucideIcon::Monitor)
                            .size(px(16.0))
                            .text_color(rgb(tokens::SECONDARY_FG)),
                    )
                    .child(div().min_w_0().child(name.clone()))
                    .child(muted(kind))
                    .when(needs_connection_code, |el| {
                        el.child(muted(tr::desktop_needs_connection_code()))
                    }),
            )
            .child(Button::new(SharedString::from(format!("local-device-menu:{}", device.id)))
                .accessibility_label(tr::device_actions())
                .label("…").small().ghost().disabled(self.busy)
                .dropdown_menu(move |menu, _, _| {
                    let handle = handle.clone();
                    let revoke = revoke.clone();
                    let name = name.clone();
                    menu.item(PopupMenuItem::new(tr::remove_access()).on_click(move |_, _, cx| {
                        let _ = handle.update(cx, |this, cx| this.ask(Self::device_removal(&revoke, &name), cx));
                    }))
                }))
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
        if matches!(self.status.owner, HostOwner::Application(_)) {
            return card(tr::how_it_runs())
                .child(muted(tr::close_ends_sessions()))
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
            HostOwner::Application(_) => vec![service(
                self,
                "local-install",
                tr::install_service(),
                ServiceTask::Install,
                cx,
            )],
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
                                |this, cx| this.run(Action::TurnOff, cx),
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
        let (paired, visitor) = pairing_banners(&s, incoming);
        if !visitor && paired.is_none() && s.pending.is_none() {
            return None;
        }
        let notices = div().flex().flex_col().flex_shrink_0()
            .children(paired.map(|text| banner(tokens::SUCCESS, text)));
        if !visitor {
            return Some(notices.children(s.pending.as_ref().map(|(_, name)| {
                banner(tokens::WARNING, tr::pairing_banner(name))
            })).into_any_element());
        }
        let name = s.controller.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| tr::paired_device().into());
        let text = match incoming {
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
        let visit = banner(tokens::PRIMARY, text)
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
            );
        Some(notices.child(visit).into_any_element())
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
            .when(self.covers_client(), |view| {
                view.children(
                    self.snapshot()
                        .paired
                        .map(|name| banner(tokens::SUCCESS, tr::paired_with(name))),
                )
            })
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

fn pairing_banners(s: &Snapshot, incoming: Incoming) -> (Option<String>, bool) {
    let receipt = s.paired.as_ref().map(tr::paired_with);
    let visitor = incoming != Incoming::Idle;
    (receipt, visitor)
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
    use super::{Action, DisconnectTarget, LocalHostPanel};
    use gpui_kit::{
        Context, IntoElement, Modifiers, MouseButton, Render, TestAppContext, Window, point, px,
    };

    #[test]
    fn pairing_receipt_keeps_the_visitor_and_disconnect_button() {
        use super::{Incoming, Snapshot, pairing_banners};
        let s = Snapshot { paired: Some("new visitor".into()), ..Default::default() };
        for incoming in [Incoming::Controlled, Incoming::Viewing, Incoming::Terminals] {
            let (receipt, visitor) = pairing_banners(&s, incoming);
            assert!(receipt.is_some() && visitor);
        }
    }

    #[test]
    fn pairing_wait_hint_does_not_assume_the_host_needs_approval() {
        assert!(super::tr::approve_on_host().starts_with("If "));
        assert!(!super::tr::service_detail().contains("approve new devices"));
    }

    #[test]
    fn retrying_a_revocation_only_requests_revocation() {
        let (label, make) = super::sharing_action(super::SharingSetup::Missing, true);
        assert_eq!(label, super::tr::sharing_retry_revoke());
        assert!(matches!(make(String::new()), super::Request::RevokeSharing {}));
        for setup in [super::SharingSetup::Missing, super::SharingSetup::OldPortal, super::SharingSetup::Done] {
            let (label, make) = super::sharing_action(setup, false);
            assert!(matches!(make(String::new()), super::Request::SetUpSharing {}));
            assert!(label == super::tr::system_sharing_set_up() || label == super::tr::system_sharing_set_up_again());
        }
    }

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
    #[cfg(any(windows, target_os = "linux"))]
    fn minimizing_to_the_tray_resets_the_next_offer_and_preserves_withdrawal_notices() {
        use gpui_kit::AppContext as _;
        use deskpane_host::local::{AccessPanel, NumberChange, OfferStatus, Use};
        crate::platform::local_host::tests::isolated_test(|| {
            let mut app = TestAppContext::single();
            app.update(gpui_kit::init);
            let panel = app.new(|cx| LocalHostPanel::new(Default::default(), cx));
            panel.update(&mut app, |panel, cx| {
                let mut status = panel.status.clone();
                status.owner = super::HostOwner::Application(true);
                status.snapshot = Some(super::Snapshot {
                    enabled: true,
                    controller: Some("Guest".into()),
                    access: Some(AccessPanel {
                        change: NumberChange::Changed,
                        number: Some("482 913 053".into()),
                        status: OfferStatus::Withdrawing,
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                panel.apply(status, cx);
                panel.offer.purpose = Use::Pair;
                panel.offer.audio = true;
                let previous = panel.offer.revision();
                assert!(!panel.window_visibility(false, || false));
                assert_eq!(panel.offer.purpose, Use::Pair);
                assert!(panel.window_visibility(false, || true));
                assert!(panel.tray_only && !panel.offer.audio);
                assert_eq!(panel.offer.purpose, Use::Temporary);
                assert_ne!(panel.offer.revision(), previous);
                assert!(panel.tray_access().contains(super::tr::offer_saving()));
                panel.status.snapshot.as_mut().unwrap().access.as_mut().unwrap().status = OfferStatus::RemovalFailed;
                assert!(panel.tray_access().contains(super::tr::offer_retry()));
                assert!(!panel.window_visibility(true, || unreachable!()));
                assert!(!panel.tray_only);
            });
        });
    }

    #[test]
    fn the_panel_can_turn_off_a_host_waiting_for_its_port() {
        use gpui_kit::AppContext as _;
        crate::platform::local_host::tests::with_busy_port(|control| {
            let mut app = TestAppContext::single();
            app.update(gpui_kit::init);
            let panel = app.new(|cx| LocalHostPanel::new(control.clone(), cx));
            app.run_until_parked();
            panel.update(&mut app, |panel, cx| {
                assert!(panel.status.starting && panel.switch_on());
                assert!(panel.status.snapshot.is_none());
                panel.change_switch(!panel.switch_on(), cx);
                let confirm = panel.confirm.take().expect("turning off needs confirmation");
                assert!(matches!(confirm.action, Action::TurnOff));
                panel.run(confirm.action, cx);
            });
            app.run_until_parked();
            panel.read_with(&app, |panel, _| {
                assert!(panel.error.is_none());
                assert!(!panel.switch_on());
            });
        });
    }

    #[test]
    fn removing_a_device_by_its_visible_suffix_survives_reordering() {
        let mut devices = ["a", "b"].map(|prefix| super::Device {
            id: format!("iroh:{}", prefix.repeat(64)),
            // A legacy service drops the beginning to fit the type.
            name: format!("Browser · {}", format!("{prefix}{}", "x".repeat(47)).chars().skip(10).collect::<String>()),
            gamepad: false,
            terminal: false,
            file_transfer: false,
        }).to_vec();
        let target = devices[0].removal_name(&devices);
        let survivor = devices[1].id.clone();
        assert_ne!(target, devices[1].removal_name(&devices));
        assert!(!target.contains(&devices[0].id));
        devices.reverse();
        let device = devices.iter().find(|d| d.removal_name(&devices) == target).unwrap();
        let confirm = LocalHostPanel::device_removal(device, &target);
        assert!(confirm.title.contains(&target));
        let Action::Revoke(id) = confirm.action else { panic!() };
        devices.retain(|d| d.id != id);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, survivor);
        assert_eq!(devices[0].removal_name(&devices), "x".repeat(38));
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
