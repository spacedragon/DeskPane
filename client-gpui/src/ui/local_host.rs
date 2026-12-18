//! The Host side of the main window: this computer's own page, the page shown
//! while someone controls it, and the notice kept visible on the client side.
//!
//! One entity holds the state, so the rest of the client needs only a few
//! hooks in `main_window.rs` and knows nothing about pipes or services.

use std::{sync::Arc, time::Duration};

use deskpane_host::local::{Device, Request, Snapshot};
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
use crate::model::local_host::{HostOwner, Incoming, RoleRouter};
use crate::platform::local_host::{LocalHostControl, ServiceTask, Status};
use crate::ui::theme::{format_duration_hms, status_dot, tokens};

const POLL: Duration = Duration::from_millis(500);

/// Work that leaves the UI thread. UAC prompts can keep it waiting.
#[derive(Clone)]
enum Action {
    Request(fn(String) -> Request, String),
    Service(ServiceTask),
    StartApplication,
    StopApplication,
}

impl Action {
    fn plain(request: fn(String) -> Request) -> Self {
        Self::Request(request, String::new())
    }

    fn run(self, control: &LocalHostControl) -> std::io::Result<()> {
        match self {
            Self::Request(make, id) => control.request(make(id)),
            Self::Service(task) => control.service(task),
            Self::StartApplication => control.start_application(),
            Self::StopApplication => {
                control.stop_application();
                Ok(())
            }
        }
    }
}

struct Confirm {
    title: String,
    detail: &'static str,
    button: &'static str,
    danger: bool,
    action: Action,
}

pub enum LocalHostEvent {
    /// A visitor just took control of this computer.
    Controlled(String),
}

pub struct LocalHostPanel {
    control: Arc<LocalHostControl>,
    status: Status,
    router: RoleRouter,
    busy: bool,
    error: Option<String>,
    confirm: Option<Confirm>,
    _poll: Task<()>,
}

impl EventEmitter<LocalHostEvent> for LocalHostPanel {}

impl LocalHostPanel {
    pub fn new(control: Arc<LocalHostControl>, cx: &mut Context<Self>) -> Self {
        let poll = {
            let control = control.clone();
            cx.spawn(async move |this, cx| {
                loop {
                    let control = control.clone();
                    let status = cx.background_spawn(async move { control.status() }).await;
                    // Unsupported platforms start with an empty panel. Avoid waking
                    // and redrawing the Mac client for a Host that cannot run here.
                    if matches!(status.owner, HostOwner::Unsupported) {
                        return;
                    }
                    if this.update(cx, |this, cx| this.apply(status, cx)).is_err() {
                        return;
                    }
                    cx.background_executor().timer(POLL).await;
                }
            })
        };
        Self {
            control,
            status: Status {
                owner: HostOwner::Unsupported,
                snapshot: None,
                upgrade: false,
            },
            router: RoleRouter::default(),
            busy: false,
            error: None,
            confirm: None,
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
            self.router.observe(status.snapshot.as_ref())
        } else {
            self.router = RoleRouter::default();
            false
        };
        if took_control {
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

    pub fn incoming(&self) -> Incoming {
        self.router.incoming()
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
                Incoming::Controlled => format!("DeskPane · 本机被控中 {name}"),
                Incoming::Viewing => format!("DeskPane · {name} 正在观看本机"),
                Incoming::Terminals => "DeskPane · 远程终端使用中".into(),
                Incoming::Idle if enabled => "DeskPane · 等待连接".into(),
                Incoming::Idle => "DeskPane · 远程控制已暂停".into(),
            },
            connected: incoming != Incoming::Idle,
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

    pub fn disconnect_all(&mut self, cx: &mut Context<Self>) {
        self.run(Action::plain(|_| Request::Disconnect {}), cx);
    }

    fn run(&mut self, action: Action, cx: &mut Context<Self>) {
        // Ending a session must work even while a UAC prompt is open.
        let urgent = matches!(&action, Action::Request(make, id)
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
                NativeBridge::clipboard_write_string(&text);
            })
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.snapshot();
        let (tag, color) = match self.status.owner {
            HostOwner::Unsupported => ("此系统暂不支持", tokens::MUTED_FG),
            HostOwner::Service(false) => ("服务已停止", tokens::WARNING),
            HostOwner::Application(false) => ("未开启", tokens::MUTED_FG),
            _ if self.status.snapshot.is_none() => ("正在连接…", tokens::WARNING),
            _ if !s.enabled => ("已暂停", tokens::WARNING),
            HostOwner::Service(true) => ("服务运行中", tokens::SUCCESS),
            HostOwner::Application(true) => ("随应用运行中", tokens::SUCCESS),
        };
        let detail = match self.status.owner {
            HostOwner::Unsupported => "此系统还没有画面采集和输入支持，只能控制其他设备。",
            HostOwner::Service(_) => {
                "系统服务 · 开机自启 · 授权新设备和终端时由 Windows 请求管理员确认"
            }
            #[cfg(target_os = "linux")]
            HostOwner::Application(_) => "Terminal access only. Desktop sharing requires the Host CLI.",
            #[cfg(not(target_os = "linux"))]
            HostOwner::Application(_) => {
                "以当前用户权限运行 · 不能操作管理员窗口、锁屏和登录界面 · 退出应用即停止"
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
                                            .child("本机被控"),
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
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(32.0))
                    .py(px(24.0))
                    .flex()
                    .flex_col()
                    .gap(px(20.0))
                    .children(self.render_request(&s, cx))
                    .when(running, |page| {
                        page.child(self.render_pairing(&s, cx))
                            .child(self.render_devices(&s, cx))
                    })
                    .child(self.render_owner(cx)),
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
            .child("允许远程控制")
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
                                    title: "暂停远程控制？".into(),
                                    detail: "所有正在进行的控制、观看和终端会立即断开，并拒绝新的连接。",
                                    button: "断开并暂停",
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
                                .child(format!("「{name}」请求与本机配对")),
                        )
                        .children(s.comparison.clone().map(|code| {
                            div()
                                .text_size(px(13.0))
                                .child(format!("核对码 {code}，请确认与对方显示的一致"))
                        }))
                        .children(
                            s.peer_key
                                .clone()
                                .map(|key| muted(format!("设备密钥 {key}"))),
                        )
                        .child(muted(format!("{} 秒后自动取消", s.approval_seconds))),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .flex_shrink_0()
                        .child(self.button("local-deny", "拒绝", cx, move |this, cx| {
                            this.run(Action::Request(|id| Request::Deny { id }, deny.clone()), cx)
                        }))
                        .child(
                            Button::new("local-approve")
                                .label(if by_service {
                                    "查看并批准"
                                } else {
                                    "允许配对"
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
            "重新生成"
        } else {
            "生成配对码"
        };
        card("配对新设备")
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
                    .child(muted(format!(
                        "{}:{:02} 后失效",
                        s.seconds / 60,
                        s.seconds % 60
                    ))),
                None => muted("生成一次性配对码，或在另一台设备的局域网列表中选择本机后在此批准。"),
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
                        row.child(self.copy_button("local-copy", "复制配对信息", everything))
                    })
                    .children(
                        s.addresses
                            .ticket
                            .clone()
                            .map(|t| self.copy_button("local-copy-ticket", "复制连接码", t)),
                    ),
            )
            .children(s.addresses.lan.clone().map(|lan| row("局域网地址", lan)))
            .child(row("本机名称", s.host.clone()))
            .child(row(
                "证书指纹",
                crate::model::store::format_fingerprint_short(&s.fingerprint),
            ))
    }

    fn render_devices(&self, s: &Snapshot, cx: &mut Context<Self>) -> impl IntoElement {
        let clipboard = s.clipboard_allowed;
        card("权限与已配对设备")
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
                            .child("允许剪贴板同步")
                            .child(muted("仅纯文本，且只在对方控制期间同步")),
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
                card.child(muted("还没有配对的设备"))
            })
            .children(
                s.devices
                    .iter()
                    .enumerate()
                    .map(|(index, device)| self.render_device(index, device, cx)),
            )
    }

    fn render_device(&self, index: usize, device: &Device, cx: &mut Context<Self>) -> Div {
        let (terminal, revoke) = (device.clone(), device.clone());
        div()
            .pt(px(12.0))
            .border_t_1()
            .border_color(rgb(tokens::BORDER_SUBTLE))
            .flex()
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
                    .when(device.terminal, |el| el.child(muted("可打开终端"))),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .flex_shrink_0()
                    .child(
                        self.button(
                            ("local-terminal", index),
                            if device.terminal {
                                "取消终端权限"
                            } else {
                                "允许终端"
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
                                            title: format!("允许「{}」（{}）打开终端？", terminal.name, terminal.short_id()),
                                            detail: "该设备可随时以当前用户的权限运行命令，不需要打开桌面。",
                                            button: "允许终端",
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
                        self.button(("local-revoke", index), "撤销配对", cx, move |this, cx| {
                            this.ask(
                                Confirm {
                                    title: format!("撤销「{}」（{}）的配对？", revoke.name, revoke.short_id()),
                                    detail: "它的会话和终端会立即断开，再次连接需要重新配对。",
                                    button: "撤销配对",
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

    /// How the Host runs is a property of this computer, not of a session.
    fn render_owner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(target_os = "linux")]
        if let HostOwner::Application(running) = self.status.owner {
            return card("Foreground Host")
                .child(muted("Closing DeskPane ends all sessions and terminals."))
                .when(running, |card| card.child(
                    self.button("local-close", "Stop Host", cx, |this, cx| {
                        this.run(Action::StopApplication, cx)
                    }).disabled(self.busy)
                ))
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
                        self.button("local-upgrade", "更新服务", cx, |this, cx| {
                            this.ask(
                                Confirm {
                                    title: "用本程序更新系统服务？".into(),
                                    detail: "已安装的服务程序与本程序不同。更新会保留配对和设置，远控会短暂断开，从安装目录运行的旧版托盘和应用会被关闭。已停止的服务更新后仍保持停止。",
                                    button: "更新服务",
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
                        self.button("local-stop", "停止服务", cx, |this, cx| {
                            this.ask(
                                Confirm {
                                    title: "停止系统服务？".into(),
                                    detail: "所有远控会断开。下次开机时服务会自动启动。",
                                    button: "停止服务",
                                    danger: true,
                                    action: Action::Service(ServiceTask::Stop),
                                },
                                cx,
                            )
                        })
                        .disabled(self.busy)
                    } else {
                        service(self, "local-start", "启动服务", ServiceTask::Start, cx)
                    },
                    self.button("local-uninstall", "卸载服务", cx, |this, cx| {
                        this.ask(
                            Confirm {
                                title: "卸载系统服务？".into(),
                                detail: "会删除本机的服务证书和所有来访设备的配对。已保存的外连设备不受影响。",
                                button: "卸载服务",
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
                    "安装为系统服务",
                    ServiceTask::Install,
                    cx,
                )];
                if running {
                    buttons.push(
                        self.button("local-close", "停止本机被控", cx, |this, cx| {
                            this.run(Action::StopApplication, cx)
                        })
                        .disabled(self.busy),
                    );
                }
                buttons
            }
        };
        card("运行方式")
            .child(muted(match self.status.owner {
                HostOwner::Service(_) => "由独立的系统服务提供。关闭本应用不影响服务。",
                _ => "系统服务可以开机自启，并支持锁屏和管理员窗口。安装和启动需要管理员确认，本应用始终以普通权限运行。",
            }))
            .child(div().flex().gap(px(8.0)).children(buttons))
            .into_any_element()
    }

    fn render_controlled(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.snapshot();
        let viewing = self.router.incoming() == Incoming::Viewing;
        let name = s.controller.clone().unwrap_or_else(|| "已配对设备".into());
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
                                                "本机正在被观看"
                                            } else {
                                                "本机被控中"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(18.0))
                                            .child(format_duration_hms(s.elapsed)),
                                    ),
                            )
                            .child(format!("「{name}」已连接到 {}", s.host)),
                    )
                    .child(
                        Button::new("local-disconnect")
                            .label("立即断开")
                            .on_click(cx.listener(|this, _, _, cx| this.disconnect_all(cx))),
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
                        card("当前会话")
                            .child(row("设备", name))
                            .child(row(
                                "权限",
                                if viewing {
                                    "仅观看"
                                } else {
                                    "查看画面并控制键鼠"
                                },
                            ))
                            .child(row(
                                "剪贴板",
                                match (s.clipboard_allowed, s.clipboard_active) {
                                    (false, _) => "已禁止",
                                    (true, true) => "正在同步文本",
                                    (true, false) => "未使用",
                                },
                            ))
                            .when(s.terminals > 0, |card| {
                                card.child(row("终端", format!("{} 个正在运行", s.terminals)))
                            })
                            .children(s.input_error.clone().map(|text| row("输入受限", text))),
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
                    .child(muted(
                        "返回客户端不会断开对方，也不影响本机正在控制的其他设备。",
                    ))
                    .child(
                        div()
                            .flex()
                            .gap(px(8.0))
                            .child(self.button(
                                "controlled-pause",
                                "断开并暂停远程控制",
                                cx,
                                |this, cx| this.run(Action::plain(|_| Request::Pause {}), cx),
                            ))
                            .child(self.button(
                                "controlled-back",
                                "返回客户端",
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
        if incoming == Incoming::Idle {
            // A pending request expires. Show it wherever the user is.
            let (_, name) = s.pending.clone()?;
            return Some(
                banner(
                    tokens::WARNING,
                    format!("「{name}」请求与本机配对，请到「本机被控」处理"),
                )
                .into_any_element(),
            );
        }
        let name = s.controller.clone().unwrap_or_default();
        let text = match incoming {
            Incoming::Controlled => {
                format!("本机被控中 · {name} · {}", format_duration_hms(s.elapsed))
            }
            Incoming::Viewing => {
                format!("{name} 正在观看本机 · {}", format_duration_hms(s.elapsed))
            }
            _ => format!("有 {} 个远程终端正在本机运行", s.terminals),
        };
        let (show, stop) = (panel.clone(), panel.clone());
        Some(
            banner(tokens::PRIMARY, text)
                .when(incoming >= Incoming::Viewing, |bar| {
                    bar.child(Button::new("banner-show").label("查看").xsmall().on_click(
                        move |_, _, cx| show.update(cx, |this, cx| this.show_visitor(cx)),
                    ))
                })
                .child(
                    Button::new("banner-disconnect")
                        .label("断开")
                        .xsmall()
                        .on_click(move |_, _, cx| {
                            stop.update(cx, |this, cx| this.disconnect_all(cx))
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
                if let Some(confirm) = this.confirm.take() {
                    this.run(confirm.action, cx);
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
                                .child(confirm.detail),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(8.0))
                                .child(self.button("local-cancel", "取消", cx, |this, cx| {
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
    div()
        .text_size(px(12.0))
        .text_color(rgb(tokens::MUTED_FG))
        .child(text.into())
}

fn card(title: &'static str) -> Div {
    div()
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
